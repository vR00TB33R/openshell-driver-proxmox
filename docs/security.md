# Security model

## Isolation

| | VM (default) | LXC |
|---|---|---|
| Boundary | KVM: the agent cannot reach the host kernel | Shared host kernel, unprivileged user namespace |
| Network | No NIC; vsock to the supervisor only | No NIC; Unix socket to the supervisor only |
| Inside the guest | Landlock, seccomp, capability-free agent | Same, plus Proxmox's AppArmor and seccomp profiles |
| Host requirement | None | Landlock enabled on the host kernel |

VMs use the host CPU model (`cpu: host`): agent runtimes such as Bun need
SSE4.2 and AVX, which QEMU's default model lacks. The guest sees the host's
CPU model and features, as any KVM guest with that setting does. Sandboxes
are never live-migrated, so the host model costs nothing.

Use VMs for untrusted agents. LXC trades isolation for speed. Operators
control which kinds are allowed (`allowed_guests`). A sandbox can only pick
its own kind when the operator also sets `allow_driver_config = true`.

## Network fence

Guests are created without network devices, and Proxmox starts QEMU with
`-nodefaults`, so no device appears implicitly. Before each start, the driver
re-reads the guest's configuration and refuses to start it if a network
device has appeared. The only path out is the supervisor, which applies the
sandbox's OpenShell policy to every connection.

## The driver runs as root

Root is required for LXC bind mounts and QEMU `args`. Because of that:

- The driver never runs a shell. Every Proxmox command is an argument vector.
- Every value derived from a sandbox request is validated against a strict
  pattern before use. Request-supplied host paths are never accepted.
- The driver touches only guests that pass every ownership check: VMID in
  range, driver pool, `openshell` tag, ownership marker, and host record.
  Other guests on the node are invisible to it.
- The Proxmox API token is read-only (`PVEAuditor` on the pool).
- The gateway runs as an unprivileged user and reaches the driver only
  through a socket owned by its uid, with the peer uid checked on every
  connection.

## Secrets

Gateway credentials go only to the per-sandbox supervisor, as root-only
files. They never appear in guest configuration, environment variables,
descriptions or logs. The guest receives only the material it needs to verify
its supervisor.

## Reporting a vulnerability

See [SECURITY.md](../SECURITY.md).
