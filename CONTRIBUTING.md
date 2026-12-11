# Contributing

## Setup

Install [rustup](https://rustup.rs) and [mise](https://mise.jdx.dev). The
toolchain version comes from `rust-toolchain.toml`.

```shell
mise install     # cargo-nextest, cargo-deny
mise run ci      # what CI runs: format check, clippy, tests, supply-chain policy
```

## Code guidelines

- Keep modules small and single-purpose; see the code map in
  [docs/architecture.md](docs/architecture.md).
- Keep logic pure where possible. Only `pve/`, supervisor management and
  file staging may have side effects.
- Reach Proxmox only through the `Pve` trait, and test with `FakePve`.
- Clippy runs with `pedantic` and `nursery` lints as errors. Fix the code
  rather than adding `allow`s; if an `allow` is truly needed, say why.
- Never put secrets in logs, errors, guest config or descriptions.

## Commits and pull requests

- Use [Conventional Commits](https://www.conventionalcommits.org/):
  `feat(lxc): ...`, `fix(watch): ...`, `docs: ...`. The PR title is checked in CI
  and drives the changelog.
- Every PR runs `CI`. Changes to lifecycle code must also pass the e2e
  workflow on the self-hosted Proxmox runner before release: label the PR
  `e2e` (see [e2e/README.md](e2e/README.md)).

## Releases

The driver's version is always the OpenShell release it is built against, so
it changes only when OpenShell is bumped (below). Push a tag `v<version>` for
the first package of that version (Debian revision 1, e.g. `0.1.12-1`), and
`v<version>-<n>` for a driver-only fix (e.g. `v0.1.12-2`). The `Release`
workflow checks the tag against the crate version, builds the Debian package,
attests its provenance and publishes it with `SHA256SUMS`.

## Bumping OpenShell

The OpenShell crates, the deployed `openshell-sandbox` and
`openshell-supervisor` binaries, and the conformance suite must all come from
the same OpenShell release.

1. Update the `tag` of every `openshell-*` entry in the root `Cargo.toml`, and
   set `version` in `[workspace.package]` to the same release (a test checks
   that they match).
2. Update the archive and binary checksums in
   `crates/openshell-driver-proxmox/src/runtime.rs` from the release's
   `*-checksums-sha256.txt` files.
3. Run `cargo update -p openshell-core` and `mise run ci`.
4. Run the e2e workflow before merging.
