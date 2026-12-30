"""Run the comparison logic on stand-alone synthetic inputs."""

import unittest

from compatibility import check_matrix, operation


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


if __name__ == "__main__":
    unittest.main()
