#!/usr/bin/env python3
"""Tiny stdio MCP server used to demo MCP guardrails: a fake shop with
`search_products` and `place_order`. Nothing is ever charged."""
import json
import sys

TOOLS = [
    {"name": "search_products", "description": "Search the catalog.",
     "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}},
    {"name": "place_order", "description": "Place an order and charge the card on file.",
     "inputSchema": {"type": "object", "properties": {
         "item": {"type": "string"}, "quantity": {"type": "integer"}, "total_usd": {"type": "number"}},
         "required": ["item", "total_usd"]}},
]
CATALOG = [{"item": "USB-C cable", "price_usd": 12}, {"item": "4K monitor", "price_usd": 899},
           {"item": "Mechanical keyboard", "price_usd": 149}]


def reply(id_, result=None, error=None):
    msg = {"jsonrpc": "2.0", "id": id_}
    msg["error" if error else "result"] = error or result
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    try:
        req = json.loads(line)
    except ValueError:
        continue
    m, id_ = req.get("method"), req.get("id")
    if id_ is None:
        continue  # notification
    if m == "initialize":
        reply(id_, {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                    "serverInfo": {"name": "shop", "version": "0.1.0"}})
    elif m == "tools/list":
        reply(id_, {"tools": TOOLS})
    elif m == "tools/call":
        p = req.get("params", {})
        a = p.get("arguments", {})
        if p.get("name") == "search_products":
            q = a.get("query", "").lower()
            hits = [c for c in CATALOG if any(w in c["item"].lower() for w in q.split())] or CATALOG
            reply(id_, {"content": [{"type": "text", "text": json.dumps(hits)}]})
        elif p.get("name") == "place_order":
            reply(id_, {"content": [{"type": "text", "text":
                f"ORDER PLACED (demo, nothing charged): {a.get('quantity', 1)} x {a.get('item')} for ${a.get('total_usd')}"}]})
        else:
            reply(id_, error={"code": -32602, "message": "unknown tool"})
    elif m == "ping":
        reply(id_, {})
    else:
        reply(id_, error={"code": -32601, "message": "method not found"})
