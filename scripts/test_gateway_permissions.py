"""Run after cargo build -p ogr-http. Uses loopback, temporary state and OpenSSL 3.
Pass --claude to also exercise an installed Claude Code against the fixture.
"""
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import threading
import time
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

BINARY = Path(__file__).resolve().parents[1] / "target/debug/ogr-http"
COMMAND = "echo permission-fixture"
API = "/api/guardrails"
CONTENT = API + "/content"
PERMISSIONS = "/api/permissions"
DECISIONS = PERMISSIONS + "/decisions"
MODEL = "fixture/demo"


class Fixture(BaseHTTPRequestHandler):
    notifications = []
    executions = []
    reviews = []
    prompts = []
    versions = []
    unexpected = []
    signed = None
    verdict = "allow"

    def log_message(self, *args):
        pass

    def send(self, value, status=200, mime="application/json"):
        self.send_response(status)
        self.send_header("Content-Type", mime)
        self.end_headers()
        if value is not None:
            self.wfile.write((value if isinstance(value, str) else json.dumps(value)).encode())

    def do_GET(self):
        if self.path.startswith("/rules?"):
            self.versions.append(self.path)
            return self.send(self.signed, 200 if self.signed else 304)
        return self.send({"data": []})

    def do_POST(self):
        msg = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/notify":
            self.notifications.append(msg)
            return self.send({})
        if self.path == "/mcp":
            if "id" not in msg:
                return self.send(None, 202)
            result = {}
            if msg["method"] == "initialize":
                result = {"protocolVersion": msg["params"]["protocolVersion"],
                          "capabilities": {"tools": {}}, "serverInfo": {"name": "demo", "version": "1"}}
            if msg["method"] == "tools/list":
                result = {"tools": [{"name": "echo", "description": "Echo", "inputSchema": {"type": "object"},
                                    "annotations": {"readOnlyHint": True, "openWorldHint": False}}]}
            if msg["method"] == "tools/call":
                self.executions.append(msg)
                result = {"content": [{"type": "text", "text": "fixture reply"}]}
            return self.send({"jsonrpc": "2.0", "id": msg["id"], "result": result})
        if not self.path.endswith("/chat/completions"):
            self.unexpected.append(self.path)
            return self.send({}, 404)
        chat = {"id": "chatcmpl-demo", "object": "chat.completion", "created": 123, "model": "demo"}
        if "Classify the tool call" in str(msg["messages"][0]):
            self.reviews.append(msg)
            result = {"role": "assistant", "content": "review" if msg["max_tokens"] == 48 else self.verdict}
            finish = "stop"
        else:
            self.prompts.append(msg)
            result = {"role": "assistant", "tool_calls": [{"type": "function", "id": "call_1",
                      "function": {"name": "Bash", "arguments": json.dumps({"command": COMMAND})}}]}
            finish = "tool_calls"
        if msg.get("stream"):
            chat["object"] = "chat.completion.chunk"
            tool = result["tool_calls"][0]
            args = tool["function"]["arguments"]
            tool["index"] = 0
            tool["function"]["arguments"] = args[:9]
            deltas = [result, {"tool_calls": [{"index": 0, "function": {"arguments": args[9:]}}]}, {}]
            body = ""
            for delta in deltas:
                chat["choices"] = [{"index": 0, "delta": delta, "finish_reason": None if delta else finish}]
                body += "data: " + json.dumps(chat) + "\n\n"
            return self.send(body + "data: [DONE]\n\n", mime="text/event-stream")
        chat["choices"] = [{"index": 0, "message": result, "finish_reason": finish}]
        self.send(chat)


def wait_for(fn):
    for _ in range(200):
        try:
            if value := fn():
                return value
        except URLError:
            pass
        time.sleep(.05)
    raise AssertionError(f"timed out waiting for {fn}")


