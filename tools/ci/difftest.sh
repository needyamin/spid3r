#!/usr/bin/env bash
# Differential test: run every examples/*.matrix on the tree-walk interpreter
# and the bytecode VM, plus a compile->exec round-trip, and diff the output.
set -u
cd "$(dirname "$0")/../.."
BIN=target/debug/spid3r.exe
TMO=40            # per-invocation timeout (seconds) so a hang can't stall CI
OUT=/tmp/difftest
mkdir -p "$OUT"
fail=0
# Always close stdin. examples/server_report.matrix streams read_line() until
# EOF; when the harness inherits an open stdin pipe (CI, background shells),
# tree/vm/exec all block until TMO and the gate reports fake timeouts. Closing
# stdin matches tools/ci/native_diff.sh and gives all three engines the same EOF.
for f in examples/*.matrix; do
  base=$(basename "$f" .matrix)
  echo "  ... $base"
  if grep -q "fn main" "$f"; then
    timeout $TMO "$BIN" run --engine tree "$f" </dev/null > "$OUT/${base}.tree" 2>&1
    tcode=$?
    timeout $TMO "$BIN" run --engine vm   "$f" </dev/null > "$OUT/${base}.vm"   2>&1
    vcode=$?
    # Compile co-located with the source (mirrors `default_matrixc`) so that
    # module resolution during `exec` finds sibling modules like `math_util`.
    mcpath="examples/${base}.matrixc"
    timeout $TMO "$BIN" compile "$f" -o "$mcpath" </dev/null >/dev/null 2>&1
    timeout $TMO "$BIN" exec "$mcpath" </dev/null > "$OUT/${base}.exec.raw" 2>&1
    ecode=$?
    # VM-02 emits a one-line stderr advisory when running unsigned .matrixc without --untrusted/--sandbox.
    sed '/^note: .* is executable bytecode, not passive data; the SHA-256 checksum is integrity-only/d' "$OUT/${base}.exec.raw" > "$OUT/${base}.exec"
    rm -f "$mcpath" "$OUT/${base}.exec.raw"
    [ "$tcode" = 124 ] && { echo "TIMEOUT tree $base"; fail=1; }
    [ "$vcode" = 124 ] && { echo "TIMEOUT vm   $base"; fail=1; }
    [ "$ecode" = 124 ] && { echo "TIMEOUT exec $base"; fail=1; }
    if ! diff -q "$OUT/${base}.tree" "$OUT/${base}.vm" >/dev/null; then
      echo "DIFF tree<->vm   : $base (tree_exit=$tcode vm_exit=$vcode)"
      fail=1
    fi
    if ! diff -q "$OUT/${base}.tree" "$OUT/${base}.exec" >/dev/null; then
      echo "DIFF tree<->exec : $base (exec_exit=$ecode)"
      fail=1
    fi
  else
    timeout $TMO "$BIN" check "$f" </dev/null >/dev/null 2>&1 || { echo "CHECK FAIL: $base"; fail=1; }
  fi
done
for f in benchmarks/spid3r/kernels/*.matrix; do
  [ -e "$f" ] || continue
  base=$(basename "$f" .matrix)
  echo "  ... kernel/$base"
  timeout $TMO "$BIN" run --engine tree "$f" </dev/null > "$OUT/k_${base}.tree" 2>&1
  tcode=$?
  timeout $TMO "$BIN" run --engine vm --jit=off "$f" </dev/null > "$OUT/k_${base}.vmoff" 2>&1
  voffcode=$?
  timeout $TMO "$BIN" run --engine vm --jit=auto "$f" </dev/null > "$OUT/k_${base}.vmauto" 2>&1
  vautocode=$?
  mcpath="$OUT/k_${base}.matrixc"
  timeout $TMO "$BIN" compile "$f" -o "$mcpath" </dev/null >/dev/null 2>&1
  timeout $TMO "$BIN" exec "$mcpath" </dev/null > "$OUT/k_${base}.exec.raw" 2>&1
  ecode=$?
  # VM-02 emits a one-line stderr advisory when running unsigned .matrixc without --untrusted/--sandbox.
  sed '/^note: .* is executable bytecode, not passive data; the SHA-256 checksum is integrity-only/d' "$OUT/k_${base}.exec.raw" > "$OUT/k_${base}.exec"
  rm -f "$mcpath" "$OUT/k_${base}.exec.raw"
  [ "$tcode" = 124 ] && { echo "TIMEOUT tree kernel/$base"; fail=1; }
  [ "$voffcode" = 124 ] && { echo "TIMEOUT vm-off kernel/$base"; fail=1; }
  [ "$vautocode" = 124 ] && { echo "TIMEOUT vm-auto kernel/$base"; fail=1; }
  [ "$ecode" = 124 ] && { echo "TIMEOUT exec kernel/$base"; fail=1; }
  if ! diff -q "$OUT/k_${base}.tree" "$OUT/k_${base}.vmoff" >/dev/null; then
    echo "DIFF tree<->vm-off : kernel/$base (tree_exit=$tcode vmoff_exit=$voffcode)"
    fail=1
  fi
  if ! diff -q "$OUT/k_${base}.tree" "$OUT/k_${base}.vmauto" >/dev/null; then
    echo "DIFF tree<->vm-auto : kernel/$base (tree_exit=$tcode vmauto_exit=$vautocode)"
    fail=1
  fi
  if ! diff -q "$OUT/k_${base}.tree" "$OUT/k_${base}.exec" >/dev/null; then
    echo "DIFF tree<->exec : kernel/$base (exec_exit=$ecode)"
    fail=1
  fi
done
if [ "$fail" -eq 0 ]; then
  echo "ALL EXAMPLES MATCH (tree == vm == exec; + kernels verified)"
else
  echo "FAILURES DETECTED"
fi
exit $fail
