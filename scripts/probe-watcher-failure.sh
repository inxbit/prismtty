#!/bin/bash
# Measurement only, never merged: loops the watcher failure test on a runner.
bin=$1
real=cli::pty::tests::watcher_failure_after_registration_restores_cleans_joins_and_returns_cause
set +e
echo "== system"; uname -r; nproc; ls -l /bin/sh
loop() { # label runs
  local label=$1 n=$2 i out fails=0 t0=$SECONDS
  for i in $(seq 1 "$n"); do
    out=$("$bin" --exact "$real" --nocapture --test-threads=1 2>&1)
    if ! echo "$out" | grep -q "test result: ok. 1 passed"; then
      fails=$((fails+1)); echo "--- $label failing run $i"; echo "$out" | grep -E "child_gone|panicked|did not|finished in|error" | head -8
    fi
  done
  echo "== $label: $fails of $n failed, $((SECONDS-t0)) s"
}
loop alone 300
echo "== starting load: the whole lib suite in a loop"
( while :; do "$bin" --test-threads=8 > /dev/null 2>&1; done ) &
load=$!
sleep 2
loop beside-the-suite 400
kill "$load" 2>/dev/null; wait "$load" 2>/dev/null
sleep 3
echo "== the whole lib suite, 12 runs, the test's result in each"
for i in $(seq 1 12); do
  out=$("$bin" --test-threads=4 2>&1)
  echo "run $i: $(echo "$out" | grep -E "watcher_failure_after_registration_restores.* \.\.\. " | sed 's/.*\.\.\. //') | $(echo "$out" | grep -E "^test result" | cut -c1-60)"
  echo "$out" | grep -E "^failures:|^    cli::|^    profile" | head -6
done
echo "== done"
