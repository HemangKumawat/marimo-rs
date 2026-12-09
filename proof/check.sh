#!/usr/bin/env bash
set -euo pipefail

LEAN_BIN="${LEAN_BIN:-$HOME/.elan/bin/lean}"
if [[ ! -x "$LEAN_BIN" ]]; then
  LEAN_BIN="$(command -v lean || true)"
fi
if [[ -z "$LEAN_BIN" || ! -x "$LEAN_BIN" ]]; then
  echo "FAIL: lean binary not found" >&2
  exit 1
fi

PROOF_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BUILD_DIR="$PROOF_DIR/.build"
mkdir -p "$BUILD_DIR"
cd "$PROOF_DIR"

echo "marimo-rs Lean 4 Verification Gate ($("$LEAN_BIN" --version | head -n1))"

checked=0
theorems=0
for f in *.lean; do
  [[ -e "$f" ]] || continue
  base="$f"
  mod="${base%.lean}"
  if ! out="$(LEAN_PATH="$BUILD_DIR" "$LEAN_BIN" -R "$PROOF_DIR" -o "$BUILD_DIR/$mod.olean" "$f" 2>&1)"; then
    echo "FAIL [$base]: Lean kernel rejected proof!" >&2
    echo "$out" >&2
    exit 1
  fi
  if echo "$out" | grep -qE '\bsorryAx\b|declaration uses '\''sorry'\'''; then
    echo "FAIL [$base]: contains sorry / sorryAx!" >&2
    exit 1
  fi
  if echo "$out" | grep -q 'warning:'; then
    echo "FAIL [$base]: warnings present!" >&2
    echo "$out" >&2
    exit 1
  fi
  cnt="$(echo "$out" | grep -cE "depends on axioms:|does not depend on any axioms" || true)"
  theorems=$((theorems + cnt))
  checked=$((checked + 1))
  echo "  PASS [$base] ($cnt theorems, 0 sorryAx, 0 warnings)"
done

echo "ALL PASS: $checked modules, $theorems kernel-checked theorems."
