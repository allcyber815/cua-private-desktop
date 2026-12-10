# CUA Private Desktop Overlay

This repository is the canonical source for the WebGPT-maintained Windows CUA Driver private-desktop overlay and its public Windows build/verification workflow.

## Upstream

- Based on: https://github.com/trycua/cua
- Upstream component: CUA Driver
- Pinned upstream source: see `cua-private-desktop/upstreams.toml`
- Upstream license: MIT
- Upstream copyright: Copyright (c) 2025 Cua AI, Inc.

This repository maintains an overlay separately from upstream CUA. Its presence here does **not** imply that upstream CUA has adopted or endorsed these changes.

## Verified 0.73.7 source

- Upstream CUA Driver version: 0.73.7, commit fb3fb6b9a05ac64c9a3775e226814aab2718a0c9.
- Overlay build source: 6c1d9b745b22606a22d1c26de2c18af343e4cc6e, preserving the verified full-pixel private-desktop overlay.
- [Windows release CI run 48539858359](https://github.com/allcyber815/cua-private-desktop/actions/runs/48539858359) passed the configured contract, core, platform-Windows, SDK ABI and private-desktop semantic tests and produced four hash-recorded executables.
- Artifact archive SHA-256: ff4efe752a72f8438593f6ee771dd48b842134a706e9e7a9a497a90fedc15ca5.
- B13 adds selective shallow UIA caching for small WinForms prefixes while keeping the existing subtree path for wide, deeper and query reads. Provider-specific performance is not universal; private-desktop and stale-token safety remain required.

## Previously verified 0.73.1 source

- Upstream CUA Driver version: 0.73.1, commit ae2bd1d0ffc2eedb327f4169e220c1bdb059bbc1.
- Overlay build source: 8d14e71d4cdbc20295d921cef7ae6f42b55db60e.
- [Windows CI run 47730254952](https://github.com/allcyber815/cua-private-desktop/actions/runs/47730254952) passed all configured build gates and 2,041 tests across contract, core, Windows, SDK ABI, and private-desktop semantic suites, and produced four hash-recorded artifacts. Optional provider-specific tests and interactive/benchmark cases were not included.
- The artifact archive SHA-256 is `7bc5d0214e9d35ee49eb2e5bfa7ea16c94ec3313ac86783d255be9e3c05fb7bf`. The embedded build receipt identifies the exact upstream and overlay commits. Documentation-only changes after the tested commit do not change the build source.

## Previously verified 0.41.2 source

- Upstream CUA Driver version: 0.41.2, commit 86b5ea2d403017d224bb7a1057f1841668b0a68c.
- Overlay build source: e5c1fa2ef6ccc48a6f0d8cd37ff82b4b8e68c128.
- [Windows CI run 42369914594](https://github.com/allcyber815/cua-private-desktop/actions/runs/42369914594) passed contract, core, Windows, SDK ABI, and private-desktop semantic tests, and produced four hash-recorded artifacts.

The previous source manifest and build receipt remain available at the pinned 0.41.2 commit. The source manifest identifies the current 0.73.7 overlay; it does not attest machine-specific deployment. Runtime health, installation and ChatGPT action-schema verification must be established from the managed runtime, not inferred from this public repository. Optional provider-specific conformance fixtures are not part of the default CI suite.
## Layout

- `cua-private-desktop/overlay/` — tracked patch plus overlay files
- `cua-private-desktop/scripts/` — sparse materialization, capture, low-disk verification, conformance, and remote-build scripts
- `cua-private-desktop/test-fixtures/` — private-desktop conformance fixtures
- `cua-private-desktop/upstreams.toml` — exact upstream version/commit pin
- `.github/workflows/cua-private-desktop-remote-build.yml` — public Windows deep-build lane

## Build model

Ordinary source work uses the low-disk sparse materialization flow and does not require a full upstream clone or a preserved Cargo target tree.

Windows compilation and tests run only on GitHub-hosted `windows-latest` runners by default. The workflow uses read-only repository permissions and requires no repository secrets.

- **Development:** pushes to `chatgpt/cua-*` run format/metadata checks, targeted Cargo checks, private-desktop semantic integration tests, and the private execution-environment unit tests. No installable artifact or full release receipt is produced.
- **Release:** pushes to `main` and manual workflow dispatch with `mode: release` retain all existing regression, ABI, release-build, packaging and receipt gates. Dispatch a release on the exact candidate branch before deployment; a successful development run alone is not a release gate.
- Both lanes restore a pinned Rust dependency cache after sparse materialization. Workspace binaries are not cached as release artifacts. A cache miss must build normally; cache savings are measured from CI, not assumed.

Use the existing low-disk verifier locally before pushing. Do not build the Rust workspace locally merely to iterate on a patch.

## Public-repository security model

Treat workflow logs and uploaded build artifacts as public data. Do not commit runtime profiles, machine state, credentials, local paths, tunnel state, crash dumps, caches, or generated deployment material.

## License

MIT. See `LICENSE`.
