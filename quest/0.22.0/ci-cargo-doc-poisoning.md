# [XS] Prevent cancelled cargo doc runs from poisoning persistent queue target/doc

## Goal

A fail-fast cancelled `cargo doc` run on a persistent self-hosted merge-queue slot never poisons subsequent runs on that slot, while `cargo doc -D warnings` still checks every selected crate and fails loudly on documentation warnings.

Non-goals: changing local developer `target/doc` persistence outside merge-queue slots, or disabling `CHECK_FAIL_FAST`.

## Plan

Root cause: `.github/workflows/queue-build.yml` (`Clean the checkout`) runs `git clean -ffdx ... -e /target` so Cargo's compiled artifacts persist across queue runs on the self-hosted `public` slots (`mq-public`, `mq-public-2`). Under `CHECK_FAIL_FAST: "1"`, when another module fails while `check rs` is running `cargo doc` (`rs/xtask/src/jobs.rs`, `rs/justfile` `no-async`/`features lint`/`coroutines`, `sh/rs/net-features.sh`), the cancelled rustdoc process can leave shared cross-crate JS files such as `target/doc/trait.impl/core/fmt/trait.Debug.js` truncated (rustdoc rewrites them in place without an atomic write-and-rename). Every later queue run on that slot then fails `cargo doc -D warnings` with `invalid template: last line expected to start with a comment` and drops innocent PRs (observed on `mq-public` dropping [moq-dev/moq#12377](https://github.com/moq-dev/moq/pull/12377)).

Implementation:

1. In `.github/workflows/queue-build.yml`'s `Clean the checkout` step, remove `target/doc` before any build or doc step runs (`rm -rf target/doc`), and update the adjacent comment explaining why `target/doc` is excluded from `/target` persistence (rustdoc writes shared `trait.impl`, `type.impl`, and search-index JS files non-atomically in place, and rustdoc output already bypasses `mbx`). Keeping the rest of `/target` preserves warm `rlib`/`rmeta` caches, whereas a per-run `--target-dir` would forfeit warm `target/debug/deps` and deleting only `trait.impl`/`type.impl` leaves other shared rustdoc index files exposed to truncation.
2. Verify empirically with the pinned Rust toolchain whether Cargo's doc fingerprints (`target/debug/.fingerprint/*/doc-*`) treat a deleted `target/doc` as stale (rebuilding docs for unchanged sources) or fresh (silently skipping rustdoc):
   - If Cargo skips rebuilding docs when `target/doc` is deleted while doc fingerprints remain, also remove doc fingerprints in the clean step (e.g., `find target -path '*/.fingerprint/*/doc-*' -delete` or equivalent).
   - If Cargo cannot cleanly invalidate doc fingerprints without touching compiled crates, point `cargo doc` invocations at a per-run doc directory only as a fallback and document the measured compile-time cost.
3. Verify both failure prevention and doc regeneration locally:
   - Run `RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p kio` (or a small workspace pair) to populate `target/doc`.
   - Truncate a shared `target/doc/trait.impl/...` JS file (e.g., `core/fmt/trait.Debug.js`) and confirm a plain `cargo doc -D warnings` reproduces `invalid template: last line expected to start with a comment`.
   - Run the updated clean step with sources unchanged, re-run `RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p kio`, and confirm both that the run succeeds cleanly and that `target/doc/kio/index.html` is regenerated (proving Cargo did not treat stale doc fingerprints as fresh).

Public API: none. Wire: none.

## Closes

- [#12458](https://github.com/moq-dev/moq/issues/12458)
