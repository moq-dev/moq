The clusterable, media-agnostic relay: it routes by broadcast path and never inspects payloads.

- Config merges CLI > env > file > defaults via `moq_tokio::cli::Merge`. Presence comes from the source, never from whether a value looks empty. A new merged flag needs `setting = "dotted.key"`.
- `tests/drills.rs` disrupts live sessions over real QUIC; each drill proves its fault fired and requires a terminal result, not a clean finish or a hang.
