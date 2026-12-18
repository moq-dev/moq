# [S] Gate clippy::panic on the six untrusted-input crates

## Goal

Non-test code in `moq-net`, `kuic`, `moq-hls`, `moq-mux`, `moq-auth`, and `moq-relay` fails Clippy on un-expected `panic!` via `#![cfg_attr(not(test), warn(clippy::panic))]` at each crate's lib and bin roots, with all remaining legitimate sites converted or annotated with `#[expect(clippy::panic, reason = "...")]`.

Non-goals: enabling `clippy::unwrap_used`, `clippy::indexing_slicing`, or `clippy::arithmetic_side_effects`, or gating `clippy::panic` workspace-wide across gateway crates.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12311](https://github.com/moq-dev/moq/issues/12311)): ✅ gate `#![cfg_attr(not(test), warn(clippy::panic))]` at the lib/bin roots of the 6 untrusted-input crates (`moq-net`, `kuic`, `moq-hls`, `moq-mux`, `moq-auth`, `moq-relay`), converting or annotating the ~31 sites with `#[expect(clippy::panic, reason = "...")]` (or fused futures), and leave `unwrap_used`, `indexing_slicing`, and `arithmetic_side_effects` off (rejected: workspace-wide including gateways, Close).

Implementation guidance:
- Add `#![cfg_attr(not(test), warn(clippy::panic))]` at the crate roots of the six untrusted-input crates: `rs/moq-net/src/lib.rs`, `rs/kuic/src/lib.rs`, `rs/moq-hls/src/lib.rs`, `rs/moq-mux/src/lib.rs`, `rs/moq-auth/src/lib.rs`, `rs/moq-relay/src/lib.rs`, and `rs/moq-relay/src/main.rs` (CI compiles Clippy with `-D warnings`; crate-root `cfg_attr(not(test), ...)` avoids gating `#[cfg(test)]` code and bypasses the `[lints]` inheritance split in `moq-net` and `kuic`).
- Audit each of the ~31 non-test `panic!` sites: convert "future polled after completion" arms to fused futures where cleaner, or annotate truly unreachable invariants with `#[expect(clippy::panic, reason = "...")]`. Gate platform- or feature-specific annotations with `#[cfg_attr(..., expect(...))]` so cross-lint (`sh/rs/cross-lint.sh`) does not trip `unfulfilled_lint_expectations`.
- Verify with `just rs lint` and confirm an un-expected `panic!` in non-test code fails Clippy while `#[cfg(test)]` tests still pass.

Public API: none. Wire: none.

## Closes

- [#12311](https://github.com/moq-dev/moq/issues/12311)

## Related

- [Bound kuic unacknowledged packet-number distance](/quest/0.22.0/kuic-packet-number-distance.md) - removes the 1 real `kuic` panic site (`PacketNumber::new`)
- [Enable clippy::allow_attributes across the Rust workspace](/quest/0.22.x/clippy-allow-attributes.md) - enforces `#[expect]` over `#[allow]`
