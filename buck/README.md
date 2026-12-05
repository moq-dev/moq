# Buck2 spike (not for merge)

Time-boxed spike for `kixel-ai/quest` `m1/quest-test/spike-buck2.md`: build a slice of
this workspace with Buck2 + reindeer and compare it with cargo and cargo + mbx.

## What builds

- `rs/kio` (shared base crate, 7 features), `rs/kio/macros` (proc macro), `rs/test-env`,
  and `rs/moq-net` (lib with `async`/`fuzz`/`_relay`/`test-support`), plus the `kio` and
  `moq-net` unit-test binaries. `buck2 test` passes both (moq-net: 4262 passed, 32 ignored).
- Third party: `buck/third-party/rust/Cargo.toml` lists the slice's direct deps; reindeer
  resolves 158 crates at the root `Cargo.lock` versions and emits `http_archive` downloads
  from crates.io (no vendoring).
- Toolchain: rustc 1.98.1 is downloaded and pinned by sha256 (`buck/toolchains/rust.bzl`),
  so no rustc on PATH is needed. `-c spike.rust=path` uses the dev shell's rustc instead.
  gcc and python3 still come from PATH.

## Reproduce

```sh
nix build --no-link --print-out-paths nixpkgs#buck2 nixpkgs#reindeer
(cd buck/third-party/rust && reindeer buckify)   # regenerate BUCK
buck2 test //rs/kio:kio-unittest //rs/moq-net:moq-net-unittest
buck/bench.sh buck2 | buck/bench.sh cargo | buck/bench.sh mbx
```

## Measurements

Build only (the two unit-test binaries), one run each on a shared 32-core host at load
about 30, so expect noise of ±20%. CPU is the whole systemd scope, which includes the Buck2
daemon's actions. Buck2 runs had no remote cache.

| Scenario | Buck2 wall / CPU | cargo wall / CPU | cargo + mbx wall / CPU |
| --- | --- | --- | --- |
| Cold | 90 s / 263 s | 87 s / 254 s | 60 s / 96 s |
| No-op | 1.0 s / 2.1 s | 4.6 s / 0.4 s | 0.5 s / 0.7 s |
| Private body edit in kio | 66 s / 115 s | 80 s / 108 s | 76 s / 113 s |
| Public API edit in kio | 84 s / 141 s | 55 s / 79 s | 24 s / 23 s |

All three recompile kio and the moq-net test binary on both edits. That binary is about
60 s of rustc and dominates every warm number.

## Early cutoff does not happen with stock rustc

- A one-line private edit (same length, so no spans move) to a non-generic, non-inline kio
  function changes kio's rmeta by 32 bytes: the 16-byte crate hash (SVH), written twice.
  rustc hashes every item body into the SVH.
- So every dependent's action key changes, and `moq-net`'s check/diag action re-ran on the
  private edit exactly as on the public one. Buck2 can't fake it either: dependents record
  the SVH, and a mismatch fails the link.
- Test binaries compile and link in one rustc action that takes the full rlib, so they
  rebuild on any upstream change regardless.
- Buck2 has no incremental compilation, so a big crate rebuilds from scratch. cargo + mbx
  reuses incremental state, which is why the public edit costs 24 s there and 84 s here.

## Operational findings

- Manifest sync: first-party `BUCK` files are hand-written copies of each `Cargo.toml`
  (deps, features, env such as `CARGO_PKG_VERSION`, non-`.rs` fixtures). A real rollout
  needs a generator from `cargo metadata` and a check that the two agree. Buck targets have
  one feature set each, so features unify per crate, as hakari already does.
- reindeer: needed `cargo_env = true` globally, one `buildscript.run = true` fixup for each
  of 15 build-script crates, and a fixup for the `zlib-rs` opt-level that `Cargo.toml` sets.
- Toolchains: the prelude's demo toolchain assumes clang, so it needs an explicit gcc
  toolchain. Prelude Rust rules also run python3 for every action.
- Dropping Nix: rustc pins cleanly via `http_archive`. The prelude also ships a downloadable
  zig C toolchain. That covers build toolchains only, not the rest of the dev shell (bun,
  go, swift, dart, gradle, just, linters). Those would need another pinning tool, and the
  buck2 binary itself needs pinning too.
- Not tested: rust-analyzer (the prelude generates `rust-project.json` via BXL), UniFFI and
  JS targets (no first-class rules; they would be genrules), and REAPI on B2 (Buck2 needs a
  REAPI server such as bazel-remote with an S3 backend in front of B2).

## Recommendation

Drop. The premise was `.rmeta` early cutoff, and stock rustc's SVH defeats it. Without it,
Buck2's remaining gain is an action cache, which mbx already provides. Meanwhile Buck2 loses
incremental compilation and adds a second manifest per crate. Revisit only if rustc stops
hashing private bodies into the SVH.
