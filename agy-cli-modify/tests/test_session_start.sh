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

echo "PASS: agy-cli-modify session-start hook health check tests"
