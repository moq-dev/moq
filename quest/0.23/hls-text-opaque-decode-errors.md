# [S] Replace TextError variant and string branching in moq-hls text export

## Goal

Eliminate the `TextError` variant and `"overflow"` substring branching in `rs/moq-hls/src/export/rendition/text.rs:42-68` introduced by [#14909](https://github.com/moq-dev/moq/pull/14909), restoring compliance with `AGENTS.md` (*"Treat errors as opaque failures. Never branch on error variants for protocol or recovery control flow"*) while preserving identical HLS text-export behavior: only timestamp overflow fails the rendition, while malformed payloads and `TooManySegments` (`rs/moq-mux/src/container/text/decode.rs:115`) remain skipped.

Non-goals: changing WebVTT/TTML/UTF-8/transcript cue semantics, changing sidecar/MKV/fMP4 strict error behavior (`moq-mux`), or rewriting `moq-hls`'s text watcher (evaluated separately in [hls-unified-index-spike.md](/quest/0.23.x/hls-unified-index-spike.md)).

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` 24h PR audit):
- ✅ Replace `unmappable(&TextError)` in `rs/moq-hls/src/export/rendition/text.rs` with an explicit typed outcome at the `moq-mux::container::text` decode boundary so recovery control flow never inspects error variants or matches substrings in error text.

### Evidence

- `rs/moq-hls/src/export/rendition/text.rs:42-68`:
  ```rust
  fn unmappable(error: &TextError) -> bool {
      matches!(error, TextError::Overflow)
          || matches!(error, TextError::InvalidVtt(message) if message.contains("overflow"))
          || matches!(error, TextError::InvalidTtml(message) if message.contains("overflow"))
  }
  ```
- `decode()` branches on `unmappable(&err)` to choose between returning `Err(...)` (failing the HLS rendition) vs returning `Ok(Vec::new())` (ignoring malformed frames and `TextError::TooManySegments` from `rs/moq-mux/src/container/text/decode.rs:115`). Matching on error variants AND grepping `"overflow"` inside error message strings violates `AGENTS.md` and silently breaks if parser wording ever changes.

### Steps

1. **Separate skippable frame failures from fatal timestamp overflow in `moq-mux::container::text` (without error-variant branching):**
   - Expose a clean, structured decode helper on `moq_mux::container::text::Decoder` for lenient callers like HLS (e.g., `decode_lenient` / `end_lenient` returning `Result<Option<Vec<Cue>>, Error>` or `Result<Decoded, Error>`), while keeping `decode()` / `end()` strict for CLI sidecars, MKV, and fMP4.
   - Make the boundary explicit: **only** timestamp overflows (frame/cue timestamp overflow in VTT, TTML, UTF-8, or transcript) return `Err(...)` (fatal); malformed cue payloads **and** `TooManySegments` (>1024 unfinished transcript segments) return the skippable `Ok` outcome (carrying diagnostic context for `tracing::debug!` if desired) so HLS preserves exact current behavior.
   - Ensure VTT and TTML parsers propagate timestamp-overflow failures directly as overflow rather than formatting `"overflow"` into `InvalidVtt` / `InvalidTtml` strings.
2. **Simplify `rs/moq-hls/src/export/rendition/text.rs`:**
   - Delete `unmappable()` and switch `text.rs`'s `decode()` to use the structured outcome directly so `Err(_)` is always treated as an opaque fatal failure.
3. **Add tests and verify:**
   - Add unit tests in `rs/moq-mux/src/container/text/` and `rs/moq-hls/src/export/text_tests.rs` verifying that malformed VTT/TTML/UTF-8/transcript frames **and** `TooManySegments` (>1024 unfinished transcript segments) are skipped by HLS without failing the rendition, while timestamp overflows (in VTT, TTML, and frame timestamps) fail the rendition without any error-variant or error-string inspection.
   - Run `just rs test -p moq-mux -p moq-hls`, `just rs features crates`, `just api-diff`, `just check`, and `just ci`.

Public API: additive (or `pub` helper in `moq-mux::container::text` if needed; breaking changes are also allowed under `0.23` `phase = "breaking"`). Wire: none.

## Related

- [#14909](https://github.com/moq-dev/moq/pull/14909) - PR that introduced `unmappable(&TextError)`
- [Fix moq-hls --no-default-features tests and Windows moq-relay supplied_sockets import](/quest/0/fix-hls-features-and-windows-relay.md) - sibling `moq-hls` fix
- [Spike: unified moq-lite-08 stateless timeline index for moq-hls](/quest/0.23.x/hls-unified-index-spike.md) - future `moq-hls` index unification
