#!/bin/bash
# Dock launcher for FountainDive. The engine lives outside this bundle so a
# rebuild does not change the app macOS has granted permissions to.
BIN="$HOME/.local/bin/fountaindive"
MODEL="${FOUNTAINDIVE_WHISPER_MODEL:-$HOME/.local/share/fountaindive/ggml-large-v3-turbo-q5_0.bin}"
LOG="$HOME/Library/Logs/FountainDive.log"
mkdir -p "$(dirname "$LOG")"
if [ ! -x "$BIN" ]; then
  osascript -e 'display alert "FountainDive" message "The fountaindive program is missing from ~/.local/bin."'
  exit 1
fi
# One copy at a time: a second click on the Dock icon does nothing. Only a
# copy started by this launcher counts (test runs use their own copies).
if [ -f "$HOME/.cache/fountaindive-app.pid" ] && kill -0 "$(cat "$HOME/.cache/fountaindive-app.pid")" 2>/dev/null; then
  exit 0
fi
mkdir -p "$HOME/.cache"; echo $$ >"$HOME/.cache/fountaindive-app.pid"
echo "--- started $(date)" >>"$LOG"
"$HOME/.config/fountaindive/probe/probe" >>"$LOG" 2>&1
list the installed apps, for the model and as speech vocabulary.
mkdir -p "$HOME/.config/fountaindive/run"
APPS="$( { ls /Applications /System/Applications /System/Applications/Utilities "$HOME/Applications" 2>/dev/null; } \
  | grep '\.app$' | sed 's/\.app$//' | sort -u | paste -sd ',' - | sed 's/,/, /g')"
printf '%s\n' "$APPS" >"$HOME/.config/fountaindive/run/apps.txt"
VOCAB="Hey Dive."
# On-device speech recognition for "hey dive", shared across launches.
if ! curl -s -o /dev/null --max-time 1 http://127.0.0.1:8178/; then
  WHISPER="$(command -v whisper-server || echo /opt/homebrew/bin/whisper-server)"
  if [ -x "$WHISPER" ] && [ -f "$MODEL" ]; then
    "$WHISPER" -m "$MODEL" --host 127.0.0.1 --port 8178 \
      --inference-path /v1/audio/transcriptions -t 6 -l en -nf -nt >>"$LOG" 2>&1 &
    WHISPER_PID=$!
    for _ in $(seq 1 30); do
      curl -s -o /dev/null --max-time 1 http://127.0.0.1:8178/ && break
      sleep 0.3
    done
  else
    echo "whisper-server or its model is missing; voice will not work" >>"$LOG"
  fi
fi
# Quit from the Dock sends TERM to this launcher: stop for good then.
QUIT=0
trap 'QUIT=1; pkill -P $$ 2>/dev/null' TERM INT
# The engine quits when its input closes, so keep an input open that never
# ends. If it exits for any other reason, start it again.
judge from the screen whether an action sends or submits.
export FOUNTAINDIVE_SEND_JUDGE="${FOUNTAINDIVE_SEND_JUDGE:-google/gemini-3.1-flash-lite}"
while [ "$QUIT" = 0 ]; do
  FIFO="$HOME/.config/fountaindive/run/commands.fifo"
  mkdir -p "$(dirname "$FIFO")"; [ -p "$FIFO" ] || { rm -f "$FIFO"; mkfifo "$FIFO"; }
  # Typed commands can be sent with: echo "do something" > the fifo. Opened
  # read-write so the engine never sees the end of its input.
  RUST_LOG=${FOUNTAINDIVE_LOG:-fountaindive=debug} "$BIN" run <>"$FIFO" 2>&1 | while IFS= read -r line; do printf '%s %s\n' "$(date +%H:%M:%S)" "$line"; done >>"$LOG"
  status=${PIPESTATUS[0]}
  pkill -P $$ -x tail 2>/dev/null
  echo "--- engine stopped $(date) status $status" >>"$LOG"
  [ "$QUIT" = 0 ] && sleep 1
done
[ -n "$WHISPER_PID" ] && kill "$WHISPER_PID" 2>/dev/null
rm -f "$HOME/.cache/fountaindive-app.pid"
echo "--- ended $(date)" >>"$LOG"
