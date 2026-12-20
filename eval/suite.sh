#!/bin/bash
# Run test tasks through a running FountainDive app (macOS), one after another,
# and time them from the app's debug log. Sanitised copy of research/runs/suite.sh.
#
#   ./suite.sh T4 T2 T9            run the named tasks from tests.json
#   LIMIT=1800 ./suite.sh T9       per-task time limit in seconds (default 900)
#
# Environment (all optional):
#   TESTS      task file (default: tests.json next to this script; copy tests.example.json)
#   FD_LOG     the app's log (default: $HOME/Library/Logs/FountainDive.log)
#   DIVE_SEND  executable that sends one typed instruction to the running app
#              (default: $HOME/.local/bin/dive, linked by the app on launch)
#   OUT        directory for per-task logs (default: ./results)
#
# The log must contain DEBUG lines ("model tool call", "model reply",
# "reply text at finish", "HTTP request to headers") with a leading HH:MM:SS
# timestamp, as written by macos/launch.sh with FOUNTAINDIVE_LOG=fountaindive=debug.
# Logs contain what was on screen and typed: review before sharing them.
cd "$(dirname "$0")" || exit 1
TESTS="${TESTS:-tests.json}"
LOG="${FD_LOG:-$HOME/Library/Logs/FountainDive.log}"
SEND="${DIVE_SEND:-$HOME/.local/bin/dive}"
OUT="${OUT:-results}"
LIMIT="${LIMIT:-900}"
[ -f "$TESTS" ] || { echo "no $TESTS: copy tests.example.json to tests.json" >&2; exit 1; }
[ -f "$LOG" ] || { echo "no log at $LOG (set FD_LOG)" >&2; exit 1; }
[ -x "$SEND" ] || { echo "no sender at $SEND (set DIVE_SEND)" >&2; exit 1; }
mkdir -p "$OUT"

# secs since midnight for a leading HH:MM:SS (empty if the line has none)
tosecs() { local t="${1:0:8}"; [[ "$t" =~ ^[0-9]{2}:[0-9]{2}:[0-9]{2}$ ]] || return 1
           echo $(( 10#${t:0:2}*3600 + 10#${t:3:2}*60 + 10#${t:6:2} )); }

for t in "$@"; do
  instr=$(python3 -c "import json,sys; print(json.load(open(sys.argv[1]))['tasks'][sys.argv[2]])" "$TESTS" "$t") || exit 1
  fu=$(python3 -c "
import json,sys
f=json.load(open(sys.argv[1])).get('followups',{}).get(sys.argv[2])
print(f'{f[\"after_seconds\"]}\t{f[\"text\"]}' if f else '')" "$TESTS" "$t")
  start=$(wc -l < "$LOG"); t0=$(date +%s); tstart=$(date +%T)
  echo "=== $t start $tstart"
  "$SEND" "$instr"
  if [ -n "$fu" ]; then ( sleep "${fu%%$'\t'*}"; "$SEND" "${fu#*$'\t'}" ) & fi
  while :; do
    sleep 10
    new=$(tail -n +"$((start+1))" "$LOG")
    last=$(echo "$new" | grep -E "model tool call|model reply" | tail -1 | cut -c1-8)
    lastep=$(date -j -f %T "$last" +%s 2>/dev/null || echo "$t0")
    # Done = the app logged its final reply and has been quiet for 25 s. The harness therefore
    # reports wall time that includes this 25 to 35 s tail and the app's own final self-check.
    if echo "$new" | grep -q "reply text at finish" && [ $(( $(date +%s) - lastep )) -gt 25 ]; then break; fi
    [ $(( $(date +%s) - t0 )) -gt "$LIMIT" ] && { echo "TIMEOUT"; break; }
  done
  new=$(tail -n +"$((start+1))" "$LOG")
  steps=$(echo "$new" | grep -c "model tool call")
  # active = from the first log line to the last model tool call (excludes the idle tail and final check)
  lastcall=$(echo "$new" | grep "model tool call" | tail -1 | cut -c1-8)
  active=""
  if [ -n "$lastcall" ]; then a=$(tosecs "$lastcall"); b=$(tosecs "$tstart"); active=$(( (a - b + 86400) % 86400 )); fi
  reqs=$(echo "$new" | grep -oE "request_ms=[0-9]+" | cut -d= -f2 | sort -n)
  med=""; [ -n "$reqs" ] && med=$(echo "$reqs" | awk '{a[NR]=$1} END{print a[int((NR+1)/2)]}')
  echo "=== $t end $(date +%T) secs=$(( $(date +%s) - t0 )) steps=$steps active_secs=${active:-NA} median_request_ms=${med:-NA}"
  echo "$new" | grep -E "model reply|Error|interrupted" | tail -4 | cut -c1-200
  echo "$new" > "$OUT/$t.app.log"
  sleep 3
done
echo "ALL DONE"
