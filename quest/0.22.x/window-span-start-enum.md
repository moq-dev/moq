# [S] Model a window span's start resolution as one enum

## Goal

A span's start is placed, waiting for a group, or looking up a time. [moq-dev/moq#11539](https://github.com/moq-dev/moq/pull/11539) makes these mutually exclusive by letting the lookup itself switch to a live group. The parallel `waiting` and `looking` fields still permit both at once. Make that state unrepresentable in Rust and JS without changing behavior.

## Plan

- Replace the two fields on `Span` in `rs/moq-net/src/model/subscription/window.rs` with `Placed`, `Waiting`, and `Looking(Looking)` variants and mirror them as a discriminated union in `js/net/src/window.ts`. Derive index membership and reads from that state.
- Keep the window differential property test and time-start regressions passing unchanged.
