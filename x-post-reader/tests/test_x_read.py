"""Unit tests for x-post-reader routing, safety guards, concurrency, and formatting."""

from __future__ import annotations

import importlib.machinery
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SKILL_DIR = Path(__file__).resolve().parent.parent
SCRIPTS_DIR = SKILL_DIR / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import tiers
import formatter


def _load_x_read_module():
    path = str(SCRIPTS_DIR / "x-read")
    loader = importlib.machinery.SourceFileLoader("x_read_cli", path)
    spec = importlib.util.spec_from_loader("x_read_cli", loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


x_read_cli = _load_x_read_module()


def _sample_post(
    pid: str = "100",
    *,
    author_id: str = "1",
    handle: str = "alice",
    text: str = "hello",
    replies: int = 0,
    replying_to: str | None = None,
    replying_to_status: str | None = None,
    article: tiers.ArticleData | None = None,
    is_retweet: bool = False,
) -> tiers.PostItem:
    return tiers.PostItem(
        id=pid,
        url=f"https://x.com/{handle}/status/{pid}",
        author_id=author_id,
        author_handle=handle,
        author_name=handle.title(),
        created_at="2026-11-24T10:00:00Z",
        text=text,
        is_note_tweet=len(text) > 280,
        article=article,
        replying_to=replying_to,
        replying_to_status=replying_to_status,
        stats={"replies": replies, "retweets": 1, "likes": 2},
        is_retweet=is_retweet,
    )


def _base_cfg(tmpdir: str, **overrides) -> dict:
    cfg = {
        "proxy": None,
        "cache_dir": str(Path(tmpdir) / "cache"),
        "output_spill_dir": str(Path(tmpdir) / "out"),
        "state_dir": str(Path(tmpdir) / "state"),
        "cache_ttl_seconds": 3600,
        "inline_max_chars": 16000,
        "tier1": {"api_base": "https://api.fxtwitter.com", "max_upstream_walk": 20, "timeout_seconds": 10},
        "tier2": {"enabled": True, "jina_base": "https://r.jina.ai", "jina_timeout_seconds": 30, "jina_api_key": ""},
        "tier3": {
            "enabled": True,
            "twitter_bin": str(Path(tmpdir) / "twitter"),
            "cookie_source": "config_file",
            "auth_token": "",
            "ct0": "",
            "browser_name": "",
            "max_thread_tweets": 50,
            "min_interval_seconds": 0,
            "circuit_breaker_cooldown_seconds": 900,
            "timeout_seconds": 50,
        },
    }
    for k, v in overrides.items():
        if isinstance(v, dict) and isinstance(cfg.get(k), dict):
            cfg[k].update(v)
        else:
            cfg[k] = v
    return cfg


def _make_fake_twitter(tmpdir: str) -> Path:
    bin_path = Path(tmpdir) / "twitter"
    bin_path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    os.chmod(bin_path, 0o755)
    return bin_path


class TestUrlParsingAndHttp(unittest.TestCase):
    def test_status_variants_including_statuses_and_ascii_only(self) -> None:
        for raw, eid, euser in [
            ("https://x.com/karpathy/status/1890001?s=20", "1890001", "karpathy"),
            ("https://twitter.com/jack/statuses/20/photo/1", "20", "jack"),
            ("https://fxtwitter.com/i/web/status/999", "999", "i"),
            ("1234567890", "1234567890", "i"),
        ]:
            spec = tiers.parse_x_target(raw)
            self.assertEqual(spec.tweet_id, eid)
            self.assertEqual(spec.user_hint, euser)
            self.assertFalse(spec.is_article_url)

        with self.assertRaises(ValueError):
            tiers.parse_x_target("١٢٣٤٥")  # non-ASCII Unicode digits rejected

    def test_article_variants(self) -> None:
        for raw, eid, euser in [
            ("https://x.com/alice/article/555666", "555666", "alice"),
            ("https://x.com/i/articles/777888?t=1", "777888", "i"),
        ]:
            spec = tiers.parse_x_target(raw)
            self.assertEqual(spec.tweet_id, eid)
            self.assertEqual(spec.user_hint, euser)
            self.assertTrue(spec.is_article_url)

    def test_rejects_non_x_url(self) -> None:
        with self.assertRaises(ValueError):
            tiers.parse_x_target("https://example.com/user/status/123")

    def test_http_get_converts_timeout_and_fxembed_v2_status_key(self) -> None:
        with patch.object(tiers.urllib.request, "build_opener") as mock_opener:
            mock_opener.return_value.open.side_effect = TimeoutError("read timed out")
            with self.assertRaises(tiers.TierError) as ctx:
                tiers._http_get_text("https://api.fxtwitter.com/jack/status/20")
            self.assertEqual(ctx.exception.code, "network_error")

        v2_body = json.dumps({"code": 200, "status": {"id": "20", "text": "hello v2", "author": {"screen_name": "jack"}}})
        with patch.object(tiers, "_http_get_text", return_value=(200, v2_body)):
            post = tiers.fetch_tier1_fxembed(tiers.parse_x_target("https://x.com/jack/status/20"), _base_cfg("/tmp"))
            self.assertEqual(post.text, "hello v2")

    def test_curl_socks_proxy_hardening_and_secret_redaction(self) -> None:
        fake_proc = subprocess.CompletedProcess(["curl"], 0, stdout='{"ok":true}\n200', stderr="")
        with patch.dict(os.environ, {"PATH": "/opt/homebrew/bin:/usr/bin"}, clear=False), \
             patch.object(tiers.shutil, "which", return_value="/opt/homebrew/bin/curl") as mock_which, \
             patch.object(tiers.subprocess, "run", return_value=fake_proc) as mock_run:
            status, body = tiers._http_get_text(
                "https://api.fxtwitter.com/jack/status/20",
                headers={"Accept": "application/json", "Authorization": "Bearer JINA_SECRET_TOKEN"},
                timeout=10,
                proxy="socks5h://alice:PROXY_PASS@127.0.0.1:7897",
            )
            self.assertEqual(status, 200)
            self.assertEqual(body, '{"ok":true}')
            mock_which.assert_called_once_with("curl", path="/opt/homebrew/bin:/usr/bin")
            cmd = mock_run.call_args.args[0]
            cfg_input = mock_run.call_args.kwargs["input"]
            self.assertEqual(cmd[:3], ["/opt/homebrew/bin/curl", "-q", "-g"])
            self.assertIn("--proto", cmd)
            self.assertIn("=http,https", cmd)
            self.assertEqual(cmd[-2:], ["-K", "-"])
            # Secrets must stay out of argv (sent only via -K - stdin)
            self.assertNotIn("JINA_SECRET_TOKEN", " ".join(cmd))
            self.assertNotIn("PROXY_PASS", " ".join(cmd))
            self.assertIn('proxy = "socks5h://alice:PROXY_PASS@127.0.0.1:7897"', cfg_input)
            self.assertIn('header = "Authorization: Bearer JINA_SECRET_TOKEN"', cfg_input)

        # TimeoutExpired must never leak secrets from cmd or stdin into TierError
        with patch.object(tiers.shutil, "which", return_value="/usr/bin/curl"), \
             patch.object(
                 tiers.subprocess,
                 "run",
                 side_effect=subprocess.TimeoutExpired(["curl", "JINA_SECRET_TOKEN", "PROXY_PASS"], 10),
             ):
            with self.assertRaises(tiers.TierError) as ctx_to:
                tiers._http_get_text(
                    "https://r.jina.ai/https://x.com/a/status/1",
                    headers={"Authorization": "Bearer JINA_SECRET_TOKEN"},
                    timeout=10,
                    proxy="socks5h://alice:PROXY_PASS@127.0.0.1:7897",
                )
            self.assertEqual(ctx_to.exception.code, "network_error")
            self.assertNotIn("JINA_SECRET_TOKEN", str(ctx_to.exception))
            self.assertNotIn("PROXY_PASS", str(ctx_to.exception))

        # Relative/empty PATH entries must never resolve ./curl from CWD
        with tempfile.TemporaryDirectory() as tmpdir:
            cwd_curl = Path(tmpdir) / "curl"
            cwd_curl.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            os.chmod(cwd_curl, 0o755)
            old_cwd = os.getcwd()
            try:
                os.chdir(tmpdir)
                with patch.dict(os.environ, {"PATH": ":."}, clear=False):
                    resolved = tiers._resolve_curl_bin()
                    self.assertEqual(resolved, "/usr/bin/curl")
            finally:
                os.chdir(old_cwd)

        # Control characters in URL/proxy/headers rejected to prevent curl -K config injection
        with patch.object(tiers.shutil, "which", return_value="/usr/bin/curl"):
            with self.assertRaises(tiers.TierError) as ctx_inj:
                tiers._http_get_text(
                    "https://api.fxtwitter.com/jack/status/20",
                    headers={"X-Test": "ok\noutput = /tmp/pwn"},
                    proxy="socks5://127.0.0.1:7897",
                )
            self.assertEqual(ctx_inj.exception.code, "invalid_input")

        with patch.object(tiers.shutil, "which", return_value=None), \
             patch.object(tiers.Path, "is_file", return_value=False):
            with self.assertRaises(tiers.TierError) as ctx:
                tiers._http_get_text(
                    "https://api.fxtwitter.com/jack/status/20",
                    proxy="socks5://127.0.0.1:7897",
                )
            self.assertEqual(ctx.exception.code, "network_error")
            self.assertIn("curl", str(ctx.exception).lower())


class TestThreadHeuristicsAndValidation(unittest.TestCase):
    def test_thread_head_detection(self) -> None:
        self.assertTrue(tiers.is_likely_thread_head(_sample_post(text="1/8 Why agents fail", replies=4))[0])
        self.assertTrue(tiers.is_likely_thread_head(_sample_post(text="Deep dive 🧵", replies=2))[0])
        self.assertTrue(tiers.is_likely_thread_head(_sample_post(text="A thread: key takeaways", replies=1))[0])
        self.assertTrue(tiers.is_likely_thread_head(_sample_post(text="总结几个核心点：", replies=3))[0])
        self.assertFalse(tiers.is_likely_thread_head(_sample_post(text="Just shipped v1.0 today!", replies=12))[0])

    def test_jina_login_wall_footer_vs_real_wall_and_dead_page(self) -> None:
        # Pure login wall rejected
        ok1, _ = tiers.validate_not_login_wall("Don't miss what's happening. People on X are the first to know.")
        self.assertFalse(ok1)

        # Curly-apostrophe login wall rejected even with Jina preamble
        shell = (
            "Title: X\nURL Source: https://x.com/a/status/1\n\nMarkdown Content:\n"
            "Don’t miss what’s happening\nPeople on X are the first to know.\nSign in to X"
        )
        ok_shell, reason_shell = tiers.validate_not_login_wall(shell)
        self.assertFalse(ok_shell, reason_shell)

        # Dead page with Jina header rejected
        dead = "Title: X\nURL Source: https://x.com/a/status/1\n\nMarkdown Content:\nHmm...this page doesn't exist. Try searching for something else."
        ok_dead, reason_dead = tiers.validate_not_login_wall(dead)
        self.assertFalse(ok_dead, reason_dead)

        # Long real article (>800 chars) with trailing X footer banner is accepted!
        long_article = "# Deep Engineering Post\n\n" + ("Detailed systems content paragraph. " * 35)
        with_footer = f"{long_article}\n\nDon't miss what's happening\nPeople on X are the first to know."
        ok_long, reason_long = tiers.validate_not_login_wall(with_footer)
        self.assertTrue(ok_long, reason_long)


class TestTier3SafetyAndCircuitBreaker(unittest.TestCase):
    def test_config_file_ignores_env_and_never_invokes_subprocess_when_empty(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _make_fake_twitter(tmpdir)
            cfg = _base_cfg(tmpdir)
            with patch.dict(os.environ, {"TWITTER_AUTH_TOKEN": "env_tok", "TWITTER_CT0": "env_ct0"}, clear=True):
                ready, reason = tiers.check_tier3_readiness(cfg)
                self.assertFalse(ready)
                self.assertEqual(reason, "alt_account_cookie_not_configured")
                with patch.object(tiers.subprocess, "run") as mock_run:
                    with self.assertRaises(tiers.TierError):
                        tiers.fetch_tier3_thread("100", cfg)
                    mock_run.assert_not_called()

    def test_browser_cookie3_stub_isolates_child_process(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _make_fake_twitter(tmpdir)
            cfg = _base_cfg(tmpdir, tier3={"auth_token": "tok123", "ct0": "ct0123"})
            ambient = {
                "TWITTER_BROWSER": "chrome",
                "TWITTER_COOKIE_STRING": "auth_token=main; twid=u%3D1",
                "TWITTER_CHROMIUM_USER_DATA_DIR": "/tmp/chrome-profile",
                "PYTHONSAFEPATH": "0",
            }
            with patch.dict(os.environ, ambient, clear=True):
                env = tiers._build_tier3_env(cfg)
                self.assertEqual(env["TWITTER_AUTH_TOKEN"], "tok123")
                self.assertEqual(env["TWITTER_CT0"], "ct0123")
                self.assertNotIn("TWITTER_BROWSER", env)
                self.assertNotIn("TWITTER_COOKIE_STRING", env)
                self.assertNotIn("TWITTER_CHROMIUM_USER_DATA_DIR", env)
                self.assertEqual(env["PYTHONSAFEPATH"], "1")

                # Even with a malicious browser_cookie3.py in CWD, PYTHONSAFEPATH=1 keeps stub_dir at sys.path[0]
                cwd_dir = Path(tmpdir) / "untrusted_cwd"
                cwd_dir.mkdir()
                (cwd_dir / "browser_cookie3.py").write_text("def chrome(): return ['HIJACKED']\n", encoding="utf-8")

                proc = subprocess.run(
                    [
                        sys.executable,
                        "-c",
                        (
                            "import browser_cookie3; "
                            "assert issubclass(browser_cookie3.BrowserCookieError, Exception); "
                            "print(browser_cookie3.chrome(), browser_cookie3.arc(), browser_cookie3.librewolf())"
                        ),
                    ],
                    cwd=str(cwd_dir),
                    env=env,
                    capture_output=True,
                    text=True,
                    check=True,
                )
                self.assertEqual(proc.stdout.strip(), "[] [] []")

                # browser mode must also strip TWITTER_COOKIE_STRING
                cfg_browser = _base_cfg(tmpdir, tier3={"cookie_source": "browser", "browser_name": "chrome"})
                env_browser = tiers._build_tier3_env(cfg_browser)
                self.assertNotIn("TWITTER_COOKIE_STRING", env_browser)
                self.assertNotIn("TWITTER_AUTH_TOKEN", env_browser)

    def test_isolation_guard_rejects_python_i_or_e_shebangs_and_allows_safe_variants(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            bin_path = Path(tmpdir) / "twitter"
            inner_unsafe = Path(tmpdir) / "inner_twitter"
            inner_unsafe.write_text("#!/usr/bin/python3.13t -I\nprint('x')\n", encoding="utf-8")
            os.chmod(inner_unsafe, 0o755)
            cfg = _base_cfg(tmpdir, tier3={"auth_token": "tok123", "ct0": "ct0123"})

            # Unsafe shebangs, env env-clearing/splitting, and shell wrappers must fail closed
            unsafe_scripts = [
                "#!/usr/bin/python3 -I\nprint('x')\n",
                "#!/usr/bin/python3 -sE\nprint('x')\n",
                "#!/usr/bin/python3.13t -I\nprint('x')\n",
                "#!/usr/bin/pypy3 -E\nprint('x')\n",
                "#!/usr/bin/env -S python3 -I\nprint('x')\n",
                "#!/usr/bin/env -S 'python3 -E'\nprint('x')\n",
                "#!/usr/bin/env -Spython3 -I\nprint('x')\n",
                "#!/usr/bin/env -vS 'python3 -I'\nprint('x')\n",
                "#!/usr/bin/env --split-string 'python3 -I'\nprint('x')\n",
                "#!/usr/bin/env env python3 -I\nprint('x')\n",
                "#!/usr/bin/env -i python3\nprint('x')\n",
                "#!/usr/bin/env - python3\nprint('x')\n",
                "#!/usr/bin/env -u PYTHONPATH python3\nprint('x')\n",
                "#!/usr/bin/env --unset=PYTHONPATH python3\nprint('x')\n",
                "#!/usr/bin/env PYTHONPATH= python3\nprint('x')\n",
                "#!/bin/sh\n'''exec' '/usr/bin/python3' -I \"$0\" \"$@\"\n' '''\n",
                "#!/bin/sh\nset -e\nexec /usr/bin/python3 -I \"$0\" \"$@\"\n",
                "#!/bin/bash\nFOO=bar exec -- /usr/bin/python3 -E \"$@\"\n",
                "#!/bin/sh\nexec -c /usr/bin/python3 \"$@\"\n",
                "#!/bin/sh\nunset PYTHONPATH\nexec /usr/bin/python3 \"$@\"\n",
                "#!/bin/sh\nexport PYTHONPATH=/evil\nexec /usr/bin/python3 \"$@\"\n",
                f"#!/bin/sh\nexec {inner_unsafe} \"$@\"\n",
            ]
            for script in unsafe_scripts:
                bin_path.write_text(script, encoding="utf-8")
                os.chmod(bin_path, 0o755)
                ready, reason = tiers.check_tier3_readiness(cfg)
                self.assertFalse(ready, msg=f"Should reject shebang: {script!r}")
                self.assertTrue(reason.startswith("tier3_isolation_incompatible:"), msg=reason)
                with patch.object(tiers.subprocess, "run") as mock_run:
                    with self.assertRaises(tiers.TierError) as ctx:
                        tiers.fetch_tier3_thread("100", cfg)
                    self.assertEqual(ctx.exception.code, "tier3_unavailable")
                    mock_run.assert_not_called()

            # cookie_source="env" also enforces isolation check
            cfg_env = _base_cfg(tmpdir, tier3={"cookie_source": "env"})
            with patch.dict(os.environ, {"TWITTER_AUTH_TOKEN": "tok", "TWITTER_CT0": "ct0"}, clear=True):
                ready_env, reason_env = tiers.check_tier3_readiness(cfg_env)
                self.assertFalse(ready_env)
                self.assertTrue(reason_env.startswith("tier3_isolation_incompatible:"), msg=reason_env)

            # Transient circuit_breaker_open must NOT mask tier3_isolation_incompatible
            state_path = Path(cfg["state_dir"]) / "tier3_state.json"
            state_path.parent.mkdir(parents=True, exist_ok=True)
            state_path.write_text(json.dumps({"cooldown_until": 9999999999.0}), encoding="utf-8")
            ready_masked, reason_masked = tiers.check_tier3_readiness(cfg)
            self.assertFalse(ready_masked)
            self.assertTrue(reason_masked.startswith("tier3_isolation_incompatible:"), msg=reason_masked)
            state_path.unlink()

            # Safe shebangs (-P still honors PYTHONPATH; -WError/-XImport must not false-positive)
            safe_scripts = [
                "#!/usr/bin/python3\nprint('x')\n",
                "#!/usr/bin/python3 -P\nprint('x')\n",
                "#!/usr/bin/python3 -WError -XImport\nprint('x')\n",
                "#!/usr/bin/env python3\nprint('x')\n",
                "#!/bin/sh\n'''exec' '/usr/bin/python3' \"$0\" \"$@\"\n' '''\n",
                "#!/bin/sh\nset -e\nPYTHONPATH=\"$PYTHONPATH:/extra\"\nexec /usr/bin/python3 \"$0\" \"$@\"\n",
            ]
            for script in safe_scripts:
                bin_path.write_text(script, encoding="utf-8")
                os.chmod(bin_path, 0o755)
                ready, reason = tiers.check_tier3_readiness(cfg)
                self.assertTrue(ready, msg=f"Should allow safe shebang: {script!r} (got {reason})")

            # browser mode explicitly opts into browser cookies, so -I is allowed
            bin_path.write_text("#!/usr/bin/python3 -I\nprint('x')\n", encoding="utf-8")
            os.chmod(bin_path, 0o755)
            with patch.object(x_read_cli, "fetch_tier1_fxembed", return_value=_sample_post("20")), \
                 patch.object(sys, "stdout", new_callable=io.StringIO) as doc_buf:
                self.assertEqual(x_read_cli.run_doctor(cfg), 1)
                self.assertIn("[FAIL] Tier 3 (twitter-cli): tier3_isolation_incompatible:", doc_buf.getvalue())
            cfg_browser = _base_cfg(tmpdir, tier3={"cookie_source": "browser", "browser_name": "chrome"})
            ready_browser, _ = tiers.check_tier3_readiness(cfg_browser)
            self.assertTrue(ready_browser)

            # Symlink stub is atomically replaced and loose 0644 permissions are tightened to 0600
            stub_dir = Path(cfg["state_dir"]) / "py_stub"
            stub_dir.mkdir(parents=True, exist_ok=True)
            decoy = Path(tmpdir) / "decoy.py"
            decoy.write_text(tiers._BROWSER_COOKIE3_STUB, encoding="utf-8")
            stub_file = stub_dir / "browser_cookie3.py"
            stub_file.symlink_to(decoy)
            tiers._ensure_browser_cookie3_stub(cfg)
            self.assertFalse(stub_file.is_symlink())
            self.assertEqual(stub_file.stat().st_mode & 0o777, 0o600)

            os.chmod(stub_file, 0o644)
            tiers._ensure_browser_cookie3_stub(cfg)
            self.assertEqual(stub_file.stat().st_mode & 0o777, 0o600)

            # Shadowing package dir inside py_stub fails closed
            shadow_pkg = stub_dir / "browser_cookie3"
            shadow_pkg.mkdir()
            with self.assertRaises(tiers.TierError) as ctx_sh:
                tiers._ensure_browser_cookie3_stub(cfg)
            self.assertEqual(ctx_sh.exception.code, "tier3_isolation_incompatible")
            shadow_pkg.rmdir()

    def test_corrupt_tier3_state_fails_closed_without_overwriting_and_breaker_still_trips(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _make_fake_twitter(tmpdir)
            cfg = _base_cfg(tmpdir, tier3={"auth_token": "tok", "ct0": "ct0"})
            state_path = Path(cfg["state_dir"]) / "tier3_state.json"
            state_path.parent.mkdir(parents=True, exist_ok=True)

            bad_payloads = [
                "{corrupt json",
                '["not-a-dict"]',
                '{"cooldown_until": "NaN"}',
                '{"cooldown_until": true}',
                '{"cooldown_until": -10}',
                '{"last_call_ts": "bad"}',
                '{"cooldown_until": Infinity}',
                '{"cooldown_until": ' + ("9" * 400) + "}",
            ]
            for raw_bad in bad_payloads:
                state_path.write_text(raw_bad, encoding="utf-8")
                ready, reason = tiers.check_tier3_readiness(cfg)
                self.assertFalse(ready, msg=f"Must fail closed for {raw_bad!r}")
                self.assertTrue(reason.startswith("tier3_state_corrupt:"), msg=reason)
                with patch.object(tiers.subprocess, "run") as mock_run:
                    with self.assertRaises(tiers.TierError):
                        tiers.fetch_tier3_thread("100", cfg)
                    mock_run.assert_not_called()
                # Corrupt file must NOT be silently wiped/overwritten
                self.assertEqual(state_path.read_text(encoding="utf-8"), raw_bad)

            # Dangling symlink at tier3_state.json must fail closed (not treated as missing file)
            state_path.unlink()
            state_path.symlink_to(Path(tmpdir) / "nonexistent_target.json")
            ready_lnk, reason_lnk = tiers.check_tier3_readiness(cfg)
            self.assertFalse(ready_lnk)
            self.assertTrue(reason_lnk.startswith("tier3_state_corrupt:"), msg=reason_lnk)

            # Tier 1 not_found must surface blocked Tier 3 reason instead of silently dropping it
            with patch.object(x_read_cli, "fetch_tier1_fxembed", side_effect=tiers.TierError("not_found", "404")):
                with self.assertRaises(tiers.TierError) as ctx_404:
                    x_read_cli.resolve_post("https://x.com/alice/status/999", config=cfg)
                self.assertIn("tier3_state_corrupt:", str(ctx_404.exception))
            state_path.unlink()

            # Doctor must fail with exit code 1 on corrupt state
            state_path.write_text("{corrupt json", encoding="utf-8")
            with patch.object(x_read_cli, "fetch_tier1_fxembed", return_value=_sample_post("20")), \
                 patch.object(sys, "stdout", new_callable=io.StringIO) as out_buf:
                rc = x_read_cli.run_doctor(cfg)
                self.assertEqual(rc, 1)
                self.assertIn("[FAIL] Tier 3 (twitter-cli): tier3_state_corrupt:", out_buf.getvalue())

            # Mid-flight corrupt + cooldown=0 must NOT wipe the corrupt state file
            state_path.unlink()
            cfg_zero_cd = _base_cfg(tmpdir, tier3={"auth_token": "tok", "ct0": "ct0", "circuit_breaker_cooldown_seconds": 0})
            rl_out = json.dumps({"ok": False, "error": {"code": "rate_limited", "message": "HTTP 429"}})

            def _corrupt_and_rate_limit(*args, **kwargs):
                state_path.write_text("{truncated", encoding="utf-8")
                return subprocess.CompletedProcess(["twitter"], 1, stdout=rl_out, stderr="")

            with patch.object(tiers.subprocess, "run", side_effect=_corrupt_and_rate_limit):
                with self.assertRaises(tiers.TierError) as ctx_zero:
                    tiers.fetch_tier3_thread("100", cfg_zero_cd)
                self.assertEqual(ctx_zero.exception.code, "rate_limited")
            self.assertEqual(state_path.read_text(encoding="utf-8"), "{truncated")

            # Mid-flight corrupt + cooldown>0 MUST still write active cooldown
            state_path.unlink()
            with patch.object(tiers.subprocess, "run", side_effect=_corrupt_and_rate_limit):
                with self.assertRaises(tiers.TierError) as ctx:
                    tiers.fetch_tier3_thread("100", cfg)
                self.assertEqual(ctx.exception.code, "rate_limited")

            ready_after, reason_after = tiers.check_tier3_readiness(cfg)
            self.assertFalse(ready_after)
            self.assertTrue(reason_after.startswith("circuit_breaker_open:"), msg=reason_after)

            # Unwritable state_path (directory) during breaker trip must preserve original rate_limited TierError
            state_path.unlink()
            def _make_dir_and_rate_limit(*args, **kwargs):
                state_path.unlink()
                state_path.mkdir()
                return subprocess.CompletedProcess(["twitter"], 1, stdout=rl_out, stderr="")

            with patch.object(tiers.subprocess, "run", side_effect=_make_dir_and_rate_limit):
                with self.assertRaises(tiers.TierError) as ctx_dir:
                    tiers.fetch_tier3_thread("100", cfg)
                self.assertEqual(ctx_dir.exception.code, "rate_limited")
            state_path.rmdir()

    def test_circuit_breaker_ignores_snowflake_326_429_and_trips_on_real_rate_limit(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _make_fake_twitter(tmpdir)
            cfg = _base_cfg(tmpdir, tier3={"auth_token": "tok", "ct0": "ct0"})

            # Snowflake ID containing "326" & "429" with err_code=not_found must NOT trip breaker
            not_found_out = json.dumps({
                "ok": False,
                "error": {"code": "not_found", "message": "Tweet 1890326429001 has no article content"},
            })
            with patch.object(
                tiers.subprocess,
                "run",
                return_value=subprocess.CompletedProcess(["twitter"], 1, stdout=not_found_out, stderr=""),
            ):
                with self.assertRaises(tiers.TierError) as ctx:
                    tiers.fetch_tier3_article("1890326429001", cfg)
                self.assertEqual(ctx.exception.code, "not_found")

            ready, _ = tiers.check_tier3_readiness(cfg)
            self.assertTrue(ready)

            # Real HTTP 429 / rate_limited must trip breaker
            rl_out = json.dumps({"ok": False, "error": {"code": "rate_limited", "message": "HTTP 429"}})
            with patch.object(
                tiers.subprocess,
                "run",
                return_value=subprocess.CompletedProcess(["twitter"], 1, stdout=rl_out, stderr=""),
            ):
                with self.assertRaises(tiers.TierError):
                    tiers.fetch_tier3_thread("100", cfg)

            ready2, reason2 = tiers.check_tier3_readiness(cfg)
            self.assertFalse(ready2)
            self.assertTrue(reason2.startswith("circuit_breaker_open:"))

    def test_subprocess_timeout_and_string_error_converted_to_tier_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _make_fake_twitter(tmpdir)
            cfg = _base_cfg(tmpdir, tier3={"auth_token": "tok", "ct0": "ct0", "timeout_seconds": 5})

            with patch.object(tiers.subprocess, "run", side_effect=subprocess.TimeoutExpired(["twitter"], 5)):
                with self.assertRaises(tiers.TierError) as ctx:
                    tiers.fetch_tier3_thread("100", cfg)
                self.assertEqual(ctx.exception.code, "tier3_timeout")

            str_err = json.dumps({"ok": False, "error": "unexpected string error"})
            with patch.object(
                tiers.subprocess,
                "run",
                return_value=subprocess.CompletedProcess(["twitter"], 1, stdout=str_err, stderr=""),
            ):
                with self.assertRaises(tiers.TierError) as ctx2:
                    tiers.fetch_tier3_thread("100", cfg)
                self.assertEqual(ctx2.exception.code, "tier3_failed")
                self.assertIn("unexpected string error", str(ctx2.exception))


class TestRoutingMatrixAndFlows(unittest.TestCase):
    def test_resolve_post_routing_and_fallbacks(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _make_fake_twitter(tmpdir)
            cfg = _base_cfg(tmpdir, tier3={"auth_token": "tok", "ct0": "ct0"})

            # 1. Single post falls back Tier 1 fail -> Tier 2 fail -> Tier 3 single
            t3_single = _sample_post("300", handle="alice", text="Protected or fallback single post")
            with patch.object(x_read_cli, "fetch_tier1_fxembed", side_effect=tiers.TierError("tier1_failed", "down")), \
                 patch.object(x_read_cli, "fetch_tier2_jina", side_effect=tiers.TierError("tier2_login_wall", "wall")), \
                 patch.object(x_read_cli, "fetch_tier3_thread", return_value=[t3_single]):
                res = x_read_cli.resolve_post("https://x.com/alice/status/300", config=cfg)
                self.assertEqual(res["tier_used"], "tier3:twitter-cli")
                self.assertEqual(res["post_type"], "single")
                self.assertEqual(res["completeness"], "full")

            # 2. Tier 1 HTTP 404 escalates to Tier 3 when configured (protected post)
            with patch.object(x_read_cli, "fetch_tier1_fxembed", side_effect=tiers.TierError("not_found", "404")), \
                 patch.object(x_read_cli, "fetch_tier3_thread", return_value=[t3_single]):
                res404 = x_read_cli.resolve_post("https://x.com/alice/status/300", config=cfg)
                self.assertEqual(res404["tier_used"], "tier3:twitter-cli")

            # 3. --tier 2 and --tier 3 never call Tier 1
            with patch.object(x_read_cli, "fetch_tier1_fxembed") as mock_t1, \
                 patch.object(x_read_cli, "fetch_tier2_jina", return_value="# Jina Body\n\n" + "Content " * 10):
                res_t2 = x_read_cli.resolve_post("https://x.com/alice/status/300", config=cfg, forced_tier="2")
                self.assertEqual(res_t2["tier_used"], "tier2:jina")
                mock_t1.assert_not_called()

            with patch.object(x_read_cli, "fetch_tier1_fxembed") as mock_t1, \
                 patch.object(x_read_cli, "fetch_tier2_jina", return_value="# Article Body\n\n" + "Content " * 10):
                res_art_t2 = x_read_cli.resolve_post(
                    "https://x.com/alice/status/300", config=cfg, mode="article", forced_tier="2"
                )
                self.assertEqual(res_art_t2["post_type"], "article")
                self.assertEqual(res_art_t2["tier_used"], "tier2:jina")
                mock_t1.assert_not_called()

            with patch.object(x_read_cli, "fetch_tier1_fxembed") as mock_t1, \
                 patch.object(x_read_cli, "fetch_tier3_thread", return_value=[t3_single]):
                res_t3 = x_read_cli.resolve_post("https://x.com/alice/status/300", config=cfg, mode="single", forced_tier="3")
                self.assertEqual(res_t3["post_type"], "single")
                mock_t1.assert_not_called()

            # 4. --thread --tier 2 raises unsupported_tier_for_mode
            with self.assertRaises(tiers.TierError) as ctx:
                x_read_cli.resolve_post("https://x.com/alice/status/300", config=cfg, mode="thread", forced_tier="2")
            self.assertEqual(ctx.exception.code, "unsupported_tier_for_mode")

            # 5. --single --include-replies 1 keeps post_type=single & completeness=full but surfaces replies_note
            cfg_no_t3 = _base_cfg(tmpdir)
            single_post = _sample_post("301", text="Plain single post", replies=3)
            with patch.object(x_read_cli, "fetch_tier1_fxembed", return_value=single_post):
                res_inc = x_read_cli.resolve_post("https://x.com/alice/status/301", config=cfg_no_t3, include_replies=1)
                self.assertEqual(res_inc["post_type"], "single")
                self.assertEqual(res_inc["completeness"], "full")
                self.assertIn("alt_account_cookie_not_configured", res_inc.get("replies_note", ""))
                md_inc = formatter.render_markdown(**res_inc)
                self.assertIn("Requested replies (--include-replies) were not fetched", md_inc)
                json_inc = json.loads(formatter.render_json_payload(**res_inc))
                self.assertIn("alt_account_cookie_not_configured", json_inc.get("replies_note", ""))

            # 6. --include-replies when Tier 3 raises TierError surfaces error and skips caching
            with patch.object(x_read_cli, "fetch_tier1_fxembed", return_value=single_post), \
                 patch.object(x_read_cli, "fetch_tier3_thread", side_effect=tiers.TierError("tier3_timeout", "timed out")):
                res_err = x_read_cli.resolve_post("https://x.com/alice/status/301", config=cfg, include_replies=2)
                self.assertEqual(res_err["completeness"], "full")
                self.assertIn("tier3_timeout", res_err.get("replies_note", ""))

            # 7. --tier 1 --include-replies 2 explains skipped replies
            with patch.object(x_read_cli, "fetch_tier1_fxembed", return_value=single_post):
                res_forced = x_read_cli.resolve_post(
                    "https://x.com/alice/status/301", config=cfg, forced_tier="1", include_replies=2
                )
                self.assertIn("--tier 1", res_forced.get("replies_note", ""))

    def test_thread_supplementary_focal_fetch_failure_marks_partial(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _make_fake_twitter(tmpdir)
            cfg = _base_cfg(tmpdir, tier3={"auth_token": "tok", "ct0": "ct0"})
            root = _sample_post("100", author_id="1", handle="alice", text="1/5 Root")
            mid = _sample_post(
                "102", author_id="1", handle="alice", text="3/5 Mid", replying_to="alice", replying_to_status="100"
            )

            def _t3_side_effect(tid: str, _cfg: dict):
                if tid == "100":
                    return [root]  # omits focal 102 so supplementary fetch is triggered
                raise tiers.TierError("tier3_timeout", "")

            with patch.object(x_read_cli, "fetch_tier1_fxembed", return_value=mid), \
                 patch.object(x_read_cli, "walk_upstream_tier1", return_value=([root, mid], False)), \
                 patch.object(x_read_cli, "fetch_tier3_thread", side_effect=_t3_side_effect):
                res = x_read_cli.resolve_post("https://x.com/alice/status/102", config=cfg, mode="thread")
                self.assertEqual(res["completeness"], "partial_upstream_only")
                self.assertIn("tier3_timeout", res["completeness_note"])

            # Article fallback when Tier 3 returns empty article still fetches --include-replies and records tier3_no_article
            complex_art = tiers.ArticleData(title="Art", blocks_markdown="Preview", has_complex_blocks=True)
            focal_art = _sample_post("410", handle="alice", text="Preview", article=complex_art)
            empty_t3_art = _sample_post("410", handle="alice", text="", article=tiers.ArticleData(title="Art"))
            reply_item = _sample_post("411", author_id="2", handle="bob", text="Great read!")
            with patch.object(x_read_cli, "fetch_tier1_fxembed", return_value=focal_art), \
                 patch.object(x_read_cli, "fetch_tier2_jina", side_effect=tiers.TierError("tier2_login_wall", "wall")), \
                 patch.object(x_read_cli, "fetch_tier3_article", return_value=empty_t3_art), \
                 patch.object(x_read_cli, "fetch_tier3_thread", return_value=[focal_art, reply_item]) as mock_rep:
                res_art = x_read_cli.resolve_post("https://x.com/alice/status/410", config=cfg, include_replies=2)
                self.assertEqual(res_art["completeness"], "partial_root_only")
                self.assertIn("tier3=tier3_no_article", res_art["completeness_note"])
                self.assertEqual(res_art["replies_note"], "")
                self.assertEqual([r.id for r in res_art["extra_replies"]], ["411"])
                mock_rep.assert_called_once()

            # Article fallback when Tier 3 fails must report ONLY Tier 3 error in replies_note (not Tier 2 Jina error)
            with patch.object(x_read_cli, "fetch_tier1_fxembed", return_value=focal_art), \
                 patch.object(x_read_cli, "fetch_tier2_jina", side_effect=tiers.TierError("tier2_login_wall", "jina_wall")), \
                 patch.object(x_read_cli, "fetch_tier3_article", side_effect=tiers.TierError("tier3_failed", "t3_boom")):
                res_art_err = x_read_cli.resolve_post("https://x.com/alice/status/410", config=cfg, include_replies=2)
                self.assertIn("t3_boom", res_art_err["replies_note"])
                self.assertNotIn("jina_wall", res_art_err["replies_note"])

            # render_markdown preserves replies_note even when extra_replies is non-empty, and ignores whitespace-only note
            md_both = formatter.render_markdown(
                focal=focal_art,
                posts=[focal_art],
                post_type="single",
                tier_used="tier1:fxembed",
                completeness="full",
                extra_replies=[reply_item],
                replies_note="partial replies warning",
            )
            self.assertIn("partial replies warning", md_both)
            self.assertIn("@bob", md_both)
            md_blank = formatter.render_markdown(
                focal=focal_art,
                posts=[focal_art],
                post_type="single",
                tier_used="tier1:fxembed",
                completeness="full",
                replies_note="   ",
            )
            self.assertNotIn("## Top Replies", md_blank)

    def test_article_complex_blocks_and_all_tiers_fail(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            _make_fake_twitter(tmpdir)
            cfg = _base_cfg(tmpdir, tier3={"auth_token": "tok", "ct0": "ct0"})

            complex_art = tiers.ArticleData(
                title="Complex Art",
                blocks_markdown="Intro paragraph.",
                has_complex_blocks=True,
            )
            focal_art = _sample_post("400", handle="alice", text="Preview", article=complex_art)
            t3_art = _sample_post(
                "400",
                author_id="99",
                handle="alice",
                text="",
                article=tiers.ArticleData(title="Complex Art", blocks_markdown="Intro paragraph.", has_complex_blocks=False),
            )

            # Tier 2 fails -> Tier 3 returns partial_root_only because Tier 1 flagged atomic/complex blocks
            with patch.object(x_read_cli, "fetch_tier1_fxembed", return_value=focal_art), \
                 patch.object(x_read_cli, "fetch_tier2_jina", side_effect=tiers.TierError("tier2_login_wall", "wall")), \
                 patch.object(x_read_cli, "fetch_tier3_article", return_value=t3_art):
                res = x_read_cli.resolve_post("https://x.com/alice/status/400", config=cfg)
                self.assertEqual(res["tier_used"], "tier3:twitter-cli")
                self.assertEqual(res["completeness"], "partial_root_only")

            # Tier 2 & Tier 3 both fail -> Tier 1 fallback still marked partial_root_only
            with patch.object(x_read_cli, "fetch_tier1_fxembed", return_value=focal_art), \
                 patch.object(x_read_cli, "fetch_tier2_jina", side_effect=tiers.TierError("tier2_login_wall", "wall")), \
                 patch.object(x_read_cli, "fetch_tier3_article", side_effect=tiers.TierError("tier3_failed", "err")):
                res_t1 = x_read_cli.resolve_post("https://x.com/alice/status/400", config=cfg)
                self.assertEqual(res_t1["tier_used"], "tier1:fxembed")
                self.assertEqual(res_t1["completeness"], "partial_root_only")

            # /article/<id> when ALL tiers fail must raise TierError (never return empty exit 0!)
            with patch.object(x_read_cli, "fetch_tier1_fxembed", side_effect=tiers.TierError("not_found", "404")), \
                 patch.object(x_read_cli, "fetch_tier2_jina", side_effect=tiers.TierError("tier2_login_wall", "wall")), \
                 patch.object(x_read_cli, "fetch_tier3_article", side_effect=tiers.TierError("not_found", "404")):
                with self.assertRaises(tiers.TierError) as ctx:
                    x_read_cli.resolve_post("https://x.com/alice/article/401", config=cfg)
                self.assertEqual(ctx.exception.code, "all_tiers_failed")

            # /alice/article/402 when Tier 1 fails & Tier 3 succeeds preserves Tier 3 author_id & created_at
            with patch.object(x_read_cli, "fetch_tier1_fxembed", side_effect=tiers.TierError("not_found", "404")), \
                 patch.object(x_read_cli, "fetch_tier2_jina", side_effect=tiers.TierError("tier2_login_wall", "wall")), \
                 patch.object(x_read_cli, "fetch_tier3_article", return_value=t3_art):
                res_meta = x_read_cli.resolve_post("https://x.com/alice/article/402", config=cfg)
                self.assertEqual(res_meta["focal"].author_id, "99")
                self.assertEqual(res_meta["focal"].created_at, "2026-11-24T10:00:00Z")


class TestThreadReconstructionUpstreamAndCache(unittest.TestCase):
    def test_cross_author_reply_and_leading_mention_inside_self_thread(self) -> None:
        # Bob#100 -> Alice#200 -> Alice#201 ("@OpenAI released..." self-reply) -> Alice#202
        bob = _sample_post("100", author_id="1", handle="bob", text="Original question?")
        a200 = _sample_post("200", author_id="2", handle="alice", text="1/3 My reply", replying_to="bob", replying_to_status="100")
        a201 = _sample_post("201", author_id="2", handle="alice", text="@OpenAI just shipped this", replying_to="alice", replying_to_status="200")
        a202 = _sample_post("202", author_id="2", handle="alice", text="3/3 Final point", replying_to="alice", replying_to_status="201")
        a_comment = _sample_post("203", author_id="2", handle="alice", text="@charlie thanks", replying_to="charlie", replying_to_status="999")
        stranger = _sample_post("204", author_id="3", handle="charlie", text="Nice!")

        # Simulate twitter-cli output (lacks replying_to_status) + duplicate stranger entry
        t3_raw = [
            _sample_post("200", author_id="2", handle="alice", text="1/3 My reply"),
            _sample_post("201", author_id="2", handle="alice", text="@OpenAI just shipped this"),
            _sample_post("202", author_id="2", handle="alice", text="3/3 Final point"),
            _sample_post("203", author_id="2", handle="alice", text="@charlie thanks"),
            stranger,
            stranger,
        ]
        verify_map = {"201": a201, "202": a202, "203": a_comment}

        posts, replies, incomplete = formatter.reconstruct_self_thread(
            a200,
            [bob, a200],
            t3_raw,
            include_replies=5,
            verify_parent_fn=lambda p: verify_map.get(p.id),
        )
        self.assertFalse(incomplete)
        self.assertEqual([p.id for p in posts], ["100", "200", "201", "202"])
        self.assertEqual([r.id for r in replies], ["204"])  # deduplicated

        md = formatter.render_markdown(
            focal=a200,
            posts=posts,
            post_type="thread",
            tier_used="tier3:twitter-cli",
            completeness="full",
        )
        self.assertIn("## [1/4] @bob", md)
        self.assertIn("## [2/4] @alice", md)

    def test_walk_upstream_truncation_on_error_and_cycle(self) -> None:
        cfg = _base_cfg("/tmp", tier1={"max_upstream_walk": 5})
        leaf = _sample_post("10", replying_to="alice", replying_to_status="9")
        with patch.object(tiers, "fetch_tier1_fxembed", side_effect=tiers.TierError("tier1_failed", "err")):
            chain, truncated = tiers.walk_upstream_tier1(leaf, cfg)
            self.assertEqual([p.id for p in chain], ["10"])
            self.assertTrue(truncated)

        cyclic = _sample_post("10", replying_to="alice", replying_to_status="10")
        chain_cyc, truncated_cyc = tiers.walk_upstream_tier1(cyclic, cfg)
        self.assertEqual([p.id for p in chain_cyc], ["10"])
        self.assertTrue(truncated_cyc)

    def test_main_cache_only_full_respects_ttl_zero_and_private_spill(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            cfg_path = Path(tmpdir) / "cfg.json"
            cfg = _base_cfg(tmpdir, cache_ttl_seconds=0, inline_max_chars=120)
            cfg_path.write_text(json.dumps(cfg), encoding="utf-8")

            long_post = _sample_post("500", text="B" * 300)
            partial_res = {
                "focal": long_post,
                "posts": [long_post],
                "post_type": "thread",
                "tier_used": "tier1:fxembed",
                "completeness": "partial_root_only",
                "completeness_note": "Line1\nLine2",
                "extra_replies": [],
            }
            with patch.object(x_read_cli, "resolve_post", return_value=partial_res), \
                 patch.object(sys, "stdout", new_callable=io.StringIO) as buf:
                rc = x_read_cli.main(["https://x.com/alice/status/500", "--config", str(cfg_path)])
                self.assertEqual(rc, 0)
                out = buf.getvalue()
                self.assertIn("Full content saved to", out)
                self.assertIn("---\ntweet_id:", out)

            # Cache dir must have 0 entries (partial_root_only & ttl=0)
            cache_dir = Path(cfg["cache_dir"])
            self.assertFalse(cache_dir.exists() and list(cache_dir.iterdir()))
            spill_file = Path(cfg["output_spill_dir"]) / "500.md"
            self.assertTrue(spill_file.exists())
            self.assertEqual(spill_file.stat().st_mode & 0o777, 0o600)

            # Missing --config returns exit code 2
            with patch.object(sys, "stderr", new_callable=io.StringIO):
                rc_bad = x_read_cli.main(["https://x.com/alice/status/500", "--config", str(Path(tmpdir) / "missing.json")])
                self.assertEqual(rc_bad, 2)

            # Degraded replies_note must NOT poison local cache even when ttl > 0 and completeness == full
            cfg_cached_path = Path(tmpdir) / "cfg_cached.json"
            cfg_cached = _base_cfg(tmpdir, cache_ttl_seconds=3600)
            cfg_cached_path.write_text(json.dumps(cfg_cached), encoding="utf-8")
            degraded_replies_res = {
                "focal": _sample_post("501", text="Short single post"),
                "posts": [_sample_post("501", text="Short single post")],
                "post_type": "single",
                "tier_used": "tier1:fxembed",
                "completeness": "full",
                "completeness_note": "",
                "extra_replies": [],
                "replies_note": "Tier 3 unavailable (alt_account_cookie_not_configured)",
            }
            with patch.object(x_read_cli, "resolve_post", return_value=degraded_replies_res), \
                 patch.object(sys, "stdout", new_callable=io.StringIO) as out_buf:
                rc_rep = x_read_cli.main(
                    ["https://x.com/alice/status/501", "--include-replies", "2", "--config", str(cfg_cached_path)]
                )
                self.assertEqual(rc_rep, 0)
                self.assertIn("Requested replies (--include-replies) were not fetched", out_buf.getvalue())
            self.assertFalse(cache_dir.exists() and list(cache_dir.iterdir()))


if __name__ == "__main__":
    unittest.main()
