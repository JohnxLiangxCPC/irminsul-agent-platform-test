"""Run the comparison logic on stand-alone synthetic inputs."""

import unittest

from compatibility import check_matrix, check_review_chain, operation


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


class ReviewEvidence(unittest.TestCase):
    def setUp(self):
        self.task = dict(task_id="t", state="completed", agent_id="agent", version=2)
        self.charge = dict(id="charge", task_id="t", request_id="request", attempt_id="attempt",
                           state="posted", currency="USD", posted="0.01")
        outcomes = {"read": "completed", "model": "completed", "write": "denied"}
        self.events = [dict(id=str(i), task_id="t", trace_id="trace", action=a, outcome=o)
                       for i, (a, o) in enumerate(outcomes.items())]
        self.record = dict(tasks=[dict(id="t", state="completed", agent_id="agent", version=2)],
                           usage=[self.charge, dict(task_id=None)], outcomes=outcomes,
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
