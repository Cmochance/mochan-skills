from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from datetime import datetime, timedelta, timezone
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
SCRIPT_PATH = REPO_ROOT / "linear-index" / "scripts" / "linear-idx"


class LinearIdxCliTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp_dir = Path(self._tmp.name)
        self.index_dir = self.tmp_dir / "idx"
        self.cfg_path = self.tmp_dir / "config.json"
        self.cfg_path.write_text(
            json.dumps(
                {
                    "workspace": "test-ws",
                    "default_team": "CHX",
                    "index_dir": str(self.index_dir),
                    "stale_hours": 24,
                }
            ),
            encoding="utf-8",
        )

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def run_cli(
        self,
        *args: str,
        input_text: str | None = None,
        use_default_cfg: bool = True,
        extra_env: dict[str, str] | None = None,
        exe: Path | None = None,
    ) -> subprocess.CompletedProcess[str]:
        cmd = [sys.executable, str(exe or SCRIPT_PATH)] if exe is None else [str(exe)]
        if use_default_cfg:
            cmd.extend(["--config", str(self.cfg_path)])
        cmd.extend(args)
        env = dict(os.environ)
        env.pop("LINEAR_INDEX_DIR", None)
        env.pop("LINEAR_GRAPHQL_URL", None)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            cmd,
            input=input_text,
            text=True,
            capture_output=True,
            cwd=str(self.tmp_dir),
            env=env,
            check=False,
        )

    def test_status_uninitialized_fresh_stale_and_corrupt_fallback(self) -> None:
        # 1. UNINITIALIZED (text + --json)
        r_txt = self.run_cli("status")
        self.assertEqual(r_txt.returncode, 0, r_txt.stderr)
        self.assertIn("freshness: UNINITIALIZED", r_txt.stdout)

        r_json = self.run_cli("status", "--json")
        self.assertEqual(r_json.returncode, 0, r_json.stderr)
        data = json.loads(r_json.stdout)
        self.assertEqual(data["freshness"], "UNINITIALIZED")
        self.assertIsNone(data["last_sync"])
        self.assertIsNone(data["age_hours"])
        self.assertEqual(data["default_team"], "CHX")
        self.assertEqual(data["total"], 0)
        self.assertEqual(data["open"], 0)
        self.assertEqual(data["archived"], 0)

        # Search on UNINITIALIZED exits 0 cleanly
        r_uninit_search = self.run_cli("search", "anything")
        self.assertEqual(r_uninit_search.returncode, 0)
        self.assertTrue(r_uninit_search.stdout.startswith("# index: UNINITIALIZED ("))

        # 2. FRESH (after upsert)
        page = self.tmp_dir / "p1.json"
        page.write_text(
            json.dumps(
                {
                    "issues": [
                        {
                            "id": "CHX-1",
                            "title": "Alpha",
                            "status": "In Progress",
                            "statusType": "started",
                            "updatedAt": "2026-11-25T10:00:00Z",
                        }
                    ],
                    "hasNextPage": False,
                }
            ),
            encoding="utf-8",
        )
        self.assertEqual(self.run_cli("upsert", "--rebuild", str(page)).returncode, 0)

        r_fresh = self.run_cli("status", "--json")
        self.assertEqual(r_fresh.returncode, 0)
        fresh = json.loads(r_fresh.stdout)
        self.assertEqual(fresh["freshness"], "FRESH")
        self.assertLessEqual(fresh["age_hours"], 0.2)
        self.assertEqual(fresh["total"], 1)
        self.assertEqual(fresh["open"], 1)
        self.assertEqual(fresh["by_team"], {"CHX": 1})
        self.assertEqual(fresh["by_statusType"], {"started": 1})

        r_fresh_txt = self.run_cli("status")
        self.assertEqual(r_fresh_txt.returncode, 0)
        self.assertIn("freshness: FRESH", r_fresh_txt.stdout)

        # 3. STALE (> 24h, +00:00 format)
        meta_path = self.index_dir / "meta.json"
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        old_dt = datetime.now(timezone.utc) - timedelta(hours=30)
        meta["last_sync"] = old_dt.strftime("%Y-%m-%dT%H:%M:%S+00:00")
        meta_path.write_text(json.dumps(meta), encoding="utf-8")

        r_stale = self.run_cli("status", "--json")
        self.assertEqual(r_stale.returncode, 0)
        stale = json.loads(r_stale.stdout)
        self.assertEqual(stale["freshness"], "STALE")
        self.assertGreaterEqual(stale["age_hours"], 29.9)

        r_stale_txt = self.run_cli("status")
        self.assertIn("freshness: STALE", r_stale_txt.stdout)

        # 4. Future timestamp anomaly -> STALE
        future_dt = datetime.now(timezone.utc) + timedelta(hours=5)
        meta["last_sync"] = future_dt.strftime("%Y-%m-%dT%H:%M:%SZ")
        meta_path.write_text(json.dumps(meta), encoding="utf-8")
        self.assertEqual(json.loads(self.run_cli("status", "--json").stdout)["freshness"], "STALE")

        # 5. Corrupted meta.json falls back to scanning issues.jsonl
        meta_path.write_text("{corrupt json", encoding="utf-8")
        r_corrupt = self.run_cli("status", "--json")
        self.assertEqual(r_corrupt.returncode, 0)
        self.assertIn("WARNING", r_corrupt.stderr)
        recovered = json.loads(r_corrupt.stdout)
        self.assertEqual(recovered["freshness"], "STALE")
        self.assertEqual(recovered["total"], 1)
        self.assertEqual(recovered["open"], 1)

        # 6. Valid JSON object in meta.json with corrupted field types falls back cleanly (no traceback)
        meta_path.write_text(
            json.dumps(
                {
                    "last_sync": "2026-11-25T10:00:00Z",
                    "total": "bad",
                    "archived": None,
                    "open": True,
                    "by_team": "not-a-dict",
                    "by_statusType": [],
                }
            ),
            encoding="utf-8",
        )
        r_bad_types = self.run_cli("status", "--json")
        self.assertEqual(r_bad_types.returncode, 0, r_bad_types.stderr)
        self.assertIn("WARNING", r_bad_types.stderr)
        self.assertNotIn("Traceback", r_bad_types.stderr)
        recovered_types = json.loads(r_bad_types.stdout)
        self.assertEqual(recovered_types["total"], 1)
        self.assertEqual(recovered_types["open"], 1)
        self.assertEqual(recovered_types["by_team"], {"CHX": 1})

        # 7. Invalid stale_hours (negative / NaN / Inf / bool) fails cleanly with CliError
        for bad_stale in (-1, "NaN", "Infinity", True):
            bad_cfg = self.tmp_dir / "bad_cfg.json"
            bad_cfg.write_text(
                json.dumps({"index_dir": str(self.index_dir), "stale_hours": bad_stale}),
                encoding="utf-8",
            )
            r_bad_cfg = self.run_cli(
                "status", "--config", str(bad_cfg), use_default_cfg=False
            )
            self.assertEqual(r_bad_cfg.returncode, 1)
            self.assertIn("Invalid stale_hours", r_bad_cfg.stderr)
            self.assertNotIn("Traceback", r_bad_cfg.stderr)

    def test_upsert_rebuild_multipage_normalization_sort_and_pagination_warning(self) -> None:
        # No input -> exit 2
        r_no_in = self.run_cli("upsert")
        self.assertEqual(r_no_in.returncode, 2)

        long_desc = "Line1\r\n\tLine2   Line3 " + ("x" * 600)
        p1 = self.tmp_dir / "page1.json"
        p2 = self.tmp_dir / "page2.json"

        # Page 1: MCP object with hasNextPage=True (dict fields)
        p1.write_text(
            json.dumps(
                {
                    "issues": [
                        {
                            "id": " chx-10 ",
                            "team": {"key": "IGNORED", "name": "Full Team Name"},
                            "title": "First issue",
                            "status": {"name": "In Progress"},
                            "statusType": "Started",
                            "priority": {"name": "High"},
                            "labels": [{"name": "Bug"}, "Security", ""],
                            "project": {"name": "Colab ComfyUI"},
                            "projectMilestone": {"name": "M1 Followup"},
                            "description": long_desc,
                            "updatedAt": "2026-11-20T08:00:00Z",
                            "url": "https://linear.app/issue/CHX-10",
                        },
                        {
                            "id": "   ",
                            "title": "Empty ID skipped",
                        },
                    ],
                    "hasNextPage": True,
                    "cursor": "cur_page_1",
                }
            ),
            encoding="utf-8",
        )

        # Page 2: MCP object with hasNextPage=True on LAST input -> triggers WARNING
        p2.write_text(
            json.dumps(
                {
                    "issues": [
                        {
                            "id": "MOC-20",
                            "team": "Mochan Team",
                            "title": None,
                            "status": "Todo",
                            "statusType": "unstarted",
                            "priority": "Medium",
                            "labels": ["Infra"],
                            "project": "Skills",
                            "milestone": "Q4",
                            "description": None,
                            "desc": "Fallback\tdesc\nline",
                            "updatedAt": "2026-11-24T12:00:00Z",
                        },
                        {
                            "id": "NOHYPHEN1",
                            "team": {"key": "OPS", "name": "Operations"},
                            "title": "No hyphen ID uses team.key",
                            "status": "Backlog",
                            "statusType": "backlog",
                            "updatedAt": "2026-11-24T12:00:00Z",
                        },
                    ],
                    "hasNextPage": True,
                    "cursor": "cur_page_2",
                }
            ),
            encoding="utf-8",
        )

        res = self.run_cli("upsert", "--rebuild", str(p1), str(p2))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn(
            "WARNING: last input reports hasNextPage=true (cursor=cur_page_2)",
            res.stderr,
        )

        rows = [
            json.loads(line)
            for line in (self.index_dir / "issues.jsonl").read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        # Descending order by (updatedAt, id): NOHYPHEN1 > MOC-20 (same updatedAt, 'N' > 'M'), then CHX-10 (normalized uppercase)
        self.assertEqual([r["id"] for r in rows], ["NOHYPHEN1", "MOC-20", "CHX-10"])

        by_id = {r["id"]: r for r in rows}
        self.assertEqual(by_id["CHX-10"]["team"], "CHX")
        self.assertEqual(by_id["CHX-10"]["status"], "In Progress")
        self.assertEqual(by_id["CHX-10"]["statusType"], "started")
        self.assertEqual(by_id["CHX-10"]["priority"], "High")
        self.assertEqual(by_id["CHX-10"]["labels"], ["Bug", "Security"])
        self.assertEqual(by_id["CHX-10"]["project"], "Colab ComfyUI")
        self.assertEqual(by_id["CHX-10"]["milestone"], "M1 Followup")
        self.assertEqual(len(by_id["CHX-10"]["desc"]), 500)
        self.assertNotIn("\n", by_id["CHX-10"]["desc"])
        self.assertNotIn("\t", by_id["CHX-10"]["desc"])
        self.assertTrue(by_id["CHX-10"]["desc"].startswith("Line1 Line2 Line3 "))

        self.assertEqual(by_id["MOC-20"]["team"], "MOC")
        self.assertEqual(by_id["MOC-20"]["title"], "")
        self.assertEqual(by_id["MOC-20"]["milestone"], "Q4")
        self.assertEqual(by_id["MOC-20"]["desc"], "Fallback desc line")
        self.assertEqual(by_id["NOHYPHEN1"]["team"], "OPS")

        # Verify no warning when final page has hasNextPage=False
        p2_done = self.tmp_dir / "page2_done.json"
        p2_done.write_text(json.dumps({"issues": [], "hasNextPage": False}), encoding="utf-8")
        res_clean = self.run_cli("upsert", str(p1), str(p2_done))
        self.assertEqual(res_clean.returncode, 0)
        self.assertNotIn("WARNING", res_clean.stderr)

    def test_incremental_upsert_preserves_legacy_backfills_team_and_supports_stdin(self) -> None:
        self.index_dir.mkdir(parents=True, exist_ok=True)
        # Seed legacy issues.jsonl WITHOUT 'team' field
        legacy_rows = [
            {
                "id": "CHX-1",
                "title": "Legacy untouched",
                "status": "Backlog",
                "statusType": "backlog",
                "updatedAt": "2026-10-01T00:00:00Z",
                "archivedAt": None,
                "desc": "old one",
            },
            {
                "id": "chx-2",
                "title": "Legacy to overwrite",
                "status": "Todo",
                "statusType": "unstarted",
                "updatedAt": "2026-10-02T00:00:00Z",
                "archivedAt": None,
                "desc": "old two",
            },
        ]
        (self.index_dir / "issues.jsonl").write_text(
            "\n".join(json.dumps(r) for r in legacy_rows) + "\n",
            encoding="utf-8",
        )

        # Incremental upsert via --stdin using JSONL (overwriting CHX-2 case-insensitively + adding MOC-3)
        stdin_jsonl = "\n".join(
            [
                json.dumps(
                    {
                        "id": "CHX-2",
                        "title": "Updated title",
                        "status": "Done",
                        "statusType": "completed",
                        "updatedAt": "2026-11-25T09:00:00Z",
                        "description": "new two",
                    }
                ),
                "",
                json.dumps(
                    {
                        "id": "MOC-3",
                        "title": "Brand new",
                        "status": "Triage",
                        "statusType": "triage",
                        "updatedAt": "2026-11-25T11:00:00Z",
                        "description": "new three",
                    }
                ),
            ]
        )
        res = self.run_cli("upsert", "--stdin", input_text=stdin_jsonl)
        self.assertEqual(res.returncode, 0, res.stderr)

        rows = [
            json.loads(line)
            for line in (self.index_dir / "issues.jsonl").read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        self.assertEqual([r["id"] for r in rows], ["MOC-3", "CHX-2", "CHX-1"])
        by_id = {r["id"]: r for r in rows}
        self.assertEqual(by_id["CHX-1"]["team"], "CHX")
        self.assertEqual(by_id["CHX-1"]["title"], "Legacy untouched")
        self.assertEqual(by_id["CHX-2"]["title"], "Updated title")
        self.assertEqual(by_id["CHX-2"]["statusType"], "completed")

    def test_search_filters_archive_visibility_open_states_and_outputs(self) -> None:
        seed = self.tmp_dir / "seed.json"
        seed.write_text(
            json.dumps(
                [
                    {
                        "id": "CHX-1",
                        "title": "Triage tunnel drop",
                        "status": "Triage",
                        "statusType": "triage",
                        "project": "Colab ComfyUI",
                        "milestone": "Followup",
                        "labels": ["Bug", "Network"],
                        "description": "ssh proxy disconnected",
                        "updatedAt": "2026-11-25T07:00:00Z",
                    },
                    {
                        "id": "CHX-2",
                        "title": "Backlog watchdog",
                        "status": "Backlog",
                        "statusType": "backlog",
                        "project": "Colab ComfyUI",
                        "milestone": "Followup",
                        "labels": ["Feature"],
                        "description": "idle timer 30m",
                        "updatedAt": "2026-11-25T06:00:00Z",
                    },
                    {
                        "id": "MOC-3",
                        "title": "Unstarted linear cli",
                        "status": "Todo",
                        "statusType": "unstarted",
                        "project": "mochan-skills",
                        "milestone": "Q4",
                        "labels": ["CLI"],
                        "description": "multi team index",
                        "updatedAt": "2026-11-25T05:00:00Z",
                    },
                    {
                        "id": "MOC-4",
                        "title": "Started x-read tier3",
                        "status": "In Progress",
                        "statusType": "started",
                        "project": "mochan-skills",
                        "milestone": "Q4",
                        "labels": ["CLI", "Auth"],
                        "description": "cookie isolation",
                        "updatedAt": "2026-11-25T04:00:00Z",
                    },
                    {
                        "id": "CHX-5",
                        "title": "Completed build dmg",
                        "status": "Done",
                        "statusType": "completed",
                        "project": "Colab ComfyUI",
                        "milestone": "v0.1",
                        "labels": ["Release"],
                        "description": "strip=false fix",
                        "updatedAt": "2026-11-25T03:00:00Z",
                    },
                    {
                        "id": "CHX-6",
                        "title": "Canceled experiment",
                        "status": "Canceled",
                        "statusType": "canceled",
                        "updatedAt": "2026-11-25T02:00:00Z",
                    },
                    {
                        "id": "CHX-7",
                        "title": "Duplicate report",
                        "status": "Duplicate",
                        "statusType": "duplicate",
                        "updatedAt": "2026-11-25T01:00:00Z",
                    },
                    {
                        "id": "CHX-8",
                        "title": "Archived open-looking issue",
                        "status": "In Progress",
                        "statusType": "started",
                        "project": "Colab ComfyUI",
                        "description": "ssh archived secret keyword",
                        "archivedAt": "2026-11-24T00:00:00Z",
                        "updatedAt": "2026-11-25T08:00:00Z",
                    },
                ]
            ),
            encoding="utf-8",
        )
        self.assertEqual(self.run_cli("upsert", "--rebuild", str(seed)).returncode, 0)

        # 1. --id hits archived issue by default
        r_id = self.run_cli("search", "--id", "chx-8,moc-3", "--json")
        self.assertEqual(r_id.returncode, 0)
        d_id = json.loads(r_id.stdout)
        self.assertEqual([i["id"] for i in d_id["issues"]], ["CHX-8", "MOC-3"])

        # 2. Normal keyword search excludes archived by default; --include-archived includes it
        r_kw = json.loads(self.run_cli("search", "ssh", "--json").stdout)
        self.assertEqual([i["id"] for i in r_kw["issues"]], ["CHX-1"])

        r_kw_arch = json.loads(self.run_cli("search", "ssh", "--include-archived", "--json").stdout)
        self.assertEqual([i["id"] for i in r_kw_arch["issues"]], ["CHX-8", "CHX-1"])

        # 3. Multi-word AND vs --any OR
        r_and = json.loads(self.run_cli("search", "tunnel", "proxy", "--json").stdout)
        self.assertEqual([i["id"] for i in r_and["issues"]], ["CHX-1"])

        r_and_miss = json.loads(self.run_cli("search", "tunnel", "cookie", "--json").stdout)
        self.assertEqual(r_and_miss["issues"], [])

        r_or = json.loads(self.run_cli("search", "tunnel", "cookie", "--any", "--json").stdout)
        self.assertEqual([i["id"] for i in r_or["issues"]], ["CHX-1", "MOC-4"])

        # 4. --team, --default-team / --team default, --project, --milestone, --label, --status-type
        r_team = json.loads(self.run_cli("search", "--team", "moc", "--json").stdout)
        self.assertEqual([i["id"] for i in r_team["issues"]], ["MOC-3", "MOC-4"])

        r_def_team = json.loads(self.run_cli("search", "--default-team", "--open", "--json").stdout)
        self.assertEqual([i["id"] for i in r_def_team["issues"]], ["CHX-1", "CHX-2"])

        r_def_alias = json.loads(self.run_cli("search", "--team", "default", "--open", "--json").stdout)
        self.assertEqual([i["id"] for i in r_def_alias["issues"]], ["CHX-1", "CHX-2"])

        no_team_cfg = self.tmp_dir / "no_team_cfg.json"
        no_team_cfg.write_text(json.dumps({"index_dir": str(self.index_dir)}), encoding="utf-8")
        r_no_def = self.run_cli(
            "search", "--default-team", "--config", str(no_team_cfg), use_default_cfg=False
        )
        self.assertEqual(r_no_def.returncode, 1)
        self.assertIn("default_team is not configured", r_no_def.stderr)

        r_proj = json.loads(self.run_cli("search", "--project", "comfyui", "--milestone", "followup", "--json").stdout)
        self.assertEqual([i["id"] for i in r_proj["issues"]], ["CHX-1", "CHX-2"])

        r_lbl = json.loads(self.run_cli("search", "--label", "auth", "--json").stdout)
        self.assertEqual([i["id"] for i in r_lbl["issues"]], ["MOC-4"])

        r_st = json.loads(self.run_cli("search", "--status-type", "completed,canceled", "--json").stdout)
        self.assertEqual([i["id"] for i in r_st["issues"]], ["CHX-5", "CHX-6"])

        # 5. --open includes triage|backlog|unstarted|started and excludes completed|canceled|duplicate + archived
        r_open = json.loads(self.run_cli("search", "--open", "--include-archived", "--json").stdout)
        self.assertEqual([i["id"] for i in r_open["issues"]], ["CHX-1", "CHX-2", "MOC-3", "MOC-4"])

        # 6. Text header + TSV + --desc + --limit
        r_tsv = self.run_cli("search", "--team", "MOC", "--desc", "--limit", "1")
        self.assertEqual(r_tsv.returncode, 0)
        lines = r_tsv.stdout.splitlines()
        self.assertTrue(lines[0].startswith("# index: FRESH ("))
        self.assertIn("matched=2/8, returned=1", lines[0])
        self.assertEqual(
            lines[1],
            "MOC-3\tMOC\tTodo\tmochan-skills\tUnstarted linear cli\tmulti team index",
        )

        # Negative --limit errors cleanly
        self.assertEqual(self.run_cli("search", "--limit", "-1").returncode, 2)

    def test_mark_archived_and_unarchive_updates_meta_counts(self) -> None:
        seed = self.tmp_dir / "seed.json"
        seed.write_text(
            json.dumps(
                [
                    {"id": "CHX-1", "title": "One", "statusType": "started", "updatedAt": "2026-11-25T02:00:00Z"},
                    {"id": "MOC-2", "title": "Two", "statusType": "triage", "updatedAt": "2026-11-25T01:00:00Z"},
                ]
            ),
            encoding="utf-8",
        )
        self.assertEqual(self.run_cli("upsert", "--rebuild", str(seed)).returncode, 0)

        r_arch = self.run_cli("mark-archived", "chx-1", "MISSING-99")
        self.assertEqual(r_arch.returncode, 0)
        self.assertIn("WARNING", r_arch.stderr)
        self.assertIn("MISSING-99", r_arch.stderr)

        st_after = json.loads(self.run_cli("status", "--json").stdout)
        self.assertEqual(st_after["total"], 2)
        self.assertEqual(st_after["archived"], 1)
        self.assertEqual(st_after["open"], 1)

        r_unarch = self.run_cli("mark-archived", "CHX-1", "--unarchive")
        self.assertEqual(r_unarch.returncode, 0)
        st_restored = json.loads(self.run_cli("status", "--json").stdout)
        self.assertEqual(st_restored["archived"], 0)
        self.assertEqual(st_restored["open"], 2)

    def test_symlink_resolves_skill_root_config_and_env_override(self) -> None:
        # Build an isolated skill tree in tmp_dir to verify Path(__file__).resolve().parent.parent
        fake_skill = self.tmp_dir / "skill_copy"
        fake_scripts = fake_skill / "scripts"
        fake_scripts.mkdir(parents=True)
        copied_script = fake_scripts / "linear-idx"
        shutil.copy2(SCRIPT_PATH, copied_script)
        copied_script.chmod(0o755)

        sym_index_dir = self.tmp_dir / "symlink_idx"
        (fake_skill / "config.local.json").write_text(
            json.dumps(
                {
                    "workspace": "sym-ws",
                    "default_team": "SYM",
                    "index_dir": str(sym_index_dir),
                    "stale_hours": 12,
                }
            ),
            encoding="utf-8",
        )

        bin_dir = self.tmp_dir / "bin"
        bin_dir.mkdir()
        symlink_exe = bin_dir / "linear-idx"
        symlink_exe.symlink_to(copied_script)

        res = self.run_cli("status", "--json", use_default_cfg=False, exe=symlink_exe)
        self.assertEqual(res.returncode, 0, res.stderr)
        info = json.loads(res.stdout)
        self.assertEqual(info["default_team"], "SYM")
        self.assertEqual(info["index_dir"], str(sym_index_dir))

        # Verify LINEAR_INDEX_DIR env override and subcommand --index-dir override
        env_idx = self.tmp_dir / "env_idx"
        res_env = self.run_cli(
            "status",
            "--json",
            use_default_cfg=False,
            exe=symlink_exe,
            extra_env={"LINEAR_INDEX_DIR": str(env_idx)},
        )
        self.assertEqual(json.loads(res_env.stdout)["index_dir"], str(env_idx))

        cli_idx = self.tmp_dir / "cli_idx"
        res_cli = self.run_cli(
            "status",
            "--json",
            "--index-dir",
            str(cli_idx),
            use_default_cfg=False,
            exe=symlink_exe,
            extra_env={"LINEAR_INDEX_DIR": str(env_idx)},
        )
        self.assertEqual(json.loads(res_cli.stdout)["index_dir"], str(cli_idx))

        # Verify zero-config defaults when config.local.json is absent
        (fake_skill / "config.local.json").unlink()
        res_defaults = self.run_cli("status", "--json", use_default_cfg=False, exe=symlink_exe)
        self.assertEqual(res_defaults.returncode, 0)
        defaults_info = json.loads(res_defaults.stdout)
        self.assertIsNone(defaults_info["default_team"])
        self.assertEqual(
            defaults_info["index_dir"],
            str(Path("~/.claude/linear-index/workspace").expanduser()),
        )

    def test_load_jsonl_rejects_symlink_and_corrupt_rows(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            idx_dir = Path(td)
            outside = idx_dir / "outside.jsonl"
            outside.write_text('{"id":"CHX-1","title":"ok"}\n', encoding="utf-8")
            sym = idx_dir / "issues.jsonl"
            sym.symlink_to(outside)

            env = {"LINEAR_INDEX_DIR": str(idx_dir)}
            res_sym = self.run_cli("search", extra_env=env, use_default_cfg=False)
            self.assertNotEqual(res_sym.returncode, 0)
            self.assertIn("symlink", res_sym.stderr.lower())

            sym.unlink()
            sym.write_text('["not","an","object"]\n', encoding="utf-8")
            res_bad = self.run_cli("search", extra_env=env, use_default_cfg=False)
            self.assertNotEqual(res_bad.returncode, 0)
            self.assertIn("expected json object", res_bad.stderr.lower())

            sym.write_text('{"title":"missing id"}\n', encoding="utf-8")
            res_noid = self.run_cli("search", extra_env=env, use_default_cfg=False)
            self.assertNotEqual(res_noid.returncode, 0)
            self.assertIn("missing issue 'id'", res_noid.stderr.lower())


class _MockLinearGraphQLServer:
    """Loopback ThreadingHTTPServer simulating Linear GraphQL for doc CLI tests."""

    def __init__(self, expected_api_key: str) -> None:
        self.expected_api_key = expected_api_key
        self.requests: list[dict[str, object]] = []
        self.issues: dict[str, dict[str, object]] = {
            "CHX-91": {
                "id": "11111111-2222-3333-4444-555555555555",
                "identifier": "CHX-91",
                "title": "Sample tracked issue",
            }
        }
        self.documents: dict[str, dict[str, object]] = {}
        self.attachments: list[dict[str, object]] = []
        self.force_http_status: int | None = None
        self.force_http_body: str | None = None
        self.force_redirect_location: str | None = None
        self.force_graphql_errors: list[dict[str, object]] | None = None
        self.force_link_attachment_error: str | None = None
        self.force_link_attachment_false: bool = False
        self.doc_list_page_size: int | None = None
        self._doc_seq = 0
        self._server: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None

    @property
    def url(self) -> str:
        assert self._server is not None
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}/graphql"

    def __enter__(self) -> "_MockLinearGraphQLServer":
        mock = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw_body = self.rfile.read(length).decode("utf-8")
                payload = json.loads(raw_body) if raw_body else {}
                auth = self.headers.get("Authorization", "")
                mock.requests.append(
                    {
                        "path": self.path,
                        "authorization": auth,
                        "query": payload.get("query", ""),
                        "variables": payload.get("variables", {}),
                    }
                )

                if mock.force_redirect_location is not None:
                    self.send_response(302)
                    self.send_header("Location", mock.force_redirect_location)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return

                if mock.force_http_status is not None:
                    body_bytes = (mock.force_http_body or "forced error").encode("utf-8")
                    self.send_response(mock.force_http_status)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body_bytes)))
                    self.end_headers()
                    self.wfile.write(body_bytes)
                    return

                if auth != mock.expected_api_key:
                    err_bytes = json.dumps({"error": f"Unauthorized for {auth}"}).encode("utf-8")
                    self.send_response(401)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(err_bytes)))
                    self.end_headers()
                    self.wfile.write(err_bytes)
                    return

                if mock.force_graphql_errors is not None:
                    resp = {"data": None, "errors": mock.force_graphql_errors}
                else:
                    resp = mock.handle_graphql(
                        str(payload.get("query") or ""),
                        dict(payload.get("variables") or {}),
                    )

                out = json.dumps(resp).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(out)))
                self.end_headers()
                self.wfile.write(out)

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
        if self._thread is not None:
            self._thread.join(timeout=5)

    def _find_doc(self, lookup_id: str) -> dict[str, object] | None:
        for doc in self.documents.values():
            if doc["slugId"] == lookup_id or doc["id"] == lookup_id:
                return doc
        return None

    def handle_graphql(self, query: str, variables: dict[str, object]) -> dict[str, object]:
        if "query IssueDocs" in query:
            issue_key = str(variables.get("id") or "")
            issue = self.issues.get(issue_key)
            if issue is None:
                return {"data": {"issue": None}}
            all_nodes = [
                {
                    "id": d["id"],
                    "slugId": d["slugId"],
                    "title": d["title"],
                    "url": d["url"],
                    "createdAt": d["createdAt"],
                    "updatedAt": d["updatedAt"],
                }
                for d in self.documents.values()
                if d["issueId"] == issue["id"]
            ]
            if self.doc_list_page_size is not None:
                after = variables.get("after")
                start = int(str(after).split(":", 1)[1]) if after else 0
                end = start + self.doc_list_page_size
                nodes = all_nodes[start:end]
                has_next = end < len(all_nodes)
                end_cursor = f"idx:{end}" if has_next else None
            else:
                nodes = all_nodes
                has_next = False
                end_cursor = None
            return {
                "data": {
                    "issue": {
                        "id": issue["id"],
                        "identifier": issue["identifier"],
                        "title": issue["title"],
                        "documents": {
                            "nodes": nodes,
                            "pageInfo": {"hasNextPage": has_next, "endCursor": end_cursor},
                        },
                    }
                }
            }

        if "query ResolveIssue" in query:
            issue_key = str(variables.get("id") or "")
            issue = self.issues.get(issue_key)
            if issue is None:
                return {"data": {"issue": None}}
            return {"data": {"issue": {"id": issue["id"], "identifier": issue["identifier"]}}}

        if "mutation CreateDoc" in query:
            inp = dict(variables.get("input") or {})
            self._doc_seq += 1
            slug = f"abc123def45{self._doc_seq}"
            doc_id = f"aaaaaaaa-bbbb-cccc-dddd-00000000000{self._doc_seq}"
            issue_ident = next(
                (i["identifier"] for i in self.issues.values() if i["id"] == inp.get("issueId")),
                "UNKNOWN",
            )
            doc = {
                "id": doc_id,
                "slugId": slug,
                "title": inp.get("title", ""),
                "content": inp.get("content", ""),
                "icon": inp.get("icon"),
                "url": f"https://linear.app/mochance/document/chx-91-plan-{slug}",
                "createdAt": "2026-12-11T00:00:00Z",
                "updatedAt": "2026-12-11T00:00:00Z",
                "issueId": inp.get("issueId"),
                "issue": {"identifier": issue_ident},
            }
            self.documents[doc_id] = doc
            return {
                "data": {
                    "documentCreate": {
                        "success": True,
                        "document": {
                            "id": doc["id"],
                            "slugId": doc["slugId"],
                            "title": doc["title"],
                            "url": doc["url"],
                            "createdAt": doc["createdAt"],
                            "updatedAt": doc["updatedAt"],
                        },
                    }
                }
            }

        if "mutation LinkDoc" in query:
            if mock_err := self.force_link_attachment_error:
                return {"data": None, "errors": [{"message": mock_err}]}
            if self.force_link_attachment_false:
                return {"data": {"attachmentLinkURL": {"success": False}}}
            self.attachments.append(
                {
                    "issueId": variables.get("issueId"),
                    "url": variables.get("url"),
                    "title": variables.get("title"),
                }
            )
            return {"data": {"attachmentLinkURL": {"success": True}}}

        if "query GetDoc" in query:
            lookup_id = str(variables.get("id") or "")
            doc = self._find_doc(lookup_id)
            if doc is None:
                return {"data": {"document": None}}
            return {
                "data": {
                    "document": {
                        "id": doc["id"],
                        "slugId": doc["slugId"],
                        "title": doc["title"],
                        "content": doc["content"],
                        "url": doc["url"],
                        "createdAt": doc["createdAt"],
                        "updatedAt": doc["updatedAt"],
                        "issue": doc["issue"],
                    }
                }
            }

        if "mutation UpdateDoc" in query:
            lookup_id = str(variables.get("id") or "")
            inp = dict(variables.get("input") or {})
            doc = self._find_doc(lookup_id)
            if doc is None:
                return {"data": {"documentUpdate": {"success": False, "document": None}}}
            if "title" in inp:
                doc["title"] = inp["title"]
            if "content" in inp:
                doc["content"] = inp["content"]
            doc["updatedAt"] = "2026-12-11T01:00:00Z"
            return {
                "data": {
                    "documentUpdate": {
                        "success": True,
                        "document": {
                            "id": doc["id"],
                            "slugId": doc["slugId"],
                            "title": doc["title"],
                            "url": doc["url"],
                            "updatedAt": doc["updatedAt"],
                        },
                    }
                }
            }

        return {"data": None, "errors": [{"message": f"Unexpected query: {query}"}]}


