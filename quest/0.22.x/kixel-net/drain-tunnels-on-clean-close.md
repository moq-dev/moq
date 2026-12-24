# [S] Drain arrived tunnel bytes on peer clean link close

## Goal

When the peer closes a `kixel-00-wip` link cleanly with `NO_ERROR`, `kixel_net::stream::Driver` drains bytes and FINs that already arrived in the transport buffers for open tunnels instead of immediately resetting every tunnel with `SESSION_CLOSED`, bounded by the receiving relay's `drain_timeout` via an additive field on `#[non_exhaustive]` `stream::Limits`. Tunnels whose end never arrived, or that are still open when `drain_timeout` expires, are reset with `SESSION_CLOSED`. Local closes, narrowed grants, and non-`NO_ERROR` closes (such as `GOAWAY_TIMEOUT`) continue to cut tunnels immediately.

Non-goals: delaying local closes or grant revocations, keeping a closed link routable for new dials, or changing `moq-lite` session close semantics.

## Plan

Decided 2026-12-23 (maintainer, `/quest-import` of [moq-dev/moq#13447](https://github.com/moq-dev/moq/issues/13447)):
- ✅ After the peer closes a link cleanly with `NO_ERROR`, drain already-arrived bytes on open tunnels (resetting only tunnels whose end never arrived), bounded by the receiving relay's own `drain_timeout` passed through an additive field on `#[non_exhaustive]` `stream::Limits`, while keeping immediate cuts for local closes, narrowed grants, and non-`NO_ERROR` codes (such as `GOAWAY_TIMEOUT`) (rejected: an unbounded drain; a hardcoded constant timeout; changing the closing peer to wait for application reads instead of ACKs).

### Root cause (from [moq-dev/moq#13303](https://github.com/moq-dev/moq/pull/13303))

1. In `rs/kixel-net/src/stream/driver.rs`, `Driver::poll_tunnels` calls `self.end()` as soon as `self.shared.link.poll_accept_bi(waiter)` returns `Poll::Ready(None)`, and `end()` immediately cuts every leg with `ResetCode::SESSION_CLOSED`.
2. In `rs/kixel-net/src/stream/flow.rs`, `Flow` reads only one `CHUNK` (`64 * 1024` bytes) ahead until `send` takes it, so with a slow next hop up to a stream window of acknowledged bytes and the stream's FIN can still sit unread in the transport receive buffer.
3. The closing peer waits for its last bytes to be acknowledged before closing cleanly with `NO_ERROR`, not for the receiver to finish reading them, so replacing or draining an inter-relay link can cut the tail of a reply to a slow reader while drain grace remains.
4. `rs/kixel-net/src/link/driver.rs` (`Driver::end`) currently stores `Error::Closed { code: CloseCode::NO_ERROR, .. }` without distinguishing a peer-initiated clean `NO_ERROR` close from a local `Link::close(NO_ERROR, ...)` or `Driver` drop, and `Weak::poll_accept_bi` (`rs/kixel-net/src/link/service.rs`) returns bare `None` without exposing why the link closed.

### Approach

- **Additive `Limits::drain_timeout` (`rs/kixel-net/src/stream/driver.rs`)**:
  - Add a `pub drain_timeout: Duration` field (with a sensible default on `Limits::default()`) to `#[non_exhaustive] kixel_net::stream::Limits`, with a plain doc line.
  - Wire the receiving relay's configured `drain_timeout` (`Config::drain_timeout()` in `rs/moq-relay/src/config.rs` / `rs/moq-relay/src/relay.rs`) into `stream::Limits::drain_timeout` in `rs/moq-relay/src/kixel.rs` for both client and peer tunnel limits.
- **Distinguish peer clean close in `kixel-net::link` (`rs/kixel-net/src/link/`)**:
  - Track in link close state (and surface to `link::Weak`) whether the link ended via a **peer-initiated `CloseCode::NO_ERROR`** close versus a local close (`Link::close`, `Drop`, violation, or unauthorized route withdrawal) or any non-`NO_ERROR` close (`GOAWAY_TIMEOUT`, `UNAUTHORIZED`, `PROTOCOL_VIOLATION`, transport error).
- **Bounded drain in `stream::Driver` (`rs/kixel-net/src/stream/driver.rs`)**:
  - When `poll_accept_bi` returns `None`:
    - If the link closed locally or with any code other than peer `NO_ERROR` (or `drain_timeout.is_zero()`), run the existing immediate `end()` cut with `ResetCode::SESSION_CLOSED`.
    - If the peer closed cleanly with `NO_ERROR`, enter a draining state armed with `now + limits.drain_timeout`: detach the link from `Switch` and close/drain queued outbound `calls` immediately so no new tunnels route over it, stop accepting new streams, and continue polling existing legs so already-arrived bytes and FINs drain through `Flow` to the next hop (the transport trait allows reads after a close).
    - Cut legs whose stream never reached FIN or that cannot progress once the peer link is closed (such as `Opening`, unanswered `Dialing` / `Routing` / `Reading` whose peer side fails on read, and open legs whose receive side returns a transport/session error rather than `Ok(None)`), mapping link loss to `ResetCode::SESSION_CLOSED` as before.
    - Keep grant narrowing (`permit` -> `ResetCode::UNAUTHORIZED`) and `Driver::drop` cutting immediately even while draining.
    - Once all legs finish or the `drain_timeout` deadline passes, cut any remaining legs with `ResetCode::SESSION_CLOSED` and finish `Driver::poll`.
- **Draft update (`drafts/draft-lcurley-kixel.md`)**:
  - Update the `Tunnels` section (currently stating "Closing a link resets both directions of every tunnel over it with `SESSION_CLOSED`") on unpublished `kixel-00-wip` to specify that after a peer clean `NO_ERROR` close, an endpoint may drain already-arrived bytes on open tunnels up to a local timeout and resets any direction whose end did not arrive with `SESSION_CLOSED`, while local closes, withdrawn grants, and non-`NO_ERROR` closes cut immediately.

### Verification

- **Unit and simulation tests (`rs/kixel-net/tests/stream/tunnels.rs`)**:
  - Update `losing_a_link_resets_the_tunnels_over_it` to distinguish an unclean/local close (immediate `SESSION_CLOSED` reset of open and unanswered tunnels) from a peer clean `NO_ERROR` close.
  - Add a slow-reader test sending more than `Flow`'s 64 KiB `CHUNK` (so acknowledged bytes and FIN remain buffered in the transport after the peer closes the link cleanly with `NO_ERROR`) and verifying the slow reader receives every byte and clean EOF, while an unfinished direction still resets with `SESSION_CLOSED`.
  - Add tests verifying that:
    - a stalled reader past `Limits::drain_timeout` is cut with `SESSION_CLOSED` at the deadline;
    - a local close, narrowed grant (`UNAUTHORIZED`), and non-`NO_ERROR` peer close (such as `GOAWAY_TIMEOUT`) cut open tunnels immediately without waiting for `drain_timeout`.
- **Relay wiring test (`rs/moq-relay/src/kixel/tests.rs` or `rs/moq-relay/tests/integration/tunnels.rs`)**:
  - Verify `moq-relay` passes its `drain_timeout` through to `kixel_net::stream::Limits::drain_timeout`.
- Run `just check`, `just drafts check`, and `just api-diff --deny --changed=origin/main`.

Public API: additive (`drain_timeout: Duration` on `#[non_exhaustive] kixel_net::stream::Limits`). Wire: behavior clarification on unpublished `kixel-00-wip` (`drafts/draft-lcurley-kixel.md`).

## Required

- [Add native Service::Stream unicast forwarding to kixel-net and opt-in moq-relay](/quest/0.22.x/kixel-net/unicast-stream.md) - introduces `kixel_net::stream`, `Limits`, `Driver`, `Flow`, and the `draft-lcurley-kixel.md` tunnel text (in flight in [moq-dev/moq#13303](https://github.com/moq-dev/moq/pull/13303))

## Closes

- [#13447](https://github.com/moq-dev/moq/issues/13447)
