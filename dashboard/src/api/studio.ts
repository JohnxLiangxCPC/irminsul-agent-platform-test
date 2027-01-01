import * as sdk from "@irminsul/sdk/studio";
import { client } from "@irminsul/sdk/studio/client";
import { sessionConfig } from "@irminsul/auth";

client.setConfig(sessionConfig());

export class Failure extends Error {
  constructor(readonly status: number) { super("Studio request failed"); }
}
client.interceptors.error.use((error, response, request) =>
  request?.url === location.origin + "/api/v1/me" ? error : new Failure(response?.status ?? 0));

let csrf: string | undefined;
client.interceptors.request.use(request => {
  const path = new URL(request.url).pathname;
  const privateRead = path.endsWith("/private-review") || path.startsWith("/api/v1/workflow-releases/") ||
    path.startsWith("/api/v1/workflows/") || path.startsWith("/api/v1/skills/") || path.startsWith("/api/v1/skill-submissions");
  if (csrf && (request.method !== "GET" || privateRead)) request.headers.set("X-CSRF-Token", csrf);
  return request;
});

export async function studioSession() {
  csrf = undefined;
  const result = await sdk.readStudioSession();
  if (result.response?.status === 200 && typeof result.data?.csrfToken === "string") {
    csrf = result.data.csrfToken;
  }
  return result;
}

export async function logoutStudio() {
  const token = csrf;
  csrf = undefined;
  if (!token) throw new Failure(401);
  const { response } = await sdk.logoutStudio({ headers: { "X-CSRF-Token": token } });
  if (response?.status !== 204) throw new Failure(response?.status ?? 0);
}

const request = { throwOnError: true } as const;
const key = (id: string) => ({ "Idempotency-Key": id });
const match = (head: Pick<sdk.Revision, "revision">) => ({ "If-Match": '"' + head.revision + '"' });

export async function discover() {
  const { data: report } = await sdk.testConnection({
    ...request, body: { connectionRef: "sandbox" },
  });
  if (report.revision !== "gateway-v1" || report.connectionRef !== "sandbox") throw new Failure(502);
  const [models, tools] = await Promise.all([sdk.listModels(request), sdk.listTools(request)]);
  return { report, models: models.data, tools: tools.data };
}

export type Catalog = Awaited<ReturnType<typeof discover>>;

export const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export async function draftHistory(id: string) {
  if (!uuid.test(id)) throw new Failure(404);
  const { data } = await sdk.draftHistory({ ...request, path: { id } });
  if (!data.length) throw new Failure(404);
  if (data.some(change => !uuid.test(change.event_id) || !Number.isSafeInteger(change.recorded_at_micros) ||
    !Array.isArray(change.changed_fields) || (change.action === "version_frozen" ?
      !change.version_id || !uuid.test(change.version_id) : change.version_id !== null))) throw new Failure(502);
  return data.reverse();
}

export async function loadDraft(id: string) {
  if (!uuid.test(id)) throw new Failure(404);
  const path = { id };
  const { data: head } = await sdk.readDraft({ ...request, path });
  if (head.agent_id !== id.toLowerCase()) throw new Failure(502);
  const changes = await draftHistory(id);
  if (changes[0].revision !== head.revision) throw new Failure(412);
  const latest = changes.find(change => change.version_id)?.version_id;
  return { head, version: latest ? await version(latest, head.agent_id) : undefined };
}

export async function save(body: sdk.Agent, operation: string, head?: sdk.Revision) {
  if (!head) return (await sdk.createDraft({ ...request, body, headers: key(operation) })).data;
  return (await sdk.updateDraft({
    ...request, body, path: { id: head.agent_id }, headers: match(head),
  })).data;
}

export async function deleteDraft(head: sdk.Revision) {
  const { response } = await sdk.deleteDraft({
    ...request, path: { id: head.agent_id }, headers: match(head),
  });
  if (response.status !== 204) throw new Failure(502);
}

export async function version(id: string, agentId?: string) {
  if (!uuid.test(id)) throw new Failure(404);
  const { data } = await sdk.readVersion({ ...request, path: { id } });
  if (data.version_id !== id.toLowerCase() || (agentId && data.agent_id !== agentId)) throw new Failure(502);
  return data;
}

export async function freeze(head: sdk.Revision, operation: string) {
  const { data } = await sdk.freezeVersion({
    ...request, path: { id: head.agent_id }, headers: { ...key(operation), ...match(head) },
  });
  return version(data.version_id, head.agent_id);
}

export async function openPreview(id: string, operation: string) {
  return (await sdk.openPreview({ ...request, path: { id }, headers: key(operation) })).data;
}

