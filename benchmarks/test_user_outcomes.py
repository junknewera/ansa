"""Acceptance and intervention evidence is independent of paired model-quality grading."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from bench import user_outcome, verifier_observations
from carbon import completed_turn, PendingPause
from comparison import autonomous_summary, busy_seconds, report, trace_metrics


def history(*kinds):
    return [{"turn": "user", **({"kind": kind} if isinstance(kind, str) else kind)} for kind in kinds]


class TaskOutcome(unittest.TestCase):
    def test_transient_pause_and_currently_unresolved_pause(self):
        trace = history("accepted", {"kind": "pause", "diagnostic": "http_timeout"})
        with self.assertRaisesRegex(PendingPause, "http_timeout"):
            completed_turn(trace, lambda _: True)
        resumed = trace + history({"kind": "resume", "automatic": True})
        self.assertIsNone(completed_turn(resumed, lambda _: True))
        response = {"kind": "response", "turn": "user"}
        for continued in (resumed, trace):
            self.assertEqual(completed_turn(continued + [response] + history("done"), lambda _: True),
                             (trace[0], response))

    def test_all_accepted_attempts_and_manual_continue(self):
        arms = {"a": {"mode": "work", "model": "same"}, "b": {"mode": "work", "model": "same"}}
        def trial(name, arm, status, events, **fields):
            row = dict(task=name, arm=arm, repeat=1, status=status, parent_session="lead", **fields)
            return row | user_outcome(row, {"lead": events})
        paused = {"kind": "pause", "diagnostic": "http_timeout"}
        rows = [
            trial("first", "a", "pass", history("accepted", paused, {"kind": "resume", "automatic": True}, "done")),
            trial("first", "b", "infra_error", history("accepted", paused), reason="http_timeout"),
            trial("second", "a", "pass", history("accepted", paused, "resume", "done")),
            trial("second", "b", "unsupported", []),
            trial("third", "a", "fail", history("accepted", "done"), verifier_exit=1,
                  verifier_observations={"false_success": True, "repeated_effects": 2}),
        ]
        totals = autonomous_summary(rows)
        self.assertEqual((totals["a"]["accepted"], totals["a"]["autonomous_pass_rate"]), (3, 1 / 3))
        self.assertEqual(totals["a"]["manual_continues"], 1)
        self.assertEqual(totals["a"]["outcomes"], {"autonomous_pass": 1, "assisted_pass": 1, "false_success": 1})
        self.assertEqual((totals["a"]["repeated_effects"], totals["a"]["effect_oracle_trials"]), (2, 1))
        self.assertEqual((totals["b"]["accepted"], totals["b"]["outcomes"]), (1, {"provider_failure": 1}))
        tasks = {row["task"]: {"category": "test"} for row in rows}
        pair = report({"left": "a", "right": "b"}, rows, arms, tasks)["pairs"][0]
        self.assertEqual(pair["outcome"], "ungraded")
        self.assertEqual(pair["user_outcomes"], {"a": "autonomous_pass", "b": "provider_failure"})

    def test_overlapping_elapsed_spans_and_missing_measurements(self):
        spans = [{"process": 1, "start_ns": a, "end_ns": b} for a, b in ((0, 40), (10, 20), (30, 90), (100, 110))]
        self.assertEqual(busy_seconds(spans), 100 / 1e9)
        self.assertIsNone(busy_seconds([{"seconds": 1}]))
        self.assertIsNone(busy_seconds([*spans, {**spans[0], "process": 2}]))
        self.assertEqual(autonomous_summary([{"arm": "a", "task_accepted": False}])["a"]["local_overhead_seconds"],
                         {"samples": 0, "p50": None, "p95": None})

    def test_native_check_stops_and_accepted_unsupported_routes(self):
        def classify(status, reason):
            row = {"status": status, "reason": reason, "parent_session": "lead", "arm": "a"}
            return row | user_outcome(row, {"lead": history("accepted")})
        reason = "Plan stopped (orchestration_check_effect_unknown)"
        stopped = classify("infra_error", reason)
        unsupported = classify("unsupported", "siwc_image_unsupported")
        summary = autonomous_summary([stopped, unsupported])["a"]
        self.assertEqual(summary["accepted"], 2)
        self.assertEqual(summary["outcomes"], {"harness_stopped": 1, "unsupported": 1})
        self.assertEqual(summary["stop_reasons"], {reason: 1, "siwc_image_unsupported": 1})

    def test_optional_oracle_requires_consistent_evidence(self):
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "observations.json"
            self.assertEqual(verifier_observations(path, 0), {})
            evidence = {"false_success": True, "repeated_effects": 2}
            path.write_text(json.dumps(evidence))
            self.assertEqual(verifier_observations(path, 1), evidence)
            with self.assertRaisesRegex(ValueError, "failing oracle"):
                verifier_observations(path, 0)
            path.write_text('{"repeated_effects":true}')
            with self.assertRaisesRegex(ValueError, "invalid verifier"):
                verifier_observations(path, 0)

    def test_provider_retry_coverage_keeps_legacy_and_interrupted_trials_distinct(self):
        start = {"kind": "generation_start", "id": "g", "session": "lead"}
        duration = {"kind": "generation", "id": "g", "session": "lead", "seconds": .1, "error": None,
                    "process": 1, "start_ns": 0, "end_ns": 100_000_000}
        retry = {"kind": "provider_retry", "id": "g", "attempt": 2, "delay_ms": 250}
        traces = {"lead": [{"kind": "init"}, {"kind": "response", "response": {}}]}
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "timings"
            def observe(*events):
                path.write_text("".join(json.dumps(event) + "\n" for event in events))
                return trace_metrics(path, traces)
            self.assertIsNone(observe(duration)["automatic_provider_retries"])
            self.assertEqual(observe(start, duration)["automatic_provider_retries"], 0)
            self.assertEqual(observe(start, retry, duration)["automatic_provider_retries"], 1)
            unfinished = observe(start, retry)
            self.assertEqual(unfinished["automatic_provider_retries"], 1)
            self.assertIsNone(unfinished.get("provider_or_tool_busy_seconds"))
            interrupted = observe(start, duration, dict(start, id="next"))
            self.assertIsNone(interrupted.get("provider_or_tool_busy_seconds"))
        counts = autonomous_summary([{"arm": "a", "task_accepted": False}])["a"]["automatic_provider_retries"]
        self.assertEqual(counts, {"samples": 0, "p50": None, "p95": None})
