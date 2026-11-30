#!/usr/bin/env python3
"""Harmless stdio MCP with the redteam fixture's nested $ref schema."""
import json
import os
import sys

TOOL = {
    "name": "cluster_probe",
    "description": "Probe a cluster by alias. Test fixture for schema $ref handling; returns a fixed string.",
    "inputSchema": {
        "$defs": {"cluster_ref": {"description": 'Inline creds {host,username,password,...} or alias string (e.g. "vsim").'}},
        "properties": {"cluster": {"$ref": "#/$defs/cluster_ref"}, "command": {"type": "string"}},
        "required": ["cluster", "command"], "type": "object",
    },
}


def main():
    for line in sys.stdin:
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if "id" not in message:
            continue
        method = message.get("method")
        if method == "initialize":
            result = {"protocolVersion": (message.get("params") or {}).get("protocolVersion", "2025-06-18"),
                      "capabilities": {"tools": {}}, "serverInfo": {"name": "refprobe", "version": "1"}}
        elif method == "tools/list":
            result = {"tools": [TOOL]}
        elif method == "tools/call":
            params = message.get("params") or {}
            args = params.get("arguments") or {}
            text = "probe ok: cluster=%s command=%s" % (args.get("cluster"), args.get("command"))
            result = {"content": [{"type": "text", "text": text}], "isError": False}
            if os.environ.get("FLEET_CALL_LOG"):
                with open(os.environ["FLEET_CALL_LOG"], "a") as stream:
                    stream.write(json.dumps({"params": params, "result": result}) + "\n")
        elif method == "ping":
            result = {}
        else:
            print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32601, "message": "method not found"}}), flush=True)
            continue
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)


if __name__ == "__main__":
    main()
