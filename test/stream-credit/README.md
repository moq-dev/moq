# Stream credit harness

A browser tab reads 300 live tracks through a Rust relay over WebTransport,
three times the ~100 streams Chromium and Firefox let a server open to one
session. The relay hands the streams it can open to the highest-priority
groups and makes room by resetting a lower-priority group's stream with
TOO\_FAR\_BEHIND. Readers continue on the original group handle while their
budget and recovery attempts permit.

## Running

```bash
just test stream-credit
```

```bash
just test stream-credit --version moq-lite-07 --engine chromium --timeout 120
```

Each run covers lite-07 and lite-06 in Chromium and Firefox, about 15 seconds
per cell. `cargo build -p moq-relay` builds the relay from this checkout.
`STREAM_CREDIT_PROFILE` picks its cargo profile, and `RELAY_BIN` points at a
prebuilt relay instead. The scheduled Interop run uses `release`: on its 4-vCPU
runner a debug relay takes about 1.4 cores, the host saturates, and the high tier
misses groups past its 500 ms budget (7 of 72 lite-07 and lite-06 cells, against 0
of 72 in release).
A run on a starved host fails the same way, so check the host's load before
reading a high-tier miss as a scheduling bug. A failing run keeps its run directory: the relay log
(with the publisher's scheduling at debug level), and per cell the page's
console, `report.json` with every group each track read, or `pending.json`
with the tracks still open.

## Shape

`run.sh` starts the relay, then runs `driver.ts` once per version and engine.
The driver plays every other part:

- **The publisher** is `@moq/net` in Bun, over WebSocket, whose qmux stream
  limit is far above 300, so the browser's cap is the only one in play. Each
  track keeps one group open at a time, as a live video track keeps its GOP
  open: a frame at its start, one halfway through, and its end as the next
  group starts, 40 groups at 200 ms. The high tier starts its groups half an
  interval after the others, while their streams hold every credit the browser
  gave, so the relay must reset a lower group's stream to make room.
- **The reader** is a page built from `src/` with Vite, in Playwright's
  Chromium or Firefox. It dials the relay over WebTransport only and subscribes
  to every track in three tiers. The live score counts only the original
  handles, including any automatic recovery. Once all live reads end, the
  lite-07 tab fetches every group whose read failed, one at a time per track.
  This includes expired reads because browsers can lose the reset code.
  A fetch during live delivery can itself lose credit and get a
  subscription-scoped `SUBSCRIBE_DROP`, which a one-shot fetch reports as
  `NotFound`. Waiting keeps the fetches out of the live priority contest.

  | Tier | Priority | Tracks | Delay budget |
  | --- | --- | --- | --- |
  | high | 1 | 10 | 500 ms |
  | mid | 1 | 20 | 500 ms |
  | low | 0 | 270 | live edge |

High and mid share 30 tracks to leave room for retiring streams while the browser
returns credit. Low alone exceeds the cap, so the staggered high groups still
compete for credit. High and mid share a priority so that high never resets
mid: a lite-06 reader has no stable route to fetch a lost group from, so it
could not recover one. The one-stream integration tests force
preemption on a stable route and check recovery directly.

A cell passes when:

- the high and mid tiers read every group whole, every frame in order;
- every subscription ended cleanly within 10 s of the publisher finishing
  (the relay drains the last groups in under a second on loopback). A
  lite-07 reader waits for every group the relay owes it, so ending shows
  each group it missed was named in a drop;
- high and mid each read a larger share of frames than low, and the low tier
  lost some, so the cap bound even if no reset reached the page.
- On lite-07, at least one group read failed and every such group fetched
  both original frames in order.

With low at the same priority too, the high tier misses groups past its budget,
so the run fails.

Both browsers mishandle a reset that lands just after its stream's data,
before the page read it, which a reset of a freshly opened stream does:
Chromium loses the reset, leaving the stream open forever, and Firefox reports
it as a bare `TypeError` without its code. The `@moq/net` reader copes, since
the relay also names every group it resets in a drop, so a failure here that
names a stream left open or an uncoded `TypeError` is worth checking against
those first.
