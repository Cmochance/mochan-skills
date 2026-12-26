#!/bin/sh
set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
HOOK="$SCRIPT_DIR/scripts/session-start.sh"
TMPDIR=$(mktemp -d /tmp/agy-cli-modify-test.XXXXXX)
trap 'rm -rf "$TMPDIR"' EXIT INT TERM

mkdir -p "$TMPDIR/ws" "$TMPDIR/cfg/plugins/good-plug/bin" "$TMPDIR/cfg/plugins/bad-plug"
cat > "$TMPDIR/cfg/plugins/good-plug/bin/run.sh" <<'EOF'
#!/bin/sh
exit 0
EOF
chmod +x "$TMPDIR/cfg/plugins/good-plug/bin/run.sh"

cat > "$TMPDIR/cfg/plugins/good-plug/hooks.json" <<'EOF'
{"g":{"PreToolUse":[{"type":"command","command":"./bin/run.sh","timeout":2}]}}
EOF

# 1. Healthy plugin directory -> zero [warn] bytes
OUT_OK=$(printf '{"cwd":"%s"}' "$TMPDIR/ws" | AGY_CONFIG_DIR="$TMPDIR/cfg" sh "$HOOK")
case "$OUT_OK" in
  *"[warn] broken hook"*)
    echo "FAIL: unexpected broken hook warning in healthy setup: $OUT_OK" >&2
    exit 1
    ;;
esac

# 2. Add broken plugin hook -> must emit [warn] broken hook: bad-plug:./bin/missing-bin
cat > "$TMPDIR/cfg/plugins/bad-plug/hooks.json" <<'EOF'
{"b":{"PreToolUse":[{"type":"command","command":"./bin/missing-bin --flag","timeout":2}]}}
EOF

OUT_BAD=$(printf '{"cwd":"%s"}' "$TMPDIR/ws" | AGY_CONFIG_DIR="$TMPDIR/cfg" sh "$HOOK")
case "$OUT_BAD" in
  *"[warn] broken hook: bad-plug:./bin/missing-bin"*)
    ;;
  *)
    echo "FAIL: expected broken hook warning, got: $OUT_BAD" >&2
    exit 1
    ;;
esac

# 3. Rules tiered research routing contract, cross-env command hygiene, line/byte budget, and version sync
RULES_FILE="$SCRIPT_DIR/rules/AGENTS.md"
RULE_L3=$(sed -n '3p' "$RULES_FILE")
RULE_L5=$(sed -n '5p' "$RULES_FILE")
RULE_L6=$(sed -n '6p' "$RULES_FILE")

if ! printf '%s\n' "$RULE_L3" | grep -Fq '留意任务轻重，轻量任务适度排查分析，避免过度深挖。'; then
  echo "FAIL: rules/AGENTS.md line 3 missing light-task depth hint" >&2
  exit 1
fi

if ! printf '%s\n' "$RULE_L5" | grep -Fq '宿主配置有专职只读调研代理/Bot（如 Orca `bot:architect`）时优先委派该专职代理归档带源报告'; then
  echo "FAIL: rules/AGENTS.md line 5 missing host specialized research Bot routing clause" >&2
  exit 1
fi

if ! printf '%s\n' "$RULE_L5" | grep -Fq '纯 CLI 无外部专职调研代理时回退内置 `research` 子代理'; then
  echo "FAIL: rules/AGENTS.md line 5 missing pure-CLI research subagent fallback clause" >&2
  exit 1
fi

if grep -Fq '；广域多文件摸底交给 `research` 子代理，仅带回' "$RULES_FILE"; then
  echo "FAIL: rules/AGENTS.md still contains legacy unconditional research subagent phrase" >&2
  exit 1
fi

if ! printf '%s\n' "$RULE_L6" | grep -Fq '跨环境命令防错与输出限流'; then
  echo "FAIL: rules/AGENTS.md line 6 missing cross-env command hygiene heading" >&2
  exit 1
fi

if ! printf '%s\n' "$RULE_L6" | grep -Fq '避免在 `-c` 单行字符串里多层转义'; then
  echo "FAIL: rules/AGENTS.md line 6 missing avoid nested -c escaping clause" >&2
  exit 1
fi

if ! printf '%s\n' "$RULE_L6" | grep -Fq '不凭印象盲猜'; then
  echo "FAIL: rules/AGENTS.md line 6 missing do-not-guess-flags clause" >&2
  exit 1
fi

if grep -Fq 'macOS `zsh` 与输出限流' "$RULES_FILE"; then
  echo "FAIL: rules/AGENTS.md must not hardcode macOS zsh command clause" >&2
  exit 1
fi

if grep -Fq '阶段切换用 Handoff' "$RULES_FILE"; then
  echo "FAIL: rules/AGENTS.md must not retain legacy Handoff clause" >&2
  exit 1
fi

RULE_LINES=$(wc -l < "$RULES_FILE" | tr -d ' ')
if ! [ "$RULE_LINES" -eq 8 ]; then
  echo "FAIL: rules/AGENTS.md must be strictly 8 lines, got $RULE_LINES" >&2
  exit 1
fi

RULE_BYTES=$(wc -c < "$RULES_FILE" | tr -d ' ')
if ! [ "$RULE_BYTES" -le 1900 ]; then
  echo "FAIL: rules/AGENTS.md UTF-8 byte count exceeds 1900 budget, got $RULE_BYTES" >&2
  exit 1
fi

PLUGIN_VERSION=$(jq -r '.version' "$SCRIPT_DIR/plugin.json")
if [ "$PLUGIN_VERSION" != "1.2.2" ]; then
  echo "FAIL: plugin.json version expected 1.2.2, got $PLUGIN_VERSION" >&2
  exit 1
fi

if ! grep -Fq '（v1.2.2）' "$SCRIPT_DIR/README.md"; then
  echo "FAIL: README.md missing version heading （v1.2.2）" >&2
  exit 1
fi

if grep -Fq '阶段 Handoff' "$SCRIPT_DIR/README.md"; then
  echo "FAIL: README.md must not retain legacy 阶段 Handoff wording" >&2
  exit 1
fi

if ! grep -Fq 'rtk-ai/rtk (https://github.com/rtk-ai/rtk), Apache-2.0 License' "$SCRIPT_DIR/NOTICE"; then
  echo "FAIL: NOTICE must label rtk-ai/rtk as Apache-2.0" >&2
  exit 1
fi

if grep -Fq 'rtk-ai/rtk (https://github.com/rtk-ai/rtk), MIT License' "$SCRIPT_DIR/NOTICE"; then
  echo "FAIL: NOTICE must not label rtk-ai/rtk as MIT" >&2
  exit 1
fi

echo "PASS: agy-cli-modify session-start hook & rules contract tests"
