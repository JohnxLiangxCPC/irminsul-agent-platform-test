"""Offline checks for an OpenAPI comparison and its scoped evidence rows."""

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


def check_review_chain(task, *, tasks, usage, traces, detail, outcomes, currency, posted):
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

    charge = unique(usage, "task_id", target)
    for key in ("id", "attempt_id", "request_id"):
        unique(usage, key, identifier(charge, key))
    if (charge.get("state"), charge.get("currency"), charge.get("posted")) != ("posted", currency, posted):
        raise ValueError("unexpected settlement")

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
