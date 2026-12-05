import importlib.util
from pathlib import Path
import sys
import threading
import time
import unittest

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


if __name__ == "__main__":
    unittest.main()
