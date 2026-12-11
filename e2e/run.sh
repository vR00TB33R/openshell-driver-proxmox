#!/usr/bin/env bash
# End-to-end tests on a Proxmox node prepared with e2e/host/install.sh: build
# this checkout, deploy it as the test driver, and run OpenShell's
# conformance suite and a root disk size check against VM and then LXC
# sandboxes.
#
#   e2e/run.sh [vm] [lxc]          (default: both)
#
# Runs as the CI runner user (sudo for openshell-e2e-deploy only) or as root.
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"
guests=("$@")
[[ ${#guests[@]} -gt 0 ]] || guests=(vm lxc)
gateway="${E2E_GATEWAY:-e2e}"
openshell_tag="v$(sed -n 's/^pub const OPENSHELL_VERSION: &str = "\(.*\)";/\1/p' \
  crates/openshell-driver-proxmox/src/runtime.rs)"
work="${E2E_WORK:-$repo/target/e2e}"
sudo=()
[[ $(id -u) -eq 0 ]] || sudo=(sudo -n)

cargo build --locked --release -p openshell-driver-proxmox
cargo build --locked --release -p openshell-proxmox-init --target x86_64-unknown-linux-musl
build="$work/build"
mkdir -p "$build"
cp target/release/openshell-driver-proxmox \
  target/x86_64-unknown-linux-musl/release/openshell-proxmox-init "$build/"

# OpenShell's conformance suite at the release the driver is built against.
suite="$work/openshell-$openshell_tag"
if [[ ! -d "$suite/tests/suites/conformance" ]]; then
  rm -rf "$suite"
  git clone --quiet --depth 1 --branch "$openshell_tag" \
    https://github.com/ai-openshell/openshell.git "$suite"
fi

# Tests that run python3, curl, git or openssl default to an image OpenShell
# builds locally and never publishes. Use the pullable, digest-pinned image
# OpenShell's own VM runner uses, read from the suite so it follows the tag.
if [[ -z "${OPENSHELL_TEST_PYTHON_IMAGE:-}" ]]; then
  OPENSHELL_TEST_PYTHON_IMAGE="$(sed -n 's/^E2E_PULLABLE_PYTHON_IMAGE="\(.*\)"$/\1/p' \
    "$suite/e2e/support/conformance.sh")"
  [[ -n "$OPENSHELL_TEST_PYTHON_IMAGE" ]] || {
    echo "set OPENSHELL_TEST_PYTHON_IMAGE: the suite names no pullable Python image" >&2
    exit 1
  }
fi
export OPENSHELL_TEST_PYTHON_IMAGE
echo "python test image: $OPENSHELL_TEST_PYTHON_IMAGE"

cleanup() {
  openshell --gateway "$gateway" sandbox list 2>/dev/null \
    | sed 's/\x1b\[[0-9;]*m//g' | awk 'NR > 1 { print $1 }' \
    | xargs -r -n 1 openshell --gateway "$gateway" sandbox delete >/dev/null 2>&1 || true
}
trap cleanup EXIT

# The root filesystem fills the sandbox disk (default 16 GiB), not just the
# template it was cloned from. ext4 overhead keeps it a little under 16 GiB.
check_root_disk() {
  local kib
  kib=$(openshell --gateway "$gateway" sandbox create --no-keep --no-tty -- df -Pk / \
    | sed 's/\x1b\[[0-9;]*m//g' | awk '$NF == "/" { print $2 }')
  echo "root filesystem: ${kib:-unknown} KiB"
  [[ ${kib:-0} -ge $((14 * 1024 * 1024)) ]]
}

status=0
for guest in "${guests[@]}"; do
  echo "=== conformance on $guest sandboxes"
  "${sudo[@]}" /usr/local/sbin/openshell-e2e-deploy "$build" "$guest"
  for _ in $(seq 1 30); do
    openshell --gateway "$gateway" status >/dev/null 2>&1 && break
    sleep 2
  done
  (
    cd "$suite/tests/suites/conformance"
    OPENSHELL_GATEWAY="$gateway" OPENSHELL_BIN="$(command -v openshell)" \
      cargo test --locked --no-fail-fast -- --test-threads=2
  ) || status=1
  echo "=== root disk size on $guest sandboxes"
  check_root_disk || status=1
  cleanup
done
exit "$status"
