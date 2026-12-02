# [M] Raise workspace MSRV to Rust 1.96 and adopt useful 1.92 to 1.96 features

## Goal

Raise the workspace `rust-version` floor from `1.91` (and binary crate overrides from `1.95`) to `1.96`, update CI MSRV checks and docs, and adopt clearly worthwhile Rust 1.92 to 1.96 language and stdlib improvements that simplify existing code.

Non-goals: bumping the pinned `1.98.1` build toolchain to `1.100` (tracked separately in [rust-1-100](/quest/m4/rust-1-100.md)) or churning code for stylistic-only changes.

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10200](https://github.com/moq-dev/moq/issues/10200)): ✅ raise the whole workspace MSRV floor to Rust `1.96` (unblocking `retina 0.4.22` for RTSP Opus ingest and removing per-crate `1.95` binary overrides) and audit Rust 1.92 to 1.96 release notes for genuinely useful simplifications to adopt (rejected: per-crate `1.96` override only for `moq-rtsp`/`moq-cli`; keeping `1.91` with a local RFC 7587 Opus depacketizer).

Steps:
- Bump `workspace.package.rust-version` in `Cargo.toml` to `"1.96"`, drop redundant `rust-version = "1.95"` overrides in `rs/moq-cli/Cargo.toml` and `rs/moq-relay/Cargo.toml` (and check any other crate manifests + CI MSRV checks + docs).
- Review Rust 1.92 through 1.96 release notes and adopt high-value simplifications where existing workarounds can be deleted cleanly (documenting adopted features in the PR body; skip noisy churn).
- Run MSRV compile check on Rust `1.96` and full `just ci`.

Public API: MSRV bump to Rust `1.96` (semver-breaking for downstream Rust 1.91-1.95 users; land after `0.22.0` or in the next breaking window). Wire: none.

## Related

- [Build on Rust 1.100 with a crate cooldown](/quest/m4/rust-1-100.md) - toolchain bump to 1.100 keeping this 1.96 floor
- [Ingest Opus audio from RTSP cameras in moq-rtsp](/quest/m4/rtsp-opus-ingest.md) - adopts `retina 0.4.22` on Rust 1.96
