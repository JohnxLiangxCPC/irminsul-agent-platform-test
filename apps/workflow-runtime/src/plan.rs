//! Plan exactly one visit against the authorized active prefix. Old step
//! outputs never move. A return only changes the next checkpoint's cursor.
use super::{gateway::Call, *};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use storage::workflows::{Next, Response, Run, Transition, Usage};
use workflow::{Action, Context, Counter, Node, Overflow, Reason, Retry, Visit};

#[derive(Default)]
pub(super) struct Local {
    pub input: Option<Value>,
    pub response: Option<Response>,
}

fn digest(s: &Snapshot, b: &Binding, r: &Run, post: &str, input: &Value) -> String {
    let bytes = json!({"version":r.version_id,"actor":r.subject,"operation":r.run_id,
        "deployment":binding(b),"target":b.deployment.targets[post],"schema":s.schema_pin(post),
        "node":post,"arguments":input})
    .to_string();
    format!(
        "sha256:{}",
        hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            bytes.as_bytes()
        ))
    )
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Cursor {
    pub path: Vec<Uuid>,
    counters: BTreeMap<String, Counter>,
    history: BTreeMap<String, Vec<Value>>,
    working: Value,
    sources: BTreeMap<String, Uuid>,
}

pub(super) struct BranchPlan {
    pub input: Value,
    pub call: Call,
    pub reserve: Usage,
    pub name: String,
}

// Fixture tariff: one unit per aggregate model token or tool operation.
// Reserve a byte per possible input token plus framing and the output cap.
fn charge(call: &Call, input: &Value, context: &Value) -> Result<Usage, workflow::Error> {
    let extra = match call {
        Call::Specialist { .. } => {
            return Ok(Usage {
                tokens: 4096,
                cost: 4096,
            });
        }
        Call::Read { .. } | Call::Write { .. } => return Ok(Usage { tokens: 0, cost: 1 }),
        Call::Model {
            instructions,
            fields,
            max_output_tokens,
            ..
        } => instructions.len() + fields.to_string().len() + *max_output_tokens as usize,
        Call::Summary {
            max_output_tokens, ..
        } => *max_output_tokens as usize,
    };
    let tokens = i32::try_from(extra + input.to_string().len() + context.to_string().len() + 64)
        .map_err(|_| workflow::Error::Budget)?;
    Ok(Usage {
        tokens,
        cost: i64::from(tokens),
    })
}

pub(super) struct ChildPlan {
    pub version: Uuid,
    pub digest: String,
    pub limits: workflow::Limits,
}

pub(super) struct Plan {
    pub child: Option<ChildPlan>,
    pub branches: Vec<BranchPlan>,
    pub approval: Option<String>,
    pub next: Transition,
    pub call: Option<Call>,
    pub input: Value,
    pub context: Value,
    pub reserve: Usage,
    pub retry: Retry,
    pub blocked_reason: Option<&'static str>,
}

fn region(s: &Snapshot, id: &str) -> Option<String> {
    s.graph().region(id).map(str::to_owned)
}

