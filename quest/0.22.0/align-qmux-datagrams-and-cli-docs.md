# [S] Align QMux datagrams spec/docs and fix stale CLI --max-age help and relay README

## Goal

Resolve the spec/doc contradiction on MoQ datagrams over QMux bindings (`drafts/draft-lcurley-moq-lite.md:143` and `doc/concept/moq-lite.md:107`) to match `draft-lcurley-qmux-websocket.md` and both Rust/JS implementations, fix the contradictory `moq import --max-age` `--help` text in `rs/moq-cli/src/args.rs:880-882`, and update `rs/moq-relay/README.md` so it no longer contradicts the relay's CLI flags and HTTP endpoints.

Non-goals: changing runtime QMux or `moq-mux` behavior, or running the full repository-wide documentation audit (owned by `/quest/0.24/audit-docs.md`).

## Plan

Decided 2026-12-24 (maintainer, wire parity audit): ✅ permit MoQ datagrams on record-framed QMux (`qmux-01`/`qmux-02`) in `draft-lcurley-moq-lite.md` and `doc/concept/moq-lite.md` with an explicit note on TCP reliability vs QMux queue shedding, matching `draft-lcurley-qmux-websocket.md` and both live implementations (rejected: disabling MoQ datagrams over QMux in `moq-net` and `@moq/net`).

Steps:

1. **QMux datagrams alignment (`drafts/draft-lcurley-moq-lite.md:143`, `doc/concept/moq-lite.md:107`)**:
   - Update `draft-lcurley-moq-lite.md` to permit MoQ datagrams on bindings 3 and 4 when the underlying QMux transport negotiates `max_datagram_frame_size > 0` (`qmux-01`/`qmux-02`, matching `draft-lcurley-qmux-websocket.md:42`, `rs/kuic/src/connection/mux/mod.rs:100`, and `js/qmux/src/session.ts:107`), noting that TCP reliably delivers records already flushed to the socket while QMux sheds queued datagrams under backpressure.
   - Update `doc/concept/moq-lite.md:107` to match (removing the flat `"not WebSocket/TCP"` contradiction and clarifying QMux datagram support and reliability trade-off).
2. **CLI `--max-age` `--help` fix (`rs/moq-cli/src/args.rs:880-882`)**:
   - Fix the doc comment on `Import::max_age` so it accurately reflects `rs/moq-mux/src/catalog/producer.rs:874` (`hang::Catalog::default_track_info().with_max_age(config.max_age)`, default 30s, matching `draft-lcurley-moq-hang.md`), instead of claiming the catalog keeps a zero default.
3. **Relay README cleanup (`rs/moq-relay/README.md`)**:
   - Replace the stale claim on line 6 (*"The only argument is the path to a TOML configuration file"*) and the incomplete HTTP route list (missing `/health`, `/ready`, and `/fetch?group=N`) with accurate summary text pointing to `moq-relay --help`, `doc/bin/relay/config.md`, and `doc/bin/relay/http.md` so flags and endpoints are not duplicated.
4. Run `just ci` on the touched crates/docs.

Public API: none. Wire: none (aligns draft prose with shipped Rust/JS and `draft-lcurley-qmux-websocket.md`).

## Related

- [Check CLI and relay docs against usage_rs::spec() and HTTP routes](/quest/0.22.x/cli-relay-doc-spec-check.md) - adds automated drift detection after these fixes land
- [Audit the docs](/quest/0.24/audit-docs.md) - recurring repo-wide doc audit
