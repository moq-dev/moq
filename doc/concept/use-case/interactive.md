---
title: MoQ for interactive live video
description: Live auctions, in-play betting, and live shopping with video and data on one MoQ session
---

# MoQ for interactive live video

At a live auction, you want everyone to see the auctioneer open the next
lot within about a second and still have time to bid. In-play betting and
live shopping have the same problem. The offer can close while a viewer
is still watching it open.

## How close to live?

Each viewer chooses how much to buffer. On
[`<moq-watch>`](/lib/js/watch), leave `delay="auto"` to adapt to late
frames, or set a target like `delay="300ms"`. A smaller buffer gets you
closer to live but leaves less room for a late frame.

Those 300 ms are a local buffer on top of the time it takes the video to
reach that viewer. They put no upper bound on camera-to-screen latency.
If one viewer gets the video half a second later than another, giving both
the same buffer still leaves them half a second apart.

## One auction, many bidders

Publish the lot number, current price, and closing time as a
[JSON snapshot](/lib/js/json) alongside the video. Someone joining mid-auction
can pick up the current state without replaying every bid. The
[relay](/bin/relay/) pulls one copy of each requested track upstream and
fans it out to the viewers who asked for it.

A bidder can publish bids on a separate data track over the same MoQ
session if they have permission to publish. Give each bidder their own
broadcast that only the auction service can read, or keep bids on your
existing bidding API. Acknowledge each bid on a private return
track or in the API response. Publish the new price to everyone when the
service accepts a bid.

## Who beat the clock?

On the [WebSocket fallback](/concept/transport#websocket-fallback), a lost
TCP packet can hold up both the video and the price update behind it.
That bidder may have less time to react than someone on WebTransport.

Give each lot a common closing time on the server's clock. Have the app
show a countdown against that clock and the server decide which bids
arrived in time. Waiting for the auctioneer's "sold" to play would give
each viewer a different deadline.

## How to build it

- **Ingest & fan-out**: publish from [OBS](/bin/obs), [SRT](/bin/srt), or [`<moq-publish>`](/lib/js/publish) into [moq-relay](/bin/relay/).
- **Browser viewer**: embed [`<moq-watch delay="300ms">`](/lib/js/watch) and subscribe to your state track with [`@moq/json`](/lib/js/json).
- **Auth & reference demo**: grant viewers subscribe-only (or per-bidder publish prefixes) with [Authentication](/guide/auth); see [MoQ Boy](/bin/demo#moq-boy) ([`moq-dev/demos/boy`](https://github.com/moq-dev/demos/tree/main/boy)) for a working example.
- **Input-to-picture latency**: when viewers steer the picture itself, play it at `delay="instant"` and echo each input beside the frame it changed; the [world model demo](/bin/demo#world-model) ([`moq-dev/demos/world`](https://github.com/moq-dev/demos/tree/main/world)) measures every stage this way.
