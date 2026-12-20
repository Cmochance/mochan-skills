use std::process::Command;

use ar_route::safari_jxa_script::SAFARI_JXA_DISPATCH_SCRIPT;

fn run_js_harness(label: &str, iife_body: &str) {
    let node_runner = format!("console.log({iife_body});");
    let verify = |runner: &str, out: std::process::Output| {
        assert!(
            out.status.success(),
            "{label} ({runner}) failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("OK"),
            "{label} ({runner}) missing OK"
        );
    };
    match Command::new("node").args(["-e", &node_runner]).output() {
        Ok(out) => verify("node", out),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if cfg!(target_os = "macos") {
                let out = Command::new("/usr/bin/osascript")
                    .args(["-l", "JavaScript", "-e", iife_body])
                    .output()
                    .expect("osascript fallback on macOS");
                verify("osascript", out);
            } else if std::env::var_os("GITHUB_ACTIONS").is_some() {
                panic!("node is required in GITHUB_ACTIONS CI for {label}: {err}");
            } else {
                eprintln!("skipping {label} in non-macOS/non-CI sandbox without node");
            }
        }
        Err(err) => panic!("failed running node for {label}: {err}"),
    }
}

fn safari_jxa_body_without_objc() -> String {
    SAFARI_JXA_DISPATCH_SCRIPT
        .strip_prefix("ObjC.import(\"Foundation\");")
        .expect("SAFARI_JXA_DISPATCH_SCRIPT must start with ObjC.import")
        .to_string()
}

fn common_harness_prelude(js_script: &str) -> String {
    format!(
        r#"
const delay = () => {{}};
const ObjC = {{ import() {{}}, unwrap: x => x }};
let __mockSafari = null;
function Application() {{ return __mockSafari; }}
{js_script}

function makeMockNode(opts) {{
  const attrs = Object.assign({{}}, (opts && opts.attrs) || {{}});
  const descendantCount = (opts && opts.descendantCount) || 0;
  let innerTextVal = (opts && opts.innerText) || "";
  const node = {{
    parentElement: null,
    focused: false,
    dispatchedEvents: [],
    get innerText() {{ return innerTextVal; }},
    set innerText(v) {{ innerTextVal = String(v); }},
    get textContent() {{ return innerTextVal; }},
    set textContent(v) {{ innerTextVal = String(v); }},
    getAttribute(k) {{ return Object.prototype.hasOwnProperty.call(attrs, k) ? attrs[k] : null; }},
    setAttribute(k, v) {{ attrs[k] = String(v); }},
    closest() {{ return null; }},
    focus() {{ this.focused = true; }},
    dispatchEvent(ev) {{ this.dispatchedEvents.push(ev); return true; }},
    querySelectorAll(sel) {{
      if (sel === "*") return {{ length: descendantCount }};
      return [];
    }},
  }};
  return node;
}}

function runPrepareComposer(spec) {{
  const userQueries = (spec.userQueries || []).map(makeMockNode);
  const modelResponses = (spec.modelResponses || []).map(makeMockNode);
  const fallbackModels = (spec.fallbackModels || []).map(makeMockNode);
  const attachments = (spec.attachments || []).map(label => makeMockNode({{ innerText: label, attrs: {{ "aria-label": label }} }}));
  const composer = spec.composer === null ? null : makeMockNode(spec.composer || {{}});
  const execDeleteClears = spec.execDeleteClears !== false;
  let execDeleteCalls = 0;

  const doc = {{
    querySelector(sel) {{
      if (sel === '[contenteditable="true"]') return composer;
      return null;
    }},
    querySelectorAll(sel) {{
      if (sel === "user-query") return userQueries;
      if (sel === "model-response") return modelResponses;
      if (sel === 'message-content, [data-message-author-role="model"]') return fallbackModels;
      if (sel.includes("uploader-file-preview")) return attachments;
      return [];
    }},
    createRange() {{
      return {{ selectNodeContents() {{}} }};
    }},
    execCommand(cmd) {{
      if (cmd === "delete") {{
        execDeleteCalls++;
        if (execDeleteClears && composer) composer.innerText = "";
        return true;
      }}
      return false;
    }},
  }};

  const win = {{
    getSelection() {{
      return {{ removeAllRanges() {{}}, addRange() {{}} }};
    }},
  }};

  function MockInputEvent(type, init) {{
    this.type = type;
    this.init = init || {{}};
  }}

  const rawTab = {{
    url: () => "https://gemini.google.com/u/1/app/projectslug",
  }};
  const safari = {{
    running: () => true,
    windows: () => [{{ id: () => 501, tabs: () => [rawTab] }}],
    doJavaScript(code) {{
      const s = String(code);
      if (s.includes("pageAuthBlocked")) {{
        return JSON.stringify({{
          hasUi: true,
          pageAuthBlocked: false,
          emails: ["reviewer-cn@example.com"],
          busyGenerating: false,
        }});
      }}
      return new Function("document", "window", "InputEvent", "return (" + s + ");")(doc, win, MockInputEvent);
    }},
  }};
  __mockSafari = safari;

  const invoke = () => JSON.parse(run([
    "prepare_composer",
    "501",
    spec.fname || "",
    "1",
    "reviewer-cn",
    "projectslug",
  ]));

  const res = invoke();
  return {{ res, invoke, userQueries, modelResponses, fallbackModels, composer, getExecDeleteCalls: () => execDeleteCalls }};
}}
"#
    )
}

