# Local dev-loop and build speed

## Goal

Cut local edit-compile-test and `just check` turnaround across Rust, FFI, JS/TS, and Nix by 5x to 25x (targeting ~3 to 5 s for warm incremental Rust and JS edits, and ~1 to 3 s for diff-scoped local lints), while moving generic cross-repo runner, linker, caching, and polyglot diff-scoped lint capabilities into `kixel-ai/swole` so `moq`, `moq.pro`, `studio`, `hang.live`, `kixel.quest`, `rind`, and `rust2` all share one fast tool.

Non-goals: changing GitHub merge-queue policy, runner concurrency, or `rs_cross` CI scope (explicitly left unchanged); building custom `moq`-only test runners or test caches that duplicate `kixel-ai/swole`; repeating previously rejected experiments (Cranelift, `--jobs-frontend=8`, thin LTO for release, `BTreeMap` key sharing).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster):

- Scope: ✅ target both `moq-relay`'s media data plane and developer feedback loops (rejected: relay only, dev loops only, client/browser latency, `quest` CLI, drop).
- Rust compile/link overhaul: ✅ full Rust overhaul ([split-moq-net-tests](/quest/m3/split-moq-net-tests.md) + [moq-wire split](/quest/m3/moq-wire-crate.md) + fast linker `mold`/`lld` + single `cdylib` FFI dev build + integration test binary consolidation), with anything generic planned and implemented in `kixel-ai/swole` (rejected: keeping `moq-net` one crate; skipping Rust build changes).
- Workflow, queue, and JS/TS scope: ✅ local `just check`/Nix and incremental JS/TS only, leaving merge queue policy unchanged (rejected: changing merge queue batching/CI policy; merge queue only).
- Cross-repo shared tooling home: ✅ grow `kixel-ai/swole` into the shared fast runner across `moq`, `moq.pro`, `studio`, `hang.live`, `kixel.quest`, `rind`, and `rust2` (fast-linker `mold`/`lld` support alongside `RUSTFLAGS`, `swole test`, diff-scoped polyglot repo lints over `mbx-cache`, and incremental Bun/TS checks), keeping `kixel-ai/quest` focused on quests and CPU admission, and keeping `moq`-specific wins here (rejected: splitting between `swole` and `quest`; creating a brand-new shared CLI repo; keeping `swole` Rust-only and optimizing only inside `moq`).

Children in this epic cover the `moq`-specific wins and the adoption of `kixel-ai/swole`:

1. [Single cdylib FFI dev build and consolidated Rust integration test binaries](/quest/m4/dev-loops/ffi-and-test-linking.md)
2. [Incremental JS/TS builds, parallel local checks, and cached TypeDoc API checks](/quest/m4/dev-loops/js-incremental.md)
3. [Layered Nix devShells and workspace-hack diet](/quest/m4/dev-loops/nix-shells-and-hakari.md)
4. [Adopt swole's fast linker, test runner, and polyglot diff-scoped checks](/quest/m4/dev-loops/adopt-swole-runner.md) (waits on `kixel-ai/swole`)

Once all children merge, record a before/after table of warm incremental Rust (`moq-net`, `moq-wire`, `moq-ffi`), JS (`@moq/net`), and non-code `just check` wall and CPU times in the closing PR.

## Related

- [Split moq-net unit tests out of rs/moq-net/src](/quest/m3/split-moq-net-tests.md) - extracts 240k LOC of inline unit tests
- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/m3/moq-wire-crate.md) - breaks the 41-crate rebuild cascade on wire/route edits
- [Audit build and CI cost](/quest/m3/audit-cost.md) - recurring build and test cost audit
