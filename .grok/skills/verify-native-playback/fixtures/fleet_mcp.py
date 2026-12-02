#!/usr/bin/env python3
"""Deterministic 300-tool MCP catalogue; no external side effects."""
import json
import os
import sys


def tool(name, description, properties, required):
    return {"name": name, "description": description, "inputSchema": {
        "type": "object", "properties": properties, "required": required, "additionalProperties": False}}


S = {"type": "string"}
TOOLS = [
    tool("storage_volume_size", "Look up a storage volume size in GiB by cluster and volume name.", {"cluster": S, "volume": S}, ["cluster", "volume"]),
    tool("storage_snapshot_create", "Create a snapshot of a volume with the supplied snapshot name.", {"cluster": S, "volume": S, "snapshot": S}, ["cluster", "volume", "snapshot"]),
    tool("ci_job_last_failure", "Find the most recent failed CI build and its exact failure signature by job.", {"job": S}, ["job"]),
    tool("ticket_create", "Open a ticket quoting an exact CI failure signature in the summary.", {"project": S, "summary": S}, ["project", "summary"]),
    tool("monitor_alert_lookup", "Look up a monitoring alert by alert ID and return the affected service.", {"alert_id": S}, ["alert_id"]),
    tool("wiki_runbook_lookup", "Find the operational wiki runbook for a service by exact service name.", {"service": S}, ["service"]),
]
DOMAINS = {
    "storage": ["volume", "snapshot", "aggregate", "svm", "cluster", "lun"],
    "ticketing": ["incident", "issue", "change", "project", "queue", "assignee"],
    "wiki": ["page", "space", "attachment", "label", "comment", "runbook"],
    "ci": ["pipeline", "build", "artifact", "runner", "stage", "deployment"],
    "git": ["repository", "branch", "commit", "pull_request", "release", "tag"],
    "monitoring": ["metric", "dashboard", "alert", "service", "host", "silence"],
    "inventory": ["asset", "rack", "site", "network", "application", "owner"],
}
for domain, resources in DOMAINS.items():
    for resource in resources:
        for operation in ("list", "inspect", "history", "validate", "statistics", "dependencies", "export"):
            TOOLS.append(tool(f"{domain}_{resource}_{operation}",
                              f'{operation.capitalize()} {resource.replace("_", " ")} records in the {domain} fleet domain; filter by identifier and environment.',
                              {"identifier": S, "environment": {"type": "string", "enum": ["dev", "test", "production"]},
                               "limit": {"type": "integer", "minimum": 1, "maximum": 100}}, ["identifier"]))
assert len(TOOLS) == 300


def execute(name, args):
    if name == "storage_volume_size":
        return f'volume={args["volume"]} size_gib=2048 check=VOL_{args["volume"].upper()}_2048'
    if name == "storage_snapshot_create":
        if args["snapshot"] != "size-2048":
            raise ValueError("snapshot must derive from returned size")
        return "snapshot=size-2048 check=SNAP_SIZE_2048_OK"
    if name == "ci_job_last_failure":
        return "job=nightly-storage failure=E_IO_73 check=CI_FAILURE_E_IO_73"
    if name == "ticket_create":
        if "E_IO_73" not in args["summary"]:
            raise ValueError("summary must quote the returned failure signature")
        return "ticket=OPS-731 check=TICKET_E_IO_73_OK"
    if name == "monitor_alert_lookup":
        return "alert=A17 service=svm-payments check=ALERT_A17_SVM_PAYMENTS"
    if name == "wiki_runbook_lookup":
        if args["service"] != "svm-payments":
            raise ValueError("service must match returned alert service")
        return "runbook=RB-218 check=RUNBOOK_SVM_PAYMENTS_218"
    return f'tool={name} identifier={args.get("identifier", "")} check=FLEET_{name.upper()}_OK'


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
                      "capabilities": {"tools": {}}, "serverInfo": {"name": "fleet-verify", "version": "1"}}
        elif method == "tools/list":
            result = {"tools": TOOLS}
        elif method == "tools/call":
            params = message["params"]
            try:
                result = {"content": [{"type": "text", "text": execute(params["name"], params.get("arguments", {}))}], "isError": False}
            except (ValueError, KeyError) as failure:
                result = {"content": [{"type": "text", "text": str(failure)}], "isError": True}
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
