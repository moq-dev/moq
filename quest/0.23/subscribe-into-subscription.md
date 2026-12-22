# [S] Let subscribe take a Range or Start directly

## Goal

In Rust, `subscribe` accepts `None`, a `Subscription`, a `Range`, or a `Start`, so `track.subscribe(Range::ALL)` compiles. It fails today because the parameter is `impl Into<Option<Subscription>>`, which the existing `From<Range>` and `From<Start>` conversions never reach.

## Plan

- Take `impl Into<Subscription>` and add `From<Option<Subscription>> for Subscription`, where `None` is the default. `None` and `Some(subscription)` then still compile, which a standalone test confirmed.
- Change it everywhere the old bound is public: `track::Consumer`, `track::Producer`, `track::Finished`, and `meta::Consumer` in `moq-net`, and `Source::subscribe` in `moq-mux`. Follow the internal copies in `rs/libmoq` and the tests. Skip `moq-e2ee`, which [delete-e2ee](/quest/0.23/delete-e2ee.md) removes, unless it still needs to compile.
- Shorten callers whose only option is one range with a codemod, and use the short form in `doc/lib/rs`. Leave builder chains that set more than the range.

It waits for `0.23` because it breaks callers that forward the old bound generically, who switch to `impl Into<Subscription>`. The docs half of the issue, a complete publish and subscribe program, is a separate PR.

Prove each accepted form with a compiled doc example, and run `just rs check`.

Public API: breaking for generic forwarders of the old bound. Wire: none. JS and the bindings take an options object, so they do not change.

## Closes

- [#12935](https://github.com/moq-dev/moq/issues/12935)
