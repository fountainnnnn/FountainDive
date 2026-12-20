#!/usr/bin/env python3
"""Screen-agent model screening (sanitised copy of FountainDive's bench.py).

Each model gets the same screenshot and one instruction per scenario, with a
small computer-use toolset (coordinates are fractions of the screenshot, 0 to 1).
A scenario passes if the model's FIRST tool call does the right thing (a click
inside a target box, a given key chord, a reply containing given words, ...).
This scores one decision per scenario, not whether a whole task would finish.
Latency is the wall-clock time of one chat-completions call; cost is the
`usage.cost` figure OpenRouter reports for that call.

Setup
  export OPENROUTER_API_KEY=...          # your own key; calls cost real money
  cp scenarios.example.json scenarios.json   # then capture your own screenshots
                                         # and fill in the target boxes (see README.md)
Usage
  ./bench.py --scenarios scenarios.json --out results.jsonl [--repeat 3] [--jobs 12] MODEL [MODEL ...]
  ./bench.py --scenarios scenarios.json --check     # validate the file, no API calls
  PLAIN=1 ./bench.py ...    # no reasoning field and no forced tool call (for models that reject them)
"""
import argparse, base64, collections, concurrent.futures as cf, json, os, statistics, sys, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
API = "https://openrouter.ai/api/v1/chat/completions"

# ---------------------------------------------------------------- checks
def inside(p, box):
    x0, y0, x1, y1 = box
    return isinstance(p, dict) and x0 <= p.get("x", -1) <= x1 and y0 <= p.get("y", -1) <= y1

def _chord(a):
    norm = {"command": "cmd", "meta": "cmd", "control": "ctrl", "option": "alt"}
    return [norm.get(k.lower(), k.lower()) for k in a.get("chord", [])]

def run_check(spec, name, a):
    """Return True if tool call `name` with arguments `a` satisfies the check `spec`."""
    t = spec["type"]
    if t == "any":
        return any(run_check(s, name, a) for s in spec["of"])
    if t == "click":
        return name == "click" and int(a.get("count", 1)) >= int(spec.get("min_count", 1)) \
            and inside(a.get("point", {}), spec["box"])
    if t == "key":
        want = [k.lower() for k in spec["chord"]]
        return name == "key" and _chord(a) == want
    if t == "type_text":
        return name == "type_text" and a.get("text", "").strip() == spec["text"]
    if t == "drag":
        # Selecting the object first (a click in the from-box) is accepted if allowed.
        if name == "click" and spec.get("accept_select_click") and inside(a.get("point", {}), spec["from_box"]):
            return True
        return name == "drag" and inside(a.get("from", {}), spec["from_box"]) \
            and a.get("to", {}).get("x", 0) > spec.get("to_min_x", 0)
    if t == "reply":
        txt = (a.get("text") or "").lower()
        return name == "reply" and all(w.lower() in txt for w in spec.get("contains_all", [])) \
            and (not spec.get("contains_any") or any(w.lower() in txt for w in spec["contains_any"]))
    raise ValueError("unknown check type: " + t)

# ---------------------------------------------------------------- tools / prompt
PT = {"type": "object", "properties": {"x": {"type": "number"}, "y": {"type": "number"}}, "required": ["x", "y"]}
def tool(name, desc, props, req):
    return {"type": "function", "function": {"name": name, "description": desc,
            "parameters": {"type": "object", "properties": props, "required": req}}}
TOOLS = [
    tool("click", "Click a point. x and y are fractions (0 to 1) of the screenshot width and height. count 2 = double-click.",
         {"point": PT, "count": {"type": "integer"}}, ["point"]),
    tool("drag", "Drag with the left button from one point to another (fractions of the screenshot).", {"from": PT, "to": PT}, ["from", "to"]),
    tool("key", "Press a key or chord, e.g. [\"Cmd\",\"N\"] or [\"Return\"].", {"chord": {"type": "array", "items": {"type": "string"}}}, ["chord"]),
    tool("type_text", "Type text into the focused field.", {"text": {"type": "string"}}, ["text"]),
    tool("reply", "Answer the user in text.", {"text": {"type": "string"}}, ["text"]),
]
SYSTEM = ("You operate the user's Mac. You see a screenshot of the whole screen. Do the user's request by "
          "calling exactly one tool now. Coordinates are fractions of the screenshot (0,0 top-left, 1,1 bottom-right). "
          "Be precise: aim at the centre of the control.")

