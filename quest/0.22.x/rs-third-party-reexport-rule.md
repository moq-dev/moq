# [XS] Record the third-party-only public API re-export rule in rs/AGENTS.md

## Goal

Add the settled public API dependency re-export rule to `rs/AGENTS.md`: forbid re-exporting or naming types from third-party dependencies that break often, while explicitly exempting first-party in-repo crates (`kio`, `kuic`, `kongest`).

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [#10727](https://github.com/moq-dev/moq/issues/10727) and [#10671](https://github.com/moq-dev/moq/issues/10671)): ✅ exempt first-party in-repo crates (`kio`, `kuic`, `kongest`) from the public API re-export rule and close [#10671](https://github.com/moq-dev/moq/issues/10671), keeping the rule strictly for third-party dependencies such as `ndk` and `web_transport_proto` (rejected: wrapping `kuic` value types in `m2` or `m3`).

- Update `rs/AGENTS.md` with the concise rule, noting that first-party in-repo crates (`kio`, `kuic`, `kongest`) are exempt so `quest/m2/congestion-custom.md` and `quest/m3/embedder-slots/README.md` have no policy conflict.

## Closes

- [#10727](https://github.com/moq-dev/moq/issues/10727)
