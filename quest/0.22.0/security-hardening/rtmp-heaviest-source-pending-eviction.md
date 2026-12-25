# [S] Evict heaviest source when moq-rtmp::Server pending handshake table is full

## Goal

Prevent a single host or small IPv6 `/64` flood from evicting legitimate RTMP/RTMPS handshakes or locking out the pending handshake table in `moq-rtmp::Server` by keying pending connections by canonical IPv4 or IPv6 `/64`, capping pending slots per source, and evicting the oldest slot from the source holding the most pending handshakes when full.

Non-goals: changing `moq-rtmp`'s public API or altering authenticated RTMP publish/play sessions.

## Plan

Verified state on `main` (`ca356acb19`):
- `rs/moq-rtmp/src/server.rs:68,375-377`: `MAX_PENDING_REQUESTS = 128`; whenever the pending table is full, accepting a new TCP socket unconditionally aborts the oldest pending handshake globally via `self.pending_order.pop_first()`. A single laptop opening >128 bare TCP sockets per handshake RTT evicts 100% of legitimate RTMP/RTMPS publishers before they finish TLS + RTMP handshakes.
- Simply dropping the newest socket on full table (fail-closed) would make a lockout even cheaper: 8 IPv4 addresses or 1 IPv6 `/64` holding 16 idle slots each for 5-15 s (`REQUEST_TIMEOUT`) could hold all 128 slots at ~10-25 conn/s and reject every legitimate publisher at accept.

Implementation:
- In `rs/moq-rtmp/src/server.rs`:
  - Key pending handshakes by canonical source (`source_key(peer_ip)`: IPv4 canonical address, IPv6 truncated to `/64`, matching `rs/moq-tokio/src/quic/backend.rs:1003`).
  - Enforce a per-source pending cap (e.g., `MAX_PENDING_PER_SOURCE = 16`): if a source is already at its per-source cap, evict that source's own oldest pending slot (or reject the duplicate from that source) so one host can never consume more than its share.
  - When `self.pending.len() == MAX_PENDING_REQUESTS`, keep evicting rather than dropping the newest socket, but pick the **source holding the most pending slots** and evict its oldest pending handshake (falling back to oldest globally only when all sources hold 1 slot).
  - Keep a tight pre-first-byte / TLS+RTMP handshake deadline alongside `REQUEST_TIMEOUT` so stalled slots recycle promptly.
  - Update existing pending-eviction unit tests in `rs/moq-rtmp/src/server.rs` (around line 2089) to cover heaviest-source eviction and IPv6 `/64` grouping.

Verification:
- Deterministic unit tests in `rs/moq-rtmp`:
  - A flood from one IPv4 host or multiple addresses in the same IPv6 `/64` cannot evict a single-connection legitimate publisher from a different source while holding multiple pending slots.
  - When 8 distinct sources hold 16 idle slots each (filling all 128 slots), a 9th legitimate publisher still gets admitted by evicting a slot from one of the heaviest sources rather than being dropped at accept.
  - Completing, aborting, or timing out a pending handshake decrements its source count accurately with zero leaked slots.
- Run `quest gate cargo test -p moq-rtmp`.

Public API: none. Wire: none.
