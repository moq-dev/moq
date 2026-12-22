# [L] JS fronts feed one logical track

## Goal

`@moq/net` keeps one logical track per front as Rust does, and the per-reader failover in `js/net/src/resume.ts` is gone.

## Plan

Port the shape Rust settled on, with its `resume_model.rs` regressions as shared cases.

Public API: none. Wire: none.

## Waiting

- Maintainer: build this, or drop it? The spike's plan asked for landing quests in Rust and JS, but [the shared-.wasm cutover](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) deletes the hand-written `js/net`. This rewrites a 5,551-line file that goes with it, and changes no API or wire.
  - Drop it (Recommended) - `js/net` gets the Rust engine at the cutover; re-file if that slips
  - Build it - worth it only if hand-written `js/net` will ship for long enough to keep collecting failover fixes

## Required

- [Fronts feed one logical track](/quest/0.22.0/one-track-failover/switch-fronts.md) - settles the shape to port

## Related

- [A JS route switch resumes the newest group past the frames held](/quest/m4/js-route-resume.md) - changes the same file
