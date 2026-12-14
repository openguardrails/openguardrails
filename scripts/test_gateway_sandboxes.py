"""Exercise the management API against a real msb 0.8.5 microVM on loopback."""
import base64
from contextlib import contextmanager
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from test_gateway_permissions import BINARY, wait_for


def gateway(directory, mode="builder", overrides=None):
    password = secrets.token_hex()
    auth = "Basic " + base64.b64encode(f"admin:{password}".encode()).decode()
    config = {"auth_config": {"admin_username": "admin", "admin_password": password, "is_enabled": True},
              "client": {"deployment_mode": mode},
              "providers": {"ngila": {"network_config": {"base_url": "http://127.0.0.1:1"},
                             "keys": [{"name": "unset", "value": "env.NGILA_API_KEY"}]}}}
    (directory / "config.json").write_text(json.dumps(config))
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    env = {"HOME": str(directory), "MSB_HOME": str(directory / "msb"), "PATH": os.environ["PATH"],
           "OGR_SANDBOX_RUNTIMES": "local,kata", **(overrides or {})}

    def call(path="", body=None, method=None, status=200, admin=True):
        if not path.startswith(("/api/", "/health", "/openapi")):
            path = "/api/sandboxes" + path
        headers = {"Content-Type": "application/json"}
        if admin:
            headers["Authorization"] = auth
        req = Request(f"http://127.0.0.1:{port}" + path,
                      data=json.dumps(body).encode() if body is not None else None, headers=headers, method=method)
        try:
            response = urlopen(req, timeout=90)
        except HTTPError as e:
            response = e
        with response:
            data = response.read().decode()
            assert response.status == status, (path, response.status, data[:500])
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
                print(log.read()[-2200:])
                raise
            finally:
                proc.terminate()
                proc.wait(timeout=10)

    return run, call


def exercise(directory):
    run, call = gateway(directory)
    with run():
        call(admin=False, status=401)
        assert "/api/sandboxes/instances/{id}/exec" in call("/openapi.json")["paths"]
        data = call()
        assert data["network"] == "offline" and not data["auto_allow"] and not data["host_mounts"]
        assert data["runtimes"] == [{"kind": "local", "enabled": True}], data
        assert call("/runtimes/local/check")["ok"]
        call("/runtimes/kata/check", status=409)
        call("", {"runtime": "kata", "template": "alpine"}, status=409)
        settings = dict(data["settings"], max_instances=1, lifetime_minutes=5)
        call("/settings", dict(settings, idle_minutes=6), "PUT", 400)
        call("/settings", settings, "PUT")
        template = dict(data["templates"][0], name="test")
        call("/templates/test", dict(template, image="busybox:latest"), "PUT", 400)
        call("/templates/test", template, "PUT")
        call("/templates/test", dict(template, cpus=9), "PUT", 400)
        print("PASS API, authentication, deployment mode, runtime checks and resource validation")
        call("/api/permissions/policies/agent-action", {"name": "agent-action", "enabled": True,
             "apply_to": ["tool_call"], "detect": {"type": "permissions", "deny": ["Bash(echo blocked*)"],
             "ask": ["Bash(echo reviewed)"], "allow": ["Bash"], "ngila": False, "approval_timeout_ms": 8000}}, "PUT")
        call("/api/guardrails/content/policies/vm-result", {"name": "vm-result", "apply_to": ["tool_result"],
             "detect": {"type": "regex", "patterns": [{"pattern": "private-output"}]},
             "action": "hard_block"}, "PUT", 201)
        spec = {"template": "test", "runtime": "local"}
        row = call("", spec)
        path = "/instances/" + row["id"]
        cmd = path + "/exec"
        call("", spec, status=409)
        call("/instances/unknown/exec", {"command": "true"}, status=404)
        call("/templates/test", method="DELETE")
        call("/templates/alpine", method="DELETE", status=409)
        for _ in range(260):
            row = call()["instances"][0]
            if row["status"] != "starting":
                break
            time.sleep(.5)
        assert row["status"] == "ready", row
        try:
            out = call(cmd, {"command": "id -u && echo hello > /tmp/test && if nslookup example.com >/dev/null 2>&1; then exit 23; fi"})
            assert out["exit_code"] == 0 and out["stdout"].split() == ["65534"], out
            call(cmd, {"command": "echo blocked > /tmp/test"}, status=403)
            call(cmd, {"command": "echo private-output"}, status=403)
            with ThreadPoolExecutor() as pool:
                result = pool.submit(call, cmd, {"command": "echo reviewed"})
                pending = "/api/permissions/approvals"
                ticket = wait_for(lambda: call(pending)["pending"])[0]
                assert ticket["request"]["session"] == row["id"]
                assert call()["instances"][0]["status"] == "busy"
                call(cmd, {"command": "true"}, status=409)
                call(path, method="DELETE", status=409)
                call(pending + "/" + ticket["id"], {"approve": True}, "PUT")
                assert result.result()["stdout"].strip() == "reviewed"
            assert "sandbox" in str(call("/api/permissions/decisions?surface=sandbox"))
            print("PASS one-time approval and exclusive command reservation")
            print("PASS real offline VM, guest UID, call denial and result filtering")
        except Exception:
            call(path, method="DELETE")
            raise

    with run():
        try:
            assert call()["settings"] == settings
            assert call(cmd, {"command": "cat /tmp/test"})["stdout"].strip() == "hello"
        finally:
            call(path, method="DELETE")
        assert call()["instances"] == []
        print("PASS restart, persisted guest state, explicit teardown")
        call("/settings", dict(settings, idle_minutes=1), "PUT")
        call("", {"runtime": "local", "template": "alpine"})
        assert wait_for(lambda: call()["instances"][0]["status"] == "ready")
        deadline = time.monotonic() + 80
        while call()["instances"] and time.monotonic() < deadline:
            time.sleep(1)
        assert not call()["instances"]
        assert not subprocess.check_output(["msb", "list", "--local", "--quiet"], cwd=directory,
                 env={"HOME": str(directory), "MSB_HOME": str(directory / "msb"), "PATH": os.environ["PATH"]}).strip()
        print("PASS automatic idle teardown and empty runtime registry")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="ogr-") as root:
        exercise(Path(root))
