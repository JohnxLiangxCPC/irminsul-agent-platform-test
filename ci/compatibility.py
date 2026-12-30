"""Offline checks for an OpenAPI comparison and its scoped evidence rows."""

from copy import deepcopy
from datetime import datetime


def operation(document, path, method, *, request=None, response, if_match=False):
    """Return the pinned JSON schemas. Stop for review on required-field drift."""
    op = document["paths"][path][method]
    label = f"{method.upper()} {path}"

    def schema(body, fields):
        value = body["content"]["application/json"]["schema"]
        if (value.get("type") != "object" or set(value["required"]) != set(fields)
                or not set(fields) <= value["properties"].keys()):
            raise ValueError(f"{label} field contract changed")
        return value

    if if_match and not any(
        item.get("in") == "header" and item.get("name", "").lower() == "if-match"
        and item.get("required") is True for item in op.get("parameters", [])
    ):
        raise ValueError(f"{label} missing required If-Match")
    req = None
    if request is not None:
        if op["requestBody"].get("required") is not True:
            raise ValueError(f"{label} request body must be required")
        req = schema(op["requestBody"], request)
    return req, schema(op["responses"]["200"], response)


def check_matrix(rows, environment, expected, *, release=None, profile=None):
    """Compare a tested fixture or an unprobed target. Neither can claim live success."""
    if (release is None) != (profile is None):
        raise ValueError("incomplete fixture identity")
    seen = set()
    for row in rows:
        if row["environment"] != environment:
            continue
        capability = row["capability"]
        if capability in seen or capability not in expected:
            raise ValueError(f"duplicate or unexpected capability {capability}")
        seen.add(capability)
        status = row["status"]
        if status != expected[capability] or status not in {"blocked", "fixture_pass", "unsupported"}:
            raise ValueError(f"unexpected status for {capability}")
        detail = "scope" if status == "fixture_pass" else "reason"
        for key in ("binding", "evidence", detail):
            if not isinstance(row.get(key), str) or not row[key].strip():
                raise ValueError(f"missing {key} for {capability}")
        if row.get("celestia_release") != release or row["fixture_revision"] != profile:
            raise ValueError(f"stale revision for {capability}")
        when = row["tested_at"]
        if release is None:
            if status != "blocked" or when is not None or row["contract_digest"] is not None:
                raise ValueError(f"unprobed target has results for {capability}")
        elif when is None:
            if status != "blocked":
                raise ValueError(f"missing timestamp for {capability}")
        elif datetime.fromisoformat(when).tzinfo is None:
            raise ValueError(f"ambiguous timestamp for {capability}")
    if expected.keys() != seen:
        raise ValueError(f"missing capabilities {sorted(expected.keys() - seen)}")


def revision_probes(current, *, scope, revision, name, backend, digest):
    """Prepare isolated validation requests for the single-agent synthetic profile."""
    if type(revision) is not int or revision < 1 or type(current["revision"]) is not int:
        raise ValueError("invalid revision")
    draft = current["draft"]
    if current["revision"] != revision or draft["scope"] != scope:
        raise ValueError("stale or foreign draft")
    original, = draft["agents"]
    if set(original) != {"name", "backend", "version"}:
        raise ValueError("unexpected agent binding")
    if (not name or name == original["name"] or not backend or backend == original["backend"]
            or not digest):
        raise ValueError("missing or indistinguishable candidate")

    def probe(expected, binding=None, *, match=revision):
        proposed = deepcopy(draft)
        if binding is not None:
            proposed["agents"].append(binding)
        body = {"draft": proposed, "reason": "isolated binding validation", "confirm": False}
        return f"/revisions/{revision + 1}/validate", {"If-Match": f'"{match}"'}, body, expected

    # First isolate the name change. Then vary one binding property per request.
    alias = dict(original, name=name)
    return [
        probe(200),
        probe(412, match=revision - 1),
        probe(200, alias),
        probe(422, dict(alias, backend=backend)),
        probe(422, dict(alias, visibility="private")),
        probe(422, dict(alias, digest=digest)),
    ]


