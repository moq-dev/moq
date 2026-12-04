# [S] Ordered HLS segment reads respect kio's ready-poll budget

## Goal

Ordered HLS segment size and media reads yield back to `kio`'s cooperative budget during long drains so a lite-07 multi-relay simulation never panics with `kio Ready poll limit exceeded`, while still delivering the exact same segment. Non-goals: changing HLS playlist or billing semantics.

## Plan

Imported 2026-12-02 from [moq-dev/moq#10424](https://github.com/moq-dev/moq/issues/10424) (`m3` bug fix in shipped code).

On [8572a2bda7](https://github.com/moq-dev/moq/commit/8572a2bda7abe2af93a18c8cc2a3468a01ad789f), a Linux two-relay lite-07 simulation reproducibly panicked in `track::Consumer::poll_complete` via `resume::copy_failed -> resume::Reader::window -> resume::Subscriber::ranges -> track::Subscriber::settle_record -> track::Subscriber::poll_drop_probing -> track::Ordered::find_gap -> track::Ordered::poll_next_item -> export::rendition::Span::poll_group -> export::rendition::Fetch::poll_groups -> export::rendition::Fetch::poll_size -> export::segments::Consumer::poll_peek`.

Source inspection confirms `Span::poll_group` (`rs/moq-hls/src/export/rendition.rs:3115`) and `Fetch::poll_groups` (`rs/moq-hls/src/export/rendition.rs:1818`) loop over `ready!(ordered.poll_next_item(waiter))` with no `kio::coop::Budget`.

Guidance:

- First re-verify on current `main` whether the simulation panic still reproduces (13 commits landed since `8572a2bda7`, including [moq-dev/moq#10307](https://github.com/moq-dev/moq/pull/10307) and [moq-dev/moq#10388](https://github.com/moq-dev/moq/pull/10388)).
- Isolate whether a single ordered drain (`Span::poll_group` / `Fetch::poll_groups` / `track::Ordered`) or repeated ready segment reads exhaust `kio`'s ready-poll budget, add cooperative yielding (`kio::coop::Budget`) at the unbounded loop, and add a controlled-clock regression test at that layer.

Public API: none. Wire: none.

## Closes

- [#10424](https://github.com/moq-dev/moq/issues/10424)
