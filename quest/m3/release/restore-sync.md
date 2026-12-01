# [S] Restore accidental auto-trait losses

## Goal

The 0.22.0 cut ships no `Sync` loss that a private implementation detail
caused: `just api-diff` reports none for the types below, and a compile-time
assertion keeps each `Sync`.

## Plan

Found 2026-11-30 by the landed-so-far [migration
audit](/quest/m3/release/migrate-audit.md) (`/migrate-0.22/`), whose Plan
says to restore an accidental loss at its source. Split out because it is
code, independent of m2, and can land now (the 2026-11-29 decision kept
verifying the losses in the audit rather than in a separate m2 quest; the
verifying is done). Each loss is accidental: every use already goes through
`&mut self`, so `Sync` costs nothing.

- moq-mux `container::fmp4::Import`, the MKV, FLV, and TS importers,
  `container::Producer`, and moq-hls `import::Import`: the private
  `trait Rendition<R>: Send` (`rs/moq-mux/src/container/producer.rs`) boxed
  as `dyn Rendition<R>` drops `Sync`. Caused by
  [moq-dev/moq#6250](https://github.com/moq-dev/moq/pull/6250). Require
  `Send + Sync`.
- moq-json `stream::{Consumer, Decoder}` and `window::{Consumer, Decoder,
  Group}`: the duplicate-key `RefCell<strict::Scratch>` from
  [moq-dev/moq#5941](https://github.com/moq-dev/moq/pull/5941). Hold a plain
  `Scratch` and pass it by `&mut`.
- moq-video `decode::Consumer`: the in-flight read `Slot::Busy(Step)`, a
  `Pin<Box<dyn Future + Send>>` from
  [moq-dev/moq#8857](https://github.com/moq-dev/moq/pull/8857). Require
  `+ Sync` on the boxed future if every step already is, or hold it in a cell
  that hands it out only through `&mut`.

If the maintainer picks them in the migration audit's `## Waiting`, also mark
`moq_mux::container::Read` `#[non_exhaustive]` or restore the other losses
that item lists, and drop their ledger notes. Drop the ledger's "not `Sync`" notes for each type restored.
