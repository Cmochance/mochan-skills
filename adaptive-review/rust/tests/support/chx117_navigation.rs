use super::{run_js_harness, safari_jxa_body_without_objc};

fn run_nav_harness(label: &str, body: &str) {
    let js_script = safari_jxa_body_without_objc();
    run_js_harness(
        label,
        &format!(
            r#"(() => {{
const delay = () => {{}};
const ObjC = {{ import() {{}}, unwrap: x => x }};
{js_script}
const R1_JSON = "R1 review\n<<<REVIEW_JSON_START>>>\n```json\n{{\"decision\":\"REQUEST_CHANGES\"}}\n```\n<<<REVIEW_JSON_END>>>";
function makeNavEnv(opts) {{
  const log = [];
  let curUrl = opts.initialUrl || "https://gemini.google.com/u/1/app/oldslug";
  let navTriggered = false;
  let staleLeft = 0;
  let urlSeqIdx = 0;
  let readySeqIdx = 0;
  let histIdx = 0;
  let cleanCalls = 0;
  let modeOrModelCalls = 0;
  let foreignJsAfterNav = 0;
  let blankJsCalls = 0;
  let postCount = 0;
  const counts = {{ mark: 0, setUrl: 0, reload: 0, ready: 0, history: 0, post: 0, clean: 0 }};

  const triggerNav = (kind, nextUrl) => {{
    navTriggered = true;
    staleLeft = opts.staleSteps === undefined ? 0 : opts.staleSteps;
    if (kind === "setUrl") {{
      counts.setUrl++;
      log.push("setUrl");
      if (!opts.urlSeq) curUrl = opts.redirectTo !== undefined ? opts.redirectTo : nextUrl;
    }} else {{
      counts.reload++;
      log.push("reload");
    }}
  }};

  const rawTab = new Proxy({{}}, {{
    get(_, prop) {{
      if (prop === "url") {{
        return () => {{
          if (navTriggered && opts.urlSeq && opts.urlSeq.length > 0) {{
            const u = opts.urlSeq[Math.min(urlSeqIdx, opts.urlSeq.length - 1)];
            urlSeqIdx++;
            curUrl = u;
            return u;
          }}
          return curUrl;
        }};
      }}
      return undefined;
    }},
    set(_, prop, val) {{
      if (prop === "url") {{
        triggerNav("setUrl", val);
        return true;
      }}
      return true;
    }},
  }});

  const win = {{ id: () => 301, tabs: () => [rawTab] }};
  const safari = {{
    running: () => true,
    windows: () => [win],
    doJavaScript(code, callOpts) {{
      const s = String(code || "");
      const u = curUrl;
      if (navTriggered && (!u || u === "about:blank")) blankJsCalls++;
      if (navTriggered && u && !u.startsWith("https://gemini.google.com")) foreignJsAfterNav++;

      if (s.includes("/*__arNavMark*/")) {{
        counts.mark++;
        log.push("mark");
        if (opts.markBehavior === "throw_boom") throw new Error("boom");
        if (opts.markBehavior === "throw_disabled") throw new Error("Safari got an error: 允许来自 Apple 事件的 JavaScript");
        if (opts.markBehavior === "unmarked") return "unmarked";
        return "marked";
      }}
      if (s === "location.reload()") {{
        triggerNav("reload", curUrl);
        return "";
      }}
      if (s.includes("/*__arNavReady*/")) {{
        counts.ready++;
        let isStale = false;
        if (staleLeft === Infinity) {{
          isStale = true;
        }} else if (staleLeft > 0) {{
          staleLeft--;
          isStale = true;
        }}
        let done = true;
        let ui = true;
        if (!isStale && opts.readySeq && opts.readySeq.length > 0) {{
          const r = opts.readySeq[Math.min(readySeqIdx, opts.readySeq.length - 1)];
          readySeqIdx++;
          done = r.done;
          ui = r.ui;
        }}
        log.push(`ready(stale:${{isStale}},done:${{done}},ui:${{ui}})`);
        return JSON.stringify({{ stale: isStale, done, ui }});
      }}
      if (s.includes("/*__arHistorySample*/")) {{
        counts.history++;
        log.push("history");
        if (staleLeft > 0) {{
          staleLeft--;
          return JSON.stringify({{ count: 1, lastText: "B_OLD_JSON", domBusy: false, busyGenerating: false, pageAuthBlocked: false, stale: true }});
        }}
        const seq = opts.historySeq || [
          {{ count: 1, lastText: R1_JSON, domBusy: false, busyGenerating: false, pageAuthBlocked: false, stale: false }},
          {{ count: 1, lastText: R1_JSON, domBusy: false, busyGenerating: false, pageAuthBlocked: false, stale: false }},
        ];
        const sample = seq[Math.min(histIdx, seq.length - 1)];
        histIdx++;
        return JSON.stringify(sample);
      }}
      if (s.includes("pageAuthBlocked")) {{
        if (navTriggered) {{
          counts.post++;
          postCount++;
          log.push("post");
        }}
        return JSON.stringify({{ hasUi: true, pageAuthBlocked: false, emails: ["reviewer-cn@example.com"], busyGenerating: false }});
      }}
      if (s.includes("model-response').length === 0")) {{
        counts.clean++;
        cleanCalls++;
        log.push("clean");
        return opts.cleanResult || "yes";
      }}
      if (s.includes("model-response').length > 0")) return "yes";
      if (s.includes("发起新对话|new chat")) return "none";
      if (s.includes("findBtn") || s.includes("模式选择器") || s.includes("menuitemradio")) {{
        modeOrModelCalls++;
        if (s.includes("findBtn")) return "active";
        if (s.includes("getAttribute('aria-label')")) return "Carbon";
        return "ok";
      }}
      if (s.includes(".cdk-overlay-backdrop")) return "";
      return JSON.stringify({{ ok: true }});
    }},
  }};
  globalThis.Application = () => safari;
  return {{
    log,
    counts,
    getHistoryReads: () => histIdx,
    getCleanCalls: () => cleanCalls,
    getModeOrModelCalls: () => modeOrModelCalls,
    getForeignJsAfterNav: () => foreignJsAfterNav,
    getBlankJsCalls: () => blankJsCalls,
    getPostCount: () => postCount,
  }};
}}
{body}
return "OK";
}})()"#
        ),
    );
}

