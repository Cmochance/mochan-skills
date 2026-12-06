import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock

MODULE_PATH = Path(__file__).resolve().parent.parent / "server" / "tri_router_mcp.py"
SPEC = importlib.util.spec_from_file_location("tri_router_mcp", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
tri = importlib.util.module_from_spec(SPEC)
sys.modules["tri_router_mcp"] = tri
SPEC.loader.exec_module(tri)


class TriRouterJobsTest(unittest.TestCase):
    def test_fast_job_completes_within_window(self) -> None:
        jm = tri.JobManager()

        def fast_handler(args: dict, ctx: tri.CancelContext) -> tuple[str, bool]:
            ctx.emit_progress(1, 1, "Done fast")
            return f"ok:{args.get('cwd')}", False

        job = jm.start_job("neon_analyze", {"cwd": "/tmp"}, fast_handler)
        finished = job.done_event.wait(timeout=2.0)
        self.assertTrue(finished)
        snap = job.snapshot()
        self.assertEqual(snap["status"], "completed")
        self.assertEqual(snap["result_text"], "ok:/tmp")
        self.assertFalse(snap["result_is_error"])

    def test_slow_job_hands_off_at_window_then_completes_on_await(self) -> None:
        jm = tri.JobManager()
        release = threading.Event()

        def slow_handler(args: dict, ctx: tri.CancelContext) -> tuple[str, bool]:
            ctx.emit_progress(1, 2, "Phase 1: Neon implementing...")
            release.wait(timeout=2.0)
            ctx.emit_progress(2, 2, "Phase 2: Carbon review passed")
            return "final-closed-loop-report", False

        job = jm.start_job("execute_with_review", {"cwd": "/tmp"}, slow_handler)
        # First window expires before release
        finished_1 = job.done_event.wait(timeout=0.05)
        self.assertFalse(finished_1)
        running_msg = jm.format_running(job)
        self.assertIn("Status:** `RUNNING`", running_msg)
        self.assertIn(job.job_id, running_msg)
        self.assertIn("await_pipeline", running_msg)

        # Let background job complete and await it
        release.set()
        finished_2 = job.done_event.wait(timeout=2.0)
        self.assertTrue(finished_2)
        snap = job.snapshot()
        self.assertEqual(snap["status"], "completed")
        self.assertEqual(snap["result_text"], "final-closed-loop-report")
        self.assertFalse(ctx_is_cancelled := job.cancel_ctx.cancelled.is_set())

    def test_cancel_pipeline_aborts_running_job_and_handles_missing(self) -> None:
        jm = tri.JobManager()
        started = threading.Event()

        def blocking_handler(args: dict, ctx: tri.CancelContext) -> tuple[str, bool]:
            started.set()
            while not ctx.cancelled.is_set():
                time.sleep(0.02)
            return "cancelled", True

        job = jm.start_job("execute_with_review", {"cwd": "/tmp"}, blocking_handler)
        self.assertTrue(started.wait(timeout=1.0))

        msg, is_err = jm.cancel_job(job.job_id)
        self.assertFalse(is_err)
        self.assertIn("Cancelled background job", msg)
        self.assertTrue(job.cancel_ctx.cancelled.is_set())
        self.assertTrue(job.done_event.wait(timeout=1.0))
        self.assertEqual(job.snapshot()["status"], "cancelled")

        miss_msg, miss_err = jm.cancel_job("tri-nonexistent")
        self.assertTrue(miss_err)
        self.assertIn("Unknown job_id", miss_msg)

    def test_cancel_context_link_target_before_and_after_cancel(self) -> None:
        # Cancel happens BEFORE link_target (race window simulation)
        wait_ctx_1 = tri.CancelContext(req_id="r1")
        job_ctx_1 = tri.CancelContext(req_id="j1")
        wait_ctx_1.cancel()
        wait_ctx_1.link_target(job_ctx_1)
        self.assertTrue(job_ctx_1.cancelled.is_set())

        # Cancel happens AFTER link_target
        wait_ctx_2 = tri.CancelContext(req_id="r2")
        job_ctx_2 = tri.CancelContext(req_id="j2")
        wait_ctx_2.link_target(job_ctx_2)
        self.assertFalse(job_ctx_2.cancelled.is_set())
        wait_ctx_2.cancel()
        self.assertTrue(job_ctx_2.cancelled.is_set())

    def test_write_gate_receipt_atomic_and_rejects_symlink(self) -> None:
        import json
        import tempfile

        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            receipt = {
                "schema": "tri.gate.receipt.v1",
                "gate_status": "VERIFIED_PASS",
                "changed_files": 2,
                "changed_lines": 40,
            }
            out = tri._write_gate_receipt(receipt, receipt_dir=d)
            self.assertEqual(out, d / "tri-receipt.json")
            assert out is not None
            loaded = json.loads(out.read_text(encoding="utf-8"))
            self.assertEqual(loaded["schema"], "tri.gate.receipt.v1")
            self.assertEqual(loaded["changed_files"], 2)

            # Symlink destination must be rejected without writing through it
            outside = d / "outside.json"
            outside.write_text("original", encoding="utf-8")
            out.unlink()
            out.symlink_to(outside)
            self.assertIsNone(tri._write_gate_receipt(receipt, receipt_dir=d))
            self.assertEqual(outside.read_text(encoding="utf-8"), "original")


def _agy_ok(response: str, cid: str = "cid-1", duration: float = 1.0, tokens: int = 100) -> dict:
    return {
        "ok": True,
        "response": response,
        "conversation_id": cid,
        "duration_seconds": duration,
        "usage": {"total_tokens": tokens},
        "model": "test-model",
        "error": "",
    }


def _fake_diff(changed_files: int = 1, changed_lines: int = 20) -> dict:
    return {
        "changed_files": changed_files,
        "changed_lines": changed_lines,
        "file_list": ["app.py"],
        "status_text": " M app.py",
        "diff_text": "+x = 1",
        "diff_truncated": False,
    }


class TriRouterReviewFailClosedTest(unittest.TestCase):
    def test_extract_review_json_valid_pass_and_actionable_override(self) -> None:
        r_pass = tri.extract_review_json('{"verdict": "PASS", "summary": "Clean.", "findings": []}')
        self.assertEqual(r_pass["verdict"], "PASS")
        self.assertTrue(r_pass["parsed"])
        self.assertEqual(r_pass["findings"], [])

        r_low = tri.extract_review_json(
            '```json\n{"verdict": "PASS", "summary": "Minor nit", "findings": '
            '[{"severity": "LOW", "file": "a.py", "line": 3, "issue": "style", "fix": "rename"}]}\n```'
        )
        self.assertEqual(r_low["verdict"], "PASS")
        self.assertTrue(r_low["parsed"])
        self.assertEqual(tri.get_actionable_findings(r_low), [])

        r_override = tri.extract_review_json(
            '{"verdict": "PASS", "summary": "Actually broken", "findings": '
            '[{"severity": "HIGH", "file": "a.py", "line": 10, "issue": "SQLi", "fix": "bind"}]}'
        )
        self.assertEqual(r_override["verdict"], "NEEDS_FIX")
        self.assertTrue(r_override["parsed"])
        self.assertEqual(len(tri.get_actionable_findings(r_override)), 1)

    def test_extract_review_json_needs_fix_with_empty_or_low_only_synthesizes_actionable(self) -> None:
        for payload in (
            '{"verdict": "NEEDS_FIX", "summary": "Missing check", "findings": []}',
            '{"verdict": "NEEDS_FIX", "summary": "Missing findings key"}',
            '{"verdict": "NEEDS_FIX", "summary": "Lock race", "findings": '
            '[{"severity": "LOW", "file": "a.py", "line": 1, "issue": "nit", "fix": "nit"}]}',
        ):
            res = tri.extract_review_json(payload)
            self.assertEqual(res["verdict"], "NEEDS_FIX")
            self.assertTrue(res["parsed"])
            self.assertGreaterEqual(len(tri.get_actionable_findings(res)), 1, payload)
            self.assertFalse(tri.is_verified_pass_review(res), payload)

    def test_extract_review_json_ignores_preamble_quoted_pass_in_favor_of_final_review(self) -> None:
        raw = (
            'Unlike {"verdict": "PASS", "summary": "example", "findings": []}, '
            'this diff has a real issue:\n'
            '```json\n'
            '{"verdict": "NEEDS_FIX", "summary": "Real bug", "findings": '
            '[{"severity": "HIGH", "file": "a.py", "line": 7, "issue": "Bug", "fix": "Fix"}]}\n'
            '```'
        )
        res = tri.extract_review_json(raw)
        self.assertTrue(res["parsed"])
        self.assertEqual(res["verdict"], "NEEDS_FIX")
        self.assertEqual(len(tri.get_actionable_findings(res)), 1)

    def test_extract_review_json_unparsed_prose_and_empty_fail_closed(self) -> None:
        for raw in (
            "",
            "   \n  ",
            "SQL injection on line 42; do not merge.",
            "发现严重竞态缺陷，建议修复后再合并。",
            "I cannot inspect this repository right now.",
        ):
            res = tri.extract_review_json(raw)
            self.assertFalse(res["parsed"], raw)
            self.assertEqual(res["verdict"], "UNPARSED", raw)
            self.assertEqual(res["findings"], [], raw)

        marked = tri.extract_review_json("[HIGH] app.py:42 unsanitized SQL input")
        self.assertFalse(marked["parsed"])
        self.assertEqual(marked["verdict"], "NEEDS_FIX")
        self.assertEqual(len(tri.get_actionable_findings(marked)), 1)

    def test_extract_review_json_unexpected_verdict_or_malformed_findings_fail_closed(self) -> None:
        cases = [
            '{"verdict": "FAIL", "summary": "Broken", "findings": []}',
            '{"verdict": "BLOCKED", "summary": "Security block", "findings": []}',
            '{"verdict": "ERROR", "summary": "Tool error", "findings": []}',
            '{"verdict": "", "summary": "Empty verdict", "findings": []}',
            '{"summary": "Missing verdict", "findings": []}',
            '{"verdict": "PASS", "summary": "Missing findings key"}',
            'Prose mentioning {"verdict": "PASS"} should not fail open.',
            '{"verdict": "PASS", "summary": "String findings", "findings": "SQL injection"}',
            '{"verdict": "PASS", "summary": "Non-dict finding", "findings": ["SQL injection on line 42"]}',
            '{"verdict": "PASS", "summary": "Mixed findings", "findings": [{"severity": "LOW", "file": "a.py", "line": 1, "issue": "nit", "fix": "nit"}, "raw bug"]}',
        ]
        for payload in cases:
            res = tri.extract_review_json(payload)
            self.assertFalse(res["parsed"], payload)
            self.assertNotEqual(res["verdict"], "PASS", payload)
            self.assertEqual(res["verdict"], "UNPARSED", payload)

    def test_run_carbon_review_with_retry_behaviors(self) -> None:
        # 1. Retry succeeds in reformatting to valid PASS JSON
        with mock.patch.object(
            tri,
            "run_agy",
            side_effect=[
                _agy_ok("Everything looks fine to me", cid="c1", duration=2.0, tokens=100),
                _agy_ok('{"verdict": "PASS", "summary": "OK", "findings": []}', cid="c1", duration=1.5, tokens=50),
            ],
        ):
            res, review = tri.run_carbon_review_with_retry("prompt", Path("/tmp"), 60)
            self.assertTrue(res["ok"])
            self.assertTrue(review["parsed"])
            self.assertEqual(review["verdict"], "PASS")
            self.assertEqual(res["duration_seconds"], 3.5)
            self.assertEqual(res["usage"]["total_tokens"], 150)

        # 2. Retry also returns unparsed prose -> MUST stay UNPARSED, never PASS
        with mock.patch.object(
            tri,
            "run_agy",
            side_effect=[
                _agy_ok("Unstructured prose with subtle bug", cid="c2"),
                _agy_ok("Still not JSON", cid="c2"),
            ],
        ):
            res, review = tri.run_carbon_review_with_retry("prompt", Path("/tmp"), 60)
            self.assertTrue(res["ok"])
            self.assertFalse(review["parsed"])
            self.assertEqual(review["verdict"], "UNPARSED")

        # 3. Retry surfaces structured defect marker in prose -> keep NEEDS_FIX
        with mock.patch.object(
            tri,
            "run_agy",
            side_effect=[
                _agy_ok("Ambiguous output", cid="c3"),
                _agy_ok("[HIGH] app.py:12 missing auth check", cid="c3"),
            ],
        ):
            res, review = tri.run_carbon_review_with_retry("prompt", Path("/tmp"), 60)
            self.assertTrue(res["ok"])
            self.assertFalse(review["parsed"])
            self.assertEqual(review["verdict"], "NEEDS_FIX")
            self.assertEqual(len(tri.get_actionable_findings(review)), 1)

    def test_handle_carbon_reviewer_returns_error_on_unparsed_output(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ctx = tri.CancelContext(req_id="rev-1")
            with (
                mock.patch.object(tri, "collect_diff_context", return_value=_fake_diff()),
                mock.patch.object(
                    tri,
                    "run_agy",
                    side_effect=[
                        _agy_ok("SQL injection on line 42; do not merge."),
                        _agy_ok("Still plain prose without JSON."),
                    ],
                ),
            ):
                body, is_err = tri.handle_carbon_reviewer({"cwd": td}, ctx)
            self.assertTrue(is_err)
            self.assertNotIn("`PASS`", body)
            self.assertIn("UNPARSED", body)

    def test_execute_with_review_r1_unparsed_fails_closed_without_receipt(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ctx = tri.CancelContext(req_id="pipe-r1")
            with (
                mock.patch.object(tri, "snapshot_baseline", return_value={}),
                mock.patch.object(tri, "collect_diff_context", return_value=_fake_diff(1, 20)),
                mock.patch.object(tri, "_write_gate_receipt") as write_receipt,
                mock.patch.object(
                    tri,
                    "run_agy",
                    side_effect=[
                        _agy_ok("Implemented changes", cid="neon-1"),
                        _agy_ok("SQL injection in app.py; do not merge.", cid="carb-1"),
                        _agy_ok("Still plain prose.", cid="carb-1"),
                    ],
                ),
            ):
                report, is_err = tri._execute_with_review_inner(
                    cwd=Path(td),
                    task="Add feature",
                    plan_session_id=None,
                    large_lines=300,
                    large_files=6,
                    pipeline_deadline=time.monotonic() + 600,
                    telemetry_rows=[],
                    tmp_obj=Path(td) / "obj",
                    cancel_ctx=ctx,
                )
            self.assertTrue(is_err)
            self.assertNotIn("VERIFIED_PASS", report)
            write_receipt.assert_not_called()

    def test_execute_with_review_r2_unparsed_fails_closed_without_receipt(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ctx = tri.CancelContext(req_id="pipe-r2")
            with (
                mock.patch.object(tri, "snapshot_baseline", return_value={}),
                mock.patch.object(tri, "collect_diff_context", return_value=_fake_diff(8, 500)),
                mock.patch.object(tri, "_write_gate_receipt") as write_receipt,
                mock.patch.object(
                    tri,
                    "run_agy",
                    side_effect=[
                        _agy_ok("Implemented large change", cid="neon-1"),
                        _agy_ok('{"verdict": "PASS", "summary": "R1 ok", "findings": []}', cid="carb-1"),
                        _agy_ok('{"verdict": "FAIL", "summary": "Regression", "findings": []}', cid="carb-2"),
                        _agy_ok("Still cannot format JSON", cid="carb-2"),
                    ],
                ),
            ):
                report, is_err = tri._execute_with_review_inner(
                    cwd=Path(td),
                    task="Large refactor",
                    plan_session_id=None,
                    large_lines=300,
                    large_files=6,
                    pipeline_deadline=time.monotonic() + 600,
                    telemetry_rows=[],
                    tmp_obj=Path(td) / "obj",
                    cancel_ctx=ctx,
                )
            self.assertTrue(is_err)
            self.assertNotIn("VERIFIED_PASS", report)
            write_receipt.assert_not_called()

    def test_execute_with_review_blocker_gate_unparsed_never_verified_pass(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ctx = tri.CancelContext(req_id="pipe-r4")
            r2_blocker = json.dumps(
                {
                    "verdict": "NEEDS_FIX",
                    "summary": "Auth bypass",
                    "findings": [
                        {
                            "severity": "BLOCKER",
                            "file": "app.py",
                            "line": 10,
                            "issue": "Auth bypass",
                            "fix": "Require auth",
                        }
                    ],
                }
            )
            with (
                mock.patch.object(tri, "snapshot_baseline", return_value={}),
                mock.patch.object(tri, "collect_diff_context", return_value=_fake_diff(8, 500)),
                mock.patch.object(tri, "_write_gate_receipt") as write_receipt,
                mock.patch.object(
                    tri,
                    "run_agy",
                    side_effect=[
                        _agy_ok("Implemented", cid="neon-1"),
                        _agy_ok('{"verdict": "PASS", "summary": "R1 ok", "findings": []}', cid="carb-1"),
                        _agy_ok(r2_blocker, cid="carb-2"),
                        _agy_ok("Fixed auth bypass", cid="neon-1"),
                        _agy_ok("Model crashed mid-output", cid="carb-2"),
                        _agy_ok("", cid="carb-2"),
                    ],
                ),
            ):
                report, is_err = tri._execute_with_review_inner(
                    cwd=Path(td),
                    task="Auth change",
                    plan_session_id=None,
                    large_lines=300,
                    large_files=6,
                    pipeline_deadline=time.monotonic() + 600,
                    telemetry_rows=[],
                    tmp_obj=Path(td) / "obj",
                    cancel_ctx=ctx,
                )
            self.assertFalse(is_err)
            self.assertNotIn("VERIFIED_PASS", report)
            self.assertIn("NEEDS_HUMAN_ATTENTION", report)
            write_receipt.assert_called_once()
            receipt_arg = write_receipt.call_args[0][0]
            self.assertNotIn("VERIFIED_PASS", receipt_arg["gate_status"])
            self.assertEqual(receipt_arg["r4_verdict"], "UNPARSED")

    def test_extract_review_json_blocks_nested_trailing_and_prose_pass_bypasses(self) -> None:
        # C1(a): nested PASS inside outer NEEDS_FIX JSON or inside finding dict
        nested_outer = json.dumps(
            {
                "verdict": "NEEDS_FIX",
                "summary": "Real bug",
                "findings": [
                    {
                        "severity": "HIGH",
                        "file": "a.py",
                        "line": 12,
                        "issue": "Bug",
                        "fix": "Fix",
                        "example_pass": {"verdict": "PASS", "summary": "ok", "findings": []},
                    }
                ],
                "expected_after_fix": {"verdict": "PASS", "summary": "ok", "findings": []},
            }
        )
        res_nested = tri.extract_review_json(nested_outer)
        self.assertTrue(res_nested["parsed"])
        self.assertEqual(res_nested["verdict"], "NEEDS_FIX")
        self.assertEqual(len(tri.get_actionable_findings(res_nested)), 1)

        # C1(a): trailing quoted PASS after valid NEEDS_FIX JSON
        trailing_pass = (
            '{"verdict": "NEEDS_FIX", "summary": "Auth bug", "findings": '
            '[{"severity": "HIGH", "file": "auth.py", "line": 5, "issue": "bypass", "fix": "check"}]}\n'
            'Expected once fixed: {"verdict": "PASS", "summary": "ok", "findings": []}'
        )
        res_trailing = tri.extract_review_json(trailing_pass)
        self.assertTrue(res_trailing["parsed"])
        self.assertEqual(res_trailing["verdict"], "NEEDS_FIX")

        # C1(b): preamble PASS followed by partial NEEDS_FIX / findings-only / FAIL / malformed JSON
        res_partial_nf = tri.extract_review_json(
            'Example {"verdict": "PASS", "summary": "ok", "findings": []}\n'
            'Actual: {"verdict": "NEEDS_FIX", "summary": "Auth bypass"}'
        )
        self.assertTrue(res_partial_nf["parsed"])
        self.assertEqual(res_partial_nf["verdict"], "NEEDS_FIX")

        res_findings_only = tri.extract_review_json(
            'Example {"verdict": "PASS", "summary": "ok", "findings": []}\n'
            'Actual: {"findings": [{"severity": "BLOCKER", "file": "a.py", "line": 1, "issue": "x", "fix": "y"}]}'
        )
        self.assertTrue(res_findings_only["parsed"])
        self.assertEqual(res_findings_only["verdict"], "NEEDS_FIX")

        res_preamble_fail = tri.extract_review_json(
            'Example {"verdict": "PASS", "summary": "ok", "findings": []}\n'
            'Actual: {"verdict": "FAIL", "summary": "Broken", "findings": []}'
        )
        self.assertFalse(res_preamble_fail["parsed"])
        self.assertEqual(res_preamble_fail["verdict"], "UNPARSED")

        # C1(b): prose defect report quoting a complete PASS JSON (with or without severity tag)
        res_prose_blocker = tri.extract_review_json(
            '[BLOCKER] auth.py:10 bypass — do not emit {"verdict": "PASS", "summary": "ok", "findings": []}.'
        )
        self.assertFalse(res_prose_blocker["parsed"])
        self.assertEqual(res_prose_blocker["verdict"], "NEEDS_FIX")

        res_prose_plain = tri.extract_review_json(
            'Found SQL injection; do NOT treat this as {"verdict": "PASS", "summary": "ok", "findings": []}.'
        )
        self.assertFalse(res_prose_plain["parsed"])
        self.assertEqual(res_prose_plain["verdict"], "UNPARSED")

        # C1(b): truncated outer NEEDS_FIX JSON containing nested PASS object
        truncated_outer = (
            '{"verdict": "NEEDS_FIX", "findings": [{"severity": "HIGH", '
            '"sample": {"verdict": "PASS", "summary": "ok", "findings": []}'
        )
        res_trunc = tri.extract_review_json(truncated_outer)
        self.assertFalse(res_trunc["parsed"])
        self.assertEqual(res_trunc["verdict"], "NEEDS_FIX")

    def test_normalize_finding_handles_infinity_and_bool_line_without_overflow(self) -> None:
        raw = (
            '{"verdict": "NEEDS_FIX", "summary": "Bad lines", "findings": ['
            '{"severity": "HIGH", "file": "a.py", "line": 1e309, "issue": "inf", "fix": "fix"},'
            '{"severity": "MEDIUM", "file": "b.py", "line": true, "issue": "bool", "fix": "fix"}'
            "]}"
        )
        res = tri.extract_review_json(raw)
        self.assertTrue(res["parsed"])
        self.assertEqual(res["verdict"], "NEEDS_FIX")
        self.assertEqual([f["line"] for f in res["findings"]], [0, 0])

    def test_run_carbon_review_with_retry_propagates_cancel_and_merges_failed_telemetry(self) -> None:
        # C2: cancel fires BEFORE retry starts
        ctx_before = tri.CancelContext(req_id="c-before")

        def first_then_cancel(**_kwargs):
            ctx_before.cancel()
            return _agy_ok("[HIGH] app.py:10 bug", cid="c1", duration=2.0, tokens=100)

        with mock.patch.object(tri, "run_agy", side_effect=first_then_cancel) as mocked:
            res, review = tri.run_carbon_review_with_retry("p", Path("/tmp"), 60, cancel_ctx=ctx_before)
            self.assertEqual(mocked.call_count, 1)
            self.assertFalse(res["ok"])
            self.assertTrue(res.get("cancelled"))
            self.assertFalse(review["parsed"])

        # C2 + C4: cancel fires DURING retry -> propagates cancel AND merges retry telemetry
        ctx_during = tri.CancelContext(req_id="c-during")
        retry_cancelled = {
            "ok": False,
            "cancelled": True,
            "error": "Cancelled by client request.",
            "response": "",
            "conversation_id": "c2",
            "duration_seconds": 3.5,
            "usage": {"total_tokens": 40},
            "model": "test-model",
        }
        with mock.patch.object(
            tri,
            "run_agy",
            side_effect=[
                _agy_ok("[HIGH] app.py:10 bug", cid="c2", duration=2.0, tokens=100),
                retry_cancelled,
            ],
        ):
            res, review = tri.run_carbon_review_with_retry("p", Path("/tmp"), 60, cancel_ctx=ctx_during)
            self.assertFalse(res["ok"])
            self.assertTrue(res.get("cancelled"))
            self.assertEqual(res["duration_seconds"], 5.5)
            self.assertEqual(res["usage"]["total_tokens"], 140)
            self.assertFalse(review["parsed"])

        # C4: non-cancelled retry failure still merges duration & token usage
        retry_timeout = {
            "ok": False,
            "error": "Timed out after 120s.",
            "response": "",
            "conversation_id": "c3",
            "duration_seconds": 120.0,
            "usage": {"total_tokens": 250},
            "model": "test-model",
        }
        with mock.patch.object(
            tri,
            "run_agy",
            side_effect=[
                _agy_ok("Unparseable prose", cid="c3", duration=10.0, tokens=500),
                retry_timeout,
            ],
        ):
            res, review = tri.run_carbon_review_with_retry("p", Path("/tmp"), 180)
            self.assertTrue(res["ok"])
            self.assertEqual(res["duration_seconds"], 130.0)
            self.assertEqual(res["usage"]["total_tokens"], 750)
            self.assertEqual(review["verdict"], "UNPARSED")

    def test_execute_with_review_phase4_cancel_and_error_handling(self) -> None:
        r2_blocker = json.dumps(
            {
                "verdict": "NEEDS_FIX",
                "summary": "Auth bypass",
                "findings": [
                    {
                        "severity": "BLOCKER",
                        "file": "app.py",
                        "line": 10,
                        "issue": "Auth bypass",
                        "fix": "Require auth",
                    }
                ],
            }
        )
        # C3(a): Phase 4 cancelled -> error report, no receipt written
        with tempfile.TemporaryDirectory() as td:
            ctx = tri.CancelContext(req_id="p4-cancel")
            p4_cancelled = {
                "ok": False,
                "cancelled": True,
                "error": "Cancelled by client request.",
                "response": "",
                "conversation_id": "carb-2",
                "duration_seconds": 1.0,
                "usage": {},
                "model": "test-model",
            }
            with (
                mock.patch.object(tri, "snapshot_baseline", return_value={}),
                mock.patch.object(tri, "collect_diff_context", return_value=_fake_diff(8, 500)),
                mock.patch.object(tri, "_write_gate_receipt") as write_receipt,
                mock.patch.object(
                    tri,
                    "run_agy",
                    side_effect=[
                        _agy_ok("Implemented", cid="neon-1"),
                        _agy_ok('{"verdict": "PASS", "summary": "R1 ok", "findings": []}', cid="carb-1"),
                        _agy_ok(r2_blocker, cid="carb-2"),
                        _agy_ok("Fixed auth bypass", cid="neon-1"),
                        p4_cancelled,
                    ],
                ),
            ):
                report, is_err = tri._execute_with_review_inner(
                    cwd=Path(td),
                    task="Auth change",
                    plan_session_id=None,
                    large_lines=300,
                    large_files=6,
                    pipeline_deadline=time.monotonic() + 600,
                    telemetry_rows=[],
                    tmp_obj=Path(td) / "obj",
                    cancel_ctx=ctx,
                )
            self.assertTrue(is_err)
            self.assertIn("Cancelled", report)
            write_receipt.assert_not_called()

        # C3(b): Phase 4 timeout/error -> NEEDS_HUMAN_ATTENTION, error rendered, r4_verdict=ERROR
        with tempfile.TemporaryDirectory() as td:
            ctx = tri.CancelContext(req_id="p4-timeout")
            p4_timeout = {
                "ok": False,
                "error": "Timed out after 180s.",
                "response": "",
                "conversation_id": "carb-2",
                "duration_seconds": 180.0,
                "usage": {},
                "model": "test-model",
            }
            with (
                mock.patch.object(tri, "snapshot_baseline", return_value={}),
                mock.patch.object(tri, "collect_diff_context", return_value=_fake_diff(8, 500)),
                mock.patch.object(tri, "_write_gate_receipt") as write_receipt,
                mock.patch.object(
                    tri,
                    "run_agy",
                    side_effect=[
                        _agy_ok("Implemented", cid="neon-1"),
                        _agy_ok('{"verdict": "PASS", "summary": "R1 ok", "findings": []}', cid="carb-1"),
                        _agy_ok(r2_blocker, cid="carb-2"),
                        _agy_ok("Fixed auth bypass", cid="neon-1"),
                        p4_timeout,
                    ],
                ),
            ):
                report, is_err = tri._execute_with_review_inner(
                    cwd=Path(td),
                    task="Auth change",
                    plan_session_id=None,
                    large_lines=300,
                    large_files=6,
                    pipeline_deadline=time.monotonic() + 600,
                    telemetry_rows=[],
                    tmp_obj=Path(td) / "obj",
                    cancel_ctx=ctx,
                )
            self.assertFalse(is_err)
            self.assertIn("NEEDS_HUMAN_ATTENTION (Post-R2 Blocker Gate Failed)", report)
            self.assertIn("Timed out after 180s.", report)
            write_receipt.assert_called_once()
            self.assertEqual(write_receipt.call_args[0][0]["r4_verdict"], "ERROR")

    def test_extract_review_json_preserves_mixed_blocker_and_merges_multiple_negative_reviews(self) -> None:
        # Mixed findings array with structured BLOCKER + stray string must stay parsed NEEDS_FIX (no retry wipe)
        mixed = json.dumps(
            {
                "verdict": "NEEDS_FIX",
                "summary": "Dropped records",
                "findings": [
                    {
                        "severity": "BLOCKER",
                        "file": "db.py",
                        "line": 22,
                        "issue": "Silent record drop",
                        "fix": "Propagate error",
                    },
                    "Also fix missing lock",
                ],
            }
        )
        with mock.patch.object(
            tri,
            "run_agy",
            side_effect=[
                _agy_ok(mixed, cid="c-mix"),
                _agy_ok('{"verdict": "PASS", "summary": "Hallucinated clean retry", "findings": []}', cid="c-mix"),
            ],
        ) as mocked:
            res, rev = tri.run_carbon_review_with_retry("p", Path("/tmp"), 60)
            self.assertEqual(mocked.call_count, 1)
            self.assertTrue(res["ok"])
            self.assertTrue(rev["parsed"])
            self.assertEqual(rev["verdict"], "NEEDS_FIX")
            severities = [f["severity"] for f in rev["findings"]]
            self.assertIn("BLOCKER", severities)
            self.assertEqual(len(rev["findings"]), 2)

        # Two negative reviews in one response must merge and deduplicate all findings (preserving earlier BLOCKER)
        two_neg = (
            '{"verdict": "NEEDS_FIX", "summary": "First", "findings": ['
            '{"severity": "BLOCKER", "file": "auth.py", "line": 10, "issue": "Auth bypass", "fix": "Check token"}'
            "]}\n"
            '{"verdict": "NEEDS_FIX", "summary": "Second", "findings": ['
            '{"severity": "BLOCKER", "file": "auth.py", "line": 10, "issue": "Auth bypass", "fix": "Check token"},'
            '{"severity": "MEDIUM", "file": "util.py", "line": 5, "issue": "Leak", "fix": "Close fd"}'
            "]}"
        )
        merged = tri.extract_review_json(two_neg)
        self.assertTrue(merged["parsed"])
        self.assertEqual(merged["verdict"], "NEEDS_FIX")
        self.assertEqual([f["severity"] for f in merged["findings"]], ["BLOCKER", "MEDIUM"])
        self.assertIn("First", merged["summary"])
        self.assertIn("Second", merged["summary"])


if __name__ == "__main__":
    unittest.main()
