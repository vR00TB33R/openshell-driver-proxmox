# Architecture

## Where the driver sits

OpenShell's gateway owns the public API, policy and sandbox records. A compute
driver only places sandboxes on a runtime. This driver is an *extension*
driver: a separate process that serves OpenShell's `compute_driver.proto` on a
Unix socket. The gateway, driver and supervisors all run on the Proxmox node.

```
openshell-gateway (User=openshell)
   │ gRPC over /run/openshell-proxmox/driver.sock (owned by the gateway uid, SO_PEERCRED-checked)
   ▼
openshell-driver-proxmox (root)
   ├─ reads:  Proxmox HTTP API on 127.0.0.1:8006 (CA-pinned, read-only token)
   ├─ writes: pct / qm (argv only, never a shell)
   └─ starts: openshell-proxmox-supervisor@<sandbox>.service
```

Root is needed because Proxmox lets only `root@pam` set LXC bind mounts and
QEMU `args`. Those two features give each guest a private channel to its
supervisor without a network device.

## Inside a sandbox

| Part | Runs where | Holds |
|---|---|---|
| `openshell-supervisor` | Host, one systemd unit per sandbox | Gateway credentials, policy, all egress |
| `openshell-sandbox` | Inside the guest | Nothing secret; launches the agent capability-free |
| Agent | Inside the guest | Its workload |

The guest has **no network device**. The agent's TCP and DNS requests go
through `openshell-sandbox` to the supervisor, which decides on each one.

| Guest | Channel to supervisor |
|---|---|
| VM (default) | vsock, opened by the guest; the supervisor checks the guest's CID |
| LXC | Unix socket in a bind-mounted host directory |

## Code map

| Module | Job |
|---|---|
| `main.rs` | CLI, socket, server startup and shutdown |
| `config.rs` | `driver.toml` parsing and validation |
| `grpc.rs` | Thin adapter from gRPC to the driver |
| `capabilities.rs` | Protocol negotiation with the gateway |
| `driver/` | Lifecycle orchestration; `validate.rs` checks requests |
| `pve/` | The `Pve` trait: the only way the driver reaches Proxmox |
| `watch.rs` | Polls Proxmox and turns changes into watch events |
| `status.rs` | Maps guest state to OpenShell conditions |
| `ownership.rs` | Decides which guests are the driver's |
| `resources.rs` | CPU and memory quantities to Proxmox values |
| `socket.rs` | The gateway-facing Unix socket |
| `image/` | OCI image to Proxmox templates, and pruning of unused ones |
| `pve/lxc_raw.rs` | Raw `lxc.*` keys (the process limit) in container configs |
| `runtime.rs` | The pinned OpenShell runtime binaries: download and verification |
| `setup.rs`, `doctor.rs` | Node preparation and read-only checks |

## State

The driver keeps no database. It rebuilds its view from Proxmox on every poll:
a guest belongs to the driver only if its VMID is in range, it is in the
driver's pool, it has the `openshell` tag, and its description holds a
matching ownership marker. Destructive operations also require the driver's
host record for that sandbox.

## Status reporting

Proxmox has no event stream, so the driver polls one API call every two
seconds and diffs the result. The gateway derives a sandbox's phase from the
`Ready` condition: `Starting` while provisioning, `True` while the guest runs,
and OpenShell's standard stopped and exited reasons otherwise. A sandbox
becomes usable once its supervisor also connects to the gateway.

## Version coupling

The driver depends on OpenShell crates pinned to one release tag. The
`openshell-sandbox` and `openshell-supervisor` binaries it deploys must come
from that same release, because their boundary messages reject unknown
fields. Bump them together; see [CONTRIBUTING.md](../CONTRIBUTING.md).
