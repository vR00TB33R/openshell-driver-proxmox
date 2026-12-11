# openshell-driver-proxmox

An [OpenShell](https://github.com/ai-openshell/openshell) compute driver that runs
each sandbox as its own Proxmox VE guest: a QEMU VM by default, or an
unprivileged LXC container.

Sandboxed agents get no network device. All of their traffic goes through the
OpenShell supervisor on the Proxmox host, which enforces the sandbox's policy.

> **Status: preview.** Packaged as a Debian package with `setup` and `doctor`
> commands. Single node only.

## How it works

```
openshell CLI → openshell-gateway ─(Unix socket)→ openshell-driver-proxmox
                                                   ├─ Proxmox API (read-only token) + pct/qm
                                                   └─ one supervisor unit per sandbox
                                                         │ vsock (VM) / Unix socket (LXC)
                                                   guest without a NIC → openshell-sandbox → agent
```

The driver runs on the Proxmox node as an OpenShell
[extension compute driver](https://github.com/ai-openshell/openshell/blob/main/docs/extensibility/drivers.mdx).
See [docs/architecture.md](docs/architecture.md) for the design and
[docs/security.md](docs/security.md) for the threat model.

## Requirements

- Proxmox VE 9.1 or newer, single node.
- OpenShell gateway and CLI matching the pinned OpenShell release (v0.1.12).
- LXC sandboxes only: Landlock enabled on the host kernel (`lsm=` must include `landlock`).

## Install

Install the Debian package, run `openshell-driver-proxmox setup`, point the
OpenShell gateway at the driver and run `openshell-driver-proxmox doctor`.
[docs/operations.md](docs/operations.md) has the steps;
[`packaging/config/driver.toml.example`](packaging/config/driver.toml.example)
lists every setting.

## Development

```shell
mise run ci      # format check, clippy, tests, supply-chain policy
mise run test    # tests only
mise run deb     # Debian package in dist/
```

Tests never touch Proxmox: they use an in-memory fake behind the `Pve` trait.
End-to-end tests run OpenShell's conformance suite on a real node through a
self-hosted runner; see [e2e/README.md](e2e/README.md) and
[CONTRIBUTING.md](CONTRIBUTING.md).

## Not yet supported

Multi-node clusters, GPU passthrough, user volumes, and suspend and resume.

## License

Apache-2.0. See [LICENSE](LICENSE).