class LinearIdxDocCliTest(unittest.TestCase):
    TEST_API_KEY = "lin_api_SECRET_TEST_TOKEN_999"

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp_dir = Path(self._tmp.name)
        self.index_dir = self.tmp_dir / "idx"
        self.key_path = self.tmp_dir / "linear_api_key"
        self.key_path.write_text(f"{self.TEST_API_KEY}\n", encoding="utf-8")
        self.cfg_path = self.tmp_dir / "config.json"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def write_cfg(
        self,
        *,
        graphql_url: str | None = None,
        api_key_path: Path | None = None,
    ) -> Path:
        cfg: dict[str, object] = {
            "workspace": "mochance",
            "default_team": "CHX",
            "index_dir": str(self.index_dir),
            "stale_hours": 24,
        }
        if api_key_path is not None:
            cfg["api_key_path"] = str(api_key_path)
        if graphql_url is not None:
            cfg["graphql_url"] = graphql_url
        self.cfg_path.write_text(json.dumps(cfg), encoding="utf-8")
        return self.cfg_path

    def run_cli(
        self,
        *args: str,
        input_text: str | None = None,
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        cmd = [sys.executable, str(SCRIPT_PATH), "--config", str(self.cfg_path), *args]
        env = dict(os.environ)
        env.pop("LINEAR_INDEX_DIR", None)
        env.pop("LINEAR_GRAPHQL_URL", None)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            cmd,
            input=input_text,
            text=True,
            capture_output=True,
            cwd=str(self.tmp_dir),
            env=env,
            check=False,
        )

    def test_doc_create_resolves_issue_uuid_and_links_attachment(self) -> None:
        with _MockLinearGraphQLServer(self.TEST_API_KEY) as srv:
            self.write_cfg(graphql_url=srv.url, api_key_path=self.key_path)
            body_file = self.tmp_dir / "plan.md"
            body_file.write_text("# CHX-91 Plan\n\nFull markdown body.\n", encoding="utf-8")

            res = self.run_cli(
                "doc",
                "create",
                "--issue",
                "CHX-91",
                "--title",
                "[CHX-91] 实现方案 r1",
                "--body-file",
                str(body_file),
                "--icon",
                "Document",
                "--link-attachment",
                "--json",
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            payload = json.loads(res.stdout)
            self.assertTrue(payload["ok"])
            self.assertEqual(payload["issue"], "CHX-91")
            self.assertTrue(payload["linkedAttachment"])
            slug = payload["document"]["slugId"]
            self.assertEqual(payload["document"]["title"], "[CHX-91] 实现方案 r1")

            # Verify exact GraphQL sequence: ResolveIssue -> CreateDoc -> LinkDoc
            self.assertEqual(len(srv.requests), 3)
            for req in srv.requests:
                self.assertEqual(req["authorization"], self.TEST_API_KEY)
            self.assertIn("ResolveIssue", str(srv.requests[0]["query"]))
            self.assertEqual(srv.requests[0]["variables"], {"id": "CHX-91"})
            self.assertIn("CreateDoc", str(srv.requests[1]["query"]))
            create_input = srv.requests[1]["variables"]["input"]  # type: ignore[index]
            self.assertEqual(create_input["issueId"], "11111111-2222-3333-4444-555555555555")
            self.assertEqual(create_input["icon"], "Document")
            self.assertIn("LinkDoc", str(srv.requests[2]["query"]))

            self.assertEqual(len(srv.attachments), 1)
            self.assertEqual(srv.attachments[0]["issueId"], "11111111-2222-3333-4444-555555555555")
            self.assertEqual(srv.attachments[0]["title"], f"[Doc:{slug}] [CHX-91] 实现方案 r1")
            self.assertEqual(srv.attachments[0]["url"], payload["document"]["url"])

            # Verify --stdin and default TSV output
            res_tsv = self.run_cli(
                "doc",
                "create",
                "--issue",
                "CHX-91",
                "--title",
                "[CHX-91] 审查报告 R1",
                "--stdin",
                input_text="## Review R1\nAll checks green.",
            )
            self.assertEqual(res_tsv.returncode, 0, res_tsv.stderr)
            cols = res_tsv.stdout.strip().split("\t")
            self.assertEqual(len(cols), 3)
            self.assertEqual(cols[2], "[CHX-91] 审查报告 R1")

    def test_doc_list_tsv_and_json(self) -> None:
        with _MockLinearGraphQLServer(self.TEST_API_KEY) as srv:
            self.write_cfg(graphql_url=srv.url, api_key_path=self.key_path)
            r_create = self.run_cli(
                "doc",
                "create",
                "--issue",
                "CHX-91",
                "--title",
                "[CHX-91] Plan r1",
                "--stdin",
                input_text="Body 1",
            )
            self.assertEqual(r_create.returncode, 0, r_create.stderr)

            r_tsv = self.run_cli("doc", "list", "CHX-91")
            self.assertEqual(r_tsv.returncode, 0, r_tsv.stderr)
            lines = r_tsv.stdout.splitlines()
            self.assertEqual(lines[0], "# issue: CHX-91 documents=1")
            cols = lines[1].split("\t")
            self.assertEqual(len(cols), 4)
            self.assertEqual(cols[0], "abc123def451")
            self.assertEqual(cols[2], "[CHX-91] Plan r1")
            self.assertTrue(cols[3].startswith("https://linear.app/mochance/document/"))

            r_json = self.run_cli("doc", "list", "CHX-91", "--json")
            self.assertEqual(r_json.returncode, 0, r_json.stderr)
            data = json.loads(r_json.stdout)
            self.assertTrue(data["ok"])
            self.assertEqual(data["issue"], "CHX-91")
            self.assertEqual(len(data["documents"]), 1)
            self.assertEqual(data["documents"][0]["slugId"], "abc123def451")

            # Unknown issue returns exit code 1
            r_missing = self.run_cli("doc", "list", "CHX-9999")
            self.assertEqual(r_missing.returncode, 1)
            self.assertIn("Issue not found", r_missing.stderr)

    def test_doc_get_by_slug_and_full_url_and_atomic_out_Over_25k_chars(self) -> None:
        with _MockLinearGraphQLServer(self.TEST_API_KEY) as srv:
            self.write_cfg(api_key_path=self.key_path)
            # 30,000-char Markdown body exceeding orca linear's 20,000-char truncation cap
            prefix = "# Long Implementation Plan\n\n"
            suffix = "\n<!-- END-SENTINEL-30K -->\n"
            filler_unit = "0123456789abcdef中文段落\n"
            repeat_count = (30000 - len(prefix) - len(suffix)) // len(filler_unit) + 1
            long_md = prefix + (filler_unit * repeat_count)
            long_md = long_md[: 30000 - len(suffix)] + suffix
            self.assertEqual(len(long_md), 30000)

            srv.documents["doc-uuid-30k"] = {
                "id": "doc-uuid-30k",
                "slugId": "abc123def456",
                "title": "[CHX-91] 30k Plan",
                "content": long_md,
                "url": "https://linear.app/mochance/document/chx-91-plan-abc123def456",
                "createdAt": "2026-12-11T00:00:00Z",
                "updatedAt": "2026-12-11T00:00:00Z",
                "issueId": "11111111-2222-3333-4444-555555555555",
                "issue": {"identifier": "CHX-91"},
            }

            # Verify LINEAR_GRAPHQL_URL env override works
            env = {"LINEAR_GRAPHQL_URL": srv.url}

            # 1. Fetch by slugId
            r_slug = self.run_cli("doc", "get", "abc123def456", extra_env=env)
            self.assertEqual(r_slug.returncode, 0, r_slug.stderr)
            self.assertEqual(r_slug.stdout, long_md)
            self.assertEqual(len(r_slug.stdout), 30000)

            # 2. Fetch by full Linear document URL (with query/hash)
            full_url = "https://linear.app/mochance/document/chx-91-plan-abc123def456?view=full#top"
            r_url = self.run_cli("doc", "get", full_url, "--json", extra_env=env)
            self.assertEqual(r_url.returncode, 0, r_url.stderr)
            parsed = json.loads(r_url.stdout)
            self.assertTrue(parsed["ok"])
            self.assertEqual(parsed["document"]["content"], long_md)
            self.assertEqual(parsed["document"]["slugId"], "abc123def456")

            # 3. Atomic write via --out (text + --json)
            out_file = self.tmp_dir / "exported" / "plan-30k.md"
            r_out = self.run_cli("doc", "get", full_url, "--out", str(out_file), extra_env=env)
            self.assertEqual(r_out.returncode, 0, r_out.stderr)
            self.assertEqual(out_file.read_text(encoding="utf-8"), long_md)
            expected_bytes = len(long_md.encode("utf-8"))
            self.assertEqual(r_out.stdout.strip(), f"abc123def456\t{out_file}\t{expected_bytes}B")

            out_file_json = self.tmp_dir / "exported" / "plan-30k-json.md"
            r_out_json = self.run_cli(
                "doc", "get", "abc123def456", "--out", str(out_file_json), "--json", extra_env=env
            )
            self.assertEqual(r_out_json.returncode, 0, r_out_json.stderr)
            out_meta = json.loads(r_out_json.stdout)
            self.assertEqual(out_meta["outPath"], str(out_file_json))
            self.assertEqual(out_meta["bytes"], expected_bytes)
            self.assertEqual(out_file_json.read_text(encoding="utf-8"), long_md)

            # 4. Refuse writing to a symlink target
            real_target = self.tmp_dir / "real_target.md"
            real_target.write_text("KEEP-ME", encoding="utf-8")
            sym_out = self.tmp_dir / "symlink_out.md"
            sym_out.symlink_to(real_target)
            r_sym = self.run_cli("doc", "get", "abc123def456", "--out", str(sym_out), extra_env=env)
            self.assertEqual(r_sym.returncode, 1)
            self.assertIn("symlink", r_sym.stderr.lower())
            self.assertEqual(real_target.read_text(encoding="utf-8"), "KEEP-ME")

    def test_doc_update_content_and_title(self) -> None:
        with _MockLinearGraphQLServer(self.TEST_API_KEY) as srv:
            self.write_cfg(graphql_url=srv.url, api_key_path=self.key_path)
            r_create = self.run_cli(
                "doc",
                "create",
                "--issue",
                "CHX-91",
                "--title",
                "Initial Title",
                "--stdin",
                "--json",
                input_text="Initial Body",
            )
            self.assertEqual(r_create.returncode, 0, r_create.stderr)
            doc_url = json.loads(r_create.stdout)["document"]["url"]

            # Missing both --title and body -> exit 2
            r_no_args = self.run_cli("doc", "update", doc_url)
            self.assertEqual(r_no_args.returncode, 2)

            # Update both title and body via --body-file
            new_body = self.tmp_dir / "updated.md"
            new_body.write_text("# Updated Body\nRevised details.\n", encoding="utf-8")
            r_upd = self.run_cli(
                "doc",
                "update",
                doc_url,
                "--title",
                "Updated Title",
                "--body-file",
                str(new_body),
                "--json",
            )
            self.assertEqual(r_upd.returncode, 0, r_upd.stderr)
            upd = json.loads(r_upd.stdout)
            self.assertTrue(upd["ok"])
            self.assertEqual(upd["document"]["title"], "Updated Title")

            # Verify updated content persisted
            r_get = self.run_cli("doc", "get", doc_url)
            self.assertEqual(r_get.returncode, 0, r_get.stderr)
            self.assertEqual(r_get.stdout, "# Updated Body\nRevised details.\n")

    def test_doc_errors_never_leak_api_key(self) -> None:
        with _MockLinearGraphQLServer(self.TEST_API_KEY) as srv:
            # 1. Missing api_key_path in config
            self.write_cfg(graphql_url=srv.url, api_key_path=None)
            r_no_cfg_key = self.run_cli("doc", "list", "CHX-91")
            self.assertEqual(r_no_cfg_key.returncode, 1)
            self.assertIn("api_key_path", r_no_cfg_key.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_no_cfg_key.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_no_cfg_key.stdout)

            # 2. Non-existent api_key_path file
            self.write_cfg(graphql_url=srv.url, api_key_path=self.tmp_dir / "does_not_exist.key")
            r_missing_file = self.run_cli("doc", "list", "CHX-91")
            self.assertEqual(r_missing_file.returncode, 1)
            self.assertIn("api_key_path", r_missing_file.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_missing_file.stderr)

            # 3. HTTP 401 (mock echoes Authorization header in body — CLI must not leak it)
            self.write_cfg(graphql_url=srv.url, api_key_path=self.key_path)
            srv.force_http_status = 401
            srv.force_http_body = f'{{"error":"invalid token {self.TEST_API_KEY}"}}'
            r_401 = self.run_cli("doc", "list", "CHX-91")
            self.assertEqual(r_401.returncode, 1)
            self.assertIn("401", r_401.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_401.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_401.stdout)
            self.assertNotIn("Authorization", r_401.stderr)

            # 4. HTTP 500
            srv.force_http_status = 500
            srv.force_http_body = f"Internal Server Error with {self.TEST_API_KEY}"
            r_500 = self.run_cli("doc", "list", "CHX-91")
            self.assertEqual(r_500.returncode, 1)
            self.assertIn("500", r_500.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_500.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_500.stdout)

            # 5. GraphQL errors array (even if server echoes token in message)
            srv.force_http_status = None
            srv.force_http_body = None
            srv.force_graphql_errors = [
                {"message": f"Permission denied for credential {self.TEST_API_KEY}"}
            ]
            r_gql = self.run_cli("doc", "list", "CHX-91")
            self.assertEqual(r_gql.returncode, 1)
            self.assertIn("Linear GraphQL error", r_gql.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_gql.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_gql.stdout)

    def test_doc_get_out_allows_symlink_parent_dir_but_rejects_symlink_target(self) -> None:
        with _MockLinearGraphQLServer(self.TEST_API_KEY) as srv:
            self.write_cfg(graphql_url=srv.url, api_key_path=self.key_path)
            srv.documents["doc-uuid-sym"] = {
                "id": "doc-uuid-sym",
                "slugId": "symparent123",
                "title": "[CHX-94] Symlink Parent Test",
                "content": "# Hello via symlinked parent dir\n",
                "url": "https://linear.app/mochance/document/chx-94-symparent123",
                "createdAt": "2026-12-11T00:00:00Z",
                "updatedAt": "2026-12-11T00:00:00Z",
                "issueId": "11111111-2222-3333-4444-555555555555",
                "issue": {"identifier": "CHX-91"},
            }

            real_dir = self.tmp_dir / "private_tmp_real"
            real_dir.mkdir()
            sym_dir = self.tmp_dir / "tmp_symlink"
            sym_dir.symlink_to(real_dir)

            # Writing into a symlinked parent dir (like macOS /tmp -> /private/tmp) succeeds atomically
            out_via_sym = sym_dir / "doc.md"
            r_ok = self.run_cli("doc", "get", "symparent123", "--out", str(out_via_sym))
            self.assertEqual(r_ok.returncode, 0, r_ok.stderr)
            self.assertEqual(
                (real_dir / "doc.md").read_text(encoding="utf-8"),
                "# Hello via symlinked parent dir\n",
            )

            # When real_dir/doc.md itself is a symlink, both sym_dir/doc.md and real_dir/doc.md must be rejected
            protected = self.tmp_dir / "protected.md"
            protected.write_text("DO-NOT-OVERWRITE", encoding="utf-8")
            (real_dir / "doc.md").unlink()
            (real_dir / "doc.md").symlink_to(protected)

            for candidate in (sym_dir / "doc.md", real_dir / "doc.md"):
                r_rej = self.run_cli("doc", "get", "symparent123", "--out", str(candidate))
                self.assertEqual(r_rej.returncode, 1)
                self.assertIn("symlink", r_rej.stderr.lower())
                self.assertEqual(protected.read_text(encoding="utf-8"), "DO-NOT-OVERWRITE")

    def test_doc_blocks_non_loopback_plaintext_http_and_302_redirects(self) -> None:
        # 1. Non-loopback plaintext http:// is rejected before sending any request
        self.write_cfg(graphql_url="http://evil.example/graphql", api_key_path=self.key_path)
        r_http = self.run_cli("doc", "list", "CHX-91")
        self.assertEqual(r_http.returncode, 1)
        self.assertIn("http://", r_http.stderr.lower())
        self.assertNotIn(self.TEST_API_KEY, r_http.stderr)
        self.assertNotIn(self.TEST_API_KEY, r_http.stdout)

        # 2. 302 redirect from loopback mock is blocked; redirect target receives 0 requests
        with (
            _MockLinearGraphQLServer(self.TEST_API_KEY) as srv,
            _MockLinearGraphQLServer(self.TEST_API_KEY) as capture_srv,
        ):
            self.write_cfg(graphql_url=srv.url, api_key_path=self.key_path)
            srv.force_redirect_location = capture_srv.url + "/capture"
            r_redir = self.run_cli("doc", "list", "CHX-91")
            self.assertEqual(r_redir.returncode, 1)
            self.assertIn("302", r_redir.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_redir.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_redir.stdout)
            self.assertEqual(len(srv.requests), 1)
            self.assertEqual(len(capture_srv.requests), 0)

    def test_doc_create_link_attachment_partial_failure_preserves_doc_id_and_url(self) -> None:
        with _MockLinearGraphQLServer(self.TEST_API_KEY) as srv:
            self.write_cfg(graphql_url=srv.url, api_key_path=self.key_path)

            # Case A: attachmentLinkURL returns success=false
            srv.force_link_attachment_false = True
            r_false = self.run_cli(
                "doc",
                "create",
                "--issue",
                "CHX-91",
                "--title",
                "[CHX-91] Partial Failure Plan A",
                "--stdin",
                "--link-attachment",
                input_text="Plan A content",
            )
            self.assertEqual(r_false.returncode, 1)
            self.assertIn("Document created", r_false.stderr)
            self.assertIn("abc123def451", r_false.stderr)
            self.assertIn("https://linear.app/mochance/document/chx-91-plan-abc123def451", r_false.stderr)
            self.assertIn("do not re-run 'doc create'", r_false.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_false.stderr)

            # Case B: attachmentLinkURL returns GraphQL error containing secret echo
            srv.force_link_attachment_false = False
            srv.force_link_attachment_error = f"Attachment denied for {self.TEST_API_KEY}"
            r_err = self.run_cli(
                "doc",
                "create",
                "--issue",
                "CHX-91",
                "--title",
                "[CHX-91] Partial Failure Plan B",
                "--stdin",
                "--link-attachment",
                input_text="Plan B content",
            )
            self.assertEqual(r_err.returncode, 1)
            self.assertIn("Document created", r_err.stderr)
            self.assertIn("abc123def452", r_err.stderr)
            self.assertIn("https://linear.app/mochance/document/chx-91-plan-abc123def452", r_err.stderr)
            self.assertNotIn(self.TEST_API_KEY, r_err.stderr)

    def test_doc_api_key_lazy_expanduser_and_first_nonempty_line(self) -> None:
        # 1. Invalid ~nonexistent_user_xyz path does NOT break local commands like `status`,
        #    and `doc list` returns clean CliError (no traceback).
        cfg = {
            "workspace": "mochance",
            "default_team": "CHX",
            "index_dir": str(self.index_dir),
            "stale_hours": 24,
            "api_key_path": "~nonexistent_user_xyz/key",
        }
        self.cfg_path.write_text(json.dumps(cfg), encoding="utf-8")

        r_status = self.run_cli("status", "--json")
        self.assertEqual(r_status.returncode, 0, r_status.stderr)
        self.assertNotIn("Traceback", r_status.stderr)

        r_doc = self.run_cli("doc", "list", "CHX-91")
        self.assertEqual(r_doc.returncode, 1)
        self.assertIn("ERROR:", r_doc.stderr)
        self.assertNotIn("Traceback", r_doc.stderr)

        # 2. Leading blank lines before the API key are skipped cleanly
        with _MockLinearGraphQLServer(self.TEST_API_KEY) as srv:
            blank_lead_key = self.tmp_dir / "blank_lead.key"
            blank_lead_key.write_text(f"\n   \n  {self.TEST_API_KEY}  \nignored\n", encoding="utf-8")
            self.write_cfg(graphql_url=srv.url, api_key_path=blank_lead_key)

            r_list = self.run_cli("doc", "list", "CHX-91", "--json")
            self.assertEqual(r_list.returncode, 0, r_list.stderr)
            self.assertTrue(json.loads(r_list.stdout)["ok"])

    def test_doc_loopback_http_bypasses_http_proxy_env(self) -> None:
        with (
            _MockLinearGraphQLServer(self.TEST_API_KEY) as gql_srv,
            _MockLinearGraphQLServer(self.TEST_API_KEY) as proxy_srv,
        ):
            self.write_cfg(graphql_url=gql_srv.url, api_key_path=self.key_path)
            proxy_url = proxy_srv.url.rsplit("/graphql", 1)[0]
            r_list = self.run_cli(
                "doc",
                "list",
                "CHX-91",
                "--json",
                extra_env={"HTTP_PROXY": proxy_url, "http_proxy": proxy_url},
            )
            self.assertEqual(r_list.returncode, 0, r_list.stderr)
            self.assertTrue(json.loads(r_list.stdout)["ok"])
            self.assertEqual(len(gql_srv.requests), 1)
            self.assertEqual(len(proxy_srv.requests), 0)

    def test_doc_list_pagination_and_crlf_no_trailing_newline_fidelity(self) -> None:
        with _MockLinearGraphQLServer(self.TEST_API_KEY) as srv:
            self.write_cfg(graphql_url=srv.url, api_key_path=self.key_path)

            # Create 3 docs, paginate with page_size=2 (2 pages: hasNextPage True -> False)
            for idx in range(1, 4):
                r_c = self.run_cli(
                    "doc",
                    "create",
                    "--issue",
                    "CHX-91",
                    "--title",
                    f"Doc {idx}",
                    "--stdin",
                    input_text=f"Body {idx}",
                )
                self.assertEqual(r_c.returncode, 0, r_c.stderr)

            srv.doc_list_page_size = 2
            r_list = self.run_cli("doc", "list", "CHX-91", "--json")
            self.assertEqual(r_list.returncode, 0, r_list.stderr)
            docs = json.loads(r_list.stdout)["documents"]
            self.assertEqual([d["title"] for d in docs], ["Doc 1", "Doc 2", "Doc 3"])

            # Verify exact CRLF and no-trailing-newline preservation via --body-file and --stdin
            exact_bytes = b"Line 1\r\nLine 2 \xe4\xb8\xad\xe6\x96\x87\r\nNoTrailingNL"
            body_file = self.tmp_dir / "crlf.md"
            body_file.write_bytes(exact_bytes)

            r_file_create = self.run_cli(
                "doc",
                "create",
                "--issue",
                "CHX-91",
                "--title",
                "CRLF File",
                "--body-file",
                str(body_file),
                "--json",
            )
            self.assertEqual(r_file_create.returncode, 0, r_file_create.stderr)
            slug_file = json.loads(r_file_create.stdout)["document"]["slugId"]

            env = dict(os.environ)
            env.pop("LINEAR_INDEX_DIR", None)
            env.pop("LINEAR_GRAPHQL_URL", None)

            r_get_file = subprocess.run(
                [sys.executable, str(SCRIPT_PATH), "--config", str(self.cfg_path), "doc", "get", slug_file],
                capture_output=True,
                cwd=str(self.tmp_dir),
                env=env,
                check=False,
            )
            self.assertEqual(r_get_file.returncode, 0, r_get_file.stderr.decode("utf-8", "replace"))
            self.assertEqual(r_get_file.stdout, exact_bytes)

            # Same check via --stdin with raw bytes
            r_stdin_create = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_PATH),
                    "--config",
                    str(self.cfg_path),
                    "doc",
                    "create",
                    "--issue",
                    "CHX-91",
                    "--title",
                    "CRLF Stdin",
                    "--stdin",
                    "--json",
                ],
                input=exact_bytes,
                capture_output=True,
                cwd=str(self.tmp_dir),
                env=env,
                check=False,
            )
            self.assertEqual(r_stdin_create.returncode, 0, r_stdin_create.stderr.decode("utf-8", "replace"))
            slug_stdin = json.loads(r_stdin_create.stdout.decode("utf-8"))["document"]["slugId"]

            r_get_stdin = subprocess.run(
                [sys.executable, str(SCRIPT_PATH), "--config", str(self.cfg_path), "doc", "get", slug_stdin],
                capture_output=True,
                cwd=str(self.tmp_dir),
                env=env,
                check=False,
            )
            self.assertEqual(r_get_stdin.returncode, 0, r_get_stdin.stderr.decode("utf-8", "replace"))
            self.assertEqual(r_get_stdin.stdout, exact_bytes)

    def test_doc_create_utf8_stdout_under_ascii_encoding(self) -> None:
        with _MockLinearGraphQLServer(self.TEST_API_KEY) as srv:
            self.write_cfg(graphql_url=srv.url, api_key_path=self.key_path)
            body_file = self.tmp_dir / "cn_plan.md"
            body_file.write_text("# 中文实现方案\n内容正文。\n", encoding="utf-8")

            env = dict(os.environ)
            env.pop("LINEAR_INDEX_DIR", None)
            env.pop("LINEAR_GRAPHQL_URL", None)
            env["PYTHONIOENCODING"] = "ascii"

            r_create = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT_PATH),
                    "--config",
                    str(self.cfg_path),
                    "doc",
                    "create",
                    "--issue",
                    "CHX-91",
                    "--title",
                    "[CHX-91] 中文方案标题",
                    "--body-file",
                    str(body_file),
                    "--json",
                ],
                capture_output=True,
                cwd=str(self.tmp_dir),
                env=env,
                check=False,
            )
            self.assertEqual(r_create.returncode, 0, r_create.stderr.decode("utf-8", "replace"))
            payload = json.loads(r_create.stdout.decode("utf-8"))
            self.assertTrue(payload["ok"])
            self.assertEqual(payload["document"]["title"], "[CHX-91] 中文方案标题")
            self.assertTrue(payload["document"]["slugId"])
            self.assertTrue(payload["document"]["url"])


if __name__ == "__main__":
    unittest.main()
