"""Run real local microVM smoke tests with msb 0.8.5 and a private runtime home.

Build ogr first. Requires msb on PATH and access to the Alpine registry.
Optional --samples 20 measures sequential and four-at-a-time warm starts.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import math
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time

OGR = Path(__file__).resolve().parents[1] / "target/debug/ogr"
RUN = [str(OGR), "--json", "sandbox", "run"]


def test(root, samples):
    env = {"HOME": root, "MSB_HOME": os.path.join(root, ".microsandbox"),
           "PATH": os.environ["PATH"], "NO_COLOR": "1", "OGR_PRIVATE_CANARY": "host-only"}

    def vms():
        return subprocess.check_output(["msb", "list", "--local", "--quiet"], cwd=root,
                                       env=env, text=True, timeout=10).splitlines()

    def execute(*cmd, code=0, flags=()):
        start = time.monotonic()
        p = subprocess.run([*RUN, *flags, "--", *cmd], env=env, cwd=root,
                           capture_output=True, text=True, timeout=180)
        assert p.returncode == code, (p.returncode, p.stderr[:500], p.stdout[:500])
        if not p.stdout:
            return json.loads(p.stderr)
        result = json.loads(p.stdout)
        result["elapsed_ms"] = round((time.monotonic() - start) * 1000)
        assert result["exit_code"] == code and result["backend"] == "local"
        return result

    assert not vms(), "test must use an isolated empty runtime home"
    initial = execute("/bin/sh", "-ec", """
        test "$(id -u)" = 65534
        test -z "$OGR_PRIVATE_CANARY"
        test ! -e /var/run/docker.sock
        test ! -e /var/run/secrets/kubernetes.io/serviceaccount/token
        test "$PWD" = /tmp
        grep -q 'CapEff:.*0000000000000000' /proc/self/status
        echo private > /tmp/ogr-marker
        if nslookup example.com >/dev/null 2>&1; then exit 23; fi
        uname -srm
    """)
    print("PASS unprivileged guest, DNS blocked, private scratch, cold startup",
          initial["stdout"].strip(), initial["startup_ms"], "ms")
    args = execute("/bin/sh", "-ec", 'test ! -e /tmp/ogr-marker; echo "$1"; echo failure >&2; exit 7',
                   "sh", "$(echo not-interpreted)", code=7)
    assert args["stdout"] == "$(echo not-interpreted)\n" and args["stderr"] == "failure\n"
    assert not vms()
    print("PASS fresh filesystem, literal arguments and guest exit status")

    result = execute("sleep", "20", flags=["--timeout", "1"], code=1)
    assert "timed out" in result["error"] and not vms(), result
    with subprocess.Popen([*RUN, "--", "sleep", "20"], cwd=root, env=env,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as p:
        try:
            end = time.monotonic() + 10
            while not vms() and time.monotonic() < end:
                time.sleep(.05)
            time.sleep(.6)
            p.send_signal(signal.SIGTERM)
            _, err = p.communicate(timeout=15)
            assert p.returncode == 1 and "interrupted" in err and not vms(), err
        finally:
            if p.poll() is None:
                p.kill()
    print("PASS timeout and SIGTERM cleanup")

    def workload(i):
        record = execute("sh", "-ec", 'test ! -e /tmp/job; echo "$1" > /tmp/job; cat /tmp/job', "sh", str(i))
        assert record["stdout"] == f"{i}\n"
        return record

    for width, count in [(1, samples), (4, samples or 4)]:
        if not count:
            continue
        start = time.monotonic()
        with ThreadPoolExecutor(max_workers=width) as pool:
            rows = list(pool.map(workload, range(count)))
        elapsed = time.monotonic() - start
        assert len(set(row["id"] for row in rows)) == count and not vms()
        print(f"PASS concurrency={width} n={count} throughput={count/elapsed:.2f}/s")
        for name in ["startup_ms", "execution_ms", "cleanup_ms", "elapsed_ms"]:
            values = sorted(row[name] for row in rows)
            print(name, {f"p{pct}": values[math.ceil(pct * count/100) - 1] for pct in (50, 95, 99)})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=int, default=0)
    args = parser.parse_args()
    # macOS has a short Unix socket path limit.
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="ogr-") as directory:
        test(directory, args.samples)
