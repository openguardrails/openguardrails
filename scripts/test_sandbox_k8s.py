"""Exercise the Kata adapter against a disposable loopback API server (no kubelet).

Usage: python3 scripts/test_sandbox_k8s.py /path/to/envtest /path/to/sandbox.yaml
Requires openssl and the controller-tools envtest binaries. No cluster is selected
from the user's kubeconfig. Only the upstream Sandbox CRD is installed.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack

OGR = Path(__file__).resolve().parents[1] / "target/debug/ogr"
CRD_SHA256 = "bb21e33fd957526da9d8a16a35b250a22e169f8ccd61ff3ffe6bcbb061c858ec"
RESOURCE = "sandboxes.agents.x-k8s.io"


def ports():
    with ExitStack() as stack:
        sockets = [stack.enter_context(socket.socket()) for _ in range(3)]
        for s in sockets:
            s.bind(("127.0.0.1", 0))
        return [s.getsockname()[1] for s in sockets]


def wait_for(fn, seconds=15):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if result := fn():
            return result
        time.sleep(.1)
    raise AssertionError(f"timeout waiting for {fn}")


def test(bins, manifest, root, controller, gateway):
    raw = manifest.read_bytes()
    assert hashlib.sha256(raw).hexdigest() == CRD_SHA256, "expected SIG Agent Sandbox v1.0.14 sandbox.yaml"
    crd = next(doc for doc in raw.decode().split("\n---\n") if "\nkind: CustomResourceDefinition\n" in doc)
    etcd, peer, api = ports()
    server = f"https://127.0.0.1:{api}"
    db = f"http://127.0.0.1:{etcd}"
    peer_url = f"http://127.0.0.1:{peer}"
    env = {**os.environ, "KUBECONFIG": str(root / "config"), "HOME": str(root),
           "PATH": str(bins) + os.pathsep + os.environ["PATH"], "NO_PROXY": "127.0.0.1"}

    def run(*args, data=None, check=True):
        p = subprocess.run(args, text=True, input=data, cwd=root, env=env, timeout=30, capture_output=True)
        if check and p.returncode:
            raise AssertionError((args, p.returncode, p.stderr[-1200:]))
        return p

    def kubectl(*args, **kwargs):
        return run("kubectl", "--request-timeout=4s", *args, **kwargs)

    def create(obj):
        kubectl("create", "-f", "-", data=json.dumps(obj))

    # Temporary admin certificate is scoped to the disposable control plane.
    run("openssl", "req", "-new", "-newkey", "rsa:2048", "-nodes", "-x509", "-days", "1",
        "-subj", "/CN=ogr-test/O=system:masters", "-addext", "subjectAltName=IP:127.0.0.1",
        "-keyout", "key.pem", "-out", "cert.pem")
    run("openssl", "genrsa", "-out", "sa.pem", "2048")
    kubectl("config", "set-cluster", "test", "--server=" + server, "--certificate-authority=cert.pem")
    kubectl("config", "set-credentials", "test", "--client-key=key.pem", "--client-certificate=cert.pem")
    kubectl("config", "set-context", "trial", "--cluster=test", "--user=test", "--namespace=ogr-trial")
    kubectl("config", "use-context", "trial")

    with ExitStack() as stack:
        log = stack.enter_context((root / "server.log").open("w+"))

        def start(*args):
            p = subprocess.Popen(args, cwd=root, env=env, stdout=log, stderr=log)
            stack.enter_context(p)
            stack.callback(p.terminate)

        start("etcd", "--listen-client-urls=" + db, "--advertise-client-urls=" + db,
              "--listen-peer-urls=" + peer_url, "--initial-advertise-peer-urls=" + peer_url,
              "--initial-cluster=default=" + peer_url)
        start("kube-apiserver", "--etcd-servers=" + db, "--bind-address=127.0.0.1",
              "--advertise-address=127.0.0.1", "--secure-port=" + str(api), "--authorization-mode=RBAC",
              "--service-cluster-ip-range=10.0.0.0/24", "--service-account-issuer=" + server,
              "--service-account-key-file=sa.pem", "--service-account-signing-key-file=sa.pem",
              "--client-ca-file=cert.pem", "--tls-cert-file=cert.pem", "--tls-private-key-file=key.pem")
        try:
            wait_for(lambda: kubectl("get", "--raw=/readyz", check=False).returncode == 0)
        except AssertionError:
            print((root / "server.log").read_text()[-1200:])
            raise
        kubectl("create", "namespace", "ogr-trial")
        kubectl("create", "-f", "-", data=crd)
        kubectl("wait", "--for=condition=Established", "crd/" + RESOURCE, "--timeout=15s")

        if controller:
            kubectl("create", "serviceaccount", "default")
            start(controller, "--leader-elect=false", "--metrics-bind-address=0", "--health-probe-bind-address=0")

        def job(runtime):
            p = run(OGR, "sandbox", "run", "--backend", "kata", "--kube-context", "trial",
                    "--namespace", "ogr-trial", "--runtime-class", runtime, "--startup-timeout", "4",
                    "--", "id", check=False)
            assert p.returncode == 1, (p.returncode, p.stderr)
            return json.loads(p.stderr)["error"]

        def sandboxes():
            return json.loads(kubectl("get", RESOURCE, "-o", "json").stdout)["items"]

        for handler in ["runc", "kata"]:
            create({"apiVersion": "node.k8s.io/v1", "kind": "RuntimeClass",
                    "metadata": {"name": handler}, "handler": handler})
        assert "Kata handler" in job("runc")
        assert "deny-all" in job("kata")
        assert not sandboxes()
        print("PASS no fallback to runc or unprotected namespace")
        create({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
                "metadata": {"name": "offline"},
                "spec": {"podSelector": {}, "policyTypes": ["Ingress", "Egress"]}})
        with ThreadPoolExecutor() as pool:
            result = pool.submit(job, "kata")
            try:
                sandbox = wait_for(sandboxes, 3)[0]
            except AssertionError:
                raise AssertionError(result.result()) from None
            spec = sandbox["spec"]
            pod = spec["podTemplate"]["spec"]
            assert spec["shutdownPolicy"] == "Delete" and spec["service"] is False
            assert pod["runtimeClassName"] == "kata" and pod["automountServiceAccountToken"] is False
            assert pod["containers"][0]["securityContext"]["readOnlyRootFilesystem"]
            assert pod["volumes"] == [{"name": "scratch", "emptyDir": {"sizeLimit": "1Gi"}}]
            if controller:
                name = sandbox["metadata"]["name"]

                def pending_pod():
                    p = kubectl("get", "pod", name, "-o", "json", check=False)
                    return json.loads(p.stdout) if p.returncode == 0 else None

                try:
                    actual = wait_for(pending_pod, 3)
                    assert actual["spec"]["runtimeClassName"] == "kata"
                    assert actual["metadata"]["ownerReferences"][0]["uid"] == sandbox["metadata"]["uid"]
                    assert actual["status"]["phase"] == "Pending"
                    assert actual["spec"]["automountServiceAccountToken"] is False
                    assert len(actual["spec"]["volumes"]) == 1
                    print("PASS upstream SIG controller reconciled Sandbox to a pending Kata Pod")
                except AssertionError:
                    print((root / "server.log").read_text()[-1600:])
                    raise
                # envtest lacks the cluster garbage collector. Model that step
                # only AFTER OGR deleted the controller-owned parent object.
                wait_for(lambda: not sandboxes(), 8)
                kubectl("delete", "pod", name, "--now", "--wait=false")
            error = result.result()
            assert "timed out" in error and "could not confirm" not in error, error
            assert not sandboxes()
        print("PASS real API server admitted SIG Sandbox and OGR cleaned it up on readiness timeout")

        if gateway:
            from test_gateway_sandboxes import gateway as make_gateway
            app = root / "gateway"
            app.mkdir()
            launch, call = make_gateway(app, "enterprise", {
                "OGR_SANDBOX_RUNTIMES": "kata", "OGR_SANDBOX_KUBE_CONTEXT": "trial",
                "OGR_SANDBOX_NAMESPACE": "ogr-trial", "KUBECONFIG": env["KUBECONFIG"], "PATH": env["PATH"]})
            with launch():
                assert call("/runtimes/kata/check")["ok"]
                call("/runtimes/local/check", status=409)
                row = call("", {"template": "alpine", "runtime": "kata"})
                name = "ogr-" + row["id"].replace("-", "")
                obj = wait_for(sandboxes)[0]
                assert obj["metadata"]["name"] == name
                assert obj["spec"]["podTemplate"]["spec"]["runtimeClassName"] == "kata"
                call("/instances/" + row["id"] + "/exec", {"command": "id"}, status=409)
                if controller:
                    wait_for(lambda: kubectl("get", "pod", name, check=False).returncode == 0)
            with launch():
                wait_for(lambda: not sandboxes())
                if controller:
                    kubectl("delete", "pod", name, "--now", "--wait=false", "--ignore-not-found")
                wait_for(lambda: not call()["instances"])
                print("PASS Gateway Kata provisioning, readiness gate and cleanup on restart")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gateway", action="store_true", help="Also test the enterprise Gateway API")
    parser.add_argument("envtest", type=Path)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("--controller", type=Path, help="Optional SIG agent-sandbox-controller v1.0.14 binary")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        test(args.envtest.resolve(), args.manifest, Path(directory), args.controller.resolve() if args.controller else None, args.gateway)
