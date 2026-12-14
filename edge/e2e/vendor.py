"""Fake servers: `vendor.py tls <ip> <cert> <key>` is the real vendor,
`vendor.py upstream <port>` is what the gateway's provider talks to.
Both log what they received as JSON lines on stdout."""
import json, ssl, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

KIND = sys.argv[1]

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def do_GET(self): self.go()
    def do_POST(self): self.go()
    def do_PUT(self): self.go()
    def do_DELETE(self): self.go()
    def go(self):
        body = self.rfile.read(int(self.headers.get("content-length") or 0))
        h = {k.lower(): v for k, v in self.headers.items()}
        line = {"kind": KIND, "method": self.command, "path": self.path, "headers": h}
        line["body"] = body[:4000].decode(errors="replace")
        print(json.dumps(line), flush=True)
        stream = KIND == "upstream" and body and json.loads(body).get("stream")
        if stream:
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("connection", "close")
            self.end_headers()
            def ev(n, d):
                self.wfile.write(f"event: {n}\ndata: {json.dumps({'type': n, **d})}\n\n".encode()); self.wfile.flush()
            ev("message_start", {"message": {"id": "m", "type": "message", "role": "assistant", "model": "claude-x", "content": [], "usage": {"input_tokens": 1, "output_tokens": 0}}})
            if b"RUN-LS" in body and b"tool_result" not in body:
                # The model asks for a tool (Cursor's agent runs it).
                ev("content_block_start", {"index": 0, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "Shell", "input": {}}})
                for p in ('{"comm', 'and": "ls"}'):
                    ev("content_block_delta", {"index": 0, "delta": {"type": "input_json_delta", "partial_json": p}})
                ev("content_block_stop", {"index": 0})
                ev("message_delta", {"delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}})
                ev("message_stop", {})
                self.close_connection = True
                return
            ev("content_block_start", {"index": 0, "content_block": {"type": "text", "text": ""}})
            for w in ("one ", "two ", "three"):
                ev("content_block_delta", {"index": 0, "delta": {"type": "text_delta", "text": w}}); time.sleep(0.3)
            ev("content_block_stop", {"index": 0})
            ev("message_delta", {"delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}})
            ev("message_stop", {})
            self.close_connection = True
            return
        if KIND == "tls" and b"ANSWER" in body and "/conversation" in self.path:
            # ChatGPT's answer, in its v1 delta encoding.
            out = b""
            for d in ['"v1"',
                      json.dumps({"p": "", "o": "add", "v": {"message": {"id": "m1", "author": {"role": "assistant"}, "content": {"content_type": "text", "parts": [""]}}}, "c": 0}),
                      json.dumps({"p": "/message/content/parts/0", "o": "append", "v": "VENDOR-ANSWER reach me "}),
                      json.dumps({"v": "at bot@vendor.co"}),
                      "[DONE]"]:
                out += f"data: {d}\n\n".encode()
            self.send_response(200)
            self.send_header("content-type", "text/event-stream; charset=utf-8")
            self.send_header("content-length", str(len(out)))
            self.end_headers()
            self.wfile.write(out)
            return
        if KIND == "upstream" and self.command == "GET" and self.path.startswith("/v1/models"):
            out = {"data": [{"type": "model", "id": "claude-x", "display_name": "Claude X", "created_at": "2025-01-01T00:00:00Z"}], "has_more": False}
        elif KIND == "upstream":
            out = {"id": "m", "type": "message", "role": "assistant", "model": "claude-x", "content": [{"type": "text", "text": "FROM-GATEWAY-UPSTREAM"}], "stop_reason": "end_turn", "usage": {"input_tokens": 1, "output_tokens": 1}}
        elif self.path.endswith(":fetchAvailableModels"):
            out = {"models": {"gemini-3-pro-high": {"displayName": "Gemini 3 Pro (High)", "apiProvider": "API_PROVIDER_GOOGLE_GEMINI",
                "model": "MODEL_PLACEHOLDER_M7", "promptTemplaterType": "PROMPT_TEMPLATER_TYPE_GEMINI", "quotaInfo": {"remainingFraction": 0.5}}},
                "defaultAgentModelId": "gemini-3-pro-high", "served_by": "VENDOR"}
        elif "/chat_conversations_v2" in self.path:
            out = {"data": [{"uuid": "c1", "name": ""}, {"uuid": "other", "name": "Theirs"}]}
        elif self.command == "GET" and "/chat_conversations/" in self.path and self.path.split("?")[0].count("/") == 5:
            out = {"uuid": self.path.split("?")[0].rsplit("/", 1)[1], "name": "", "chat_messages": [], "served_by": "VENDOR"}
        else:
            out = {"served_by": "VENDOR", "host": h.get("host"), "auth": h.get("authorization")}
        d = json.dumps(out).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(d)))
        self.end_headers()
        self.wfile.write(d)

if KIND == "tls":
    s = ThreadingHTTPServer((sys.argv[2], 443), H)
    c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); c.load_cert_chain(sys.argv[3], sys.argv[4])
    s.socket = c.wrap_socket(s.socket, server_side=True)
else:
    s = ThreadingHTTPServer(("127.0.0.1", int(sys.argv[2])), H)
s.serve_forever()
