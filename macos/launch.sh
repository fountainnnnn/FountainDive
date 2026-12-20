#!/bin/bash
# FountainDive launcher, run by FountainDive.app.
# Two layouts are supported:
#  - App bundle: this script sits in FountainDive.app/Contents/Resources next to
#    bin/ (engine, whisper-server and helpers). Used by the DMG and Homebrew.
#  - Source install: macos/install.sh copies it to ~/.config/fountaindive and
#    the programs live in ~/.local/bin and ~/.config/fountaindive.
HERE="$(cd "$(dirname "$0")" && pwd)"
CONF="$HOME/.config/fountaindive"
SHARE="$HOME/.local/share/fountaindive"
LOG="$HOME/Library/Logs/FountainDive.log"
MODEL="${FOUNTAINDIVE_WHISPER_MODEL:-$SHARE/ggml-large-v3-turbo-q5_0.bin}"
MODEL_URL="https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin"
MODEL_SHA256="394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2"
mkdir -p "$(dirname "$LOG")" "$CONF/bin" "$CONF/run" "$SHARE"

alert() { osascript -e "display alert \"FountainDive\" message \"$1\"" >/dev/null 2>&1; }
note() { osascript -e "display notification \"$1\" with title \"FountainDive\"" >/dev/null 2>&1; }

if [ -x "$HERE/bin/fountaindive" ]; then
  BIN="$HERE/bin/fountaindive"
  WHISPER="$HERE/bin/whisper-server"
  PROBE="$HERE/bin/probe"
  # The engine looks for its text-recognition helper here.
  cmp -s "$HERE/bin/ocr" "$CONF/bin/ocr" || cp "$HERE/bin/ocr" "$CONF/bin/ocr"
  [ -f "$CONF/fountaindive.toml" ] || cp "$HERE/fountaindive.toml" "$CONF/fountaindive.toml"
  [ -f "$CONF/instructions.md" ] || printf '# Custom instructions for Dive (plain text, read at start)\n' >"$CONF/instructions.md"
  # Command-line tools for terminals and coding agents (fountaindive, dive),
  # unless the user already has their own copies there.
  mkdir -p "$HOME/.local/bin"
  for tool in fountaindive dive; do
    dest="$HOME/.local/bin/$tool"
    { [ ! -e "$dest" ] || [ -L "$dest" ]; } && ln -sf "$HERE/bin/$tool" "$dest"
  done
else
  BIN="$HOME/.local/bin/fountaindive"
  WHISPER="$(command -v whisper-server || echo /opt/homebrew/bin/whisper-server)"
  PROBE="$CONF/probe/probe"
fi
if [ ! -x "$BIN" ]; then
  alert "The fountaindive engine is missing. Reinstall FountainDive."
  exit 1
fi

# One copy at a time: a second click on the Dock icon does nothing.
PIDFILE="$HOME/.cache/fountaindive-app.pid"
if [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then
  exit 0
fi
mkdir -p "$HOME/.cache"; echo $$ >"$PIDFILE"
echo "--- started $(date)" >>"$LOG"
[ -x "$PROBE" ] && "$PROBE" >>"$LOG" 2>&1

# First run: FountainDive is built for OpenRouter and needs one key.
if ! "$BIN" credential list --json 2>/dev/null | grep -q '"openrouter"'; then
  msg="FountainDive runs on OpenRouter. Paste your OpenRouter API key (create one at openrouter.ai/keys and add a few dollars of credit)."
  while :; do
    KEY="$(osascript -e "text returned of (display dialog \"$msg\" default answer \"\" with hidden answer with title \"FountainDive setup\" buttons {\"Quit\", \"Save\"} default button \"Save\" cancel button \"Quit\")" 2>/dev/null)" || { rm -f "$PIDFILE"; exit 0; }
    [ -n "$KEY" ] || continue
    code="$(curl -s -o /dev/null -w '%{http_code}' --max-time 15 -H "Authorization: Bearer $KEY" https://openrouter.ai/api/v1/key)"
    if [ "$code" = 200 ]; then
      printf '%s' "$KEY" | "$BIN" credential set openrouter --stdin >/dev/null && break
    fi
    msg="OpenRouter did not accept that key (HTTP $code). Paste a valid OpenRouter API key."
  done
  unset KEY
fi

# First run: download the local speech model (about 550 MB) and check it.
if [ ! -f "$MODEL" ]; then
  note "Downloading the speech model (about 550 MB). FountainDive starts when it's done."
  if curl -fsSL --retry 3 -o "$MODEL.part" "$MODEL_URL" \
     && [ "$(shasum -a 256 "$MODEL.part" | cut -d' ' -f1)" = "$MODEL_SHA256" ]; then
    mv "$MODEL.part" "$MODEL"
    note "Speech model ready. Say \"Hey Dive\"."
  else
    rm -f "$MODEL.part"
    alert "The speech model could not be downloaded. Typed commands still work; voice will not until FountainDive is reopened online."
  fi
fi

# List the installed apps, for the model and as speech vocabulary.
APPS="$( { ls /Applications /System/Applications /System/Applications/Utilities "$HOME/Applications" 2>/dev/null; } \
  | grep '\.app$' | sed 's/\.app$//' | sort -u | paste -sd ',' - | sed 's/,/, /g')"
printf '%s\n' "$APPS" >"$CONF/run/apps.txt"

# On-device speech recognition, shared across launches.
if ! curl -s -o /dev/null --max-time 1 http://127.0.0.1:8178/; then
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
# A separate vision model judges from the screen whether an action sends or submits.
export FOUNTAINDIVE_SEND_JUDGE="${FOUNTAINDIVE_SEND_JUDGE:-google/gemini-3.1-flash-lite}"
# The engine quits when its input closes, so keep an input open that never
# ends. If it exits for any other reason, start it again.
while [ "$QUIT" = 0 ]; do
  FIFO="$CONF/run/commands.fifo"
  [ -p "$FIFO" ] || { rm -f "$FIFO"; mkfifo "$FIFO"; }
  # Typed commands can be sent with `dive "do something"`. The FIFO is opened
  # read-write so the engine never sees the end of its input.
  RUST_LOG=${FOUNTAINDIVE_LOG:-fountaindive=info} "$BIN" run <>"$FIFO" 2>&1 | while IFS= read -r line; do printf '%s %s\n' "$(date +%H:%M:%S)" "$line"; done >>"$LOG"
  status=${PIPESTATUS[0]}
  echo "--- engine stopped $(date) status $status" >>"$LOG"
  [ "$QUIT" = 0 ] && sleep 1
done
[ -n "$WHISPER_PID" ] && kill "$WHISPER_PID" 2>/dev/null
rm -f "$PIDFILE"
echo "--- ended $(date)" >>"$LOG"
