# Operations

How to install and run the driver on a Proxmox node.

## 1. Install

Install the OpenShell package of the release the driver pins (v0.1.12), then
the driver's Debian package from its GitHub release:

```shell
apt install ./openshell-driver-proxmox_<version>_amd64.deb
```

Check the download first with `sha256sum -c SHA256SUMS`, and optionally with
`gh attestation verify openshell-driver-proxmox_<version>_amd64.deb --repo <owner>/openshell-driver-proxmox`.

The package installs the driver, the static guest init, and three systemd
units: the driver, a gateway unit wired to it, and the per-sandbox supervisor
template. It enables nothing by itself.

## 2. Prepare the node

```shell
install -D -m 0644 /usr/share/doc/openshell-driver-proxmox/driver.toml.example \
  /etc/openshell-proxmox/driver.toml       # then edit; set gateway_uid
openshell-driver-proxmox setup
```

`setup` is safe to rerun. It changes only what is missing:

- creates the `openshell-supervisor` system user;
- loads `vhost_vsock` now and at boot (VM sandboxes);
- creates the Proxmox pool, a user with `PVEAuditor` on that pool only, and
  an API token, written to `api.token_file` with mode `0600`;
- downloads `openshell-sandbox` and `openshell-supervisor` of the pinned
  OpenShell release, verifies their SHA-256 against checksums built into the
  driver, installs them with the guest init into
  `/var/lib/openshell-proxmox/runtime/<version>/` and points `current` at it.

LXC sandboxes need Landlock on the host kernel. `setup --enable-landlock` adds
it to GRUB's kernel command line; reboot the node afterwards. Nodes that boot
through `proxmox-boot-tool` need `lsm=landlock,lockdown,yama,integrity,apparmor`
in `/etc/kernel/cmdline` and `proxmox-boot-tool refresh` instead.

## 3. Gateway

Create the gateway user and its TLS and launch-signing material:

```shell
useradd --system --home-dir /var/lib/openshell --create-home --shell /usr/sbin/nologin openshell
install -d -o openshell -g openshell -m 0700 /var/lib/openshell/tls
runuser -u openshell -- env HOME=/var/lib/openshell \
  openshell-gateway generate-certs --output-dir /var/lib/openshell/tls
```

Put the uid of `openshell` into `gateway_uid` in the driver config. Configure
`/etc/openshell/gateway.toml` with `compute_driver = "proxmox"`, the TLS
files, `[openshell.gateway.gateway_jwt]` pointing at
`/var/lib/openshell/tls/jwt/`, and
`[openshell.drivers.proxmox] socket_path = "/run/openshell-proxmox/driver.sock"`.

## 4. Start and check

```shell
systemctl enable --now openshell-driver-proxmox openshell-gateway-proxmox
openshell-driver-proxmox doctor
```

`doctor` checks the configuration, Landlock, vsock, the VM kernel and guest
modules, the supervisor user and unit, the runtime binaries against their
pinned checksums, the CA, token and registry files (and that secrets are not
readable by others), the Proxmox API token, the storages, the tools the
driver runs and the service. It exits non-zero when anything fails.

Optionally pre-build an image's templates so the first sandbox starts fast:

```shell
openshell-driver-proxmox image prepare nvcr.io/nvidia/base/ubuntu:24.04 --guest vm
```

## Upgrades

Install the new package. It restarts a running driver, and sandboxes keep
running meanwhile. Then run `openshell-driver-proxmox setup` again: a new
driver release can pin a new OpenShell release, whose runtime `setup`
installs beside the old one. Upgrade the OpenShell package to the same
release.

VM sandboxes pick up a new init when they start.

## Image templates

The first sandbox from an image builds its templates (an LXC template, plus a
VM template for VMs); later sandboxes are linked clones. Every hour the driver
removes the templates, archive and record of each image that no sandbox uses
and that has gone unused for `unused_image_days` (default 7; 0 removes them
as soon as they are unused).

## Limits

- `[defaults]` and `[limits]` bound cores, memory and disk per sandbox.
- An LXC sandbox runs at most `defaults.lxc_pids_max` processes (default
  4096), set as the container's `lxc.cgroup2.pids.max`. VMs have their own
  kernel.

## Troubleshooting

| Symptom | Where to look |
|---|---|
| Anything | `openshell-driver-proxmox doctor` |
| Sandbox fails to start | The gateway error includes the guest console. Full logs: `journalctl -u openshell-driver-proxmox`. |
| A container does not start | `pvesh get /nodes/<node>/tasks --typefilter vzstart --limit 1`, then that task's log. |
| A VM does not boot | `/var/lib/openshell-proxmox/sandboxes/<id>/console.log` (serial console). |
| Supervisor problems | `journalctl -u openshell-proxmox-supervisor@<sandbox-id>`. |
| "symlink encountered" from Proxmox | A bind-mount source contains a symlink; the driver resolves `runtime_dir`, so check custom paths. |
