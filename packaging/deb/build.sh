#!/usr/bin/env bash
# Build the openshell-driver-proxmox Debian package from release binaries.
#
#   packaging/deb/build.sh <version> <out-dir>
#
# <version> is the driver (= OpenShell) version, optionally with a Debian
# revision: 0.1.12 builds 0.1.12-1, 0.1.12-2 is a driver-only fix.
#
# Expects, relative to the repository root (`mise run dist` builds both):
#   target/release/openshell-driver-proxmox            (built on Debian trixie)
#   target/x86_64-unknown-linux-musl/release/openshell-proxmox-init
set -euo pipefail

version="${1:?usage: build.sh <version> <out-dir>}"
out="${2:?usage: build.sh <version> <out-dir>}"
version="${version#v}"
[[ "$version" =~ ^([0-9]+\.[0-9]+\.[0-9]+)([~+][0-9A-Za-z.~+]+)?(-[1-9][0-9]*)?$ ]] || {
  echo "not a package version: $version" >&2
  exit 1
}
openshell="${BASH_REMATCH[1]}"
[[ -n "${BASH_REMATCH[3]}" ]] || version="$version-1"
repo="$(cd "$(dirname "$0")/../.." && pwd)"
driver="$repo/target/release/openshell-driver-proxmox"
init="$repo/target/x86_64-unknown-linux-musl/release/openshell-proxmox-init"
maintainer="${DEB_MAINTAINER:-vR00TB33R <vR00TB33R@users.noreply.github.com>}"
for binary in "$driver" "$init"; do
  [[ -x "$binary" ]] || { echo "missing $binary; run: mise run dist" >&2; exit 1; }
done

pkg="$(mktemp -d)"
trap 'rm -rf "$pkg"' EXIT
chmod 0755 "$pkg"
doc="$pkg/usr/share/doc/openshell-driver-proxmox"

install -D -m 0755 "$driver" "$pkg/usr/bin/openshell-driver-proxmox"
install -D -m 0755 "$init" "$pkg/usr/lib/openshell-driver-proxmox/openshell-proxmox-init"
install -d "$pkg/usr/lib/systemd/system"
install -m 0644 "$repo"/packaging/systemd/*.service "$pkg/usr/lib/systemd/system/"
install -D -m 0644 "$repo/packaging/config/driver.toml.example" "$doc/driver.toml.example"
install -m 0644 "$repo/README.md" "$repo/SECURITY.md" "$doc/"
install -d "$doc/docs"
install -m 0644 "$repo"/docs/*.md "$doc/docs/"
install -m 0644 "$repo/LICENSE" "$doc/copyright"

install -d "$pkg/DEBIAN"
install -m 0755 "$repo"/packaging/deb/{postinst,prerm,postrm} "$pkg/DEBIAN/"
cat >"$pkg/DEBIAN/control" <<CONTROL
Package: openshell-driver-proxmox
Version: $version
Architecture: amd64
Maintainer: $maintainer
Section: admin
Priority: optional
Depends: pve-manager (>= 9.0), pve-container, qemu-server, skopeo, e2fsprogs, tar, systemd
Recommends: openshell (>= $openshell)
Installed-Size: $(du -sk --exclude=DEBIAN "$pkg" | cut -f1)
Homepage: https://github.com/vR00TB33R/openshell-driver-proxmox
Description: OpenShell compute driver for Proxmox VE
 Runs OpenShell sandboxes as Proxmox VMs or unprivileged LXC containers with
 no network device; each sandbox reaches the network only through its
 OpenShell supervisor on the node. Run "openshell-driver-proxmox setup" after
 installing.
CONTROL

mkdir -p "$out"
deb="$out/openshell-driver-proxmox_${version}_amd64.deb"
dpkg-deb --root-owner-group -Zxz --build "$pkg" "$deb" >/dev/null
echo "$deb"
