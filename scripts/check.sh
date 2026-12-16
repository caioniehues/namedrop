#!/bin/sh
# Deterministic local guardrail for namedrop (Rust + pi extension + mirrors + static rules).
# Modes:
#   sh scripts/check.sh               Full suite (pre-push / CI mirror)
#   sh scripts/check.sh --fast        Fmt, clippy, contract tests, pi extension, mirrors, static rules
#   sh scripts/check.sh --static-only Fmt, pi typecheck, mirrors, static rules (pre-commit)
set -eu

# Git hooks export GIT_DIR and friends. Tests that run git in temp repos would
# inherit them and commit into this repository, so drop them before anything runs.
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars)

MODE="full"
case "${1:-}" in
  "") ;;
  --fast) MODE="fast" ;;
  --static-only) MODE="static" ;;
  *)
    echo "Usage: sh scripts/check.sh [--fast | --static-only]" >&2
    exit 64
    ;;
esac

REPO_ROOT="$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

echo "[1/7] cargo fmt --check"
cargo fmt --all -- --check

if [ "$MODE" != "static" ]; then
  echo "[2/7] cargo clippy --all-targets --all-features -- -D warnings"
  cargo clippy --all-targets --all-features -- -D warnings
fi

if [ "$MODE" = "full" ]; then
  echo "[3/7] cargo test --all-targets --all-features (isolated from live Rex)"
  env -u REX_BLOCK -u XDG_RUNTIME_DIR cargo test --all-targets --all-features -- -q

  echo "[4/7] cargo test --doc"
  env -u REX_BLOCK -u XDG_RUNTIME_DIR cargo test --doc
elif [ "$MODE" = "fast" ]; then
  echo "[3/7] cargo test --test integrations (fast contract check)"
  env -u REX_BLOCK -u XDG_RUNTIME_DIR cargo test --test integrations -- -q
fi

echo "[5/7] pi extension tests & typecheck"
(
  cd "$REPO_ROOT/integrations/pi-extension"
  if [ "$MODE" != "static" ]; then
    npm test
  fi
  if command -v tsc >/dev/null 2>&1; then
    npm run typecheck
  else
    echo "note: tsc not on PATH; skipping pi-extension typecheck" >&2
  fi
)

echo "[6/7] skill & reference mirror parity"
diff -ru integrations/references integrations/agy-plugin/skills/namedrop/references
diff -u integrations/skills/namedrop-doctor/SKILL.md integrations/agy-plugin/skills/namedrop-doctor/SKILL.md
diff -u integrations/skills/namedrop-orchestrate/SKILL.md integrations/agy-plugin/skills/namedrop-orchestrate/SKILL.md

echo "[7/7] deterministic static guardrails (module size, allow attrs, skills, ts escapes)"
python3 - "$REPO_ROOT" <<'PY'
import os, re, sys

root = sys.argv[1]
errors = []

SIZE_GUARDED = [
    "src/mcp.rs",
    "src/ipc.rs",
    "src/ipc/tools.rs",
    "src/delivery.rs",
    "src/agy_hook.rs",
]
ALLOW_GUARDED = SIZE_GUARDED + [
    "src/rex_bridge.rs",
    "src/mux/rex.rs",
]

for rel in SIZE_GUARDED:
    path = os.path.join(root, rel)
    if not os.path.exists(path):
        continue
    with open(path, encoding="utf-8") as fh:
        lines = fh.readlines()
    if len(lines) > 2000:
        errors.append(f"{rel}: {len(lines)} lines exceeds 2000-line module limit")
    for idx, line in enumerate(lines, 1):
        if re.match(r"\s*#\[cfg\(test\)\]\s*$", line) and idx < len(lines) and "mod tests {" in lines[idx]:
            inline_len = len(lines) - idx + 1
            if inline_len > 300:
                errors.append(f"{rel}:{idx}: inline #[cfg(test)] block is {inline_len} lines (>300); move to sibling tests.rs")

for rel in ALLOW_GUARDED:
    path = os.path.join(root, rel)
    if not os.path.exists(path):
        continue
    with open(path, encoding="utf-8") as fh:
        for idx, line in enumerate(fh, 1):
            if re.search(r"#!?\[allow\(", line):
                errors.append(f"{rel}:{idx}: use #[expect(..., reason = \"...\")] instead of bare #[allow(...)]")

if errors:
    for err in errors:
        print(f"error: {err}", file=sys.stderr)
    sys.exit(1)
print("static Rust guardrails ok")
PY

VALIDATE_SKILLS="${HOME:-}/.pi/agent/skills/writing/writing-for-agents/scripts/validate-skills.py"
if [ -f "$VALIDATE_SKILLS" ]; then
  python3 "$VALIDATE_SKILLS" --root "$REPO_ROOT/integrations/agy-plugin/skills"
fi

DIFF_ESCAPES="${HOME:-}/.pi/agent/skills/code/typescript/scripts/diff-escapes.sh"
if [ -f "$DIFF_ESCAPES" ]; then
  bash "$DIFF_ESCAPES" HEAD
fi

echo "All checks passed ($MODE)."
