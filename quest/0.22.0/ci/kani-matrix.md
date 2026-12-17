# [S] Split Nightly Kani into a per-crate matrix

## Goal

`just rs kani` accepts an optional crate selector (running one configured Kani crate or all of them by default), and `.github/workflows/suite-kani.yml` runs a parallel per-crate Nightly matrix (starting with `moq-net`, ready for `kuic`, `kuic-sock`, and later `moq-ffi` to add themselves as matrix entries without hitting the single-job 30-minute timeout or serializing unrelated crates).

Non-goals: adding new Kani harnesses in this PR, changing the pinned `kani-verifier` version, or moving Kani out of Nightly into the merge gate.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` on core formal proofs):
- ✅ Split `.github/workflows/suite-kani.yml` into a per-crate matrix and let `just rs kani` accept an optional crate name so multi-crate Kani runs stay parallel and within each job's timeout budget (rejected: keeping a single serial Kani job and capping every crate's harnesses under one 30-minute timeout).

Implementation guidance:

- Update `rs/justfile`'s `kani` recipe (`kani crate=""`) to dispatch over the configured Kani crates:
  - `just rs kani moq-net` runs `cargo kani -p moq-net --features _fuzz --target-dir "${CARGO_TARGET_DIR:-target}/kani"`.
  - `just rs kani` with no argument iterates through every configured Kani crate in order.
  - Reject an unknown crate name with a clear non-zero exit so typos never pass vacuously.
- Add `unexpected_cfgs = { level = "warn", check-cfg = ["cfg(kani)"] }` under `[workspace.lints.rust]` in root `Cargo.toml` so crates using `[lints] workspace = true` (`kuic`, `kuic-sock`, `moq-uring`, `moq-ffi`) accept `#[cfg(kani)]` without overriding workspace clippy lints.
- Update `.github/workflows/suite-kani.yml` to use `strategy.fail-fast: false` and a `matrix.crate` list (initially `[moq-net]`), naming each job `Kani proofs (${{ matrix.crate }})` and invoking `nix develop .#rs --command just rs kani ${{ matrix.crate }}`.
- Check and update `sh/gh/nightly.test.py` (and any workflow lint checks) so the matrix workflow shape passes `just check`.
- Keep the single source of truth for per-crate Kani flags (e.g. `--features _fuzz` for `moq-net`) inside `rs/justfile` (or a small helper script it calls) so `suite-kani.yml` only names the crate.
- When this quest lands, update `quest/0.24/ffi-lifecycle-proofs.md` (if still open) so its Kani instructions register `moq-ffi` in both `rs/justfile` and `.github/workflows/suite-kani.yml`'s matrix.

Public API: none. Wire: none.

## Related

- [Prove kuic wire parsers and range sets with Kani](/quest/0.22.0/kani-kuic-wire-and-ranges.md) - adds `kuic` to the Kani matrix
- [Prove Linux cmsg bounds and termination in kuic-sock and moq-uring with Kani](/quest/0.22.0/kani-kuic-sock-cmsg.md) - adds `kuic-sock` (and `moq-uring` if separate) to the Kani matrix
- [Prove post-exporter moq-ffi cancellation and demand-release invariants with kla and Kani](/quest/0.24/ffi-lifecycle-proofs.md) - adds `moq-ffi` to the Kani matrix after `ffi-exporter`
