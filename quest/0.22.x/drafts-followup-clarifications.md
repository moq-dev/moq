# [XS] Clarify verified non-routing draft ambiguities from PR #11191 review

## Goal

Clarify the verified non-routing draft ambiguities surfaced during PR `#11191` review across `moq-lite` (`Minted` alongside `Identity` in edge claims, gating, and failover), `moq-socket`, `moq-flate`, `moq-mpegts`, and `qmux-websocket` in `drafts/`.

Non-goals: touching `moq-lite`'s equal `Time` anchor rule (already fixed at `draft-lcurley-moq-lite.md:794`), editing `draft-lcurley-moq-cluster.md` (scheduled for deletion by `/quest/m3/kixel-net/drop-moq-cluster.md`), rewriting relay routing text being stripped from `moq-lite-08-wip` by `/quest/m3/kixel-net/moq-service.md`, or editing published changelog sections (`drafts/README.md:38-41`).

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11196](https://github.com/moq-dev/moq/issues/11196)): ✅ apply the verified non-routing editorial clarifications in `0.22.x`, dropping the already-fixed anchor item, doomed `moq-cluster`, and published changelog edits (rejected: deferring to `0.23`; closing).

1. **`drafts/draft-lcurley-moq-lite.md:345-346,366,386`**: Include `Minted` alongside `Identity` in `#claims`, failover, and `#resolution` epoch gating (consistent with `:74`'s `(path, Identity, Minted)` definition; leave `#floors` routing-batch wording to `kixel-00-wip` / `moq-service.md`).
2. **`drafts/draft-lcurley-moq-socket.md:184,188-189,227-229,241-244,263-268,281-289`**: Clarify initial Group behavior, pre-write clean FIN, track-wide buffering vs per-Group pacing, and acceptor callback cancellation.
3. **`drafts/draft-lcurley-moq-flate.md:69`**: Add the `when Compression != none` condition on `Inflated Size` (matching `draft-lcurley-moq-lite.md:1041`).
4. **`drafts/draft-lcurley-moq-mpegts.md:299,362-378`**: Clarify how synthesized PAT/PMT interacts with `si` (matching the implementation in `rs/moq-mux/src/container/ts/export.rs`).
5. **`drafts/draft-lcurley-qmux-websocket.md:88`**: Align `QX_TRANSPORT_PARAMETERS` wording regarding leading `PADDING` frames with `rs/qmux` and `js/qmux`.
- Run `just drafts check`.

Public API: none. Wire: editorial clarifications only (no wire change).

## Closes

- [#11196](https://github.com/moq-dev/moq/issues/11196)

## Related

- [Drop moq-cluster](/quest/m3/kixel-net/drop-moq-cluster.md) - removes `draft-lcurley-moq-cluster.md`
- [MoQ service](/quest/m3/kixel-net/moq-service.md) - strips relay routing from `moq-lite-08-wip`