impl Plan {
    pub fn build(
        s: &Snapshot,
        b: &Binding,
        r: &Run,
        mut cursor: Cursor,
        path: &[Visit],
        local: Local,
        skills: &WorkflowSkills,
    ) -> Result<Self, workflow::Error> {
        use workflow::Error;
        let node = s.graph().nodes.get(&r.node).ok_or(Error::Path)?;
        let mut p = Self {
            child: None,
            branches: vec![],
            approval: None,
            next: Transition::stop(r, "ready", "next"),
            call: None,
            input: Value::Null,
            context: Value::Null,
            reserve: Usage::default(),
            retry: Retry::default(),
            blocked_reason: None,
        };
        let working = std::mem::take(&mut cursor.working);
        cursor.sources.clear();
        cursor.path.push(r.visit_id);
        let mut target = node.next();
        let mut returned = None;
        if let Node::HumanApproval {
            next,
            timeout_seconds,
            ..
        } = node
        {
            p.input = json!(s.map(&r.node, path)?);
            let action = digest(s, b, r, next, &p.input);
            if r.state != "waiting" {
                p.approval = Some(action);
                p.next.state = "waiting";
                p.next.reason = "approval_requested";
                p.next.backoff_ms = timeout_seconds * 1000;
                return Ok(p);
            }
            let Some(response) = local.response else {
                p.next = Transition::stop(r, "timed_out", "approval_expired");
                return Ok(p);
            };
            if action != response.action_digest {
                return Err(Error::Integrity);
            }
            p.next.signal = Some(response.signal_id);
            p.next.rule = Some(response.decision.clone());
            match response.decision.as_str() {
                "approve" => {
                    p.next.output = Some(p.input.take());
                    p.next.reason = "approved";
                }
                "reject" => {
                    p.next.state = "rejected";
                    p.next.reason = "rejected";
                    return Ok(p);
                }
                "return" => returned = Some(response.feedback.ok_or(Error::Mapping)?),
                _ => return Err(Error::Rule),
            }
        }
        match node {
            Node::Input { .. } => {
                if !path.is_empty() {
                    return Err(Error::Path);
                }
                let bytes = local.input.ok_or(Error::Mapping)?.to_string();
                p.next.output = Some(json!(s.result(&r.node, bytes.as_bytes())?));
            }
            Node::Wait { seconds, .. } => {
                s.path(&r.node, path)?;
                if r.state != "waiting" {
                    p.next.state = "waiting";
                    p.next.reason = "timer_started";
                    p.next.backoff_ms = seconds * 1000;
                    return Ok(p);
                }
                if r.lease_ms > 0 {
                    return Err(Error::Path);
                }
                p.next.reason = "timer_elapsed";
                p.next.output = Some(json!({}));
            }
            Node::HumanApproval { .. } if returned.is_none() => {}
            Node::SubWorkflow {
                version, digest, ..
            } => {
                p.input = json!(s.map(&r.node, path)?);
                p.child = Some(ChildPlan {
                    version: *version,
                    digest: digest.clone(),
                    limits: b.deployment.limits,
                });
            }
            Node::Parallel { branches, .. } => {
                let inputs = s.fork(&r.node, path)?;
                for (name, branch) in branches {
                    let input = json!(inputs[name]);
                    let call = match branch {
                        workflow::Branch::Model {
                            alias,
                            instructions,
                            fields,
                            max_output_tokens,
                            ..
                        } => Call::Model {
                            alias: alias.clone(),
                            instructions: instructions.clone(),
                            fields: json!(fields),
                            max_output_tokens: *max_output_tokens,
                        },
                        workflow::Branch::McpRead { max_bytes, .. } => {
                            let key = format!("{}.{name}", r.node);
                            Call::Read {
                                target: b.deployment.targets.get(&key).ok_or(Error::Tool)?.clone(),
                                schema: s.schema_pin(&key).ok_or(Error::Schema)?.into(),
                                max_bytes: *max_bytes,
                            }
                        }
                    };
                    let reserve = charge(&call, &input, &Value::Null)?;
                    p.reserve.tokens += reserve.tokens;
                    p.reserve.cost += reserve.cost;
                    p.branches.push(BranchPlan {
                        name: name.clone(),
                        call,
                        input,
                        reserve,
                    });
                }
                p.next.reason = "joined";
                p.next.strategy = Some("all");
            }
            Node::Specialist { version, .. } => {
                p.input = json!(s.map(&r.node, path)?);
                p.call = Some(Call::Specialist { version: *version });
            }
            Node::McpWrite { .. } => {
                p.input = json!(s.map(&r.node, path)?);
                p.call = Some(Call::Write {
                    target: b.deployment.targets[&r.node].clone(),
                    schema: s.schema_pin(&r.node).ok_or(Error::Schema)?.into(),
                    digest: digest(s, b, r, &r.node, &p.input),
                });
            }
            Node::HumanReview { .. } => {
                // Validate the projected candidate. Only a separately authorized
                // reviewer can release it. There is no automatic successor.
                s.map(&r.node, path)?;
                p.next.state = "review_required";
                p.next.reason = "human_review";
            }
            Node::Map { .. } | Node::Output { .. } => {
                p.next.output = Some(json!(s.map(&r.node, path)?));
                if target.is_none() {
                    p.next.state = "succeeded";
                    p.next.reason = "completed";
                }
            }
            Node::Model {
                alias,
                instructions,
                fields,
                max_output_tokens,
                retry,
                ..
            } => {
                p.input = json!(s.map(&r.node, path)?);
                p.context = working;
                p.retry = *retry;
                p.call = Some(Call::Model {
                    alias: alias.clone(),
                    instructions: instructions.clone(),
                    fields: json!(fields),
                    max_output_tokens: *max_output_tokens,
                });
            }
            Node::Skill {
                binding,
                alias,
                fields,
                max_output_tokens,
                retry,
                ..
            } => {
                p.input = json!(s.map(&r.node, path)?);
                p.context = working;
                p.retry = *retry;
                p.call = Some(Call::Model {
                    alias: alias.clone(),
                    fields: json!(fields),
                    max_output_tokens: *max_output_tokens,
                    instructions: skills.instructions(binding).ok_or(Error::Skill)?,
                });
            }
            Node::McpRead {
                max_bytes, retry, ..
            } => {
                p.input = json!(s.map(&r.node, path)?);
                p.retry = *retry;
                p.call = Some(Call::Read {
                    target: b.deployment.targets[&r.node].clone(),
                    schema: s.schema_pin(&r.node).ok_or(Error::Schema)?.into(),
                    max_bytes: *max_bytes,
                });
            }
            Node::HumanApproval { .. }
            | Node::Condition { .. }
            | Node::Switch { .. }
            | Node::AiDecision { .. } => {
                let counter = region(s, &r.node)
                    .and_then(|name| cursor.counters.get(&name).copied())
                    .unwrap_or_default();
                let d = s.decide(&r.node, path, counter)?;
                p.next.rule = Some(d.rule.into());
                p.next.output = Some(json!({}));
                match d.action {
                    Action::Next(id) => target = Some(id),
                    Action::Review(reason) => {
                        p.next.state = "review_required";
                        p.next.reason = match reason {
                            Reason::Escalation => "ai_escalation",
                            Reason::DefaultHold => "default_hold",
                            Reason::Iterations => "iteration_limit",
                            Reason::NoImprovement => "no_improvement",
                        };
                    }
                    Action::Reenter(ret) => {
                        let mut fields = BTreeMap::new();
                        for (key, item) in ret.fields {
                            cursor.sources.insert(key.clone(), item.source_visit);
                            fields.insert(key, item.value);
                        }
                        if let Some(feedback) = returned {
                            cursor.sources.insert("feedback".into(), r.visit_id);
                            fields.insert("feedback".into(), json!(feedback));
                        }
                        let fields = json!(fields);
                        p.next.reason = "return";
                        p.next.strategy = Some(match ret.context {
                            Context::Reset => "reset",
                            Context::Feedback => {
                                cursor.working = fields;
                                "feedback"
                            }
                            Context::Replace => {
                                cursor.working = fields;
                                "replace"
                            }
                            Context::Append {
                                max_entries,
                                max_bytes,
                                overflow,
                            } => {
                                let history = cursor.history.entry(ret.edge.into()).or_default();
                                history.push(fields);
                                while history.len() > *max_entries
                                    || json!(history).to_string().len() > *max_bytes
                                {
                                    if history.len() == 1
                                        || matches!(overflow, Overflow::ReviewRequired)
                                    {
                                        p.next.state = "review_required";
                                        p.next.reason = "context_limit";
                                        p.next.strategy = Some("append");
                                        return Ok(p);
                                    }
                                    history.remove(0);
                                }
                                cursor.working = json!(history);
                                "append"
                            }
                            Context::Summarize {
                                alias,
                                max_output_tokens,
                                max_bytes,
                            } => {
                                p.input = fields;
                                p.call = Some(Call::Summary {
                                    alias: alias.clone(),
                                    max_output_tokens: *max_output_tokens,
                                    max_bytes: *max_bytes,
                                });
                                "summarize"
                            }
                        });
                        cursor.path.truncate(ret.keep);
                        // An outer return begins a fresh inner invocation. Previous
                        // visits remain in the journal, never in the new working set.
                        let outer = &s.graph().loops[ret.region];
                        for (key, inner) in &s.graph().loops {
                            if key != ret.region && inner.members.is_subset(&outer.members) {
                                cursor.counters.remove(key);
                                for edge in inner.returns.keys() {
                                    cursor.history.remove(edge);
                                }
                            }
                        }
                        cursor.counters.insert(ret.region.into(), ret.counter);
                        target = Some(ret.to);
                    }
                }
            }
        }
        if let Some(node) = target {
            let region = region(s, node);
            let iteration = region
                .as_ref()
                .and_then(|name| cursor.counters.get(name))
                .map_or(1, |c| c.iteration as i32);
            p.next.next = Some(Next {
                node: node.into(),
                write: matches!(s.graph().nodes[node], Node::McpWrite { .. }),
                region,
                iteration,
            });
        }
        p.next.cursor = json!(cursor);
        if let Some(call) = &p.call {
            p.reserve = charge(call, &p.input, &p.context)?;
        }
        Ok(p)
    }

