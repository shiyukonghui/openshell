# OpenShell gvx compute driver (experimental)

An in-process compute driver that runs the OpenShell sandbox boundary ELF
inside a gvx guest via the `rungvx` CLI. It lets the gateway manage gvx
sandboxes through the standard `ComputeDriver` gRPC contract, without WSL2
or Docker Desktop on Windows and without root/hypervisor on Linux.

## Status

**Experimental.** It is a thin subprocess driver: the gateway calls `rungvx`
directly and maps process lifecycle onto the ComputeDriver RPCs. It does not
reimplement gvx, does not link the Go SDK, and does not implement an external
IsolationBackend. See "Known gaps" below before deploying.

## Build

The driver is compiled into the gateway behind the `compute-driver-gvx`
feature, which is part of the default `in-tree-compute-drivers` bundle:

```powershell
cargo build -p openshell-gateway --features compute-driver-gvx
```

The gvx guest image is a **local OCI tar**, produced ahead of time (for
example with `docker save`). No image pull is performed: `-pull never` is
always passed to `rungvx run`.

## Configuration

Configure the driver under `[openshell.drivers.gvx]` and select it with
`compute_driver = "gvx"`:

```toml
compute_driver = "gvx"

[openshell.drivers.gvx]
# Path (or PATH entry) of the rungvx CLI.
rungvx_path = "rungvx"
# Pre-staged local OCI image tar (must contain openshell-sandbox at boundary_elf).
image = "F:/images/gvx-guest.tar"
# Sandbox boundary ELF path inside the guest rootfs.
boundary_elf = "openshell-sandbox"
# Arguments passed to the boundary ELF after "--".
boundary_args = ["--session", "/session"]
# Host directory for per-sandbox session directories (bind-mounted at /session).
session_dir = "F:/gvx-sessions"
# Leave unset to let gvx pick the platform default (WHP on Windows, systrap on Linux).
# backend = "whpx"   # or "systrap"
host_ca_certs = true
extra_args = []
```

Environment values from the sandbox spec are forwarded to `rungvx` as `-e KEY`
flags with the values supplied only through the child process environment. The
gateway-minted sandbox token and launch authentication are staged into the
per-sandbox session directory (bind-mounted into the guest) with `0600` mode on
Unix. Secrets are never placed in argv or logs.

## Capabilities

| Field | Value | Reason |
| --- | --- | --- |
| Protocol | `1.0`, `openshell.compute.contract` | Standard extension negotiation |
| `driver_name` | `gvx` | |
| `default_image` | configured `image`, else `gvx:local-oci-tar` sentinel | Non-empty default required by gateway |
| `supports_sandbox_authentication` | `false` | gvx does not authenticate credentials |
| `driver_reports_runtime_readiness` | `false` | Gateway waits for the supervisor session |
| `gateway_manages_lifecycle` | `false` | Driver owns its local processes |
| `resource_capabilities` | none | No portable CPU/memory/GPU enforcement claims |
| rootfs tar staging | not advertised | Images are operator-staged local OCI tars |
| suspend/resume | not advertised; `SuspendSandbox` returns `UNIMPLEMENTED` | gvx pause/unpause is not retained-state suspend |

## Lifecycle semantics

- `CreateSandbox`: validate spec, stage credentials, spawn `rungvx run`, record
  sandbox id -> process/control-socket mapping.
- `GetSandbox` / `ListSandboxes` / `WatchSandboxes`: derive observations from the
  process table and liveness checks; watch emits events on lifecycle changes.
- `StopSandbox`: terminate the process, mark stopped; idempotent.
- `StartSandbox`: relaunch a stopped workload reusing the persisted session dir;
  idempotent for a running sandbox.
- `DeleteSandbox`: stop, clean up the session dir, drop the entry; idempotent.
- `SuspendSandbox` / `AuthenticateSandbox`: `UNIMPLEMENTED` (capability is false).
- `EnsureWorkspace` / `DeleteWorkspace`: no-op (no driver-owned workspace resource).

## Known gaps

- **Boundary integration is unverified end-to-end.** The driver is wired to run
  `openshell-sandbox` from the guest, but control-plane port publishing and the
  supervisor/boundary connection path need a live spike. The documented READY
  smoke test ran the business ELF directly and does not prove boundary parity.
- **Not equivalent isolation to Docker/VM.** Running the business ELF directly
  would bypass the gateway security model; this driver is only meaningful with
  the OpenShell sandbox boundary ELF in the guest.
- **No suspend/resume.** gvx `pause`/`unpause` is not retained-memory suspend.
- **No image pull.** Docker Hub is unreachable from Windows in the test setup;
  images must be pre-staged as local OCI tars. Production image acquisition is
  out of scope.
- **Process control is best-effort.** Termination and liveness use `taskkill`/
  `kill -0` on the host; there is no daemon or kernel driver to fence processes.
- **Windows secret file ACLs.** Staged secret files use Unix `0600`; on Windows
  callers must restrict the `session_dir` ACL themselves.
- **Experimental maturity.** gvx is a young project (~0.4x); syscall
  compatibility with MoonBit native binaries is only smoke-tested (READY).