#[test]
fn prepare_composer_folds_prior_turns_idempotently_and_keeps_latest_turn_and_composer_visible() {
    let js_script = safari_jxa_body_without_objc();
    let prelude = common_harness_prelude(&js_script);
    run_js_harness(
        "chx158_regular_multi_turn_fold",
        &format!(
            r#"(() => {{
{prelude}
const ctx = runPrepareComposer({{
  fname: "review-bundle.md",
  attachments: ["review-bundle.md"],
  userQueries: [{{}}, {{}}, {{}}, {{}}, {{}}],
  modelResponses: [
    {{ descendantCount: 180 }},
    {{ descendantCount: 240 }},
    {{ descendantCount: 320 }},
    {{ descendantCount: 410 }},
    {{ descendantCount: 700 }},
  ],
  composer: {{ innerText: "" }},
}});

if (!ctx.res.ok || ctx.res.queryCountBefore !== 5 || ctx.res.modelCountBefore !== 5) {{
  throw new Error("unexpected result: " + JSON.stringify(ctx.res));
}}

for (let i = 0; i < 4; i++) {{
  if (ctx.userQueries[i].getAttribute("aria-hidden") !== "true") {{
    throw new Error("expected user-query[" + i + "] aria-hidden=true");
  }}
  if (ctx.modelResponses[i].getAttribute("aria-hidden") !== "true") {{
    throw new Error("expected model-response[" + i + "] aria-hidden=true");
  }}
}}
if (ctx.userQueries[4].getAttribute("aria-hidden") !== null) {{
  throw new Error("latest user-query must stay accessible");
}}
if (ctx.modelResponses[4].getAttribute("aria-hidden") !== null) {{
  throw new Error("latest model-response with <= 700 descendants must stay accessible");
}}
if (ctx.composer.getAttribute("aria-hidden") !== null) {{
  throw new Error("composer must never be aria-hidden");
}}

// Calling prepare_composer a second time must be idempotent
const res2 = ctx.invoke();
if (!res2.ok || res2.queryCountBefore !== 5 || res2.modelCountBefore !== 5) {{
  throw new Error("second invoke failed: " + JSON.stringify(res2));
}}
if (ctx.modelResponses[4].getAttribute("aria-hidden") !== null || ctx.composer.getAttribute("aria-hidden") !== null) {{
  throw new Error("second invoke unexpectedly hid latest turn or composer");
}}

return "OK";
}})()"#
        ),
    );
}

