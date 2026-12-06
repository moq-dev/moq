The clusterable, media-agnostic relay.

- Config merges CLI > env > file > defaults via `moq_tokio::cli::Merge`. Presence comes from the source, never from whether a value looks empty. A new merged flag needs `setting = "dotted.key"` and a matching `usage_rs::Config` field in `settings.rs`.
- `tests/drills.rs` disrupts live sessions over real QUIC; each drill proves its fault fired and requires a terminal result, not a clean finish or a hang. Add a mutation in `test/drill/README.md` for any recovery behavior a new drill grades.
