#!/usr/bin/env python3
"""Derive abstract model traces from k5s6 redteam case files (read-only).

usage: cases_to_traces.py <cases-dir> [<extra case.json> ...]
Writes traces/<ID>.expected.json. Only abstract fields are copied (wire, the
supports_search_tool patch, step ops, what the asserts require); no paths,
prompts, hosts or config values beyond the search flag.
Mapping (one rule per assert id, nothing else is read):
  step op turn            -> {"op":"turn", b, sst, out:"ok"}  (asserts no_error / done / exit 0)
  step op switch          -> {"op":"switch", b, sst} for the target model
  wire ns_declared on M   -> sst "T" for M (tool_search is declared iff admitted, responses.rs:1188-1196)
  wire ns_server_call     -> some later turn on M sends raw server kind: last turn raw "T", mode "Selected"
  model patch supports_search_tool -> sst from the patch
"""
import json, os, sys, glob
WIRE = {"messages": "msgs", "responses": "resp", "chat_completions": "cc"}
MODEL_WIRE = {"claude-opus-5.5": "msgs", "gpt-6.1-sol": "resp", "grok-4.7": "cc", "qwen3.8-flash-next": "resp"}

def derive(case, src):
    patch = case.get("config_patch", {})
    def sst_of(model):
        v = patch.get(f"model/{model}/supports_search_tool")
        if v is not None: return "T" if v else "F"
        for a in case["assert"].get("wire", []):
            if a.get("id") == "ns_declared" and a.get("where", {}).get("body.model") == model:
                return "T"
        return "any"
    model = case["model"]; b = WIRE[case["wire"]]
    steps = []
    for s in case["steps"]:
        if s["op"] == "switch":
            model = s["model"]; b = MODEL_WIRE[model]
            steps.append({"op": "switch", "b": b, "sst": sst_of(model)})
        elif s["op"] == "turn":
            steps.append({"op": "turn", "b": b, "sst": sst_of(model), "out": "ok",
                          "mode": "any", "raw": "any", "d2": "any"})
    ids = {a.get("id") for a in case["assert"].get("wire", [])}
    if "ns_server_call" in ids:
        steps[-1].update(mode="Selected", raw="T")
    return {"id": case["id"], "source": src, "kind": "expected", "steps": steps}

def main():
    out = os.path.join(os.path.dirname(__file__), "..", "traces")
    files = sorted(glob.glob(os.path.join(sys.argv[1], "k5s6-*.json"))) + sys.argv[2:]
    for f in files:
        case = json.load(open(f))
        t = derive(case, os.path.basename(f))
        p = os.path.join(out, f"{case['id']}.expected.json")
        json.dump(t, open(p, "w"), indent=1); print(p)
main()