export async function submitTask(id: string, input: string, operation: string, session?: sdk.SessionHandle) {
  return (await sdk.submitPreviewTask({
    ...request, path: { id }, headers: key(operation), body: { input, session },
  })).data;
}

export function validReference(id: string) {
  return /^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,127}$/.test(id);
}

export async function readRun(id: string) {
  if (!validReference(id)) throw new Failure(404);
  const { data } = await sdk.readRun({ ...request, path: { id } });
  if ((data.runId !== id && data.platformTaskId !== id) || data.activity.length > 16 ||
      data.activity[0]?.kind !== "task_admitted" || (data.status === "completed") !== !!data.answer) throw new Failure(502);
  return data;
}

export async function cancelRun(run: sdk.Run, operation: string) {
  const { data } = await sdk.cancelRun({
    ...request, path: { id: run.runId }, headers: key(operation),
  });
  if (data.runId !== run.runId || data.platformTaskId !== run.platformTaskId) throw new Failure(502);
}

export async function startSession(versionId: string, operation: string) {
  return (await sdk.startSession({
    ...request, headers: key(operation), body: { versionId, optIn: true },
  })).data;
}

export async function listSessions() {
  const { data } = await sdk.listSessions(request);
  if (!Array.isArray(data) || data.some(row => !uuid.test(row.sessionId) || !uuid.test(row.versionId) ||
    !Number.isSafeInteger(row.generation) || row.generation < 1 || typeof row.active !== "boolean" ||
    (row.receipt !== null && !uuid.test(row.receipt)) || typeof row.erased !== "boolean")) throw new Failure(502);
  return data;
}

function checkedReceipt(data: sdk.DeletionReceipt, sessionId: string) {
  // A receipt identifies the generation reached by invalidating the previous one.
  if (data?.sessionId !== sessionId || !uuid.test(data.receipt) || typeof data.erased !== "boolean" ||
    !Number.isSafeInteger(data.generation) || data.generation < 2) throw new Failure(502);
  return data;
}

export async function readDeletion(sessionId: string, receipt: string) {
  if (!uuid.test(sessionId) || !uuid.test(receipt)) throw new Failure(404);
  const { data, response } = await sdk.readDeletion({ ...request, path: { id: sessionId, receipt } });
  if (response.status !== 200 || data?.receipt !== receipt) throw new Failure(502);
  return checkedReceipt(data, sessionId);
}

export async function invalidate(session: sdk.SessionHandle, forget: boolean, operation: string) {
  const args = { ...request, path: { id: session.sessionId }, headers: key(operation),
    body: { generation: session.generation } };
  const { data, response } = forget ? await sdk.forgetSession(args) : await sdk.resetSession(args);
  if (response.status !== 202 || data?.generation !== session.generation + 1) throw new Failure(502);
  return checkedReceipt(data, session.sessionId);
}

export type { ReleaseCandidate, ReleaseReview, Release, ComparisonValue } from "@irminsul/sdk/studio";

export type { PrivateReview } from "@irminsul/sdk/studio";

const digest = /^sha256:[a-f0-9]{64}$/;

export async function reviewPrivateCandidate(id: string) {
  if (!uuid.test(id)) throw new Failure(404);
  const { data: r } = await sdk.reviewPrivateCandidate({ ...request, path: { id } });
  const base = r.baseline;
  if (r.versionId !== id.toLowerCase() || r.action !== "register_private" || r.visibility !== "private" ||
      r.environment !== "sandbox" || r.target !== "review-private" || r.alias !== "pr-summarizer-preview" ||
      r.registrationName !== r.alias + "-" + r.versionId || r.agentName !== "pr-summarizer" ||
      !r.tenant || !r.project || ![r.definitionDigest, r.bindingDigest, r.reviewDigest].every(d => digest.test(d)) ||
      !Number.isSafeInteger(r.expiresAt) || !Array.isArray(r.requiredNodes) || r.requiredNodes.join(",") !== "node-a,node-b" ||
      !Array.isArray(r.changedFields) || r.changedFields.some(field => typeof field !== "string") ||
      (base !== null && (!base || !uuid.test(base.versionId) || !uuid.test(base.deploymentId) ||
        !digest.test(base.reviewDigest) || !digest.test(base.definitionDigest)))) throw new Failure(409);
  return r;
}

export async function approvePrivateCandidate(review: sdk.PrivateReview, operation: string) {
  const { versionId, reviewDigest, expiresAt } = review;
  const { data, response } = await sdk.approvePrivateCandidate({
    ...request, path: { id: versionId }, headers: key(operation), body: { reviewDigest, expiresAt },
  });
  if (response.status !== 200 || data?.versionId !== versionId || data.reviewDigest !== reviewDigest ||
      data.expiresAt !== expiresAt || !uuid.test(data.approvalId)) throw new Failure(502);
  return data.approvalId;
}