#[test]
fn prepare_composer_folds_oversized_latest_model_response_above_700_descendants() {
    let js_script = safari_jxa_body_without_objc();
    let prelude = common_harness_prelude(&js_script);
    run_js_harness(
        "chx158_oversized_tail_fold",
        &format!(
            r#"(() => {{
{prelude}
const ctx = runPrepareComposer({{
  userQueries: [{{}}, {{}}, {{}}],
  modelResponses: [
    {{ descendantCount: 120 }},
    {{ descendantCount: 250 }},
    {{ descendantCount: 701 }},
  ],
  composer: {{ innerText: "" }},
}});

if (!ctx.res.ok || ctx.res.queryCountBefore !== 3 || ctx.res.modelCountBefore !== 3) {{
  throw new Error("unexpected result: " + JSON.stringify(ctx.res));
}}

for (let i = 0; i < 3; i++) {{
  if (ctx.modelResponses[i].getAttribute("aria-hidden") !== "true") {{
    throw new Error("expected model-response[" + i + "] aria-hidden=true when tail > 700");
  }}
}}
if (ctx.userQueries[0].getAttribute("aria-hidden") !== "true" || ctx.userQueries[1].getAttribute("aria-hidden") !== "true") {{
  throw new Error("prior user-query nodes must be folded");
}}
if (ctx.userQueries[2].getAttribute("aria-hidden") !== null) {{
  throw new Error("latest user-query should remain visible");
}}
if (ctx.composer.getAttribute("aria-hidden") !== null) {{
  throw new Error("composer must never be aria-hidden");
}}

// Even a single oversized model-response (> 700 descendants) should fold itself
const singleHuge = runPrepareComposer({{
  userQueries: [{{}}],
  modelResponses: [{{ descendantCount: 850 }}],
  composer: {{ innerText: "" }},
}});
if (!singleHuge.res.ok || singleHuge.res.modelCountBefore !== 1) {{
  throw new Error("single huge failed: " + JSON.stringify(singleHuge.res));
}}
if (singleHuge.modelResponses[0].getAttribute("aria-hidden") !== "true") {{
  throw new Error("single oversized model-response must be folded");
}}

return "OK";
}})()"#
        ),
    );
}

#[test]
fn prepare_composer_fallback_message_content_selector_folds_and_counts_accurately() {
    let js_script = safari_jxa_body_without_objc();
    let prelude = common_harness_prelude(&js_script);
    run_js_harness(
        "chx158_fallback_selector_fold",
        &format!(
            r#"(() => {{
{prelude}
const normal = runPrepareComposer({{
  userQueries: [{{}}, {{}}, {{}}],
  modelResponses: [],
  fallbackModels: [
    {{ descendantCount: 90 }},
    {{ descendantCount: 150 }},
    {{ descendantCount: 300 }},
  ],
  composer: {{ innerText: "" }},
}});

if (!normal.res.ok || normal.res.queryCountBefore !== 3 || normal.res.modelCountBefore !== 3) {{
  throw new Error("fallback normal unexpected result: " + JSON.stringify(normal.res));
}}
if (normal.fallbackModels[0].getAttribute("aria-hidden") !== "true" || normal.fallbackModels[1].getAttribute("aria-hidden") !== "true") {{
  throw new Error("prior fallback message-content nodes must be folded");
}}
if (normal.fallbackModels[2].getAttribute("aria-hidden") !== null) {{
  throw new Error("latest fallback message-content <= 700 must remain visible");
}}

const hugeTail = runPrepareComposer({{
  userQueries: [{{}}, {{}}],
  modelResponses: [],
  fallbackModels: [
    {{ descendantCount: 100 }},
    {{ descendantCount: 701 }},
  ],
  composer: {{ innerText: "" }},
}});
if (!hugeTail.res.ok || hugeTail.res.modelCountBefore !== 2) {{
  throw new Error("fallback hugeTail unexpected result: " + JSON.stringify(hugeTail.res));
}}
if (hugeTail.fallbackModels[0].getAttribute("aria-hidden") !== "true" || hugeTail.fallbackModels[1].getAttribute("aria-hidden") !== "true") {{
  throw new Error("fallback message-content tail > 700 must also fold");
}}

return "OK";
}})()"#
        ),
    );
}

