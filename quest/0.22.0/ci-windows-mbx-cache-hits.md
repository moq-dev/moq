# [S] Diagnose mbx analyze and fix Windows Rust cache misses in platform.yml

## Goal

Eliminate cold Rust recompilations on `Platform / Windows` (`Nightly / platform / Windows`: **9 runs / 5.5h in 7 days, avg 36.8 min/run**, with ~11 min / 670s spent in `Rust compile` alone due to `mbx` cache misses documented at `.github/workflows/platform.yml:99`) so Windows achieves warm `mbx` hit rates comparable to macOS and unblocks Windows sharding in [release-checks-fast](/quest/0.24/release-checks-fast.md).

Non-goals: sharding `platform.yml` itself (tracked in [release-checks-fast](/quest/0.24/release-checks-fast.md)); moving Windows off `windows-latest` to a self-hosted Windows PC (also tracked there); weakening Windows compile/test coverage.

## Plan

Prioritized 2027-01-01 (dev-cycle CPU audit, CPU-hours first): `.github/workflows/platform.yml:99-106` already runs `mbx analyze` right after `just rs windows --all` specifically because Windows misses most `mbx` cache lookups that macOS hits. Fixing the Windows cache-key instability saves ~6-10 min per Windows run (nightly + `release` pushes + release dry-runs) and is an explicit prerequisite for fanning out Windows test and C/C++ jobs without repeating the 11-min cold build on every shard.

### Steps

1. **Inspect live `mbx analyze` diagnostics from `Platform / Windows`:**
  - Download logs from the 2-3 most recent `Nightly / platform / Windows` runs on `main` (using one `gh api repos/moq-dev/moq/actions/runs/<id>/logs` archive per run) and read the `Explain Rust cache misses` (`mbx analyze`) output to identify the exact differing inputs (common Windows culprits: un-remapped `CARGO_HOME` / runner temp / workspace drive paths, `MSVC` / Windows SDK version or `INCLUDE`/`LIB` paths changing across `windows-latest` images, `cc`/`nasm` tool wrapper paths, or `CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS` lacking a `--remap-path-prefix` equivalent to the macOS stabilization step in `.github/actions/rust-cache/action.yml:149-163`).
2. **Stabilize Windows cache keys in `.github/actions/rust-cache/action.yml` and `.github/workflows/platform.yml`:**
  - Apply the targeted normalization proven by `mbx analyze` (e.g. normalizing physical `CARGO_HOME` with `--remap-path-prefix`, pinning/normalizing `nasm` / tool paths, or fixing any Windows-specific env var leaking runner-unique paths such as `RUNNER_TEMP` or `GITHUB_WORKSPACE` into rustc/build-script inputs).
  - If the root cause is an upstream `mbx` bug on Windows (analogous to [mbx-cross-proc-macro](/quest/parked/mbx-cross-proc-macro.md)), apply a minimal clean workaround if safe, document the minimal repro, and file an upstream follow-up issue in `jdx/mr-boxington`.
3. **Verify hit rate and record evidence:**
  - Dispatch `platform.yml` twice back-to-back on the branch (or verify across two consecutive `main` runs after landing) and confirm `mbx[cache]` reports high warm object-cache hit rates on Windows and `Rust compile` drops substantially below the ~670s cold baseline.
  - Keep `Explain Rust cache misses` (`mbx analyze`) or gate it cleanly once hit rates are verified, and update the comment at `.github/workflows/platform.yml:99` if the miss condition is resolved.
  - Run `just gh check` and `just gh test`.

Public API: none. Wire: none.

## Related

- [moq's release checks take about 20 minutes](/quest/0.24/release-checks-fast.md) - notes Windows `mbx` misses as the prerequisite before sharding Windows jobs in `platform.yml`
- [Cached cross-target Rust builds load the host proc macros they were built against](/quest/parked/mbx-cross-proc-macro.md) - sibling `mbx` path-remapping issue on macOS/cross targets
