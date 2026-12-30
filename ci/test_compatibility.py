"""Run the comparison logic on stand-alone synthetic inputs."""

import unittest

from compatibility import (
    check_draft_history, check_matrix, check_review_chain, match_posted_request, operation, revision_probes,
)


def body(*fields):
    schema = {"type": "object", "required": fields,
              "properties": {name: {"type": "string"} for name in fields}}
    return {"required": True, "content": {"application/json": {"schema": schema}}}


class Comparison(unittest.TestCase):
    def test_binding(self):
        op = {"requestBody": body("name"), "responses": {"200": body("version")},
              "parameters": [{"in": "header", "name": "If-Match", "required": True}]}

        def compare(operation_data):
            doc = {"paths": {"/item": {"patch": operation_data}}}
            return operation(doc, "/item", "patch", request=["name"],
                             response=["version"], if_match=True)

        request, response = compare(op)
        self.assertIn("name", request["properties"])
        self.assertIn("version", response["required"])
        for change in ({"parameters": []}, {"requestBody": body("name", "approval")},
                       {"responses": {"200": body("id")}}):
            with self.subTest(change=change), self.assertRaises(ValueError):
                compare(op | change)
        with self.assertRaises(KeyError):
            compare(op | {"responses": {"202": body("version")}})

    def setUp(self):
        self.observed = dict(environment="demo", capability="listing", binding="GET /items",
                             status="fixture_pass", scope="first page", evidence="read.py",
                             celestia_release="abc", fixture_revision="single",
                             tested_at="2025-01-01T00:00:00Z")
        self.blocked = dict(environment="target", capability="listing", binding="GET /items",
                            status="blocked", reason="No actor grant", evidence="report.md",
                            contract_digest=None, fixture_revision=None, tested_at=None)

    def check(self, *rows):
        check_matrix(rows, "demo", {"listing": "fixture_pass"}, release="abc", profile="single")
        check_matrix(rows, "target", {"listing": "blocked"})

    def test_distinct_scopes(self):
        self.check(self.observed, self.blocked)
        with self.assertRaises(ValueError):
            self.check(self.observed)
        with self.assertRaises(ValueError):
            self.check(self.observed, self.blocked, self.blocked)

    def test_observations_need_current_evidence(self):
        for change in (dict(celestia_release="old"), dict(fixture_revision="other"),
                       dict(status="unsupported"), dict(tested_at=None), dict(evidence=""),
                       dict(tested_at="2025-01-01"), dict(scope=" ")):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.check(self.observed | change, self.blocked)

    def test_unsupported_requires_a_dated_probe(self):
        row = self.observed | {"status": "unsupported", "reason": "Rejected cursor"}
        expected = {"listing": "unsupported"}
        check_matrix([row], "demo", expected, release="abc", profile="single")
        with self.assertRaises(ValueError):
            check_matrix([row | {"tested_at": None}], "demo", expected,
                         release="abc", profile="single")

    def test_unprobed_target_cannot_inherit_results(self):
        for change in (dict(reason=" "), dict(status="live_pass"), dict(status="fixture_pass"),
                       dict(tested_at=self.observed["tested_at"]), dict(contract_digest="abc")):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.check(self.observed, self.blocked | change)