export async function queuePrivateCandidate(versionId: string, approvalId: string, operation: string) {
  const { data, response } = await sdk.queuePrivateCandidate({
    ...request, path: { id: versionId }, headers: key(operation), body: { approvalId },
  });
  if (response.status !== 202 || data?.versionId !== versionId || data.approvalId !== approvalId ||
      !uuid.test(data.jobId)) throw new Failure(502);
  return data.jobId;
}

export type { WorkflowReleaseReview, WorkflowReleasePin } from "@irminsul/sdk/studio";

function validPin(pin: sdk.WorkflowReleasePin) {
  return pin && uuid.test(pin.jobId) && uuid.test(pin.versionId) && digest.test(pin.digest) &&
    typeof pin.registrationId === "string" && validReference(pin.registrationId) && Number.isSafeInteger(pin.revision) && pin.revision > 0;
}

export async function reviewWorkflowRelease(version: string, rollback?: string) {
  if (!uuid.test(version) || (rollback !== undefined && !uuid.test(rollback))) throw new Failure(400);
  const id = version.toLowerCase();
  const source = rollback?.toLowerCase();
  const { data: review } = source ?
    await sdk.reviewWorkflowRollback({ ...request, path: { id, source } }) :
    await sdk.reviewWorkflowRelease({ ...request, path: { id } });
  const m = review.manifest;
  const prior = m.rollbackOf;
  const base = m.baseline;
  const [connection, environment, visibility] = m.changes;
  const limits = m.limits;
  if (m.versionId !== id || m.tenant !== "demo" || m.project !== "review" || m.environment !== "target-fixture" ||
      m.alias !== "workflow-assistant" || !Number.isSafeInteger(review.expiresAt) ||
      !Number.isSafeInteger(m.privateRevision) || m.privateRevision < 1 || !uuid.test(m.testEvent) ||
      ![review.reviewDigest, m.definitionDigest, m.cardDigest, m.privateBinding, m.profile].every(d => digest.test(d)) ||
      typeof m.delegated !== "boolean" || m.nodes.join(",") !== "node-a,node-b" ||
      ![limits.maxAttempts, limits.maxTokens, limits.maxSeconds, limits.maxCostUnits ?? 1]
        .every(n => Number.isSafeInteger(n) && n > 0) ||
      m.changes.length !== 3 || connection.field !== "connection" || !uuid.test(connection.from) ||
      !uuid.test(connection.to) || connection.from === connection.to ||
      environment.field !== "environment" || environment.from !== "sandbox" || environment.to !== m.environment ||
      visibility.field !== "visibility" || visibility.from !== "private" || visibility.to !== "public" ||
      (base !== null && (!validPin(base) || base.versionId === id)) ||
      (source ? m.action !== "rollback_workflow_fixture" || !base || !prior || !validPin(prior) ||
        prior.versionId !== id || prior.jobId !== source || prior.digest !== m.definitionDigest ||
        prior.jobId === base.jobId || prior.revision >= base.revision :
        m.action !== "promote_workflow_fixture" || prior !== undefined)) throw new Failure(409);
  return review;
}

export async function approveWorkflowRelease(review: sdk.WorkflowReleaseReview, operation: string) {
  const { versionId: id, rollbackOf } = review.manifest;
  const body = { reviewDigest: review.reviewDigest, expiresAt: review.expiresAt };
  const args = { ...request, headers: key(operation), body };
  const { data, response } = rollbackOf ?
    await sdk.approveWorkflowRollback({ ...args, path: { id, source: rollbackOf.jobId } }) :
    await sdk.approveWorkflowRelease({ ...args, path: { id } });
  if (response.status !== 202 || data?.versionId !== id || data.rollbackOf !== (rollbackOf?.jobId ?? null) ||
      data.reviewDigest !== body.reviewDigest || data.expiresAt !== body.expiresAt ||
      !uuid.test(data.jobId) || data.jobId === rollbackOf?.jobId || data.jobId === review.manifest.baseline?.jobId)
    throw new Failure(502);
  return data.jobId;
}

export async function candidates() {
  return (await sdk.listReleaseCandidates(request)).data;
}

