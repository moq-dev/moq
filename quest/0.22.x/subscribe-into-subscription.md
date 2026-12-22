# [S] Let subscribe take Range or Start directly and open moq-net docs with a compiled program

## Goal

In Rust, `track.subscribe(Range::ALL)` and `track.subscribe(Start::...)` compile directly across `moq-net`, `moq-mux`, `moq-e2ee`, and `libmoq` without changing any `subscribe` signature or breaking callers that forward `impl Into<Option<Subscription>>`. The `moq-net` Rust docs page (`doc/lib/rs/moq-net.md`) opens with a short, compiled publish-and-subscribe program using the short form.

Non-goals: rewriting the ~500 existing `Subscription::default().with_range(...)` call sites in `rs/`; changing JS or the bindings, which take an options object.

## Plan

- **Additive `Option<Subscription>` conversions (`rs/moq-net/src/model/subscription.rs:576,583`).** Beside the existing `From<Range> for Subscription` and `From<Start> for Subscription`, add `impl From<Range> for Option<Subscription>` and `impl From<Start> for Option<Subscription>` (each returning `Some(value.into())`). Because `core` already implements `From<T> for Option<T>`, every existing `subscribe(&self, subscription: impl Into<Option<Subscription>>)` across `moq-net` (`track::Consumer`, `track::Producer`, `track::Finished`, `meta::Consumer`), `moq-mux` (`Source::subscribe`), `moq-e2ee`, and `libmoq` accepts `None`, `Some(sub)`, `sub`, `Range`, and `Start` in `0.22.x` without changing signatures or breaking generic forwarders.
- **Compiled publish+subscribe program (`doc/lib/rs/moq-net.md`).** Add a complete publish-and-subscribe program opening `doc/lib/rs/moq-net.md` (creating a route and track, announcing, requesting, subscribing with `Range::ALL`, writing a frame, finishing, and reading the group and frame back), checked by `python3 doc/lib/snippets/check.py rust` (adding any needed prelude in `doc/lib/snippets/rust.txt`). Coordinate edits to `doc/lib/rs/moq-net.md` and `doc/lib/snippets/rust.txt` with [moq-dev/moq#12752](https://github.com/moq-dev/moq/pull/12752) if it is still open.
- **Keep existing call sites as-is.** Leave the ~500 existing long-form `Subscription::default().with_range(...)` call sites untouched.

Verify with a test covering all five accepted forms (`None`, `Some(sub)`, `sub`, `Range`, `Start`), `python3 doc/lib/snippets/check.py rust`, `just rs check`, and `just api-diff --deny`.

Public API: additive `From<Range>` and `From<Start>` for `Option<Subscription>` in `moq-net`. Wire: none.

## Closes

- [#12935](https://github.com/moq-dev/moq/issues/12935)