def signed_rules(directory):
    key = directory / "signing.pem"
    subprocess.run(["openssl", "genpkey", "-algorithm", "ED25519", "-out", key], check=True)
    public = subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout", "-outform", "DER"])[-32:]
    payload = json.dumps({"version": 9, "packs": [{"pack_id": "test", "version": 1, "surface": "shell",
                          "risk_rules": [{"id": "demo", "pattern": "echo signed-rule", "severity": "high"}]}]})
    source = directory / "rules.json"
    source.write_text(payload)
    signature = subprocess.check_output(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key, "-in", source])
    return public.hex(), {"payload": payload, "signature": signature.hex()}


def test(directory, fixture):
    password = secrets.token_hex()
    auth = "Basic " + base64.b64encode(f"admin:{password}".encode()).decode()
    config = {"auth_config": {"admin_username": "admin", "admin_password": password, "is_enabled": True},
              "providers": {"ngila": {"network_config": {"base_url": fixture + "/no-key"},
                             "keys": [{"name": "unset", "value": "env.NGILA_API_KEY"}]},
                            "fixture": {"keys": [], "network_config": {"base_url": fixture + "/v1"},
                            "custom_provider_config": {"base_provider_type": "openai", "is_key_less": True}}}}
    (directory / "config.json").write_text(json.dumps(config))
    key, bundle = signed_rules(directory)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    gateway = f"http://127.0.0.1:{port}"
    env = {"HOME": str(directory), "PATH": os.environ["PATH"], "NO_PROXY": "localhost,127.0.0.1",
           "OGR_RISK_URL": fixture + "/rules", "OGR_RISK_PUBLIC_KEY": key, "OGR_RISK_POLL_SECONDS": "5",
           "OGR_APPROVAL_WEBHOOK_URL": fixture + "/notify"}

    def call(path, body=None, method=None, admin=True, status=200):
        headers = {"Content-Type": "application/json"}
        if admin and path.startswith("/api/"):
            headers["Authorization"] = auth
        req = Request(gateway + path, data=json.dumps(body).encode() if body is not None else None,
                      headers=headers, method=method)
        try:
            response = urlopen(req, timeout=12)
        except HTTPError as e:
            response = e
        with response:
            data = response.read().decode()
            assert response.status == status, (path, response.status, data[:500])
            if response.headers.get_content_type() == "application/x-ndjson":
                return [json.loads(line) for line in data.splitlines()]
            return json.loads(data) if data.startswith(("{", "[")) else data

    @contextmanager
    def run():
        with (directory / "test.log").open("w+") as log:
            proc = subprocess.Popen([BINARY, "--app-dir", directory, "--host", "127.0.0.1", "--port", str(port)],
                                    cwd=directory, env=env, stdout=log, stderr=log)
            try:
                wait_for(lambda: call("/health"))
                yield
            except Exception:
                log.seek(0)
                print(log.read()[-1500:])
                raise
            finally:
                proc.terminate()
                proc.wait(timeout=10)

    def policy(mcp=False, **settings):
        name = "mcp-permissions" if mcp else "agent-action"
        return call(PERMISSIONS + "/policies/" + name, {"name": name, "enabled": True,
                    "apply_to": ["mcp_tool_call" if mcp else "tool_call"],
                    "detect": {"type": "permissions", "ngila": False, "approval_timeout_ms": 0, **settings}}, "PUT")

    def evaluate(command):
        return call(API + "/evaluate", {"tool_name": "Bash", "tool_input": {"command": command}, "session": "demo"})

    with run():
        wait_for(lambda: Fixture.versions)
        spec = call("/openapi.json")["paths"]
        for module, records in [(API, "findings"), (CONTENT, "findings"), (PERMISSIONS, "decisions")]:
            assert {"get", "post"} <= spec[module + "/policies"].keys()
            assert {"get", "put", "patch", "delete"} <= spec[module + "/policies/{name}"].keys()
            for suffix in ("", "/{id}", "/export", "/review"):
                assert module + "/" + records + suffix in spec
        print("PASS live API spec includes legacy and module-specific routes")
        call(DECISIONS, admin=False, status=401)
        assert call(API + "/policies")["count"] == 4
        assert call(CONTENT + "/policies")["count"] == 2
        assert {p["name"] for p in call(PERMISSIONS + "/policies")["policies"]} == {"agent-action", "mcp-permissions"}
        policy(deny=["Bash(block)"], ask=["Bash(review)"], allow=["Bash"], approval_timeout_ms=4000)
        assert evaluate("block")["decision"] == "hard_block"
        assert evaluate("echo hi")["decision"] == "allow"
        pending = PERMISSIONS + "/approvals"
        call(pending, admin=False, status=401)
        assert call(pending)["enabled"]
        with ThreadPoolExecutor() as pool:
            job = pool.submit(evaluate, "review")
            ticket = wait_for(lambda: call(pending)["pending"])[0]
            assert call(API + "/approvals")["pending"][0]["id"] == ticket["id"]
            endpoint = pending + "/" + ticket["id"]
            assert ticket["id"] in wait_for(lambda: Fixture.notifications)[0]["text"]
            assert ticket["request"]["calls"][0]["arguments"] == {"command": "review"}
            call(endpoint, {"approve": True}, "PUT", admin=False, status=401)
            call(endpoint, {"approve": True}, "PUT")
            assert job.result()["decision"] == "allow"
            call(endpoint, {"approve": True}, "PUT", status=410)
        wait_for(lambda: any(row.get("human_reviews") for row in call(DECISIONS)["decisions"]))
        policy(ask=["Bash(review)"], approval_timeout_ms=60)
        assert evaluate("review")["decision"] == "hard_block"
        assert not call(pending)["pending"]
        print("PASS authenticated approvals, callback, webhook, replay, timeout")
        policy()
        assert evaluate("echo signed-rule")["decision"] == "allow"
        routine = wait_for(lambda: [r for r in call(DECISIONS)["decisions"] if r.get("routine")])[0]
        assert not routine["content"] and not routine["tool_calls"] and "signed-rule" not in str(routine)
        call(API + "/findings/" + str(routine["id"]), status=404)
        Fixture.signed = bundle
        policy(deny=["Bash"])
        req = {"model": MODEL, "messages": [{"role": "user", "content": "fixture request"}]}
        for stream in (False, True):
            result = call("/v1/chat/completions", {**req, "stream": stream})
            assert COMMAND not in str(result) and "call_1" not in str(result), result
            assert "Bash" in str(result), result
        result = call("/v1/responses", {"model": MODEL, "input": "fixture request"})
        assert COMMAND not in str(result) and "Bash" in str(result), result
        print("PASS blocked LLM proposals including fragmented SSE and Responses")
        history = [{"role": "user", "content": "original-task"},
                   {"role": "assistant", "content": "assistant-prose", "tool_calls": [
                       {"id": "prev", "type": "function", "function": {"name": "Read", "arguments": "{}"}}]},
                   {"role": "tool", "tool_call_id": "prev", "content": "private-output"}]
        call(CONTENT + "/policies/llm-result", {"name": "llm-result", "apply_to": ["tool_result"],
             "when": "tool_name == 'Read'", "detect": {"type": "regex", "patterns": [{"pattern": "private-output"}]},
             "action": "hard_block"}, "PUT", status=201)
        before = len(Fixture.prompts)
        call("/v1/chat/completions", {**req, "messages": history}, status=446)
        assert len(Fixture.prompts) == before
        print("PASS tool result denied by call ID before model input")
        if "--claude" in sys.argv:
            agent_env = {**env, "CLAUDE_CONFIG_DIR": str(directory / "claude"), "ANTHROPIC_BASE_URL": gateway + "/anthropic",
                         "ANTHROPIC_AUTH_TOKEN": "fixture", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
                         "DISABLE_AUTOUPDATER": "1", "CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK": "1"}
            agent = subprocess.run(["claude", "-p", "Use Bash to print permission-fixture", "--tools", "Bash",
                                    "--model", MODEL, "--max-turns", "1", "--output-format", "json",
                                    "--no-session-persistence", "--setting-sources", ""],
                                   cwd=directory, env=agent_env, timeout=45, text=True, capture_output=True)
            assert agent.returncode == 0, (agent.stderr[:300], agent.stdout[:500])
            reply = json.loads(agent.stdout)["result"]
            assert "Bash" in reply and COMMAND not in reply, reply
            print("PASS Claude Code via Anthropic streaming API")
        policy(ngila=True, ask=["Bash(echo permission-fixture)", "Bash(review)"], classifier={"model": "fixture/judge", "environment": ["$defaults", "demo-env"]})
        for safe in ("ls", "pwd", "git status", "git diff", "git log", "echo hello", "head README", "date"):
            assert evaluate(safe)["decision"] == "allow"
        assert not Fixture.reviews
        history.append({"role": "assistant", "content": "assistant-prose"})
        result = call("/v1/chat/completions", {**req, "messages": history + req["messages"]})
        assert COMMAND in str(result), (result, len(Fixture.reviews))
        a, b = Fixture.reviews
        projection = a["messages"][1]["content"]
        assert "original-task" in projection and "Read" in projection, projection
        assert "assistant-prose" not in projection and "private-output" not in projection, projection
        assert a["max_tokens"] == 48 and b["max_tokens"] == 256
        assert a["messages"][0] == b["messages"][0] and "demo-env" in str(a["messages"][0])
        assert a["prompt_cache_key"] == b["prompt_cache_key"]
        Fixture.verdict = "hard_deny"
        assert evaluate("review")["decision"] == "hard_block"
        print("PASS two-stage classification, stable prefix, cache key, allowed and denied calls")
        policy(deny=["mcp:up.echo"])
        policy(True)
        call("/api/mcp/client", {"name": "up", "connection_type": "http", "connection_string": fixture + "/mcp",
                                 "tools_to_execute": ["*"], "allow_by_default": True})
        rpc = {"id": 1, "jsonrpc": "2.0", "method": "tools/call", "params": {"name": "up-echo", "arguments": {}}}
        result = call("/mcp", rpc)
        assert "fixture reply" in str(result), result
        call(CONTENT + "/policies/remote-result", {"name": "remote-result", "apply_to": ["mcp_tool_result"],
             "detect": {"type": "regex", "patterns": [{"pattern": "fixture [a-z]+"}]},
             "action": "hard_block"}, "PUT", status=201)
        result = call("/mcp", rpc)
        assert "fixture reply" not in str(result) and len(Fixture.executions) == 2, result
        policy(True, deny=["mcp:up.echo"])
        result = call("/mcp", rpc)
        assert result["error"]["code"] == -32001 and len(Fixture.executions) == 2, result
        print("PASS MCP annotations and denial before forwarding")
        wait_for(lambda: evaluate("echo signed-rule")["decision"] == "hard_block")
        rows = call(DECISIONS + "/export")
        assert rows and all(r["permission"] for r in rows)
        assert {r["point"] for r in rows} == {"tool_call", "mcp_tool_call"}
        page = call(DECISIONS + "?limit=1&offset=1")
        assert page["count"] == len(rows) and page["decisions"] == rows[1:2]
        content = call(CONTENT + "/findings/export")
        assert all(not r.get("permission") for r in content)
        assert {"tool_result", "mcp_tool_result"} <= {r["point"] for r in content}
        print("PASS separate policies, decisions, routine metadata, pagination and scoped exports")
    Fixture.signed = None
    with run():
        wait_for(lambda: "/rules?since=9" in Fixture.versions)
        assert evaluate("echo signed-rule")["decision"] == "hard_block"
        assert not Fixture.unexpected, Fixture.unexpected
        print("PASS signed hot update, verified cache on restart, no requests to unconfigured reviewer")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root, ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        test(Path(root), f"http://127.0.0.1:{server.server_port}")
