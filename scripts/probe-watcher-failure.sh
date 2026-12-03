#!/bin/bash
# Diagnostic only, never merged: loops the watcher failure probe on a runner.
bin=$1
probe=cli::pty::tests::watcher_failure_after_child_registration_probe
real=cli::pty::tests::watcher_failure_after_registration_restores_cleans_joins_and_returns_cause
state="watcher_failure_after_child_registration_probe:active EOF"
set +e
echo "== system"
uname -r; nproc; ls -l /bin/sh; (sleep --version 2>&1 | head -1); ps -o pid,ppid,comm -p 1
echo "ancestors of this shell:"; p=$$; while [ -n "$p" ] && [ "$p" -gt 0 ]; do ps -o pid=,ppid=,comm= -p "$p"; p=$(ps -o ppid= -p "$p" | tr -d ' '); done
grep -i "sigign\|sigcgt\|sigblk" /proc/$$/status

phase() { # label runs [delay]
  local label=$1 n=$2 delay=${3:-0} i
  : > "$label.txt"
  for i in $(seq 1 "$n"); do
    PRISMTTY_PROBE_DELAY_MS=$delay PRISMTTY_UNIT_TEST_PROBE=$state "$bin" --exact "$probe" --nocapture --test-threads=1 2>&1 \
      | grep -E "^DIAG|panicked|FAILED|error:" >> "$label.txt"
  done
  echo "== $label: runs $n delay ${delay} ms"
  echo "gone=true:  $(grep -c '^DIAG gone=true' "$label.txt")"
  echo "gone=false: $(grep -c '^DIAG gone=false' "$label.txt")"
  echo "still there after the wait (the test's own result): $(grep -c 'waited=false' "$label.txt")"
  echo "longest wait in microseconds: $(sed -n 's/.* after_us=\([0-9]*\).*/\1/p' "$label.txt" | sort -n | tail -1)"
  echo "other lines: $(grep -vc '^DIAG' "$label.txt")"
  echo "cleanup_ms under 500: $(grep -E -c 'cleanup_ms=[0-9]{1,2} |cleanup_ms=[1-4][0-9]{2} ' "$label.txt")"
  echo "members right after cleanup, counted:"; sed -n 's/.* members=\[\([^]]*\)\].*/\1/p' "$label.txt" | sed 's/[0-9][0-9]*:/N:/g; s/ppid[0-9][0-9]*/ppidN/g' | sort | uniq -c | sort -rn | head -8
  echo "before the failure, counted:"; sed -n 's/.* before=\[\([^]]*\)\].*/\1/p' "$label.txt" | sed 's/[0-9][0-9]*:/N:/g; s/ppid[0-9][0-9]*/ppidN/g' | sort | uniq -c | sort -rn | head -8
  echo "first 3 lines:"; head -3 "$label.txt"
  echo "gone=false lines (at most 5):"; grep '^DIAG gone=false' "$label.txt" | head -5
  echo "every waited=false line:"; grep 'waited=false' "$label.txt" | head -40
  echo "non-DIAG lines (at most 10):"; grep -v '^DIAG' "$label.txt" | head -10
}

phase alone 400

echo "== starting load: the whole lib suite in a loop"
( while :; do "$bin" --test-threads=8 > /dev/null 2>&1; done ) &
load=$!
sleep 2
phase loaded 400

echo "== the real test under load, 400 runs"
fails=0
for i in $(seq 1 400); do
  out=$("$bin" --exact "$real" --nocapture --test-threads=1 2>&1)
  if ! echo "$out" | grep -q "test result: ok. 1 passed"; then
    fails=$((fails+1)); echo "--- failing run $i"; echo "$out" | grep -E "DIAG|child_gone|panicked|finished in" | head -8
  fi
done
echo "real test under load: $fails of 400 failed"
kill "$load" 2>/dev/null; wait "$load" 2>/dev/null
sleep 3

phase forced 20 400

echo "== the whole lib suite, 12 runs, the real test's result in each"
for i in $(seq 1 12); do
  out=$("$bin" --test-threads=4 2>&1)
  echo "run $i: $(echo "$out" | grep -E "watcher_failure_after_registration_restores.* \.\.\. " | sed 's/.*\.\.\. //') | $(echo "$out" | grep -E "^test result" | cut -c1-60)"
  echo "$out" | grep -E "^DIAG gone=false" | head -3
done
echo "== done"