class RevisionProbes(unittest.TestCase):
    def setUp(self):
        scope = {"org_id": "test", "project_id": "p"}
        self.inputs = dict(scope=scope, revision=8, name="candidate", backend="worker", digest="d")
        self.original = dict(name="existing", backend="demo", version="1")
        self.draft = dict(scope=scope.copy(), agents=[self.original], policies=[{"allow": ["demo"]}])
        self.current = dict(revision=8, draft=self.draft)

    def test_validation_only_and_one_change_at_a_time(self):
        probes = revision_probes(self.current, **self.inputs)
        alias = self.original | dict(name="candidate")
        cases = [([], 200), ([], 412), ([alias], 200), ([alias | dict(backend="worker")], 422),
                 ([alias | dict(visibility="private")], 422), ([alias | dict(digest="d")], 422)]
        for (path, headers, body, status), (extra, expected) in zip(probes, cases, strict=True):
            self.assertEqual(path, "/revisions/9/validate")
            self.assertEqual(headers, {"If-Match": '"7"' if expected == 412 else '"8"'})
            self.assertIs(body["confirm"], False)
            self.assertEqual(body["draft"], self.draft | dict(agents=[self.original, *extra]))
            self.assertEqual(status, expected)
        probes[0][2]["draft"]["policies"].clear()
        self.assertEqual(probes[1][2]["draft"], self.draft)
        self.assertEqual(len(self.draft["policies"]), 1)

    def test_refuse_stale_or_ambiguous_fixture(self):
        for patch in (dict(revision=7), dict(revision=True), dict(scope={"project_id": "foreign"}),
                      dict(name="existing"), dict(backend="demo"), dict(digest="")):
            with self.subTest(patch=patch), self.assertRaises(ValueError):
                revision_probes(self.current, **(self.inputs | patch))
        for agents in ([], [self.original, self.original], [self.original | dict(extra=True)]):
            with self.subTest(agents=agents), self.assertRaises(ValueError):
                revision_probes(dict(revision=8, draft=self.draft | dict(agents=agents)), **self.inputs)


class DraftHistory(unittest.TestCase):
    def setUp(self):
        self.receipts = [dict(id="draft", version=n) for n in (1, 2)]
        self.row = dict(self.receipts[-1], name="test", settings={"version": "a"}, enabled=False)
        self.create = dict(id="one", resource="draft", actor="owner", action="agents.create",
                           changes={"version": 1}, reason="prepare")
        self.update = self.create | dict(id="two", action="agents.update",
                                         changes={"version": 2}, reason="change")

    def check(self, *, events=None, receipts=None, listing=None, cursor=None):
        check_draft_history(
            self.receipts if receipts is None else receipts, actor="owner", name="test",
            settings={"version": "a"}, reasons=["prepare", "change"],
            listing=dict(data=[self.row] if listing is None else listing, next_cursor=None),
            audit=dict(data=[self.update, self.create] if events is None else events, next_cursor=cursor),
        )

    def test_disabled_state_and_stable_resource(self):
        check_draft_history(
            self.receipts[:1], actor="owner", name="test", settings={"version": "a"}, reasons=["prepare"],
            listing=dict(data=[dict(self.row, version=1)], next_cursor=None),
            audit=dict(data=[self.create], next_cursor=None),
        )
        self.check(events=[self.update, dict(id="three", resource="other", action="key.create"), self.create])
        for change in (dict(enabled=True), dict(enabled=0), dict(settings={}), dict(id="other"),
                       dict(name="other"), dict(version=1)):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.check(listing=[self.row | change])
        for change in (dict(id="other"), dict(version=1), dict(version=2.0)):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.check(receipts=[self.receipts[0], self.receipts[1] | change])
        with self.assertRaises(ValueError):
            self.check(listing=[self.row, self.row])

    def test_require_one_matching_event_per_version(self):
        for change in (dict(id="one"), dict(resource="other"), dict(actor="other"), dict(reason="other"),
                       dict(action="agents.create"), dict(changes={"version": 1}), dict(changes=None),
                       dict(changes={"version": 2, "payload": "should not appear"})):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.check(events=[self.create, self.update | change])
        for events in ([self.create], [self.create, self.update, self.update]):
            with self.assertRaises(ValueError):
                self.check(events=events)
        with self.assertRaises(ValueError):
            self.check(cursor=2)


