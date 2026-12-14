# Offline sandboxes in the Gateway and CLI

`ogr sandbox run` gives one non-interactive command a fresh environment, captures its result and removes the environment. The Rust driver invokes **msb** locally or **kubectl** against an explicit cluster. Both binaries are external dependencies. The host owns registry and cluster credentials. The guest receives the requested command arguments and a private writable `/tmp`. Do not put secrets in arguments, which can appear in process listings and Kubernetes audit logs.

The Gateway also supports persistent, single-owner instances through the **Sandboxes** menu. The CLI runs independently. Neither mode supplies identity proof for external requests, grants auto-allow, moves an existing agent into a VM or enforces policy on unrelated host processes. See the [runtime evaluation](../docs/design/sandbox-runtime-selection.md).

## Gateway setup

Enable dashboard authentication in **Settings → Security** and sign in. Builder can keep its deployment mode. Run the Gateway from a dedicated account with a trusted PATH. Provision the runtime described below on the Gateway host. Running the console in a browser on another computer does not move the VM to that computer.

Set the following environment variables on the Gateway service before starting it.

| Variable | Meaning |
| --- | --- |
| `OGR_SANDBOX_RUNTIMES` | Disabled by default. Use `local` in Builder. Enterprise can select `local`, `kata` or `local,kata`. There is no fallback between drivers. |
| `OGR_SANDBOX_IMAGES` | Optional comma-separated list of allowed digest references in addition to the pinned Alpine image. |
| `MSB_HOME` | Private short absolute path for local runtime state. Keep it stable across restarts. |
| `OGR_SANDBOX_KUBE_CONTEXT`, `OGR_SANDBOX_NAMESPACE` | Explicit cluster context and dedicated namespace for Kata. |
| `OGR_SANDBOX_RUNTIME_CLASS` | Defaults to `kata`. The class must reference a Kata handler. |

Open **Sandboxes → Runtimes** to check prerequisites, then create an instance from **Instances**. Open the console once the instance is ready. Each command runs as a fresh shell in the same guest, under UID 65534 in `/tmp`. Files persist until deletion. Commands go through Permissions and Guardrails as `Bash` calls with surface `sandbox` and the instance ID as the session. Only an allowed command is sent to the guest. Result policies may block or redact what the caller sees after the command has executed. The registry stores metadata only. The normal policy findings and audit settings still apply.

**Templates** fixes the image and resource limits at creation. **Settings** defaults to four slots per gateway, 60 minutes per instance and idle expiry disabled. Set idle minutes to zero for continuously active workloads. A positive value deletes idle instances and their files, including those already running. There is no snapshot, suspend or swapping. In-flight commands hold an exclusive reservation. The execution timeout is 60 seconds, bounded by the remaining lease. Failed startup entries retain a slot until removed or expired. Failed cleanup is retried. A restart preserves ready instances and schedules interrupted operations for teardown. Drain instances before changing runtime paths, disabling a driver or switching clusters. In a multi-node installation pin management traffic to the same gateway. Each node owns its registry, templates and limits.

**Network** documents the offline boundary. Edge manages enrolled hosts under **Devices**, **Applications**, **MCP Servers**, **Network** and **Settings**. Use Edge to control native application routing, inspection, admission and enrollment. The old `/workspace/edge-control/inventory?catalog=mcp` link still works. The guest has no Edge proxy, host mounts or egress grants. Edge does not exempt host processes on the strength of names or request headers.

### Access and API

- `Sandboxes.View` lists visible instances and runtime prerequisites. Create, Update and Delete control provisioning, command execution and removal respectively. Owners execute their own commands. The local administrator may inspect and delete other owners’ instances. View-as sessions cannot manage instances.
- `SandboxConfig.Update` manages templates and limits. `SandboxConfig.Delete` removes templates. New Developer roles can manage their own instances. Existing role grants stay intact on upgrade. Grant the new permissions to existing roles as needed.
- See [OpenAPI](../docs/openapi/openapi.json) for all endpoints. Create with `POST /api/sandboxes` and `{"runtime":"local","template":"alpine"}`. Poll `GET /api/sandboxes` for `ready`, then send `{"command":"id -u"}` to `POST /api/sandboxes/instances/{id}/exec`. Remove with `DELETE /api/sandboxes/instances/{id}`.

## Builder