#[test]
fn prepare_composer_first_turn_empty_and_guards_remain_side_effect_free() {
    let js_script = safari_jxa_body_without_objc();
    let prelude = common_harness_prelude(&js_script);
    run_js_harness(
        "chx158_empty_and_guard_boundaries",
        &format!(
            r#"(() => {{
{prelude}
// 1) 0 turns + dirty draft cleared via fallback textContent + InputEvent
const empty = runPrepareComposer({{
  fname: "bundle.md",
  attachments: ["bundle.md"],
  userQueries: [],
  modelResponses: [],
  composer: {{ innerText: "stale draft" }},
  execDeleteClears: false,
}});
if (!empty.res.ok || empty.res.queryCountBefore !== 0 || empty.res.modelCountBefore !== 0) {{
  throw new Error("empty session unexpected result: " + JSON.stringify(empty.res));
}}
if (empty.composer.innerText !== "" || empty.composer.dispatchedEvents.length !== 1) {{
  throw new Error("draft clear fallback failed");
}}
if (empty.composer.getAttribute("aria-hidden") !== null) {{
  throw new Error("composer must not be aria-hidden");
}}

// 2) 1 turn (<= 700 descendants) -> no aria-hidden set
const single = runPrepareComposer({{
  userQueries: [{{}}],
  modelResponses: [{{ descendantCount: 500 }}],
  composer: {{ innerText: "draft" }},
}});
if (!single.res.ok || single.res.queryCountBefore !== 1 || single.res.modelCountBefore !== 1) {{
  throw new Error("single turn unexpected result: " + JSON.stringify(single.res));
}}
if (single.userQueries[0].getAttribute("aria-hidden") !== null || single.modelResponses[0].getAttribute("aria-hidden") !== null) {{
  throw new Error("single turn <= 700 must not be hidden");
}}
if (single.getExecDeleteCalls() !== 1 || single.composer.innerText !== "") {{
  throw new Error("single turn draft clear failed");
}}

// 3) Missing attachment returns SAFARI_ATTACHMENT_LOST before folding anything
const missingAttach = runPrepareComposer({{
  fname: "expected.md",
  attachments: [],
  userQueries: [{{}}, {{}}],
  modelResponses: [{{ descendantCount: 100 }}, {{ descendantCount: 800 }}],
  composer: {{ innerText: "" }},
}});
if (missingAttach.res.ok || missingAttach.res.error_code !== "SAFARI_ATTACHMENT_LOST") {{
  throw new Error("expected SAFARI_ATTACHMENT_LOST: " + JSON.stringify(missingAttach.res));
}}
if (missingAttach.modelResponses[0].getAttribute("aria-hidden") !== null || missingAttach.modelResponses[1].getAttribute("aria-hidden") !== null) {{
  throw new Error("failed attachment check must not mutate aria-hidden");
}}

// 4) Missing composer returns SAFARI_PROMPT_INSERT_FAILED before folding anything
const noComposer = runPrepareComposer({{
  userQueries: [{{}}, {{}}],
  modelResponses: [{{ descendantCount: 100 }}, {{ descendantCount: 800 }}],
  composer: null,
}});
if (noComposer.res.ok || noComposer.res.error_code !== "SAFARI_PROMPT_INSERT_FAILED") {{
  throw new Error("expected SAFARI_PROMPT_INSERT_FAILED: " + JSON.stringify(noComposer.res));
}}
if (noComposer.modelResponses[0].getAttribute("aria-hidden") !== null) {{
  throw new Error("missing composer must not mutate aria-hidden");
}}

return "OK";
}})()"#
        ),
    );
}
