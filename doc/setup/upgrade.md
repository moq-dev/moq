---
title: Upgrade
description: The order to roll out a release across relays, auth servers, and clients, and each package's migration guide
---

# Upgrade

Every hand-written published package keeps a `MIGRATE.md` saying how to
migrate past each breaking release, newest first. Its section is written when
that release is cut, not as changes land on `main`, so a build from `main` can
be ahead of its guide. The links below track `main`: apply the sections from the
version you run up to the one you install. Most binding users install a
wrapper, such as `moq-rs` on PyPI or `dev.moq:moq` on Maven, whose guide is in
the index below. The raw UniFFI
packages published as `moq-ffi` have no guide of their own:
[moq-ffi's](https://github.com/moq-dev/moq/blob/main/rs/moq-ffi/MIGRATE.md)
covers that layer, in UniFFI names. This page covers what spans packages: the
wire changes that decide the order to upgrade a deployment.

A released flag, environment variable, or config key that was renamed is
refused at startup with its replacement named, rather than ignored. Fix what the
error lists and rerun. Any other `MOQ_*` variable a binary does not read, such as
moq-cli's removed `MOQ_HOP`, is refused at startup too; its guide says what
replaces it.

## Migration guides

- **Binaries:** [moq-relay](https://github.com/moq-dev/moq/blob/main/rs/moq-relay/MIGRATE.md), [moq-cli (`moq`)](https://github.com/moq-dev/moq/blob/main/rs/moq-cli/MIGRATE.md), [moq-gst](https://github.com/moq-dev/moq/blob/main/rs/moq-gst/MIGRATE.md), [obs-moq](https://github.com/moq-dev/moq/blob/main/cpp/obs/MIGRATE.md)
- **Bindings:** [moq-ffi (UniFFI)](https://github.com/moq-dev/moq/blob/main/rs/moq-ffi/MIGRATE.md), [libmoq (C)](https://github.com/moq-dev/moq/blob/main/rs/libmoq/MIGRATE.md), [Python](https://github.com/moq-dev/moq/blob/main/py/moq-rs/MIGRATE.md), [Go](https://github.com/moq-dev/moq/blob/main/go/wrapper/MIGRATE.md), [Swift](https://github.com/moq-dev/moq/blob/main/swift/MIGRATE.md), [Kotlin](https://github.com/moq-dev/moq/blob/main/kt/moq/MIGRATE.md), [Dart](https://github.com/moq-dev/moq/blob/main/dart/moq/MIGRATE.md), [C++](https://github.com/moq-dev/moq/blob/main/cpp/moq/MIGRATE.md)
- **Rust:** [hang](https://github.com/moq-dev/moq/blob/main/rs/hang/MIGRATE.md), [kio](https://github.com/moq-dev/moq/blob/main/rs/kio/MIGRATE.md), [kio-macros](https://github.com/moq-dev/moq/blob/main/rs/kio/macros/MIGRATE.md), [kodecs-nvenc (was moq-nvenc)](https://github.com/moq-dev/kodecs/blob/main/kodecs-nvenc/MIGRATE.md), [kodecs-v4l (was moq-v4l)](https://github.com/moq-dev/kodecs/blob/main/kodecs-v4l/MIGRATE.md), [kodecs-vaapi (was moq-vaapi)](https://github.com/moq-dev/kodecs/blob/main/kodecs-vaapi/MIGRATE.md), [kuic-sock (was moq-sock)](https://github.com/moq-dev/moq/blob/main/rs/kuic-sock/MIGRATE.md), [moq-archive](https://github.com/moq-dev/moq/blob/main/rs/moq-archive/MIGRATE.md), [moq-audio](https://github.com/moq-dev/moq/blob/main/rs/moq-audio/MIGRATE.md), [moq-auth](https://github.com/moq-dev/moq/blob/main/rs/moq-auth/MIGRATE.md), [moq-e2ee](https://github.com/moq-dev/moq/blob/main/rs/moq-e2ee/MIGRATE.md), [moq-hls](https://github.com/moq-dev/moq/blob/main/rs/moq-hls/MIGRATE.md), [moq-json](https://github.com/moq-dev/moq/blob/main/rs/moq-json/MIGRATE.md), [moq-loc](https://github.com/moq-dev/moq/blob/main/rs/moq-loc/MIGRATE.md), [moq-msf](https://github.com/moq-dev/moq/blob/main/rs/moq-msf/MIGRATE.md), [moq-mux](https://github.com/moq-dev/moq/blob/main/rs/moq-mux/MIGRATE.md), [moq-net](https://github.com/moq-dev/moq/blob/main/rs/moq-net/MIGRATE.md), [moq-rtmp](https://github.com/moq-dev/moq/blob/main/rs/moq-rtmp/MIGRATE.md), [moq-srt](https://github.com/moq-dev/moq/blob/main/rs/moq-srt/MIGRATE.md), [moq-stats](https://github.com/moq-dev/moq/blob/main/rs/moq-stats/MIGRATE.md), [moq-tokio](https://github.com/moq-dev/moq/blob/main/rs/moq-tokio/MIGRATE.md), [moq-transcode](https://github.com/moq-dev/moq/blob/main/rs/moq-transcode/MIGRATE.md), [moq-uring](https://github.com/moq-dev/moq/blob/main/rs/moq-uring/MIGRATE.md), [moq-video](https://github.com/moq-dev/moq/blob/main/rs/moq-video/MIGRATE.md), [moq-webrtc (was moq-rtc)](https://github.com/moq-dev/moq/blob/main/rs/moq-webrtc/MIGRATE.md), [qmux](https://github.com/moq-dev/moq/blob/main/rs/qmux/MIGRATE.md)
- **JavaScript:** [`@moq/auth`](https://github.com/moq-dev/moq/blob/main/js/auth/MIGRATE.md), [`@moq/clock`](https://github.com/moq-dev/moq/blob/main/js/clock/MIGRATE.md), [`@moq/hang`](https://github.com/moq-dev/moq/blob/main/js/hang/MIGRATE.md), [`@moq/json`](https://github.com/moq-dev/moq/blob/main/js/json/MIGRATE.md), [`@moq/loc`](https://github.com/moq-dev/moq/blob/main/js/loc/MIGRATE.md), [`@moq/msf`](https://github.com/moq-dev/moq/blob/main/js/msf/MIGRATE.md), [`@moq/net`](https://github.com/moq-dev/moq/blob/main/js/net/MIGRATE.md), [`@moq/publish`](https://github.com/moq-dev/moq/blob/main/js/publish/MIGRATE.md), [`@moq/qmux`](https://github.com/moq-dev/moq/blob/main/js/qmux/MIGRATE.md), [`@moq/room`](https://github.com/moq-dev/moq/blob/main/js/room/MIGRATE.md), [`@moq/signals`](https://github.com/moq-dev/moq/blob/main/js/signals/MIGRATE.md), [`@moq/video`](https://github.com/moq-dev/moq/blob/main/js/video/MIGRATE.md), [`@moq/watch`](https://github.com/moq-dev/moq/blob/main/js/watch/MIGRATE.md)

## Unreleased

These land with the next breaking release.

- **Grants are prefixes.** A token, key scope, `moq auth serve` rule, relay
  public rule, origin scope, and auth-server grant lists path prefixes, each
  covering its path and everything beneath it. Config, flags, and environment
  variables refuse a wildcard at startup: rewrite `foo/**` as `foo` and `**` as
  the empty prefix `""` when you upgrade each binary. Tokens, key scopes, and
  auth-server grants work in any upgrade order: new issuers and auth servers
  spell each prefix as `foo/**` or `**`, which a released relay or verifier reads
  as the same subtree, and an upgraded one reads what released ones write,
  `put`/`get` and those subtree patterns alike. A bare `foo` minted since grants
  became patterns widens from one broadcast to its subtree, and any other
  wildcard, such as `*/chat`, is refused, so re-mint those tokens first. The
  next breaking release writes bare prefixes, which only this release onward
  reads. Released verifiers refuse a role with a `rate` cap, and a relay
  refuses one on a session with no QUIC pacer, such as WebSocket: upgrade
  verifiers first, and issue capped grants only to QUIC clients.

- **WebRTC moves to `moq-webrtc`.** The `moq-rtc` crate is renamed
  `moq-webrtc`: replace `moq_rtc::` with `moq_webrtc::`. Its last release stays
  on crates.io. Nothing changes on the wire.

- **Sockets move to `kuic-sock`.** The `moq-sock` crate is renamed
  `kuic-sock`, on its own `0.1` version line beside `kuic`: replace
  `moq_sock::` with `kuic_sock::`. Its last release stays on crates.io.
  Nothing changes on the wire.

- **The default priority byte moves again.** Priorities are signed in every
  API, -128 to 127 with 0 unset, so nobody has to know that 127 is the middle
  of a byte. The wire keeps one byte and one urgency on both protocols, so an
  unset priority now goes out as 128 on moq-lite (was 127) and 127 on
  moq-transport (was 128); the previous release moved it to match moxygen.
  hang's media priorities now sit above that default rather than below it.
  Mixed versions only differ in how an unset priority ranks against a set one,
  so upgrade publishers and players in either order.

- **moq-lite 07 is final and the default.** Replace `moq-lite-07-wip` with
  `moq-lite-07` in `listen.version`, `connect.version`, and the
  `--listen-version`/`--connect-version` flags before upgrading, or drop a list
  that only opted in: a relay still naming `moq-lite-07-wip` fails to load its
  config. A wip peer and a final peer refuse each other, so keep `moq-lite-06`
  in any pinned list while the fleet rolls. An application that relays between
  sessions through one origin must set `origin::Config::proxy`, as moq-relay does.

- **moq-transport drafts 14 through 17, 19, and 21 are dropped.** Rust and
  JavaScript speak moq-transport drafts 18, 20, and 22, and the `moql` SETUP
  negotiates moq-lite only. Before upgrading, move peers that offer only
  dropped drafts to draft 18, 20, or 22, or a moq-lite version, so they can
  still connect.

- **Timed tracks carry timestamps in their Object IDs on every moq-transport
  draft.** A timed track declares `ID_TIMESCALE` (`0x40B70`) and numbers its
  objects by [moq-timestamp](/draft/moq-timestamp) on drafts 18, 20, and 22 as
  well as 23, and `TIMESCALE` (`0x08`) is LOC's, which a Rust relay passes
  through opaquely and a JavaScript republisher drops. A
  0.3.24 peer still declares `0x08` with consecutive Object IDs on those drafts,
  so its timed tracks arrive untimed at a 0.22 node, and a 0.3.24 subscriber
  stamps a 0.22 node's objects with their arrival time. It also expects
  consecutive Object IDs, so a 0.22 node's timed group, whose IDs skip ticks,
  may fail or end early. Relays interconnect over moq-lite, so upgrade moq-transport
  publishers and subscribers together with the relays they use.

- **Refused tokens close with their own codes** (#6612). A relay closes a
  session whose token expired with `EXPIRED_AUTH_TOKEN` (`0x18`) and one it
  cannot parse with `MALFORMED_AUTH_TOKEN` (`0x16`), instead of `UNAUTHORIZED`
  (`0x2`). Released clients stop redialing only on `UNAUTHORIZED`, so they
  keep redialing on their backoff with the refused token. Upgraded clients read
  no close code: they stop when a refusal comes before any session was
  established (in JS, for the configured `url`, counting sessions reached
  through its redirects), and redial on their backoff after any close of a
  session that was, such as a token expiring mid-session.
  So upgrading stops the redials only for a token refused up front; otherwise
  replace the refused credential. A `?jwt=` in the dial URL wins over tokens
  supplied separately, so change or remove it and reconnect. Replace separate
  tokens on the live handle (Rust `Connection::tokens()`, the JS `tokens`
  signal) or through the client's dial signer.

- **WebSocket needs a QMux subprotocol** (#6231). Relays answer a WebSocket
  upgrade that offers no `qmux-NN` subprotocol with 400 instead of falling back
  to the legacy `webtransport` format, so upgrade such clients before relays.

- **Data-track breaks are an object with no bytes** (#5815). A hang data
  track (TS private PES, sections, text) marks a discontinuity with a
  group of one empty object instead of a skipped group. Older consumers fail
  to decode it, so upgrade exporters and players before publishers.

- **Auth requests name `webtransport`** (#5293). Relays report a WebTransport
  session as `webtransport` instead of `quic`, and older auth servers reject the
  new value, so upgrade auth servers before relays.

- **The join interval replaces archive timelines.** The hang catalog's root
  `archive` section is gone, and the root `clock` moved to `sync.clock`. The
  catalog's `sync.interval`, the longest GOP of any track, is the grid an
  HLS exporter numbers segments on from the media tracks themselves; Rust
  publishers and `@moq/publish` declare it. Neither side reads the other's
  shape, so upgrade HLS exporters and their publishers together.

- **Announce restarts.** On moq-lite 07 another identity at a path starts
  before the one it replaces ends, and `ANNOUNCE_UPDATE` carries a higher epoch
  of the same one. lite-06's `ANNOUNCE_RESTART` is named `ANNOUNCE_UPDATE`, as
  it always meant. Elsewhere, a restart is still an end then a start.

- **Publisher identities ride the route.** moq-lite 07 carries the identity and
  epoch after the path in `ANNOUNCE_START`, and the
  pinned identity in `TRACK`, `TRACKS`, `SUBSCRIBE`, and `DATAGRAMS`. Older wires
  carry none, so the receiving session mints an identity per announcement:
  lite-06 sessions, including cluster GOAWAY redials, lose seamless
  cross-route failover, which lite-07, now the default, restores.

- **Route cost is one value** (#4661). Upgraded nodes write lite-06's cold
  cost at 2^62-1, so an older relay that still ranks on `(warm, cold)` breaks
  equal-warm ties against routes that crossed an upgraded node. It is only a
  tie-break and ends once the fleet is upgraded.

- **A track is timed or untimed, and nothing fills in a timestamp on
  receive.** Tracks from moq-lite before 05, and moq-transport tracks without
  `ID_TIMESCALE` arrive untimed instead of
  stamped with their arrival time. moq-lite 05 and 06 can't encode absence, so
  an untimed track goes out there declared in milliseconds with every frame stamped 0,
  and their receivers drop every timestamp: a track received over moq-lite 05
  or 06 arrives untimed, timed ones included; see [untimed tracks](/concept/moq-lite#subscriptions). A new subscriber with no
  start on an untimed track starts at the latest group.

- **Max age and max delay count wall-clock time too.** A superseded group is
  stale once its successor arrived a full budget ago, as well as by media
  time, so an untimed track is no longer exempt. With the default zero
  `max_delay`, an untimed subscriber starts at the latest group and skips each
  superseded one; give it a budget to replay or tolerate reordering.

## Released

Older protocol versions still negotiate, so relays and clients can be upgraded
in any order, apart from these:

- The lite 06 ALPN is `moq-lite-06`, not `moq-lite-06-wip`. An explicit
  `moq-lite-06-wip` in a version list is refused (#3941).
- The hang catalog's root `timeline` entry is `archive`, and wall time moved to
  a root `clock: { wall, timescale }` (#3612, #3675). A new `moq export hls`
  finds no timeline in an old publisher's catalog, so upgrade publishers
  before the HLS gateway.
- **Token grants are patterns.** Existing `put`/`get` tokens and key scopes
  keep working as subtrees, but every token and key scope is now written as
  `publish` and `subscribe`, which a `moq-token` verifier (moq-relay 0.14 and
  earlier) refuses. Upgrade verifiers before their issuers.
- **Gossip discovery is removed.** Until every relay that ran
  `--cluster-mesh` is upgraded, keep client grants off `.internal/`: an older
  relay still dials any URL announced there with `cluster.token`, and an
  upgraded peer still forwards it.
- **Stats counters were renamed.** Relays still write the legacy names beside
  the new ones, so move consumers to the new names now; [Stats](/concept/stats#traffic)
  lists both.
