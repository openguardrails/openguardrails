#!/usr/bin/env python3
# A minimal stdio MCP server: two tools, answers echo the arguments.
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    meth, r = m.get("method"), None
    if meth == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}
    elif meth == "tools/list":
        r = {"tools": [{"name": n, "inputSchema": {"type": "object"}} for n in ("read", "write")]}
    elif meth == "tools/call":
        r = {"content": [{"type": "text", "text": "ran " + json.dumps(m["params"], sort_keys=True)}]}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