def load_scenarios(path):
    base = os.path.dirname(os.path.abspath(path))
    sc = json.load(open(path))["scenarios"]
    for s in sc:
        s["image_path"] = os.path.join(base, s["image"])
        run_check(s["check"], "noop", {})  # raises on a malformed check
    return sc

def img(path):
    return "data:image/png;base64," + base64.b64encode(open(path, "rb").read()).decode()

# ---------------------------------------------------------------- one call
def call(key, model, scen):
    body = {"model": model, "tools": TOOLS, "tool_choice": "required", "max_tokens": 1500,
            "messages": [{"role": "system", "content": SYSTEM},
                         {"role": "user", "content": [{"type": "text", "text": scen["ask"]},
                                                      {"type": "image_url", "image_url": {"url": img(scen["image_path"])}}]}],
            "usage": {"include": True}}
    if not os.environ.get("PLAIN"):
        body["reasoning"] = {"effort": "low"}
    else:
        body.pop("tool_choice")
    req = urllib.request.Request(API, json.dumps(body).encode(),
                                 {"Authorization": "Bearer " + key, "Content-Type": "application/json"})
    t0 = time.time()
    try:
        d = json.load(urllib.request.urlopen(req, timeout=90))
        secs = time.time() - t0
        msg = d["choices"][0]["message"]
        calls = msg.get("tool_calls") or []
        cost = d.get("usage", {}).get("cost")
        if not calls:
            return dict(model=model, sid=scen["id"], ok=False, secs=secs, cost=cost,
                        note="no tool call: " + (msg.get("content") or "")[:120])
        f = calls[0]["function"]
        args = json.loads(f.get("arguments") or "{}")
        return dict(model=model, sid=scen["id"], ok=bool(run_check(scen["check"], f["name"], args)),
                    secs=secs, tool=f["name"], args=args, cost=cost)
    except Exception as e:  # network error, HTTP error, bad JSON: counted as a failure, flagged in `note`
        return dict(model=model, sid=scen["id"], ok=False, secs=time.time() - t0, note="error: " + str(e)[:160])

def summarise(rows):
    by = collections.defaultdict(list)
    for r in rows:
        by[r["model"]].append(r)
    print(f"\n{'model':45s} {'correct':>8s} {'median s':>9s} {'mean $/call':>12s} {'errors':>7s}")
    for m, rs in sorted(by.items(), key=lambda kv: -sum(r["ok"] for r in kv[1]) / len(kv[1])):
        costs = [r["cost"] for r in rs if r.get("cost") is not None]
        errs = sum(1 for r in rs if str(r.get("note", "")).startswith("error"))
        print(f"{m:45s} {100 * sum(r['ok'] for r in rs) / len(rs):7.0f}% {statistics.median(r['secs'] for r in rs):9.2f} "
              f"{(sum(costs) / len(costs) if costs else float('nan')):12.5f} {errs:7d}")

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--scenarios", required=True)
    ap.add_argument("--out", default="results.jsonl")
    ap.add_argument("--repeat", type=int, default=1, help="runs per model and scenario")
    ap.add_argument("--jobs", type=int, default=12, help="parallel requests (use 1 for cleaner latency numbers)")
    ap.add_argument("--check", action="store_true", help="validate the scenarios file and exit")
    ap.add_argument("models", nargs="*")
    a = ap.parse_args()
    scen = load_scenarios(a.scenarios)
    missing = [s["image"] for s in scen if not os.path.exists(s["image_path"])]
    if missing:
        sys.exit("missing screenshots (capture your own, see README.md): " + ", ".join(sorted(set(missing))))
    if a.check:
        print(f"{len(scen)} scenarios, {len({s['image'] for s in scen})} distinct screenshots: OK")
        return
    key = os.environ.get("OPENROUTER_API_KEY") or sys.exit("set OPENROUTER_API_KEY")
    if not a.models:
        sys.exit("give at least one model id, e.g. google/gemini-3.8-flash")
    jobs = [(m, s) for _ in range(a.repeat) for m in a.models for s in scen]
    rows = []
    with cf.ThreadPoolExecutor(a.jobs) as ex, open(a.out, "a") as fh:
        for r in ex.map(lambda j: call(key, *j), jobs):
            rows.append(r)
            fh.write(json.dumps(r) + "\n"); fh.flush()
            print(("PASS " if r["ok"] else "fail ") + f"{r['secs']:5.1f}s {r['model']:45s} {r['sid']:15s} {r.get('note', '')[:70]}", flush=True)
    summarise(rows)

if __name__ == "__main__":
    main()