Use Apple Silicon with Hypervisor.framework or a Linux account with working KVM access. Install [Microsandbox 0.8.5](https://github.com/superradcompany/microsandbox/releases/tag/v0.8.5) for the host, check the release checksum, and keep the matching runtime libraries alongside `msb` on PATH. Use a trusted runtime installation and a private configuration without extra defaults, mounts or network grants. On macOS use a short absolute path for `MSB_HOME` to fit the Unix socket limit.

From the repository root, build the CLI and inspect the provisioner before launching it.

```sh
cargo build --locked -p ogr
target/debug/ogr sandbox run --dry-run -- id
target/debug/ogr --json sandbox run --timeout 10 -- /bin/sh -ec 'id; uname -srm; echo hello > /tmp/msg; cat /tmp/msg'
```

The default image is an Alpine 3.22 multi-architecture OCI index pinned by digest. The host needs registry access on a cache miss. The guest runs as UID/GID 65534 with the restricted profile and `--no-net`. No project directory, credential or Docker socket is requested. Use `--image registry.example/team/image@sha256:…` for another trusted image. Only digest references without tags are accepted.

## Kubernetes with Kata

Install [SIG Agent Sandbox v1.0.14](https://github.com/kubernetes-sigs/agent-sandbox/releases/tag/v1.0.14) and a working [Kata RuntimeClass](https://github.com/kata-containers/kata-containers/blob/main/docs/kata-deploy-runtimeclasses.md) in a test cluster. Use a dedicated namespace with no other writers or mutating sidecar injectors. The runner needs to read the RuntimeClass, list NetworkPolicies, create/read/watch/delete Sandbox resources, read/watch Pods and use `pods/exec`. Scope these privileges to the sandbox namespace wherever possible. The image must include `/bin/sleep`.

Before allowing workloads, have the cluster administrator enforce and verify an offline network boundary. An example policy for a **dedicated empty namespace** follows. Installing it in an existing namespace could interrupt other workloads.

```yaml
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: offline
  namespace: ogr-trial
spec:
  podSelector: {}
  policyTypes: [Ingress, Egress]
```

A RuntimeClass name and policy objects are configuration evidence only. Verify the runtime handler on nodes, CNI enforcement and node-local traffic controls separately. The runner rejects a non-Kata handler and namespaces with any additional standard NetworkPolicy grants. It never installs policies or changes cluster-wide settings.

```sh
target/debug/ogr sandbox run --backend kata --kube-context trial --namespace ogr-trial \
  --runtime-class kata --dry-run -- id
```

Remove `--dry-run` to provision. The controller receives a service-disabled Sandbox with a read-only container root, a scratch volume, no automatic service-account token and a deletion deadline. After Ready, OGR checks the owning Sandbox UID and Pod settings before requesting exec. The host must be trusted and the dedicated namespace must prevent changes between those checks and exec. Use admission policy to enforce these controls at creation.

## Lifetime and output

- Defaults are one vCPU, 512 MiB RAM, 120 seconds to provision and 60 seconds to execute. Set `--cpus`, `--memory-mib`, `--startup-timeout` and `--timeout` separately. Idle suspension, pooling and reuse are off. The independent crash deadline is startup + execution + 30 seconds.
- Use `--` before the executable. No host shell expansion is performed by OGR. The CLI reports the runtime exec process exit status, including a nonzero guest exit code when propagated by the runtime. Startup, cancellation or cleanup errors produce an error and exit 1.
- With `--json` or piped stdout, a successful exec transport returns an object with `id`, `backend`, `exit_code`, `stdout`, `stderr`, `truncated` and timing fields in milliseconds. Each stream is capped at 1 MiB. JSON uses lossy UTF-8 for binary data. Terminal mode writes captured output after teardown.
- OGR attempts teardown on success, failure, timeout, interrupt and Unix SIGTERM. SIGKILL and host failure can leave stopped VM disks. Check `msb list --local` or the named Sandbox in the selected cluster after an interrupted operation. Remove only resources that you own.
- The runner is a CLI proof of concept for trusted operators. It has no persistent session manager, brokered credentials, supervised egress, snapshot support or background orphan reconciler.

## Reproducing the tests

Run these commands from the repository root after building `ogr`.

```sh
cargo test --locked -p ogr-sandbox -p ogr
cargo build --locked -p ogr-http -p ogr
python3 scripts/test_gateway_sandboxes.py
python3 scripts/test_sandbox_local.py --samples 20
python3 scripts/test_sandbox_k8s.py /path/to/envtest /path/to/sandbox.yaml --gateway
```

The local test creates a separate runtime home in a short temporary directory. It checks guest UID, effective capabilities, DNS denial, private storage, argument boundaries, exit status, timeout, cancellation and cleanup. It measures short tasks with an empty initial image cache. Keep the working directory on a volume with enough space for concurrent VMs.

The Kubernetes test uses [controller-tools envtest v1.34.0](https://github.com/kubernetes-sigs/controller-tools/releases/tag/envtest-v1.34.0) binaries and the v1.0.14 release's `sandbox.yaml`. It extracts only the Sandbox CRD and uses a temporary etcd, API server and kubeconfig on loopback. Add `--controller /path/to/agent-sandbox-controller` to test Pod creation by the actual upstream controller. Build it with `go install sigs.k8s.io/agent-sandbox/cmd/agent-sandbox-controller@v1.0.14`. Envtest has no kubelet, scheduler or garbage collector. The test simulates dependent Pod garbage collection only after OGR deletes its parent.

### Kubernetes control-plane verification

The loopback test passed with kube-apiserver 1.34.0 and the actual SIG Agent Sandbox 1.0.14 controller. The runner rejected an ordinary runc handler and a namespace missing a deny-all policy. With the intended configuration the controller created a Pending Pod owned by the new Sandbox with the requested Kata RuntimeClass and private scratch volume. The runner removed the Sandbox on readiness timeout. This test cannot verify scheduling, a guest kernel, network enforcement or remote command execution.

### Local measurements

One development run on macOS 27.0.1 arm64, debug CLI, msb 0.8.5, Alpine, 1 vCPU and 512 MiB per guest. Initial startup with an empty cache took 7.95 seconds including the registry pull. Each warm sample still creates a new VM, writes and reads a short file, and destroys the VM.

| Parallel jobs | Samples | Startup P50 / P95 | End-to-end P50 / P95 | Completed tasks/s |
|---:|---:|---:|---:|---:|
| 1 | 20 | 237 / 244 ms | 308 / 411 ms | 3.08 |
| 4 | 20 | 360 / 426 ms | 461 / 555 ms | 8.09 |

Startup ends when `msb create` returns. End-to-end includes CLI startup, execution and cleanup. These numbers characterize short local commands only. Full agent workloads, Linux/KVM, Kata execution and network enforcement on a real cluster still require separate validation.