#[test]
fn goto_url_waits_past_stale_previous_document_before_history_baseline() {
    run_nav_harness(
        "goto_waits_past_stale",
        r#"
const env = makeNavEnv({ initialUrl: "https://gemini.google.com/u/1/app/oldslug", staleSteps: 6 });
const res = JSON.parse(run(["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"]));
if (!res.ok || res.lastText !== R1_JSON || res.lastText === "B_OLD_JSON") {
  throw new Error("bad_res: " + JSON.stringify(res));
}
const iMark = env.log.indexOf("mark");
const iSet = env.log.indexOf("setUrl");
const iFresh = env.log.indexOf("ready(stale:false,done:true,ui:true)");
const iHist = env.log.indexOf("history");
if (!(iMark >= 0 && iMark < iSet && iSet < iFresh && iFresh < iHist)) {
  throw new Error("bad_order: " + JSON.stringify(env.log));
}
"#,
    );
}

#[test]
fn nav_mark_throw_aborts_with_zero_navigation() {
    run_nav_harness(
        "nav_mark_throw",
        r#"
const cases = [
  ["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"],
  ["prepare_chat", "301", "Carbon", "medium", "Chat", "https://gemini.google.com/u/1/app", "1", "reviewer-cn"],
  ["reload_tab", "301", "https://gemini.google.com/u/1/app/oldslug", "1", "reviewer-cn"],
];
for (const argv of cases) {
  const env = makeNavEnv({ markBehavior: "throw_boom" });
  const r = JSON.parse(run(argv));
  if (r.ok || r.error_code !== "WEB_TAB_URL_DRIFTED" || r.error !== "safari_nav_mark_failed" || String(r.error).includes("boom")) {
    throw new Error(argv[0] + " bad_err: " + JSON.stringify(r));
  }
  if (env.counts.setUrl !== 0 || env.counts.reload !== 0 || env.counts.ready !== 0 || env.counts.history !== 0) {
    throw new Error(argv[0] + " leaked_nav: " + JSON.stringify(env.counts));
  }
}
"#,
    );
}

