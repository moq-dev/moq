# [L] Standardize gateway Import and Export APIs across moq-srt, moq-rtmp, moq-rtsp, and moq-webrtc

## Goal

Give `moq-srt`, `moq-rtmp`, `moq-rtsp`, and `moq-webrtc` one consistent `Import` / `Export` entry-point shape, config nesting, and lifecycle signature so callers switching ingest or egress gateways use the same Rust pattern.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut): ✅ defer gateway `Import`/`Export` unification to `m3` (for the next API phase after `0.22.0`) so it does not collide with [moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185) rewriting `moq-srt` onto `kodecs-srt` (rejected: pulling gateway unification into `m2` before `0.22.0`).

Scope:
- Audit the public `Import` / `Export` constructors, config structs, and run/close lifecycles across `rs/moq-srt`, `rs/moq-rtmp`, `rs/moq-rtsp`, and `rs/moq-webrtc` once [moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185) lands.
- Unify naming, broadcast/origin parameter passing, and error/shutdown conventions across all four crates and update `moq-cli` callers and docs.

Public API: breaking in `moq-srt`, `moq-rtmp`, `moq-rtsp`, and `moq-webrtc` (lands in the post-`0.22.0` API phase; mark `!` and put migration notes in `## Impact`). Wire: none.

## Waiting

- Maintainer (action): once [moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185) lands, run a dedicated `/quest-plan` session to audit and settle the exact target `Import`/`Export` signatures across `moq-srt`, `moq-rtmp`, `moq-rtsp`, and `moq-webrtc` (and open `phase = "breaking"`) before implementation starts (verify: target API is recorded in Plan and this wait is deleted).
