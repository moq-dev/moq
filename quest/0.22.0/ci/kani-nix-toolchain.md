# [S] Provide pinned Kani in an opt-in Nix shell for NixOS and Ubuntu

## Goal

`nix develop .#kani --command just rs kani <crate>` proves every registered crate (`kongest`, `kuic`, `kuic-sock`, `moq-uring`, `moq-auth`, `moq-net`, `kixel-net`) on both NixOS and Ubuntu, using one pinned Kani version (`0.68.0`, shared with Nightly in `.github/workflows/suite-kani.yml`) without bloating the shared `.#rs` or default dev shells or requiring an unpatched rustup toolchain or manual `PATH` workarounds.

Non-goals: adding Kani to the shared `.#rs` or default dev shells, adding new Kani proof harnesses, changing Nightly's per-crate matrix structure, or enabling parallel proof execution (`cargo kani -j`) without first measuring memory on shared hosts.

## Plan

Decided 2026-12-22 (afk, /quest-afk): ✅ provide a pinned Kani `0.68.0` in an opt-in `legacyPackages.kani` Nix shell (`nix develop .#kani`, matching `legacyPackages.verus` in `flake.nix:757-772`) with its toolchain patched for Nix and shared with Nightly in `.github/workflows/suite-kani.yml`, falling back to a linker wrapper on `PATH` inside `rs/justfile` only if packaging Kani in Nix proves heavy, and treat `cargo kani -j` as optional pending memory measurements on shared hosts (rejected: adding Kani to the shared `.#rs` or default dev shells; keeping Nightly on `cargo install` while patching only `rs/justfile` on NixOS; enabling `cargo kani -j` without measuring peak memory).

Follow-up from [moq-dev/moq#12832](https://github.com/moq-dev/moq/pull/12832). Today `just rs kani <crate>` (`rs/justfile:532-551`) fails on NixOS (`azure-x64`) before proving anything (`collect2: error: ld returned 127 exit status`) because Kani invokes its rustup-installed nightly with `cc -fuse-ld=lld` and an unpatched `gcc-ld/ld.lld`. Nightly (`.github/workflows/suite-kani.yml:28-29`) runs on Ubuntu and installs Kani via `cargo install --locked kani-verifier --version 0.68.0 && cargo kani setup`.

Steps:

1. Package pinned Kani `0.68.0` in this flake (nixpkgs currently has no `kani`/`kani-verifier` package; follow `nix/verus.nix`'s pattern with `autoPatchelfHook` / `makeWrapper` so its rustc/LLVM/solver binaries are patched for NixOS) and expose it via an opt-in `legacyPackages.kani` shell (`nix develop .#kani`, following `legacyPackages.verus` in `flake.nix:757-772` so every CI job and contributor entering `.#rs` or the default shell does not download Kani's nightly rustc, CBMC, and solvers).
2. Point `.github/workflows/suite-kani.yml:28-33` at `nix develop .#kani --command just rs kani "$CRATE"` instead of `cargo install --locked kani-verifier --version 0.68.0 && cargo kani setup`, keeping a single pinned Kani version across local runs and Nightly.
3. Fallback: if packaging Kani's full bundle in Nix proves unexpectedly heavy, add a small `cc` wrapper on `PATH` inside `rs/justfile:532-551` when the rustup toolchain's `ld.lld` cannot execute (dropping `-fuse-ld=lld` and delegating to `gcc`) while still pinning one Kani version (`0.68.0`) across `rs/justfile` and `.github/workflows/suite-kani.yml`.
4. Optional: measure peak RSS and wall time before considering `cargo kani -j` in `rs/justfile:532-551` because agents share hosts; keep proofs serial unless memory stays safely bounded.
5. Update the doc comment on `kani` in `rs/justfile:524-531` to document `nix develop .#kani`, prove every registered crate with `nix develop .#kani --command just rs kani <crate>` on NixOS, and run `just check`.

Public API: none. Wire: none.

## Hosts

- linux - Kani proofs and NixOS/Ubuntu verification target Linux hosts
- nix - verifies NixOS linking and flake packaging

## Closes

- [#13045](https://github.com/moq-dev/moq/issues/13045)