export async function reviewRelease(candidate: sdk.ReleaseCandidate) {
  const path = { id: candidate.versionId };
  const { data } = await sdk.reviewRelease({ ...request, path });
  const m = data.manifest;
  if (m.versionId !== path.id || m.sourcePreview !== candidate.previewId ||
      m.definitionDigest !== candidate.definitionDigest || (candidate.releaseId ?
        m.action !== "rollback_fixture" || m.rollbackOf !== candidate.releaseId || !m.baseline :
        m.action !== "promote_fixture" || m.rollbackOf) ||
      m.environment !== "target-fixture" || m.target !== "review-public") throw new Failure(409);
  return data;
}

export async function approveRelease(review: sdk.ReleaseReview, operation: string) {
  const path = { id: review.manifest.versionId };
  const body = { reviewDigest: review.reviewDigest, expiresAt: review.expiresAt };
  const args = { ...request, headers: key(operation) };
  const { data } = review.manifest.rollbackOf ?
    await sdk.rollbackRelease({ ...args, path: { id: review.manifest.rollbackOf }, body: { ...body, versionId: path.id } }) :
    await sdk.approveRelease({ ...args, path, body });
  if (data.action !== review.manifest.action) throw new Failure(409);
  if (data.reviewDigest !== review.reviewDigest || data.versionId !== path.id ||
      data.definitionDigest !== review.manifest.definitionDigest || data.expiresAt !== body.expiresAt) throw new Failure(409);
  return data;
}

export async function readRelease(candidate: sdk.ReleaseCandidate, id: string) {
  const { data } = await sdk.readRelease({ ...request, path: { id } });
  if (data.releaseId !== id || data.versionId !== candidate.versionId ||
      data.definitionDigest !== candidate.definitionDigest || data.target !== "review-public" ||
      data.environment !== "target-fixture" || data.alias !== "pr-summarizer") throw new Failure(409);
  if ((data.deployment === "active" || data.deployment === "draining") &&
      (data.state !== "completed" || data.phase !== "smoke" || !data.registrationId ||
       !data.revision || data.smokeTask !== "smoke-" + id || data.rejectedNodes.length ||
       data.nodes.join(",") !== "node-a,node-b")) throw new Failure(409);
  return data;
}

export type { SkillComparison, SkillPackage, SkillRevision, SkillReview, SkillSubmission, SkillRelease, SkillReleaseDetail } from "@irminsul/sdk/studio";

export async function skillHistory(name: string, before?: number) {
  if (!/^[a-z][a-z0-9-]{0,62}$/.test(name)) throw new Failure(404);
  const { data } = await sdk.skillDraftHistory({ ...request, path: { name }, query: { before } });
  if (data.some(row => row.name !== name)) throw new Failure(409);
  return data;
}

function sameRevision(actual: sdk.SkillRevision, expected: sdk.SkillRevision) {
  return actual.name === expected.name && actual.version === expected.version &&
    actual.revision === expected.revision && actual.digest === expected.digest;
}

function verifyComparison(view: sdk.SkillComparison, target: sdk.SkillRevision, base?: sdk.SkillRevision) {
  if (!sameRevision(view.target, target) ||
      (base ? !view.base || !sameRevision(view.base, base) : view.base !== null)) throw new Failure(409);
}

export async function skillDiff(head: sdk.SkillRevision, base?: sdk.SkillRevision) {
  if (base && (base.name !== head.name || base.revision >= head.revision)) throw new Failure(409);
  const path = { name: head.name, revision: head.revision };
  const { data } = await sdk.compareSkill({ ...request, path, query: { base: base?.revision } });
  verifyComparison(data, head, base);
  return data;
}

export async function skillDocument(head: sdk.SkillRevision) {
  const path = { name: head.name, revision: head.revision };
  const { data } = await sdk.readSkillRevision({ ...request, path });
  if (data.name !== head.name || data.revision !== head.revision || data.digest !== head.digest)
    throw new Failure(409);
  return data.package;
}

export type SkillInput = { source: string } | { file: File } | { edited: sdk.SkillPackage };

export async function saveSkill(input: SkillInput, operation: string, head?: sdk.SkillRevision) {
  const headers = key(operation);
  if ("source" in input) {
    const args = { ...request, body: input, headers };
    return head ? (await sdk.reimportSkill({ ...args, path: { channel: "git", name: head.name },
      headers: { ...headers, ...match(head) } })).data :
      (await sdk.importSkill({ ...args, path: { channel: "git" } })).data;
  }
  let body: sdk.SkillPackage;
  let raw: string;
  if ("file" in input) {
    if (input.file.size > 131072) throw new Failure(413);
    try {
      raw = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(await input.file.arrayBuffer());
      body = JSON.parse(raw);
    } catch { throw new Failure(422); }
  } else {
    body = input.edited;
    raw = JSON.stringify(body);
  }
  // Preserve duplicate keys and the exact upload bytes for validation and retries.
  const args = { ...request, headers, body, bodySerializer: () => raw };
  return head ? (await sdk.updateSkillDraft({ ...args, path: { name: head.name },
    headers: { ...headers, ...match(head) } })).data :
    (await sdk.createSkillDraft(args)).data;
}

