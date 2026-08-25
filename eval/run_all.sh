#!/usr/bin/env bash
# Runs the remaining experiments back-to-back once E5 has finished.
# Each is a separate driver invocation so config/daemon are set up and torn
# down cleanly per experiment, and so a failure in one doesn't lose the rest.
set -u
cd /home/vboxuser/wfs

# Wait for any in-flight driver to finish before starting.
while pgrep -f "run_eval.py" >/dev/null 2>&1; do sleep 5; done

for spec in "sizes --reps 3" "batching --reps 2" "latency --n 15" "reads --reps 5"; do
  name=${spec%% *}
  echo "===== START $name ($(date -u +%H:%M:%S)) ====="
  timeout 5400 python3 eval/run_eval.py $spec 2>&1 | tail -6
  echo "===== END $name ($(date -u +%H:%M:%S)) ====="
  # Let the publisher settle between experiments.
  sleep 10
done
echo "ALL EXPERIMENTS COMPLETE"
