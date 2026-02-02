# CyberZed

[![Zed](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/zed-industries/zed/main/assets/badge/v0.json)](https://zed.dev)
[![CI](https://github.com/zed-industries/zed/actions/workflows/run_tests.yml/badge.svg)](https://github.com/zed-industries/zed/actions/workflows/run_tests.yml)

CyberZed is a **high-performance, multiplayer code editor** forked from [zed-industries/zed](https://github.com/zed-industries/zed).

We build CyberZed because upstream contribution can take time; long review/merge cycles can drain community energy. This fork aims to:

- Ship **more aggressive / experimental** improvements (especially around agent UX and performance).
- Keep changes **aligned with Zed’s philosophy** (performance-first, pragmatic UX).
- Make it easy to **upstream** suitable changes by keeping them clearly identifiable and extractable.

---

## What’s different?

- **Faster iteration** on experimental features.
- **Upstream-friendly discipline**: changes that are good candidates for upstream should be kept small and documented so they can be cherry-picked into a clean PR.

> Tip: In this repo, we try to note upstreamable changes in commit messages/PR descriptions so they can be migrated into a dedicated “upstream PR” branch or another fork later.

---

## Installation

If you just want Zed, download it from `https://zed.dev/download`.

CyberZed may not always provide official binaries. If you want CyberZed specifically, build from source (see next section).

---

## Developing CyberZed

CyberZed follows Zed’s build workflow:

- [Building Zed for macOS](./docs/src/development/macos.md)
- [Building Zed for Linux](./docs/src/development/linux.md)
- [Building Zed for Windows](./docs/src/development/windows.md)

---

## Contributing (to CyberZed and/or upstream)

See [CONTRIBUTING.md](./CONTRIBUTING.md).

If you are adding a feature that you believe should land upstream, please:

- Keep the change **minimal and focused** (avoid mixing unrelated refactors).
- Add a short note in the PR description explaining:
  - **Why** it’s needed
  - **Which files** are touched
  - How it can be **cherry-picked** into a clean upstream PR

---

## Licensing

CyberZed inherits Zed’s licensing and third-party dependency requirements.

License information for third party dependencies must be correctly provided for CI to pass.

We use [`cargo-about`](https://github.com/EmbarkStudios/cargo-about) to automatically comply with open source licenses. If CI is failing, check the following:

- Is it showing a `no license specified` error for a crate you've created? If so, add `publish = false` under `[package]` in your crate's Cargo.toml.
- Is the error `failed to satisfy license requirements` for a dependency? If so, first determine what license the project has and whether this system is sufficient to comply with this license's requirements. If you're unsure, ask a lawyer. Once you've verified that this system is acceptable add the license's SPDX identifier to the `accepted` array in `script/licenses/zed-licenses.toml`.
- Is `cargo-about` unable to find the license for a dependency? If so, add a clarification field at the end of `script/licenses/zed-licenses.toml`, as specified in the [cargo-about book](https://embarkstudios.github.io/cargo-about/cli/generate/config.html#crate-configuration).

---

## Sponsorship

If you’d like to financially support upstream Zed development, consider GitHub Sponsors for Zed Industries:
`https://github.com/sponsors/zed-industries`
