#!/usr/bin/env bash
# One-time root setup of the end-to-end test driver and gateway on a node
# that already runs the production driver. Usage:
#
#   e2e/host/install.sh <runner-user>
#
# <runner-user> is the account the GitHub Actions runner runs as. It gets the
# test gateway's client certificate and may run openshell-e2e-deploy as root.
set -euo pipefail

runner="${1:?usage: install.sh <runner-user>}"
here="$(cd "$(dirname "$0")" && pwd)"
id "$runner" >/dev/null
id openshell >/dev/null

# Pool, readable by the driver's read-only token.
pveum pool list --output-format json | grep -q '"poolid":"openshell-e2e"' \
  || pveum pool add openshell-e2e --comment "OpenShell end-to-end tests"
pveum acl modify /pool/openshell-e2e --users openshell-driver@pve --roles PVEAuditor
pveum acl modify /pool/openshell-e2e --tokens 'openshell-driver@pve!driver' --roles PVEAuditor

install -D -m 0644 "$here/e2e.toml.in" /usr/local/share/openshell-e2e/e2e.toml.in
install -D -m 0755 "$here/openshell-e2e-deploy" /usr/local/sbin/openshell-e2e-deploy
install -m 0644 "$here/gateway-e2e.toml" /etc/openshell/gateway-e2e.toml
install -m 0644 "$here"/openshell-*-e2e.service /etc/systemd/system/
printf '%s ALL=(root) NOPASSWD: /usr/local/sbin/openshell-e2e-deploy\n' "$runner" \
  >/etc/sudoers.d/openshell-e2e
chmod 0440 /etc/sudoers.d/openshell-e2e
visudo -cf /etc/sudoers.d/openshell-e2e

# Own PKI and database for the test gateway.
install -d -m 0700 -o openshell -g openshell /var/lib/openshell-e2e
if [ ! -f /var/lib/openshell-e2e/tls/ca.crt ]; then
  openshell-gateway generate-certs --output-dir /var/lib/openshell-e2e/tls \
    --server-san 127.0.0.1 --server-san localhost
  chown -R openshell:openshell /var/lib/openshell-e2e/tls
fi
systemctl daemon-reload

# The runner's CLI registration for the test gateway.
home="$(getent passwd "$runner" | cut -d: -f6)"
mtls="$home/.config/openshell/gateways/e2e/mtls"
install -d -m 0700 -o "$runner" "$mtls"
for file in ca.crt tls.crt tls.key; do
  source=/var/lib/openshell-e2e/tls/client/$file
  [ "$file" = ca.crt ] && source=/var/lib/openshell-e2e/tls/ca.crt
  install -m 0600 -o "$runner" "$source" "$mtls/$file"
done
runuser -u "$runner" -- openshell gateway add https://127.0.0.1:17680 --local --name e2e >/dev/null 2>&1 || true
echo "Done. Deploy a build with: sudo openshell-e2e-deploy <build-dir> vm"
