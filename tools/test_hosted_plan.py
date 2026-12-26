"""Run with python3 -B -m unittest discover -s tools -p test_hosted_plan.py."""
import io
import json
import unittest
from contextlib import redirect_stdout, redirect_stderr
from pathlib import Path
from unittest.mock import patch

import hosted_plan as hp


class Preview(unittest.TestCase):
    def setUp(self):
        doc = Path(__file__).resolve().parents[1] / "contracts" / "hosted-plan-v1.md"
        examples = doc.read_text(encoding="utf-8").split("```json\n")[1:]
        self.policy, self.job = [json.loads(part.split("```")[0]) for part in examples]
        self.fly, self.rail = self.policy["offers"]

    def preview(self, **policy):
        return hp.plan(self.job, {**self.policy, **policy})

    def test_same_job_two_providers(self):
        first = self.preview()
        self.assertEqual(first["estimateMicros"], 10000)
        self.assertEqual(first["createPreview"]["path"], "/v1/apps/demo-runner/machines")
        config = first["createPreview"]["body"]["config"]
        self.assertEqual(config, {"image": self.fly["image"], "auto_destroy": True,
                                  "restart": {"policy": "no"}})
        other = self.preview(offers=[self.rail])
        self.assertEqual(first["jobSha256"], other["jobSha256"])
        self.assertNotEqual(first["attempt"], other["attempt"])
        self.assertIn("serviceCreate", other["createPreview"]["query"])
        self.assertEqual(other["createPreview"]["variables"]["input"], {
            **self.rail["target"], "name": other["name"], "source": {"image": self.rail["image"]}})
        for result in (first, other):
            self.assertTrue(result["preview"] and result["cleanupRequired"])
            self.assertEqual(result["onUnknown"], "reconcile")
            for field in ("holder", "tree", "id"):
                self.assertNotIn(self.job[field], json.dumps(result["createPreview"]))

    def test_owned_first(self):
        self.assertEqual(self.preview(owned="ready")["choice"], "owned")
        self.assertEqual(self.preview(owned="delayed")["choice"], "hosted")
        self.job["class"] = "batch"
        self.assertEqual(self.preview(owned="delayed")["choice"], "wait")
        self.assertEqual(self.preview()["choice"], "hosted")

    def test_no_blind_retry_or_fallback(self):
        for prior in ("unknown", "running", "completed", None):
            for owned in ("ready", "unavailable"):
                result = self.preview(prior=prior, owned=owned)
                self.assertEqual(result["choice"], "reconcile")
                self.assertNotIn("createPreview", result)

    def test_data_and_capacity(self):
        for settings in ({"data": "private"}, {"data": None}, {"owned": "unknown"}, {"offers": []}):
            result = self.preview(**settings)
            self.assertEqual(result["choice"], "blocked")
            self.assertNotIn("createPreview", result)

    def test_both_budgets_and_ties(self):
        self.assertEqual(self.preview(maxMicros=9999)["choice"], "blocked")
        self.assertEqual(self.preview(maxMicros=10000)["choice"], "hosted")
        self.fly["remainingMicros"] = 9999
        self.assertEqual(self.preview()["provider"], "railway")
        self.fly["remainingMicros"] = 10000
        self.rail["microsPerMinute"] = 1000
        self.assertEqual(self.preview(offers=[self.rail, self.fly])["provider"], "railway")

    def test_content_binding(self):
        before = self.preview()
        self.assertEqual(hp.plan(dict(reversed(list(self.job.items()))), self.policy), before)
        self.job["tree"] = "2" * 40
        with self.assertRaises(ValueError):
            self.preview()
        after = self.preview(tree=self.job["tree"])
        self.assertNotEqual(before["attempt"], after["attempt"])

    def test_invalid_job(self):
        for key, value in (("tree", "HEAD"), ("env", {"X": "x"}), ("params", {"x": ["x"]}),
                           ("command", "x"), ("pack", 1), ("class", "fast"), ("id", "../x"),
                           ("provider", "fly"), ("version", "pressroom.job/2")):
            with self.subTest(key=key), self.assertRaises(ValueError):
                hp.plan({**self.job, key: value}, self.policy)

    def test_invalid_policy(self):
        for value in (-1, 0.1, True, 2**53):
            with self.assertRaises(ValueError):
                self.preview(maxMicros=value)
        for change in ({"target": {"app": "../x", "region": "iad"}}, {"provider": "other"},
                       {"image": "runner:latest"}, {"microsPerMinute": -1}, {"secret": "x"}):
            with self.assertRaises(ValueError):
                self.preview(offers=[{**self.fly, **change}])

    def test_cli(self):
        with patch("builtins.open", return_value=io.BytesIO(json.dumps(self.policy).encode())), \
                redirect_stdout(io.StringIO()) as out:
            self.assertEqual(hp.main(["owner.json"], io.BytesIO(json.dumps(self.job).encode())), 0)
        self.assertEqual(json.loads(out.getvalue()), self.preview())

    def test_bad_input(self):
        for raw in (b'{"id":"x","id":"y"}', b" " * 65537, b"invalid"):
            with self.assertRaises(ValueError):
                hp.read(io.BytesIO(raw))
        with redirect_stderr(io.StringIO()) as err:
            self.assertEqual(hp.main([], io.BytesIO()), 2)
        self.assertIn("usage", err.getvalue())
