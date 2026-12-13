# [M] A reader that still wants a group reset to make room fetches it

## Goal

A routed Origin reader in Rust or `@moq/net` reads a preempted group through
the original handle, without duplicate frames, while its budget still wants
the group and recovery attempts remain. This applies where the route can
request a fill. Lite-01 through lite-04 have no recovery request. Bare
subscribers outside the Origin front have no route to ask.

## Plan

[The stream credit change](https://github.com/moq-dev/moq/pull/8965) made a
reset to make room final on the subscription. Recover the missing frames
from that route on a separate request.

- Model repeated preemption first in `rs/moq-net/verify/recover/StaleRecover.tla`.
  Bound recovery even when a peer resets every response. Preserve the
  reader's priority and expiry across the request.
- In `rs/moq-net/src/model/resume/recover.rs` and `js/net/src/resume.ts`,
  treat typed TooFarBehind, DeliveryTimeout and Evicted as delivery losses
  for subscribed and fetched groups. Excuse Old only when the subscription's
  judgment does not settle this reader (see `judged_under` and `excuses`).
  Keep content, protocol, refusal and withdrawal errors terminal on that route.
- On lite-07 use one bounded SUBSCRIBE with immediate subscriber FIN
  (maintainer, 2026-11-24). For known plain groups start at the first missing
  frame and end at frame zero of the following group. For DEFLATE or unknown
  compression replay from zero and skip the prefix to restore the dictionary
  ([maintainer, 2026-11-29](https://github.com/moq-dev/moq/pull/9992)).
  This is the baseline for measuring takeover.
- Carry frameStart and priority internally through JS wire and lite subscriber
  fetches. Use committed track metadata before encoding the range. Include
  frame offset in coalescing. Check lite-05/06 whole-group RangeFills for
  mid-group recovery. If that needs substantial changes, scope this work to
  lite-07 and file a follow-up for legacy fills.
- Exercise the ordered reader in `rs/moq-net/tests/integration/stream_credit.rs`
  and remove the manual retry in `test/stream-credit`. Require complete reads
  for high. Mid and low have zero budget and may expire. Verify contention
  independently of errors escaping to the page. Run `just test interop --all`.

No public API or wire changes.

## Waiting

- Maintainer: When a recovery stream itself loses credit, which limit should Rust and JS enforce on the same route?
  - Two recovery requests per group (Recommended) - survives one immediate re-preemption and bounds replay of compressed or legacy prefixes even if a peer advances by one frame each time. A third preemption ends the read even after progress.
  - One request per first missing frame - allows sustained recovery while complete frames arrive, but an immediate second reset ends the read and frame-zero replay can cost quadratic work.
