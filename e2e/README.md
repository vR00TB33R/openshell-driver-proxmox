# End-to-end tests

`e2e/run.sh` builds the checkout, deploys it as a separate test driver on a
Proxmox node, and runs OpenShell's conformance suite (from the OpenShell tag
the driver pins) against VM sandboxes and then LXC sandboxes. The
[E2E workflow](../.github/workflows/e2e.yml) runs it on a self-hosted GitHub
Actions runner on that node.

## How it is isolated

The test driver and its gateway run beside the production ones and share
nothing they could break:

| | Production | Tests |
|---|---|---|
| Proxmox pool | `openshell` | `openshell-e2e` |
| VMIDs | 9000-9899 | 9900-9999 |
| Driver | `openshell-driver-proxmox` | `openshell-driver-proxmox-e2e` (`/usr/local/lib/openshell-e2e/`) |
| Gateway | `openshell-gateway-proxmox`, port 17670 | `openshell-gateway-proxmox-e2e`, `127.0.0.1:17680` |
| Gateway PKI and database | `/var/lib/openshell` | `/var/lib/openshell-e2e` |
| Guest init | `runtime/current` | `runtime-e2e` (the build under test) |

Each driver acts only on guests in its own pool and range, and removes only
templates in its own pool. Per-sandbox state shares
`/var/lib/openshell-proxmox/sandboxes/` (sandbox ids are unique), because the
supervisor unit reads it from there.

## Set up the node (once)

1. Install and set up the production driver ([docs/operations.md](../docs/operations.md)).
2. Create an unprivileged user for the runner, with Rust (rustup) in its
   home, and register a
   [self-hosted runner](https://docs.github.com/actions/hosting-your-own-runners)
   for the repository as that user, with the labels `self-hosted`, `linux`
   and `proxmox`. Registration needs a token from the repository's
   **Settings → Actions → Runners** page.
3. As root, from a checkout:

   ```shell
   e2e/host/install.sh <runner-user>
   ```

   It creates the `openshell-e2e` pool with read access for the driver's
   token, installs the test units, configuration and the
   `openshell-e2e-deploy` wrapper, generates the test gateway's PKI, and
   registers the test gateway (`e2e`) for the runner user.
4. In the repository's **Settings → Environments**, create `proxmox-e2e` with
   required reviewers.

## What the runner may do

`e2e/run.sh` needs root once per guest kind: to install the build and restart
the test driver. The runner user may run exactly one command as root,
`/usr/local/sbin/openshell-e2e-deploy`, through sudo.

That command installs driver code from the checkout and runs it as root, so a
job is as powerful as root on the node. The workflow therefore runs only for
`main`, manual runs, and pull requests from this repository that carry the
`e2e` label, never for forks, and always waits for an environment reviewer.
Review a pull request's code before approving its e2e run.

## Run by hand

```shell
e2e/run.sh            # VM, then LXC
e2e/run.sh lxc        # one guest kind
```

The script deletes every sandbox on the test gateway when it finishes,
whether the tests pass or not.
