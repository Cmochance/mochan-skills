#!/bin/sh
# Fast (<40ms) read-only SessionStart workspace snapshot for Antigravity CLI.
# Fails open with {} on any unexpected error so session startup never blocks.

export PATH="/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$PATH"
export GIT_OPTIONAL_LOCKS=0

command -v jq >/dev/null 2>&1 || { printf '{}\n'; exit 0; }

INPUT=$(cat 2>/dev/null || true)
TARGET=$(printf '%s' "$INPUT" | jq -r '(.cwd // .workspacePaths[0] // empty)' 2>/dev/null || true)

if [ -z "$TARGET" ] || [ ! -d "$TARGET" ]; then
  printf '{}\n'
  exit 0
fi

is_ignored_entry() {
  case "$1" in
    .|..|.git|.build|target|node_modules|dist|build|__pycache__|.venv|.DS_Store|.pnpm-store)
      return 0 ;;
    *)
      return 1 ;;
  esac
}

GIT_ROOT=$(git -C "$TARGET" rev-parse --show-toplevel 2>/dev/null || true)

if [ -n "$GIT_ROOT" ]; then
  BRANCH=$(git -C "$TARGET" symbolic-ref --quiet --short HEAD 2>/dev/null || git -C "$TARGET" rev-parse --short HEAD 2>/dev/null || printf 'HEAD')
  STATUS_RAW=$(git -C "$TARGET" status --porcelain 2>/dev/null || true)
  if [ -n "$STATUS_RAW" ]; then
    DIRTY_COUNT=$(printf '%s\n' "$STATUS_RAW" | wc -l | tr -d ' ')
    DIRTY_SAMPLE=$(printf '%s\n' "$STATUS_RAW" | head -n 8 | awk '{printf "%s%s", (NR>1?"; ":""), $0}')
  else
    DIRTY_COUNT=0
    DIRTY_SAMPLE="clean"
  fi
  RECENT=$(git -C "$TARGET" --no-pager log -n 3 --oneline 2>/dev/null | awk '{printf "%s%s", (NR>1?" | ":""), $0}')

  TOP_ITEMS=""
  COUNT=0
  for p in "$GIT_ROOT"/*; do
    [ -e "$p" ] || continue
    base=${p##*/}
    is_ignored_entry "$base" && continue
    if [ -d "$p" ]; then
      item="${base}/"
    else
      item="$base"
    fi
    TOP_ITEMS="${TOP_ITEMS}${TOP_ITEMS:+ }${item}"
    COUNT=$((COUNT + 1))
    [ "$COUNT" -ge 22 ] && break
  done

  SNAP="[workspace snapshot] mode=git-repo root=${GIT_ROOT} branch=${BRANCH} dirty=${DIRTY_COUNT} (${DIRTY_SAMPLE})
top: ${TOP_ITEMS:-empty}
recent: ${RECENT:-none}"
else
  DIRS=""
  DIR_COUNT=0
  FILES=""
  FILE_COUNT=0
  for p in "$TARGET"/*; do
    [ -e "$p" ] || continue
    base=${p##*/}
    is_ignored_entry "$base" && continue
    if [ -d "$p" ]; then
      tags=""
      [ -e "$p/.git" ] && tags="${tags}${tags:+,}git"
      [ -f "$p/Package.swift" ] && tags="${tags}${tags:+,}Swift"
      [ -f "$p/Cargo.toml" ] && tags="${tags}${tags:+,}Rust"
      [ -f "$p/package.json" ] && tags="${tags}${tags:+,}Node"
      [ -f "$p/pyproject.toml" ] && tags="${tags}${tags:+,}Py"
      [ -f "$p/go.mod" ] && tags="${tags}${tags:+,}Go"
      if [ -n "$tags" ]; then
        item="${base}/[${tags}]"
      else
        item="${base}/"
      fi
      DIRS="${DIRS}${DIRS:+ }${item}"
      DIR_COUNT=$((DIR_COUNT + 1))
      [ "$DIR_COUNT" -ge 25 ] && break
    elif [ "$FILE_COUNT" -lt 10 ]; then
      case "$base" in
        AGENTS.md|GEMINI.md|CLAUDE.md|README.md|Makefile|Cargo.toml|Package.swift|package.json|pyproject.toml)
          FILES="${FILES}${FILES:+ }${base}"
          FILE_COUNT=$((FILE_COUNT + 1))
          ;;
      esac
    fi
  done

  COMBINED="${DIRS}${FILES:+ }${FILES}"
  SNAP="[workspace snapshot] mode=multi-dir cwd=${TARGET}
projects: ${COMBINED:-empty}"
fi

# Fast (<10ms) read-only hook health check across installed agy plugins.
# Emits 0 bytes when all referenced ./<path> hook binaries/scripts are executable.
# Reference: affaan-m/ECC@4adeee6 (scripts/config-health.py, MIT)
AGY_CFG="${AGY_CONFIG_DIR:-$HOME/.gemini/config}"
PLUGINS_DIR="${AGY_CFG}/plugins"
HOOK_WARNS=""
WARN_COUNT=0
if [ -d "$PLUGINS_DIR" ]; then
  for hfile in "$PLUGINS_DIR"/*/hooks.json; do
    [ -f "$hfile" ] || continue
    pdir=$(dirname "$hfile")
    pname=${pdir##*/}
    cmds=$(jq -r '.. | objects | select(.type? == "command" and (.command? | type == "string")) | .command' "$hfile" 2>/dev/null || true)
    [ -n "$cmds" ] || continue
    old_ifs=$IFS
    set -f
    IFS='
'
    for cmd_line in $cmds; do
      IFS=$old_ifs
      # Extract first token (command path) with noglob enabled; check only plugin-relative ./ paths.
      set -- $cmd_line
      rel_bin=$1
      case "$rel_bin" in
        ./*)
          full_bin="${pdir}/${rel_bin#./}"
          if [ ! -x "$full_bin" ]; then
            HOOK_WARNS="${HOOK_WARNS}${HOOK_WARNS:+; }${pname}:${rel_bin}"
            WARN_COUNT=$((WARN_COUNT + 1))
            [ "$WARN_COUNT" -ge 4 ] && break
          fi
          ;;
      esac
    done
    set +f
    IFS=$old_ifs
    [ "$WARN_COUNT" -ge 4 ] && break
  done
fi

if [ -n "$HOOK_WARNS" ]; then
  SNAP="${SNAP}
[warn] broken hook: ${HOOK_WARNS}"
fi

jq -cn --arg msg "$SNAP" '{injectSteps:[{systemMessage:{systemMessage:($msg[0:800])}}]}' 2>/dev/null || printf '{}\n'