#[test]
fn nav_mark_unconfirmed_aborts_with_zero_navigation() {
    run_nav_harness(
        "nav_mark_unconfirmed",
        r#"
const cases = [
  ["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"],
  ["prepare_chat", "301", "Carbon", "medium", "Chat", "https://gemini.google.com/u/1/app", "1", "reviewer-cn"],
  ["reload_tab", "301", "https://gemini.google.com/u/1/app/oldslug", "1", "reviewer-cn"],
];
for (const argv of cases) {
  const env = makeNavEnv({ markBehavior: "unmarked" });
  const r = JSON.parse(run(argv));
  if (r.ok || r.error_code !== "WEB_TAB_URL_DRIFTED" || r.error !== "safari_nav_mark_failed") {
    throw new Error(argv[0] + " bad_err: " + JSON.stringify(r));
  }
  if (env.counts.setUrl !== 0 || env.counts.reload !== 0 || env.counts.ready !== 0 || env.counts.history !== 0) {
    throw new Error(argv[0] + " leaked_nav: " + JSON.stringify(env.counts));
  }
}
"#,
    );
}

#[test]
fn nav_mark_apple_events_disabled_still_throws() {
    run_nav_harness(
        "nav_mark_disabled_throws",
        r#"
const env = makeNavEnv({ markBehavior: "throw_disabled" });
let threw = false;
try {
  run(["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"]);
} catch (e) {
  threw = String((e && e.message) || e).includes("允许来自 Apple 事件的 JavaScript");
}
if (!threw || env.counts.setUrl !== 0) {
  throw new Error("expected throw with 0 setUrl: threw=" + threw + " counts=" + JSON.stringify(env.counts));
}
"#,
    );
}