class ReviewEvidence(unittest.TestCase):
    def setUp(self):
        self.task = dict(task_id="t", state="completed", agent_id="agent", version=2)
        self.charge = dict(id="charge", task_id="t", request_id="1", attempt_id="attempt",
                           state="posted", currency="USD", posted="0.01")
        outcomes = {"read": "completed", "model": "completed", "write": "denied"}
        self.events = [dict(id=str(i), task_id="t", trace_id="trace", action=a, outcome=o)
                       for i, (a, o) in enumerate(outcomes.items())]
        self.record = dict(tasks=[dict(id="t", state="completed", agent_id="agent", version=2)],
                           usage=[self.charge, dict(task_id=None)], outcomes=outcomes, model_action="model",
                           traces=self.events, detail=self.events[::-1], currency="USD", posted="0.01")

    def test_unordered_detail_and_unrelated_records(self):
        foreign = dict(id="other", task_id="other", trace_id="other")
        check_review_chain(self.task, **(self.record | dict(traces=[foreign, *self.events])))

    def test_missing_conflicting_or_repeated_bindings(self):
        task = self.record["tasks"][0]
        for change in (dict(tasks=[]), dict(tasks=[task, task]), dict(tasks=[task | dict(version=3)]),
                       dict(usage=[]), dict(usage=[self.charge, self.charge]),
                       dict(usage=[self.charge, self.charge | dict(task_id="other", id="other")])):
            with self.subTest(change=change), self.assertRaises(ValueError):
                check_review_chain(self.task, **(self.record | change))
        for change in (dict(task_id=None), dict(request_id=""), dict(attempt_id=None),
                       dict(currency="EUR"), dict(posted="0.00"), dict(state="pending")):
            with self.subTest(change=change), self.assertRaises(ValueError):
                check_review_chain(self.task, **(self.record | dict(usage=[self.charge | change])))

    def test_only_completed_model_request_can_explain_posting(self):
        read, model, denied = self.events
        for request in (read["id"], denied["id"], "unrelated"):
            with self.subTest(request=request), self.assertRaises(ValueError):
                charge = self.charge | dict(request_id=request)
                check_review_chain(self.task, **(self.record | dict(usage=[charge])))
        for task, request in (("t", "extra"), (None, read["id"]), ("other", denied["id"]),
                              ("other", model["id"])):
            with self.subTest(task=task, request=request), self.assertRaises(ValueError):
                extra = dict(id="extra", task_id=task, request_id=request, attempt_id="more")
                check_review_chain(self.task, **(self.record | dict(usage=[extra, self.charge])))
        with self.assertRaises(ValueError):
            check_review_chain(self.task, **(self.record | dict(model_action="write")))

    def test_standalone_completion_requires_explicitly_unassigned_posting(self):
        text = self.charge | dict(id="single", request_id="completion", attempt_id="standalone", task_id=None)

        def lookup(rows):
            return match_posted_request(rows, "completion", task_id=None, currency="USD", posted="0.01")

        self.assertEqual(lookup([self.charge, text]), text)
        missing_task = text.copy()
        del missing_task["task_id"]
        for rows in ([self.charge], [missing_task], [text | dict(task_id="t")], [text, text],
                     [text, self.charge | dict(attempt_id="standalone")], [text | dict(id="")]):
            with self.subTest(rows=rows), self.assertRaises(ValueError):
                lookup(rows)

    def test_trace_must_explain_the_exact_task_once(self):
        read, model, denied = self.events
        for change in (dict(id=read["id"]), dict(task_id="other"), dict(trace_id="other"),
                       dict(action="read"), dict(outcome="completed")):
            rows = [read, model, denied | change]
            with self.subTest(change=change), self.assertRaises(ValueError):
                check_review_chain(self.task, **(self.record | dict(traces=rows, detail=rows)))
        extra = read | dict(task_id="other", id="other")
        for change in (dict(traces=[read, model]), dict(traces=[*self.events, extra]),
                       dict(detail=[read, model]), dict(detail=[read, model, denied | dict(outcome="other")])):
            with self.subTest(change=change), self.assertRaises(ValueError):
                check_review_chain(self.task, **(self.record | change))


if __name__ == "__main__":
    unittest.main()
