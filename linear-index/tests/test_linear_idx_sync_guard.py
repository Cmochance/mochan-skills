from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
SCRIPT_PATH = REPO_ROOT / "linear-index" / "scripts" / "linear-idx"

RPC_UUID_1 = "11111111-1111-4111-8111-111111111111"
RPC_UUID_2 = "22222222-2222-4222-8222-222222222222"
RPC_UUID_3 = "33333333-3333-4333-8333-333333333333"
ISSUE_UUID_1 = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
ISSUE_UUID_2 = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"
ISSUE_UUID_3 = "cccccccc-cccc-4ccc-8ccc-cccccccccccc"


def _orca_page(rpc_id: str, issues: list[dict], meta: dict, **extra: object) -> dict:
    return {"id": rpc_id, "ok": True, "result": {"issues": issues, "meta": meta, **extra}}


def _orca_issue(rpc_id: str, issue: dict) -> dict:
    return {"id": rpc_id, "ok": True, "result": {"issue": issue}}


class LinearIdxSyncGuardTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp_dir = Path(self._tmp.name)
        self.index_dir = self.tmp_dir / "idx"
        self.cfg_path = self.tmp_dir / "config.json"
        self.cfg_path.write_text(
            json.dumps(
                {
                    "workspace": "synthetic-ws",
                    "default_team": "CHX",
                    "index_dir": str(self.index_dir),
                    "stale_hours": 24,
                }
            ),
            encoding="utf-8",
        )

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def run_cli(self, *args: str, input_text: str | None = None) -> subprocess.CompletedProcess[str]:
        cmd = [sys.executable, str(SCRIPT_PATH), "--config", str(self.cfg_path), *args]
        env = {k: v for k, v in os.environ.items() if k not in ("LINEAR_INDEX_DIR", "LINEAR_GRAPHQL_URL")}
        return subprocess.run(cmd, input=input_text, text=True, capture_output=True, cwd=str(self.tmp_dir), env=env, check=False)

    def write_json(self, name: str, payload: object) -> Path:
        path = self.tmp_dir / name
        path.write_text(json.dumps(payload, ensure_ascii=False), encoding="utf-8")
        return path

    def status_json(self) -> dict:
        res = self.run_cli("status", "--json")
        self.assertEqual(res.returncode, 0, res.stderr)
        return json.loads(res.stdout)

    def load_rows_by_id(self) -> dict[str, dict]:
        issues_path = self.index_dir / "issues.jsonl"
        if not issues_path.exists():
            return {}
        return {obj["id"]: obj for line in issues_path.read_text(encoding="utf-8").splitlines() if line.strip() and (obj := json.loads(line))}

    def set_meta_last_sync(self, iso_value: str) -> None:
        meta_path = self.index_dir / "meta.json"
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        meta["last_sync"] = iso_value
        meta_path.write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    def seed_stale_mcp(self, issues: list[dict] | None = None) -> str:
        items = issues or [
            {"id": "CHX-1", "title": "Seed", "status": "In Progress", "statusType": "started", "updatedAt": "2026-11-25T10:00:00Z"}
        ]
        seed = self.write_json("seed_mcp.json", {"issues": items, "hasNextPage": False})
        self.assertEqual(self.run_cli("upsert", "--rebuild", str(seed)).returncode, 0)
        old_iso = (datetime.now(timezone.utc) - timedelta(hours=30)).strftime("%Y-%m-%dT%H:%M:%SZ")
        self.set_meta_last_sync(old_iso)
        st = self.status_json()
        self.assertEqual((st["freshness"], st["last_sync"]), ("STALE", old_iso))
        return old_iso

    def test_t1_incremental_local_inputs_preserve_last_sync_and_reject_bad_payloads(self) -> None:
        old_iso = self.seed_stale_mcp()
        single = self.write_json("single.json", {"id": "CHX-2", "title": "Single", "status": "Todo"})
        bare = self.write_json("bare.json", [{"id": "CHX-4", "title": "Bare", "status": "Todo"}])
        orca_issue = self.write_json(
            "orca_issue.json",
            _orca_issue(RPC_UUID_1, {"id": ISSUE_UUID_1, "identifier": "CHX-5", "title": "Orca single", "state": {"name": "Todo", "type": "unstarted"}}),
        )
        local_search_out = self.run_cli("search", "--json")
        self.assertEqual(local_search_out.returncode, 0)
        local_export = self.tmp_dir / "local_search_export.json"
        local_export.write_text(local_search_out.stdout, encoding="utf-8")
        orca_search = self.write_json(
            "orca_search.json",
            _orca_page(RPC_UUID_2, [{"id": ISSUE_UUID_2, "identifier": "CHX-6", "title": "Orca search"}], {"hasMore": False, "query": "orca"}),
        )
        orca_list = self.write_json(
            "orca_list.json",
            _orca_page(RPC_UUID_3, [{"id": ISSUE_UUID_3, "identifier": "CHX-7", "title": "Orca list"}], {"hasMore": False, "filter": "assigned"}),
        )

        self.assertEqual(self.run_cli("upsert", str(single)).returncode, 0)
        self.assertEqual(self.run_cli("upsert", "--stdin", input_text='{"id": "CHX-3", "title": "Jsonl"}\n').returncode, 0)
        self.assertEqual(self.run_cli("upsert", str(bare)).returncode, 0)
        self.assertEqual(self.run_cli("upsert", str(orca_issue)).returncode, 0)
        self.assertEqual(self.run_cli("upsert", str(local_export)).returncode, 0)
        self.assertEqual(self.run_cli("upsert", "--workspace-sync", str(orca_search)).returncode, 0)
        self.assertEqual(self.run_cli("upsert", "--workspace-sync", str(orca_list)).returncode, 0)

        rows = self.load_rows_by_id()
        for cid in ("CHX-1", "CHX-2", "CHX-3", "CHX-4", "CHX-5", "CHX-6", "CHX-7"):
            self.assertIn(cid, rows)
        for rpc_id in (RPC_UUID_1, RPC_UUID_2, RPC_UUID_3):
            self.assertNotIn(rpc_id, rows)
        st = self.status_json()
        self.assertEqual((st["last_sync"], st["freshness"]), (old_iso, "STALE"))

        issues_before = (self.index_dir / "issues.jsonl").read_bytes()
        meta_before = (self.index_dir / "meta.json").read_bytes()
        bad_payloads = [
            ("err_top.json", {"id": RPC_UUID_1, "ok": False, "error": {"message": "denied"}}),
            ("wrapped_page_arr.json", [_orca_page(RPC_UUID_1, [{"id": "CHX-99", "title": "Wrapped"}], {"hasMore": True}, truncated=True)]),
            ("wrapped_err_arr.json", [{"id": RPC_UUID_1, "ok": False, "error": {"message": "bad"}}]),
            ("mixed_arr.json", [{"id": "CHX-1", "title": " ok "}, {"issues": [{"id": "CHX-2"}], "hasNextPage": True}]),
        ]
        for fname, payload in bad_payloads:
            fpath = self.write_json(fname, payload)
            for flags in ((), ("--rebuild",)):
                res = self.run_cli("upsert", *flags, str(fpath))
                self.assertEqual(res.returncode, 1, f"{fname} {flags}: {res.stdout} {res.stderr}")
                self.assertEqual((self.index_dir / "issues.jsonl").read_bytes(), issues_before)
                self.assertEqual((self.index_dir / "meta.json").read_bytes(), meta_before)

    def test_t2_empty_first_incremental_and_rebuild_seed_gate(self) -> None:
        single = self.write_json("first.json", {"id": "CHX-10", "title": "First"})
        self.assertEqual(self.run_cli("upsert", str(single)).returncode, 0)
        st = self.status_json()
        self.assertEqual((st["total"], st["last_sync"], st["freshness"]), (1, None, "STALE"))
        self.assertEqual(json.loads(self.run_cli("search", "--json").stdout)["total_indexed"], 1)

        orca_single = self.write_json("r_single.json", _orca_issue(RPC_UUID_1, {"id": ISSUE_UUID_1, "identifier": "CHX-11"}))
        partial_page = self.write_json(
            "r_partial.json",
            _orca_page(RPC_UUID_1, [{"id": ISSUE_UUID_1, "identifier": "CHX-12"}], {"hasMore": False, "partial": True}),
        )
        empty_file = self.tmp_dir / "empty.json"
        empty_file.write_text("   \n", encoding="utf-8")
        empty_arr = self.write_json("empty_arr.json", [])
        invalid_elem_arr = self.write_json("invalid_elem_arr.json", [{"id": "CHX-1", "title": "Valid"}, {"id": "   ", "title": "Invalid"}])
        valid_bare = self.write_json("valid_bare.json", [{"id": "CHX-20", "title": "Seed ok"}])

        stale_cases: list[tuple[tuple[str, ...], str | None]] = [
            (("upsert", "--rebuild", str(orca_single)), None),
            (("upsert", "--rebuild", str(partial_page)), None),
            (("upsert", "--rebuild", str(empty_file)), None),
            (("upsert", "--rebuild", str(empty_arr)), None),
            (("upsert", "--rebuild", str(invalid_elem_arr)), None),
            (("upsert", "--rebuild", "--stdin"), '[{"id": "CHX-21", "title": "Stdin seed"}]'),
            (("upsert", "--rebuild", str(valid_bare), str(single)), None),
        ]
        for cli_args, stdin_text in stale_cases:
            res = self.run_cli(*cli_args, input_text=stdin_text)
            self.assertEqual(res.returncode, 0, f"{cli_args}: {res.stderr}")
            cur = self.status_json()
            self.assertEqual((cur["last_sync"], cur["freshness"]), (None, "STALE"), f"case={cli_args}")
            if str(invalid_elem_arr) in cli_args:
                self.assertEqual(cur["total"], 1)
                self.assertIn("CHX-1", self.load_rows_by_id())

        self.assertEqual(self.run_cli("upsert", "--rebuild", str(valid_bare)).returncode, 0)
        st_seed = self.status_json()
        self.assertEqual(st_seed["freshness"], "FRESH")
        self.assertIsNotNone(st_seed["last_sync"])

    def test_t3_unfinished_pages_mixed_single_and_cross_source_cursor_buckets(self) -> None:
        old_iso = self.seed_stale_mcp()
        mcp_more = self.write_json("mcp_more.json", {"issues": [{"id": "CHX-30"}], "hasNextPage": True, "cursor": "mcp_cur_1"})
        mcp_done = self.write_json("mcp_done.json", {"issues": [{"id": "CHX-31"}], "hasNextPage": False})
        orca_more = self.write_json(
            "orca_more.json",
            _orca_page(RPC_UUID_1, [{"id": ISSUE_UUID_1, "identifier": "CHX-32"}], {"hasMore": True, "partial": False, "nextCursor": "orca_cur_1"}),
        )
        orca_trunc = self.write_json(
            "orca_trunc.json",
            _orca_page(RPC_UUID_2, [{"id": ISSUE_UUID_2, "identifier": "CHX-33"}], {"hasMore": False, "partial": False, "nextCursor": "trunc_cur_1"}, truncated=True),
        )
        orca_done = self.write_json(
            "orca_done.json",
            _orca_page(RPC_UUID_3, [{"id": ISSUE_UUID_3, "identifier": "CHX-34"}], {"hasMore": False, "partial": False}),
        )
        single = self.write_json("tail_single.json", {"id": "CHX-35", "title": "Tail"})

        for path, extra_flags, expected_cur in (
            (mcp_more, (), "mcp_cur_1"),
            (orca_more, ("--workspace-sync",), "orca_cur_1"),
            (orca_trunc, ("--workspace-sync",), "trunc_cur_1"),
        ):
            r_inc = self.run_cli("upsert", *extra_flags, str(path))
            self.assertEqual(r_inc.returncode, 0, r_inc.stderr)
            self.assertIn(f"cursor={expected_cur}", r_inc.stderr)
            self.assertIn("WARNING:", r_inc.stderr)
            self.assertEqual(self.status_json()["last_sync"], old_iso)

            r_reb = self.run_cli("upsert", "--rebuild", *extra_flags, str(path))
            self.assertEqual(r_reb.returncode, 0, r_reb.stderr)
            self.assertIn(f"cursor={expected_cur}", r_reb.stderr)
            self.assertEqual((self.status_json()["last_sync"], self.status_json()["freshness"]), (None, "STALE"))
            old_iso = self.seed_stale_mcp()

        r_mix = self.run_cli("upsert", str(mcp_more), str(single))
        self.assertEqual(r_mix.returncode, 0)
        self.assertIn("WARNING:", r_mix.stderr)
        self.assertIn("cursor=mcp_cur_1", r_mix.stderr)
        self.assertEqual(self.status_json()["last_sync"], old_iso)

        r_cross = self.run_cli("upsert", "--workspace-sync", str(mcp_more), str(orca_more), str(orca_done))
        self.assertEqual(r_cross.returncode, 0)
        self.assertIn("WARNING:", r_cross.stderr)
        self.assertIn("cursor=mcp_cur_1", r_cross.stderr)
        self.assertEqual(self.status_json()["last_sync"], old_iso)

        r_close = self.run_cli("upsert", str(mcp_more), str(mcp_done))
        self.assertEqual(r_close.returncode, 0)
        self.assertNotIn("WARNING:", r_close.stderr)
        self.assertEqual(self.status_json()["freshness"], "FRESH")

    def test_t4_no_touch_sync_mutual_exclusion_and_rebuild_clears_timestamp(self) -> None:
        mcp_page = self.write_json("mcp_ok.json", {"issues": [{"id": "CHX-40"}], "hasNextPage": False})
        bare_seed = self.write_json("bare_ok.json", [{"id": "CHX-41", "title": "Bare"}])
        self.assertEqual(self.run_cli("upsert", "--workspace-sync", "--no-touch-sync", str(mcp_page)).returncode, 2)

        for src in (mcp_page, bare_seed):
            old_iso = self.seed_stale_mcp()
            self.assertEqual(self.run_cli("upsert", "--no-touch-sync", str(src)).returncode, 0)
            self.assertEqual(self.status_json()["last_sync"], old_iso)
            self.assertEqual(self.run_cli("upsert", "--rebuild", "--no-touch-sync", str(src)).returncode, 0)
            st_reb = self.status_json()
            self.assertEqual((st_reb["last_sync"], st_reb["freshness"]), (None, "STALE"))

    def test_t5_orca_workspace_sync_incremental_vs_rebuild_and_normalization(self) -> None:
        old_iso = self.seed_stale_mcp(
            [{"id": "CHX-ARCH", "title": "Archived", "status": "Done", "statusType": "completed", "archivedAt": "2026-11-20T00:00:00Z"}]
        )
        orca_team_end = self.write_json(
            "orca_team_end.json",
            _orca_page(
                RPC_UUID_1,
                [
                    {
                        "id": ISSUE_UUID_1,
                        "identifier": "chx-214",
                        "title": "Sync guard",
                        "state": {"name": "Todo", "type": "unstarted"},
                        "priority": 3,
                        "priorityLabel": "medium",
                    }
                ],
                {"hasMore": False, "partial": False},
            ),
        )
        orca_empty = self.write_json("orca_empty.json", _orca_page(RPC_UUID_2, [], {"hasMore": False, "partial": False}))
        self.assertEqual(self.run_cli("upsert", str(orca_team_end)).returncode, 0)
        self.assertEqual(self.status_json()["last_sync"], old_iso)
        self.assertEqual(self.run_cli("upsert", str(orca_empty)).returncode, 0)
        self.assertEqual(self.status_json()["last_sync"], old_iso)

        p1 = self.write_json(
            "orca_p1.json",
            _orca_page(
                RPC_UUID_1,
                [
                    {"identifier": "chx-215", "title": "No id key"},
                    {"id": None, "identifier": "chx-216", "title": "Null id"},
                    {"id": "   ", "identifier": "chx-217", "title": "Blank id"},
                ],
                {"hasMore": True, "partial": False, "nextCursor": "c2"},
            ),
        )
        p2 = self.write_json(
            "orca_p2.json",
            _orca_page(
                RPC_UUID_2,
                [
                    {
                        "id": "CHX-10",
                        "identifier": "OTHER-1",
                        "title": "Readable wins",
                        "status": {"name": "In Review", "type": "started"},
                        "state": {"name": "Todo", "type": "unstarted"},
                    }
                ],
                {"hasMore": False, "partial": False},
            ),
        )
        self.assertEqual(self.run_cli("upsert", "--workspace-sync", str(p1), str(p2)).returncode, 0)
        st_ws = self.status_json()
        self.assertEqual((st_ws["freshness"], st_ws["archived"], st_ws["total"]), ("FRESH", 1, 6))

        rows = self.load_rows_by_id()
        self.assertNotIn(RPC_UUID_1, rows)
        self.assertNotIn(RPC_UUID_2, rows)
        self.assertEqual((rows["CHX-214"]["team"], rows["CHX-214"]["status"], rows["CHX-214"]["statusType"], rows["CHX-214"]["priority"]), ("CHX", "Todo", "unstarted", "medium"))
        for cid in ("CHX-215", "CHX-216", "CHX-217", "CHX-10"):
            self.assertIn(cid, rows)
        self.assertNotIn("OTHER-1", rows)
        self.assertEqual((rows["CHX-10"]["status"], rows["CHX-10"]["statusType"]), ("In Review", "started"))

        self.set_meta_last_sync(old_iso)
        p1_partial = self.write_json(
            "orca_p1_partial.json",
            _orca_page(RPC_UUID_1, [{"id": ISSUE_UUID_1, "identifier": "CHX-218"}], {"hasMore": True, "partial": True, "nextCursor": "cp"}),
        )
        self.assertEqual(self.run_cli("upsert", "--workspace-sync", str(p1_partial), str(p2)).returncode, 0)
        self.assertEqual(self.status_json()["last_sync"], old_iso)

        self.assertEqual(self.run_cli("upsert", "--rebuild", "--workspace-sync", str(p1), str(p2)).returncode, 0)
        st_reb = self.status_json()
        self.assertEqual((st_reb["last_sync"], st_reb["freshness"]), (None, "STALE"))

    def test_t6_incremental_optional_field_inheritance_and_explicit_null_clear(self) -> None:
        self.seed_stale_mcp(
            [
                {
                    "id": "CHX-8",
                    "title": "Old title",
                    "status": "Done",
                    "statusType": "completed",
                    "milestone": "M1",
                    "archivedAt": "2026-11-24T00:00:00Z",
                    "completedAt": "2026-11-23T00:00:00Z",
                    "canceledAt": "2026-11-22T00:00:00Z",
                }
            ]
        )
        orca_update = self.write_json(
            "orca_update_chx8.json",
            _orca_issue(
                RPC_UUID_1,
                {"id": ISSUE_UUID_1, "identifier": "chx-8", "title": "Updated title", "state": {"name": "In Progress", "type": "started"}},
            ),
        )
        self.assertEqual(self.run_cli("upsert", str(orca_update)).returncode, 0)
        row = self.load_rows_by_id()["CHX-8"]
        self.assertEqual((row["title"], row["status"]), ("Updated title", "In Progress"))
        self.assertEqual(
            (row["archivedAt"], row["milestone"], row["completedAt"], row["canceledAt"]),
            ("2026-11-24T00:00:00Z", "M1", "2026-11-23T00:00:00Z", "2026-11-22T00:00:00Z"),
        )
        self.assertEqual(self.status_json()["archived"], 1)
        self.assertEqual(json.loads(self.run_cli("search", "Updated", "--json").stdout)["total_matched"], 0)

        explicit_clear = self.write_json(
            "clear_chx8.json",
            {"id": "CHX-8", "title": "Cleared", "archivedAt": None, "projectMilestone": None, "completedAt": None, "canceledAt": None},
        )
        self.assertEqual(self.run_cli("upsert", str(explicit_clear)).returncode, 0)
        row_cleared = self.load_rows_by_id()["CHX-8"]
        self.assertEqual((row_cleared["archivedAt"], row_cleared["milestone"], row_cleared["completedAt"], row_cleared["canceledAt"]), (None, None, None, None))
        self.assertEqual(self.status_json()["archived"], 0)

    def test_t7_meta_symlink_live_and_dangling_rejected_with_zero_mutation(self) -> None:
        self.seed_stale_mcp()
        outside_meta = self.tmp_dir / "outside_meta.json"
        outside_meta.write_text('{"last_sync": "2020-01-01T00:00:00Z"}\n', encoding="utf-8")
        issues_before = (self.index_dir / "issues.jsonl").read_bytes()
        outside_before = outside_meta.read_bytes()
        single = self.write_json("sym_single.json", {"id": "CHX-70", "title": "Should not write"})
        mcp_full = self.write_json("sym_mcp.json", {"issues": [{"id": "CHX-71"}], "hasNextPage": False})

        meta_path = self.index_dir / "meta.json"
        for target in (outside_meta, self.tmp_dir / "nonexistent_target.json"):
            if meta_path.exists() or meta_path.is_symlink():
                meta_path.unlink()
            meta_path.symlink_to(target)

            r_inc = self.run_cli("upsert", str(single))
            self.assertEqual(r_inc.returncode, 1)
            self.assertIn("Refusing to read symlink index file", r_inc.stderr)
            self.assertEqual((self.index_dir / "issues.jsonl").read_bytes(), issues_before)
            self.assertEqual(outside_meta.read_bytes(), outside_before)

            r_reb = self.run_cli("upsert", "--rebuild", str(mcp_full))
            self.assertEqual(r_reb.returncode, 1)
            self.assertIn("Refusing to write through symlink", r_reb.stderr)
            self.assertEqual((self.index_dir / "issues.jsonl").read_bytes(), issues_before)
            self.assertEqual(outside_meta.read_bytes(), outside_before)


if __name__ == "__main__":
    unittest.main()
