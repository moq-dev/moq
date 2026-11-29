# [XS] Rename kio UncountedProducer and UncountedConsumer to ProducerPassive and ConsumerPassive

## Goal

`kio`'s strong-Arc, uncounted channel handles use a consistent suffix (`ProducerPassive` / `ConsumerPassive`, with `passive()` and `consume_passive()`) instead of `UncountedProducer` / `UncountedConsumer`, contrasting cleanly with cycle-breaking `kio::Weak`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` relitigation of [moq-dev/moq#9931](https://github.com/moq-dev/moq/pull/9931)):

- ✅ Rename `UncountedProducer` / `UncountedConsumer` to `ProducerPassive` / `ConsumerPassive` (`producer.passive()`, `consumer.passive()`, `consume_passive()`), keeping them strong-`Arc` handles distinct from `kio::Weak` (`sync::Weak`) so watchers can still read final closed state after all producers and consumers drop (rejected: keeping `Uncounted*`; `ProducerWatch`/`ConsumerWatch`; `ProducerIdle`/`ConsumerIdle`; `ProducerWeak`/`ConsumerWeak`).

Caused by: [moq-dev/moq#9931](https://github.com/moq-dev/moq/pull/9931) introduced the `Uncounted*` prefix names.

Changes:

1. **`rs/kio/src/{weak.rs,producer.rs,consumer.rs,lib.rs,tests.rs}` and `rs/kio/CHANGELOG.md`:**
   - Rename `UncountedProducer` -> `ProducerPassive` and `UncountedConsumer` -> `ConsumerPassive`.
   - Rename `Producer::uncounted()` -> `Producer::passive()`, `Consumer::uncounted()` -> `Consumer::passive()`, and `ProducerPassive::consume_uncounted()` -> `ProducerPassive::consume_passive()`.
2. **`rs/moq-net/src/`:**
   - Update all references (`model/{track,broadcast,group,bandwidth}.rs`, `model/track/fill.rs`, `server.rs`, `lite/{session,publisher}.rs`) to the new names.

Public API: breaking in `kio`. Wire: none.
