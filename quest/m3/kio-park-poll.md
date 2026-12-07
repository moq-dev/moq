# [XS] Add Park::poll and deprecate Park::hold in kio 0.7.x

## Goal

`kio::Park` exposes `Park::poll(&mut self, cx, |waiter| -> Poll<T>)` (releasing its held waiter automatically on `Poll::Ready`) and marks `Park::hold` `#[deprecated]`, unpinning idle stream wakers in `moq-tokio` and letting [moq-dev/web-transport#617](https://github.com/moq-dev/web-transport/issues/617) delete its duplicate `Parked` wrappers in `kio` 0.7.x.

Non-goals: deleting `Park::hold` yet (done in [remove deprecated Park::hold in kio 0.8](/quest/m3/kio-drop-park-hold.md)); adding `Park::settle`.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10810](https://github.com/moq-dev/moq/issues/10810).

Decided 2026-12-06 (maintainer, `/quest-import` of [#10810](https://github.com/moq-dev/moq/issues/10810)): ✅ add `Park::poll(cx, |w| -> Poll<T>)` and `#[deprecated]` `Park::hold` in `kio 0.7.x` (no `Park::settle`), then delete `Park::hold` in `kio 0.8` during `phase = "api"` so the long-term API is `Park::poll` only and waker pinning after `Ready` is unrepresentable (rejected: `Park::poll` + `Park::settle` keeping `Park::hold`; `Park::poll` + `Park::release`).

Steps:
- Add `Park::poll<T>(&mut self, cx: &Context<'_>, f: impl FnOnce(&Waiter) -> Poll<T>) -> Poll<T>` to `rs/kio/src/waiter.rs` (reuses `Waiter` on `Pending`, clears `self.0 = None` on `Ready`), and mark `Park::hold` `#[deprecated(note = "use Park::poll")]`.
- Migrate all workspace callers (`rs/kio`, `rs/moq-tokio/src/quic/driver/{recv,send,connection}.rs`, `rs/moq-net/src/{transport,server,model/track,util/idle}.rs`, benches, tests) to `Park::poll` (splitting fields or using `mem::take(&mut self.park)` where `&mut self` is needed; keep `Waiter` directly in `util/idle.rs` if cleaner).
- Add unit tests proving `Park::poll` reuses its waiter across `Pending` polls and drops it (and its `WaiterList` registration) on `Ready`.

Public API: additive in `kio` (`Park::poll` + `#[deprecated]` on `Park::hold`, sorts to `m2` additive). Wire: none.

## Closes

- [#10810](https://github.com/moq-dev/moq/issues/10810)

## Related

- [Remove deprecated Park::hold in kio 0.8](/quest/m3/kio-drop-park-hold.md) - deletes `Park::hold` in `phase = "api"`
