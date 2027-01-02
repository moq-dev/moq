# [S] Update kixel_net::datagram::Flow::max_datagram_size() on live local link PMTU changes

## Goal

Keep `kixel_net::datagram::Flow::max_datagram_size()` updated as the local link transport's PMTU changes, clamped to the negotiated remote maximum (`min(negotiated_remote_fits, local_live_fits)`), without changing the `kixel-00` wire format.

Non-goals: adding a multi-hop in-band PMTU update message on `Service::Datagram` or modifying `kixel-00` wire framing.

## Plan

Decided 2027-01-02 (afk, /quest-afk): update Flow::max_datagram_size() via min(negotiated_remote_fits, local_live_fits) with zero wire change in 0.23.x (alternatives: add a multi-hop in-band PMTU update message on Service::Datagram in 0.23).

### Guidance

- **Current behavior (`rs/kixel-net/src/datagram/flow.rs:247-260`, `rs/kixel-net/src/datagram/driver.rs:133-137, 449, 513, 561`):**
  - `Flow::max_datagram_size()` reads a static `fits` cached in `Half` when the flow opened (`set_fits(max.min(self.fits()))` on `ACCEPT` / `admit`), while `Shared::fits(flow)` already computes the local link's current datagram payload capacity from `self.link.session().max_datagram_size()` minus the `(Service::Datagram, flow_id)` varint header overhead (capped by `MAX_DATAGRAM`).
- **Live local-link clamping (zero polling timers, zero wire change):**
  - Keep the opening negotiated remote maximum (`negotiated_remote_fits`, from `DialDatagram.max` / `DatagramVerdict::Accept(max)`) separate from the local transport's live payload capacity (`local_live_fits`), and compute `Flow::max_datagram_size()` as `negotiated_remote_fits.min(local_live_fits)`.
  - Ensure `max_datagram_size()` never reports a value above the negotiated remote maximum even if the local link PMTU grows past it, shrinks immediately when local transport PMTU drops, and recovers up to `negotiated_remote_fits` when local transport PMTU increases again.
  - Keep the send/drop path consistent with live clamping, avoid any polling loop or background timer, and update `Flow::max_datagram_size`'s doc comment (`rs/kixel-net/src/datagram/flow.rs:243-250`) to explain local-link live tracking clamped by the negotiated remote ceiling.
- **Verification:**
  - Add unit/integration tests in `rs/kixel-net` using a transport whose `max_datagram_size()` changes dynamically while a `datagram::Flow` is open with in-flight datagrams and concurrent readers, asserting:
    - PMTU decrease immediately lowers `Flow::max_datagram_size()`,
    - PMTU increase raises it back up to (and never above) `negotiated_remote_fits`, and
    - in-flight datagrams and concurrent readers stay panic-free and bounded.
  - Run `just check` and `just ci`.

Public API: none (behavior improvement on existing `kixel_net::datagram::Flow::max_datagram_size()`). Wire: none.

## Closes

- [#15269](https://github.com/moq-dev/moq/issues/15269)

## Related

- [Add exact-path Claim flag and retryable RefuseCode::UNAVAILABLE to kixel-00](/quest/0.23/kixel-net/exact-claim-and-unavailable-refuse.md) - companion `0.23` wire half of `#15269`
