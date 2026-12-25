# [S] Empty default features on moq-video and moq-transcode

## Goal

Set `default = []` on `rs/moq-video/Cargo.toml` and `rs/moq-transcode/Cargo.toml` so hardware codec stacks (`mediacodec`, `nvidia`, `v4l2`, `vaapi`) are explicit opt-in features everywhere, matching the workspace `Cargo.toml` and every downstream consumer (`moq-dev/moq.pro`, `moq-dev/obs`, `kixel-ai/kixel.ai`) without forcing every Cargo user to remember `default-features = false`.

Non-goals: gating `usage-rs` behind a `cli` feature (the maintainer decided on 2026-12-25 to keep `usage-rs` unconditional and standardize Rust consumers on `usage-rs`), or changing feature gates on `moq-mux`, `moq-tokio`, or `moq-relay` (tracked separately in sibling `0.23` quests linked below).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`):
- ✅ Empty `default = []` on `moq-video` and `moq-transcode` in `0.23` while keeping `usage-rs` unconditional across all crates (rejected: adding a `cli` feature gate for `usage-rs` in `0.23` or `0.22.x`).

Verified state on `main` (`7ae570519b`):
- `rs/moq-video/Cargo.toml:30`: `default = ["mediacodec", "nvidia", "v4l2", "vaapi"]`, while the root `Cargo.toml` already disables defaults (`default-features = false`) and turns codecs on explicitly per binary/crate.
- `rs/moq-transcode/Cargo.toml:20`: `default = ["nvidia", "v4l2", "vaapi"]`, mirroring `moq-video`.

Implementation guidance:
- Set `default = []` in `rs/moq-video/Cargo.toml` and `rs/moq-transcode/Cargo.toml`, and update the feature comments explaining that hardware backends are opt-in alongside `openh264`, `capture`, `render`, and `pipewire`.
- Audit every workspace member (`rs/*/Cargo.toml`), `justfile`, CI workflow (`.github/workflows/`), `nix/overlay.nix`, and `rs/moq-ffi` / `rs/moq-cli` / `rs/moq-relay` build configuration so binaries and tests that expect hardware codecs explicitly list the features they intend (`nvidia`, `vaapi`, `v4l2`, `mediacodec`, etc.) and `just check` / `just rs features` continue compiling all backends.
- Run `cargo hakari generate` / `just check` to keep `workspace-hack` and `Cargo.lock` / `rs/Cargo.nix` in sync.
- Document the breaking feature default change in `rs/moq-video/MIGRATE.md` and `rs/moq-transcode/MIGRATE.md`, and mark the PR with `!`.
- **Downstream follow-ups**:
  - Downstream consumers (`moq-dev/moq.pro`, `moq-dev/obs`, `kixel-ai/kixel.ai`) can drop `default-features = false` boilerplate once upgraded to `0.23` (or keep explicit backend feature lists cleanly).

Public API: breaking (`default` feature sets emptied on `moq-video` and `moq-transcode`; lands in `phase = "breaking"`). Wire: none.

## Related

- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - sibling `0.23` Rust crate-surface cleanup
- [Feature-gate moq-mux container families](/quest/0.23/mux-container-features.md) - `moq-mux` container feature gates
- [Feature-gate mdns-sd and reqwest in moq-tokio](/quest/0.23/tokio-mdns-and-http-cert-features.md) - `moq-tokio` `mdns` and `http-cert` feature gates
- [Feature-gate embedded-unused HTTP, metrics, io_uring, and TOML stacks in moq-relay](/quest/0.23/relay-embedded-features.md) - `moq-relay` embedded feature gates