def check_draft_history(receipts, *, actor, name, settings, reasons, listing, audit):
    """Match an isolated disabled draft to its write receipts and project audit events."""
    if not actor or not receipts or len(receipts) != len(reasons):
        raise ValueError("incomplete draft history")
    resource = receipts[0]["id"]
    if not resource or listing["next_cursor"] is not None or audit["next_cursor"] is not None:
        raise ValueError("missing resource or incomplete page")
    item, = listing["data"]
    if (item["id"] != resource or item["name"] != name or item["settings"] != settings
            or item["enabled"] is not False or type(item["version"]) is not int
            or item["version"] != len(receipts)):
        raise ValueError("unexpected draft state")

    events = [row for row in audit["data"]
              if row["resource"] == resource or row["action"].startswith("agents.")]
    if len(events) != len(receipts):
        raise ValueError("missing or extra draft event")
    ids = [row["id"] for row in audit["data"]]
    if len(ids) != len(set(ids)):
        raise ValueError("duplicate audit event ID")
    for version, (receipt, reason) in enumerate(zip(receipts, reasons, strict=True), 1):
        if (receipt["id"] != resource or type(receipt["version"]) is not int
                or receipt["version"] != version):
            raise ValueError("inconsistent draft receipt")
        event, = (row for row in events if (row["changes"] or {}).get("version") == version)
        action = "agents.create" if version == 1 else "agents.update"
        if (not event["id"] or event["resource"] != resource
                or event["action"] != action or event["actor"] != actor or event["reason"] != reason
                or set(event["changes"]) != {"version"} or type(event["changes"]["version"]) is not int):
            raise ValueError("inconsistent draft event")


def match_posted_request(usage, request_id, *, task_id, currency, posted):
    """Expect one posted model attempt in this synthetic profile, joined by request."""
    if not isinstance(request_id, str) or not request_id.strip():
        raise ValueError("missing model request")
    charge, = (row for row in usage if row.get("request_id") == request_id)
    if "task_id" not in charge or charge["task_id"] != task_id:
        raise ValueError("request on unexpected task")
    for key in ("id", "attempt_id"):
        value = charge.get(key)
        if not isinstance(value, str) or not value.strip() or sum(row.get(key) == value for row in usage) != 1:
            raise ValueError(f"missing or repeated {key}")
    if (charge.get("state"), charge.get("currency"), charge.get("posted")) != ("posted", currency, posted):
        raise ValueError("unexpected settlement")
    return charge


def check_review_chain(task, *, tasks, usage, traces, detail, outcomes, model_action, currency, posted):
    """Check one completed fixture task with one posted attempt and a single trace."""
    def identifier(row, name):
        value = row.get(name)
        if not isinstance(value, str) or not value.strip():
            raise ValueError(f"missing {name}")
        return value

    def unique(rows, key, value):
        matches = [row for row in rows if row.get(key) == value]
        if len(matches) != 1:
            raise ValueError(f"expected one record by {key}")
        return matches[0]

    target = identifier(task, "task_id")
    project = unique(tasks, "id", target)
    if (task["state"] != "completed"
            or any(project.get(k) != task[k] for k in ("agent_id", "version", "state"))):
        raise ValueError("task projection mismatch")

    events = [row for row in traces if row.get("task_id") == target]
    if not outcomes or len(events) != len(outcomes):
        raise ValueError("incomplete or repeated task events")
    trace = identifier(events[0], "trace_id")
    if any((row.get("task_id") == target) != (row.get("trace_id") == trace) for row in traces):
        raise ValueError("ambiguous trace binding")
    if len(detail) != len(events):
        raise ValueError("trace detail count mismatch")
    for event in events:
        event_id = identifier(event, "id")
        unique(traces, "id", event_id)
        if unique(detail, "id", event_id) != event:
            raise ValueError("trace detail mismatch")
    if {row["action"]: row["outcome"] for row in events} != outcomes:
        raise ValueError("task action or outcome mismatch")

    model = unique(events, "action", model_action)
    if model["outcome"] != "completed":
        raise ValueError("model did not complete")
    request = model["id"]
    match_posted_request(usage, request, task_id=target, currency=currency, posted=posted)
    # A different task or a null task must not conceal a charge for a non-model event.
    other = {row["id"] for row in events} - {request}
    if any(row.get("request_id") in other or
           (row.get("task_id") == target and row.get("request_id") != request) for row in usage):
        raise ValueError("unexpected charge on review task or tool request")