export async function submissions(name?: string, before?: number) {
  const query = { before };
  return name === undefined ? (await sdk.skillReviewQueue({ ...request, query })).data :
    (await sdk.skillSubmissions({ ...request, path: { name }, query })).data;
}

export async function submitSkill({ name, revision, digest }: sdk.SkillRevision, operation: string) {
  return (await sdk.submitSkill({ ...request, path: { name }, headers: key(operation),
    body: { revision, digest } })).data;
}

export async function skillReview(row: sdk.SkillSubmission, full = false) {
  const { data } = await sdk.readSkillSubmission({ ...request, path: { id: row.id }, query: { full } });
  const target = data.comparison.target;
  if (data.submission.id !== row.id || data.submission.digest !== row.digest ||
      target.name !== row.name || target.revision !== row.revision || target.digest !== row.digest ||
      data.submission.revision !== row.revision || data.submission.name !== row.name) throw new Failure(412);
  return data;
}

export type SkillDecision = sdk.DecideSkillData["body"]["decision"];
export async function decideSkill({ id, revision, digest }: sdk.SkillSubmission, decision: SkillDecision,
  reason: string, operation: string) {
  const body: sdk.DecideSkillData["body"] = decision === "approve"
    ? { revision, digest, decision } : { revision, digest, decision, reason };
  const { data } = await sdk.decideSkill({ ...request, path: { id }, headers: key(operation), body });
  if (data.submissionId !== id || (decision === "approve" && !data.releaseId)) throw new Failure(502);
  return data;
}

export async function skillVersions(name: string, before?: number) {
  if (!/^[a-z][a-z0-9-]{0,62}$/.test(name)) throw new Failure(404);
  const { data } = await sdk.skillVersions({ ...request, path: { name }, query: { before } });
  if (data.some(row => row.name !== name)) throw new Failure(409);
  return data;
}

export async function skillVersion(row: sdk.SkillRelease, base?: sdk.SkillRelease) {
  if (base && (base.name !== row.name || base.version === row.version)) throw new Failure(409);
  const path = { name: row.name, version: row.version };
  const query = base ? { base: base.version } : { full: true };
  const { data } = await sdk.readSkillVersion({ ...request, path, query });
  if (data.release.id !== row.id || !sameRevision(data.release, row)) throw new Failure(409);
  verifyComparison(data.comparison, row, base);
  return data;
}

export type { SkillEvidence, SkillImpact, SkillNotice } from "@irminsul/sdk/studio";

export async function skillImpact(name: string, version: string, before?: number) {
  if (!/^[a-z][a-z0-9-]{0,62}$/.test(name) || !/^[0-9][0-9a-zA-Z.+-]*$/.test(version)) throw new Failure(404);
  return (await sdk.skillImpact({ ...request, path: { name, version }, query: { before } })).data;
}

export async function revokeSkill({ id, name, version, digest }: sdk.SkillRelease, reason: string, operation: string) {
  const { data } = await sdk.revokeSkill({ ...request, path: { name, version }, headers: key(operation),
    body: { releaseId: id, digest, reason } });
  if (data.releaseId !== id || !data.eventId) throw new Failure(502);
  return data;
}

export async function skillNotices(last?: sdk.SkillNotice) {
  return (await sdk.skillNotices({ ...request,
    query: { before: last?.sourceSequence, ordinal: last?.ordinal } })).data;
}

export async function skillAudit(query: sdk.SkillAuditData["query"]) {
  return (await sdk.skillAudit({ ...request, query })).data;
}

// A binding always names a release, never a draft or a moving alias. A
// comparison can skip intervening releases or review an older eligible pin.
export async function bindingRelease(name: string, version: string, base?: string) {
  if (!/^[a-z][a-z0-9-]{0,62}$/.test(name) || !/^[0-9][0-9a-zA-Z.+-]*$/.test(version)) throw new Failure(404);
  const { data } = await sdk.readSkillVersion({ ...request, path: { name, version },
    query: base ? { base } : { full: true } });
  const { release, comparison } = data;
  if (release.name !== name || release.version !== version || comparison.target.name !== name ||
      comparison.target.version !== version || comparison.target.digest !== release.digest ||
      comparison.base?.version !== base || (comparison.base && comparison.base.name !== name)) throw new Failure(409);
  return data;
}
