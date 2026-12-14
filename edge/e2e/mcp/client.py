#!/usr/bin/env python3
# Start the server the way an app would, from its config, and call a tool.
#   client.py <config.json> <server name> <tool>
import json, subprocess, sys
cfg = json.load(open(sys.argv[1]))["mcpServers"][sys.argv[2]]
p = subprocess.Popen([cfg["command"], *cfg.get("args", [])], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
msgs = [
    {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
    {"jsonrpc": "2.0", "method": "notifications/initialized"},
    {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
    {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": sys.argv[3], "arguments": {"path": "/tmp/x"}}},
]
for m in msgs:
    p.stdin.write(json.dumps(m) + "\n"); p.stdin.flush()
    if "id" not in m:
        continue
    line = p.stdout.readline()
    if not line:
        print("EOF"); break
    print(line.strip(), flush=True)
    if "error" in json.loads(line):
        break
p.stdin.close(); p.wait(timeout=10)
