# [S] Fix four @moq/net and moq-net skip/abort parity gaps from #10112 review

## Goal

Close the four small skip/abort parity bugs found in `#10112`'s retroactive review across `js/net` and `rs/moq-net`, with targeted unit tests for each.

Non-goals: redesigning JS live-abort withholding (tracked separately in [js-withhold-aborted-live-group](/quest/0.22.0/js-withhold-aborted-live-group.md)) or changing wire formats.

## Plan

Found by retroactive review of [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) in [moq-dev/moq#10288](https://github.com/moq-dev/moq/pull/10288), tracked in [moq-dev/moq#10277](https://github.com/moq-dev/moq/issues/10277).

Items:
1. **`js/net/src/group.ts` (`skip()`):** clear mirror frame queues and zero `cacheBytes` on `skip()` (matching `#evict` and Rust `rs/moq-net/src/model/group.rs`), so buffered frames are not readable after `skip()` and a retained producer does not hold uncached bytes. Also verify `abort()`'s doc comment accuracy.
2. **`js/net/src/resume.ts` (`#queueDrop`):** include the `copyFailed(serving)` check alongside `dropped.failed && dropped.reason === "drop"` (matching Rust `rs/moq-net/src/model/resume.rs`).
3. **`js/net/src/lite/subscriber.ts` (`SKIP` on taken fetch):** abort `target.producer` with `StreamCode.Skip` instead of `NotFound` when a `SKIP` arrives for a fetch whose group was already taken (`target.taken`).
4. **`rs/moq-net/src/model/track.rs` (`drop_received`):** align the `open` filter with `give_up` rather than using `std::ptr::eq(slot.serving(), &slot.group)`.

Add a unit test per item.

Public API: none. Wire: none.

## Related

- [Withhold aborted live groups in @moq/net recvGroup](/quest/0.22.0/js-withhold-aborted-live-group.md) - sibling `#10112` review follow-up requiring resume recovery work

## Closes

- [#10277](https://github.com/moq-dev/moq/issues/10277)
