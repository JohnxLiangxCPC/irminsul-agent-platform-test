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
