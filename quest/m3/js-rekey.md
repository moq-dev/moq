# [L] Rekey lite-05/06 copies in JS

## Goal

A JS session receiving a track over moq-lite-05/06 keys each group by its frame 0's
timestamp, as the Rust subscriber's `Rekey` does, so a JS hop can forward that copy to a
lite-07 subscriber. Today JS keeps a lite-05/06 copy's groups on their sequence numbers, so
a JS publisher serving that copy over lite-07 resets every group but one at key 0 with
`TIMESTAMP_MISMATCH` (frame 0 off its key), live subscribers included.

Not here: history, fetches, or fills on a lite-05/06 copy, which stay refused with
`NOT_SUPPORTED` behind the `Live Only` flag in both languages.

## Plan

Accepted on [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848) (review round 3,
finding 2): no shipped JS path relays a lite-05/06 copy today, so this waits for one. ✅ m3
(rejected: m2, where the 0.22 cut would wait on a path nobody runs).

Port `Rekey` from `rs/moq-net/src/lite/subscriber.rs` to `js/net/src/lite/subscriber.ts`:

- Peek frame 0's zigzag timestamp off each lite-05/06 group stream before creating the group,
  and key it there. A stream that ends or resets before frame 0 marks its number gone.
- Keep the subscription tail in sequence space, and map SKIP, DROP, and END onto keys through
  runs of contiguous sequence numbers, capped as in Rust (`RUNS`) so a peer can't grow them.
- Place a group whose frame 0 ties a neighbour's strictly between the neighbouring runs' keys,
  refusing it when no key is free, as Rust does.
- Keep later frames' received times on the copy; lite-07 egress already raises a decreasing
  one to the frame before.
- Mirror the Rust unit tests (`rekey_follows_the_sequence`, `rekey_maps_drops_between_groups`,
  `tied_legacy_groups_keep_both`), and add a JS chain test: a lite-06 publisher, a JS hop, and
  a lite-07 subscriber that receives every group live.