    pub fn blocked(&self, r: &Run, b: &Binding) -> Option<&'static str> {
        let limits = &b.deployment.limits;
        if r.attempts + self.branches.len() as i32 >= limits.max_attempts as i32
            || r.ordinal >= self.retry.max_attempts as i32
        {
            Some("attempt_limit")
        } else if i64::from(r.tokens) + i64::from(self.reserve.tokens)
            > i64::from(limits.max_tokens)
        {
            Some("token_limit")
        } else if r.cost + self.reserve.cost > i64::from(limits.max_cost_units.unwrap_or_default())
        {
            Some("cost_limit")
        } else {
            None
        }
    }

    pub fn result(&mut self, s: &Snapshot, r: &Run, bytes: &[u8]) -> Result<(), workflow::Error> {
        use workflow::Error;
        match &self.call {
            Some(Call::Summary { max_bytes, .. }) => {
                if bytes.len() > workflow::MAX_BYTES {
                    return Err(Error::Result);
                }
                let summary: String = serde_json::from_slice(bytes).map_err(|_| Error::Result)?;
                if summary.trim().is_empty() || summary.len() > *max_bytes || summary.contains('\0')
                {
                    return Err(Error::Result);
                }
                self.next.cursor["working"] = json!({"summary":summary});
            }
            Some(_) => {
                self.next.output = Some(json!(s.result(&r.node, bytes)?));
            }
            None => return Err(Error::Result),
        }
        Ok(())
    }
}