#[test]
fn permanent_stale_times_out_per_op() {
    run_nav_harness(
        "permanent_stale_timeout",
        r#"
const cases = [
  { argv: ["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"], code: "SAFARI_HISTORY_HYDRATION_TIMEOUT", err: "safari_nav_not_committed" },
  { argv: ["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "0"], code: "WEB_TAB_URL_DRIFTED", err: "safari_nav_not_committed" },
  { argv: ["prepare_chat", "301", "Carbon", "medium", "Chat", "https://gemini.google.com/u/1/app", "1", "reviewer-cn"], code: "WEB_TAB_URL_DRIFTED", err: "safari_hard_reset_not_committed" },
  { argv: ["reload_tab", "301", "https://gemini.google.com/u/1/app/oldslug", "1", "reviewer-cn"], code: "WEB_TAB_URL_DRIFTED", err: "safari_reload_not_committed" },
];
for (const c of cases) {
  const env = makeNavEnv({ staleSteps: Infinity });
  const r = JSON.parse(run(c.argv));
  if (r.ok || r.error_code !== c.code || r.error !== c.err) {
    throw new Error(c.argv[0] + " bad_res: " + JSON.stringify(r));
  }
  if (env.counts.post !== 0 || env.counts.history !== 0 || env.counts.clean !== 0) {
    throw new Error(c.argv[0] + " leaked_after_timeout: " + JSON.stringify(env.counts));
  }
}
"#,
    );
}

#[test]
fn marker_gone_but_not_complete_or_ui_missing_is_not_ready() {
    run_nav_harness(
        "not_complete_or_no_ui",
        r#"
for (const readySeq of [[{ done: false, ui: true }], [{ done: true, ui: false }]]) {
  const env = makeNavEnv({ staleSteps: 0, readySeq });
  const r = JSON.parse(run(["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"]));
  if (r.ok || r.error_code !== "SAFARI_HISTORY_HYDRATION_TIMEOUT" || env.counts.post !== 0) {
    throw new Error("expected timeout with 0 post: " + JSON.stringify({ r, counts: env.counts }));
  }
}
const envOk = makeNavEnv({
  staleSteps: 0,
  readySeq: [
    { done: false, ui: true },
    { done: false, ui: true },
    { done: false, ui: true },
    { done: true, ui: true },
  ],
});
const rOk = JSON.parse(run(["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"]));
if (!rOk.ok || envOk.counts.ready < 4) {
  throw new Error("expected ok after 3 incomplete polls: " + JSON.stringify({ rOk, counts: envOk.counts }));
}
"#,
    );
}

#[test]
fn url_lags_old_slug_then_commits_is_not_drift() {
    run_nav_harness(
        "url_lags_old_slug_or_blank",
        r#"
const envLag = makeNavEnv({
  staleSteps: 0,
  urlSeq: [
    "https://gemini.google.com/u/1/app/oldslug",
    "https://gemini.google.com/u/1/app/oldslug",
    "https://gemini.google.com/u/1/app/oldslug",
    "https://gemini.google.com/u/1/app/r1slug",
  ],
});
const rLag = JSON.parse(run(["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"]));
if (!rLag.ok || rLag.error === "safari_slug_drifted") {
  throw new Error("lag_failed: " + JSON.stringify(rLag));
}

const envBlank = makeNavEnv({
  staleSteps: 0,
  urlSeq: ["", "about:blank", "https://gemini.google.com/u/1/app/r1slug"],
});
const rBlank = JSON.parse(run(["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"]));
if (!rBlank.ok || envBlank.getBlankJsCalls() !== 0) {
  throw new Error("blank_failed: " + JSON.stringify({ rBlank, blankJs: envBlank.getBlankJsCalls() }));
}
"#,
    );
}

#[test]
fn nav_to_auth_or_foreign_origin_runs_zero_js_after_navigation() {
    run_nav_harness(
        "nav_auth_or_foreign",
        r#"
const envAuth = makeNavEnv({ redirectTo: "https://accounts.google.com/ServiceLogin?continue=gemini" });
const rAuth = JSON.parse(run(["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"]));
if (rAuth.ok || rAuth.error_code !== "WEB_AUTH_OR_CAPTCHA" || !rAuth.authBlocked || envAuth.getForeignJsAfterNav() !== 0) {
  throw new Error("auth_failed: " + JSON.stringify({ rAuth, fjs: envAuth.getForeignJsAfterNav() }));
}

const envForeign = makeNavEnv({ redirectTo: "https://evil.example/phish" });
const rFor = JSON.parse(run(["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"]));
if (rFor.ok || rFor.error_code !== "WEB_TAB_URL_DRIFTED" || rFor.error !== "safari_nav_target_drifted" || envForeign.getForeignJsAfterNav() !== 0) {
  throw new Error("foreign_failed: " + JSON.stringify({ rFor, fjs: envForeign.getForeignJsAfterNav() }));
}
"#,
    );
}

#[test]
fn prepare_chat_hard_reset_requires_clean_app_path() {
    run_nav_harness(
        "prepare_chat_hard_reset_clean",
        r#"
const env = makeNavEnv({ staleSteps: 0, cleanResult: "no" });
const r = JSON.parse(run(["prepare_chat", "301", "Carbon", "medium", "Chat", "https://gemini.google.com/u/1/app", "1", "reviewer-cn"]));
if (r.ok || r.error_code !== "WEB_TAB_URL_DRIFTED" || r.error !== "safari_hard_reset_not_clean") {
  throw new Error("expected safari_hard_reset_not_clean: " + JSON.stringify(r));
}
if (env.getModeOrModelCalls() !== 0) {
  throw new Error("must not touch mode/model after dirty hard reset: " + env.getModeOrModelCalls());
}
"#,
    );
}

#[test]
fn history_second_line_of_defense_skips_stale_samples() {
    run_nav_harness(
        "history_second_line_stale",
        r#"
const A = { count: 1, lastText: R1_JSON, domBusy: false, busyGenerating: false, pageAuthBlocked: false, stale: false };
const env = makeNavEnv({
  staleSteps: 0,
  historySeq: [A, { ...A, stale: true }, A, A],
});
const r = JSON.parse(run(["goto_url", "301", "https://gemini.google.com/u/1/app/r1slug", "1", "reviewer-cn", "1"]));
if (!r.ok || env.getHistoryReads() !== 4) {
  throw new Error("expected ok on 4th sample: " + JSON.stringify({ r, reads: env.getHistoryReads() }));
}
"#,
    );
}
