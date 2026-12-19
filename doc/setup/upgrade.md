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

- **Binaries:** [moq-relay](https://github.com/moq-dev/moq/blob/main/rs/moq-relay/MIGRATE.md), [moq-cli (`moq`)](https://github.com/moq-dev/moq/blob/main/rs/moq-cli/MIGRATE.md), [moq-gst](https://github.com/moq-dev/moq/blob/main/rs/moq-gst/MIGRATE.md), [obs-moq](https://github.com/moq-dev/obs/blob/main/plugin/MIGRATE.md)
- **Bindings:** [moq-ffi (UniFFI)](https://github.com/moq-dev/moq/blob/main/rs/moq-ffi/MIGRATE.md), [libmoq (C)](https://github.com/moq-dev/moq/blob/main/rs/libmoq/MIGRATE.md), [Python](https://github.com/moq-dev/moq/blob/main/py/moq-rs/MIGRATE.md), [Go](https://github.com/moq-dev/moq/blob/main/go/wrapper/MIGRATE.md), [Swift](https://github.com/moq-dev/moq/blob/main/swift/MIGRATE.md), [Kotlin](https://github.com/moq-dev/moq/blob/main/kt/moq/MIGRATE.md), [C++](https://github.com/moq-dev/moq/blob/main/cpp/moq/MIGRATE.md)
- **Rust:** [hang](https://github.com/moq-dev/moq/blob/main/rs/hang/MIGRATE.md), [kio](https://github.com/moq-dev/moq/blob/main/rs/kio/MIGRATE.md), [kio-macros](https://github.com/moq-dev/moq/blob/main/rs/kio/macros/MIGRATE.md), [kodecs-nvenc (was moq-nvenc)](https://github.com/moq-dev/kodecs/blob/main/kodecs-nvenc/MIGRATE.md), [kodecs-v4l (was moq-v4l)](https://github.com/moq-dev/kodecs/blob/main/kodecs-v4l/MIGRATE.md), [kodecs-vaapi (was moq-vaapi)](https://github.com/moq-dev/kodecs/blob/main/kodecs-vaapi/MIGRATE.md), [kuic-sock (was moq-sock)](https://github.com/moq-dev/moq/blob/main/rs/kuic-sock/MIGRATE.md), [moq-archive](https://github.com/moq-dev/moq/blob/main/rs/moq-archive/MIGRATE.md), [moq-audio](https://github.com/moq-dev/moq/blob/main/rs/moq-audio/MIGRATE.md), [moq-auth](https://github.com/moq-dev/moq/blob/main/rs/moq-auth/MIGRATE.md), [moq-e2ee](https://github.com/moq-dev/moq/blob/main/rs/moq-e2ee/MIGRATE.md), [moq-hls](https://github.com/moq-dev/moq/blob/main/rs/moq-hls/MIGRATE.md), [moq-json](https://github.com/moq-dev/moq/blob/main/rs/moq-json/MIGRATE.md), [moq-msf](https://github.com/moq-dev/moq/blob/main/rs/moq-msf/MIGRATE.md), [moq-mux](https://github.com/moq-dev/moq/blob/main/rs/moq-mux/MIGRATE.md), [moq-net](https://github.com/moq-dev/moq/blob/main/rs/moq-net/MIGRATE.md), [moq-rtmp](https://github.com/moq-dev/moq/blob/main/rs/moq-rtmp/MIGRATE.md), [moq-srt](https://github.com/moq-dev/moq/blob/main/rs/moq-srt/MIGRATE.md), [moq-stats](https://github.com/moq-dev/moq/blob/main/rs/moq-stats/MIGRATE.md), [moq-tokio](https://github.com/moq-dev/moq/blob/main/rs/moq-tokio/MIGRATE.md), [moq-transcode](https://github.com/moq-dev/moq/blob/main/rs/moq-transcode/MIGRATE.md), [moq-uring](https://github.com/moq-dev/moq/blob/main/rs/moq-uring/MIGRATE.md), [moq-video](https://github.com/moq-dev/moq/blob/main/rs/moq-video/MIGRATE.md), [moq-webrtc (was moq-rtc)](https://github.com/moq-dev/moq/blob/main/rs/moq-webrtc/MIGRATE.md), [qmux](https://github.com/moq-dev/moq/blob/main/rs/qmux/MIGRATE.md)
- **JavaScript:** [`@moq/auth`](https://github.com/moq-dev/moq/blob/main/js/auth/MIGRATE.md), [`@moq/clock`](https://github.com/moq-dev/moq/blob/main/js/clock/MIGRATE.md), [`@moq/hang`](https://github.com/moq-dev/moq/blob/main/js/hang/MIGRATE.md), [`@moq/json`](https://github.com/moq-dev/moq/blob/main/js/json/MIGRATE.md), [`@moq/msf`](https://github.com/moq-dev/moq/blob/main/js/msf/MIGRATE.md), [`@moq/net`](https://github.com/moq-dev/moq/blob/main/js/net/MIGRATE.md), [`@moq/publish`](https://github.com/moq-dev/moq/blob/main/js/publish/MIGRATE.md), [`@moq/qmux`](https://github.com/moq-dev/moq/blob/main/js/qmux/MIGRATE.md), [`@moq/room`](https://github.com/moq-dev/moq/blob/main/js/room/MIGRATE.md), [`@moq/signals`](https://github.com/moq-dev/moq/blob/main/js/signals/MIGRATE.md), [`@moq/watch`](https://github.com/moq-dev/moq/blob/main/js/watch/MIGRATE.md)

## 0.22

Older protocol versions still negotiate with 0.22, so relays and clients can
mostly be upgraded in any order, apart from these:

- **Grants are prefixes.** A token, key scope, `moq auth serve` rule, relay
  public rule, origin scope, and auth-server grant lists path prefixes, each
  covering its path and everything beneath it. Config, flags, and environment
  variables refuse a wildcard at startup: rewrite `foo/**` as `foo` and `**` as
  the empty prefix `""` when you upgrade each binary. Tokens, key scopes, and
  auth-server grants work in any upgrade order: new issuers and auth servers
  spell each prefix as `foo/**` or `**`, which a released relay or verifier reads
  as the same subtree, and an upgraded one reads what released ones write,
  `put`/`get` and those subtree patterns alike. Any other wildcard, such as
  `*/chat`, is refused, so re-mint those tokens first. The next breaking
  release writes bare prefixes, which only this release onward reads. Released verifiers refuse a role with a `rate` cap or an `exclude_hidden`
  list. Upgrade verifiers first and send either field only to a relay whose
  auth request names its version (`Request::relay`). QUIC and WebTransport
  enforce [caps](/bin/relay/auth#bitrate-caps) from 0.22.0. Upgrade past
  0.22.0 before issuing capped grants to WebSocket clients. A released relay also reads an
  [`upstream` link](/bin/relay/cluster#upstream-links) as a plain peer, which
  can carry traffic between two upstreams: where that matters, refuse a relay
  whose request names no version ([relay auth](/bin/relay/auth#the-contract)).

  **Audit exact-only grants before upgrading verifiers.** A bare `foo` minted
  since grants became patterns is exact to a released verifier, the one
  broadcast `foo`, but an upgraded verifier reads it as `foo` and everything
  beneath it. A prefix has no exact-only spelling, so re-minting the same text
  keeps the widening. Before upgrading verifiers, find such grants, and where
  one must stay exact, isolate its broadcast so nothing else is published
  beneath that path (a root or namespace of its own), or enforce the
  restriction in your application. Subtree grants (`foo/**`) mean the same on
  both sides.

- **WebRTC moves to `moq-webrtc`.** The `moq-rtc` crate is renamed
  `moq-webrtc`: replace `moq_rtc::` with `moq_webrtc::`. Its last release stays
  on crates.io. Nothing changes on the wire.

- **Sockets move to `kuic-sock`.** The `moq-sock` crate is renamed
  `kuic-sock`, sharing `kuic`'s `0.1` minor: replace
  `moq_sock::` with `kuic_sock::`. Its last release stays on crates.io.
  Nothing changes on the wire.

- **The default priority byte moves again** (#6142). Priorities are signed in
  every API, -128 to 127 with 0 unset, so nobody has to know that 127 is the
  middle of a byte. The wire keeps one byte and one urgency on both protocols
  (moq-lite carries `p + 128` and moq-transport `127 - p`), so an unset
  priority now goes out as 128 on moq-lite (was 127) and 127 on moq-transport
  (was 128); the previous release moved it to match moxygen. hang's media
  priorities now sit above that default rather than below it. Mixed versions
  only differ in how an unset priority ranks against a set one, so upgrade
  publishers and players in either order.

- **moq-lite 07 is final and the default** (#10595). Replace
  `moq-lite-07-wip` with `moq-lite-07` in `listen.version`, `connect.version`,
  the `--listen-version`/`--connect-version` flags, and a `@moq/net`
  `versions` list as you upgrade each binary or package, since a released one
  refuses `moq-lite-07`, or drop a list that only opted in: an upgraded relay
  still naming `moq-lite-07-wip` fails to load its config, and `@moq/net`
  throws on it. A wip peer and a final peer refuse each other, so keep
  `moq-lite-06` in any pinned list while the fleet rolls. An application that
  relays between sessions through one origin must set `origin::Config::proxy`,
  as moq-relay does.

- **moq-transport drafts 14 through 17, 19, and 21 are dropped**
  (#6753, #6754). Rust and JavaScript offer moq-transport drafts 18, 20, and
  22 by default, and draft 23 only when named (`moq-transport-23`), since its port is
  incomplete. The `moq-00`, `moqt-15`, `moqt-16`, `moqt-17`, `moqt-19`, and
  `moqt-21` ALPNs are no longer offered or accepted, and a SETUP without a
  version ALPN (`moql`, or WebTransport with no subprotocol) negotiates moq-lite
  only, where it used to accept draft 14 too. A peer that offers only removed
  drafts fails the handshake, and a version list naming one
  (`moq-transport-14` and so on) is refused at parse in Rust and with a
  `TypeError` in `@moq/net`. Before upgrading relays, move peers pinned to a
  dropped draft to draft 18, 20, or 22, or a moq-lite version, so they can
  still connect.

- **A protocol-less session also negotiates newer moq-lite** (#6828). A
  session with no version ALPN now also offers and accepts moq-lite 03 to 07 in
  SETUP. A released `@moq/net` `accept` server stalls a new protocol-less client
  that offers them until the connect timeout: list only `moq-lite-02` and older
  on such a client, or upgrade the server first.

- **Group IDs are group starts** (#8638, #9848, #8918). A 0.22 publisher keys
  each group by its first frame's timestamp in the track's timescale (or a
  growing number on an untimed track), and puts that key on the wire as the
  group sequence on moq-lite 01 to 06 and as the Group ID on moq-transport, so
  IDs are sparse, not consecutive. The keys between two groups are reported as
  dropped on moq-lite 05 and 06 (`SUBSCRIBE_DROP`), carried as a Prior Group ID
  Gap (`0x3c`) on object 0 over moq-transport, and not reported on moq-lite 01
  to 04. A peer must not count groups by subtracting IDs; a released
  `@moq/hang` player logs the gaps as drops until it upgrades. A moq-transport
  subscriber's relative start filter or relative joining FETCH is served for
  the current or next group and refused with `NOT_SUPPORTED` for one counting
  further back (#9265).

- **Timed tracks carry timestamps in their Object IDs on every moq-transport
  draft** (#10632, #9794). A timed track declares `ID_TIMESCALE` (`0x40B70`)
  and numbers its objects by [moq-timestamp](/draft/moq-timestamp) on drafts
  18, 20, and 22 as well as 23: each object's time is
  `Group ID + Object ID - TIMESTAMP_TIE` (`0x40B72`). A 0.22 node no longer
  writes or reads the per-object Timestamp property (`0x10`) or the `TIMESCALE`
  Track Property (`0x08`), which are LOC's; a Rust relay passes them through
  opaquely and a JavaScript republisher drops them. A 0.3.24 peer still
  declares `0x08` with consecutive Object IDs on those drafts, so its timed
  tracks arrive untimed at a 0.22 node, and a 0.3.24 subscriber stamps a 0.22
  node's objects with their arrival time. It also expects consecutive Object
  IDs, so a 0.22 node's timed group, whose IDs skip ticks, may fail or end
  early, and on draft 18 it refuses a bounded FETCH that ends before its End
  Location. Relays interconnect over moq-lite, so upgrade moq-transport
  publishers and subscribers together with the relays they use.

- **moq-lite 05 and 06 no longer send FETCH** (#10590). Upgraded Rust and
  JavaScript endpoints never send a moq-lite 05 or 06 `FETCH`: over those
  versions an upgraded client asks a SUBSCRIBE instead, which released relays serve too. Unlike FETCH, that SUBSCRIBE is bounded by the track's max age, so a superseded group older than that is no longer served over moq-lite 05 or 06. They still serve a `FETCH` from a released client, such as `moq fetch`, moq-ffi's `fetch_group`, or `@moq/net`'s `fetchGroup`, from their cache or upstream, so those clients keep working through upgraded relays and publishers. A `FETCH` ending partway through a group the relay has not cached is refused when the relay's upstream also speaks moq-lite 05 or 06.

- **Datagrams are keyed by timestamp** (#9965, #7752, #7846, #7959, #4982). A
  datagram track is a track kind apart from a stream track of the same name,
  with its own keys. moq-lite 05 and 06 keep their datagram format and carry
  both kinds of a name on one SUBSCRIBE, and moq-transport carries datagrams as
  `OBJECT_DATAGRAM` with Object ID 0. A datagram a 0.22 node originates goes out
  with its timestamp value as the moq-lite sequence or moq-transport Group ID;
  a relayed one keeps the sequence it arrived with. So a subscriber of a name
  with both kinds can see a datagram and a group with the same sequence, and
  datagram sequences are sparse. Over moq-transport, a 0.22 publisher holding
  both kinds of one name answers with the stream track alone, so give a
  datagram track its own name when moq-transport readers need it. A subscriber's group range bounds the stream
  groups only, so a peer needing the same bounds on datagrams filters them
  itself. A FETCH never returns a datagram, and moq-lite 01 to 04 refuse
  datagram requests.

- **Stricter paths and bounds** (#6648, #7037, #6927, #8962, #4820). A
  released node collapsed malformed paths; a 0.22 node refuses them. On every
  moq-lite version, a path with an empty segment (leading, trailing, or doubled
  `/`), a `\` that escapes neither `\` nor `/`, or more than 4096 bytes closes
  the session with `PROTOCOL_VIOLATION`, and a control message longer than
  65,535 bytes is refused (it was 64 MiB), except moq-lite 01 and 02's
  `ANNOUNCE_INIT`. On moq-transport, a received namespace tuple field ending in
  `/`, namespace whose escaped path exceeds 4096 bytes, or namespace and track
  name exceeding 4096 bytes together closes the session with
  `PROTOCOL_VIOLATION`. A SUBSCRIBE, TRACK\_STATUS, FETCH, or PUBLISH whose
  namespace and track name would exceed 4096 bytes together fails only that
  request on the sending node. A peer past the session's announcement cap loses the session with
  `TOO_MANY_REQUESTS` (`0x7`): 100,000 by default in moq-net and on a relay's
  cluster links, but 1,000 on a relay's client sessions
  (`limits.client.announces`), so raise that before upgrading a relay whose
  clients announce more. The paths a moq-lite-07 peer's announcements name are
  capped too, at 16 MiB in all by default and 256 KiB on a relay's client
  sessions (`limits.client.announce_bytes`): raise it beside `announces`.
  Fix publishers
  of such paths before upgrading relays.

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

- **An unservable request resets with `NOT_SUPPORTED`** (#9848). A request a
  0.22 publisher cannot serve resets its stream with `NOT_SUPPORTED` (`0x30`)
  instead of `INTERNAL`. A released `@moq/net` reads `0x30` as `NoCapacity` and
  tries another route once; released Rust reads it as an unknown code.

  A relay forwarding a track its upstream refused for an unsupported mandatory
  property answers its moq-transport subscribers `NOT_SUPPORTED` (`0x3`)
  instead of `UNSUPPORTED_EXTENSION` (`0x33`); the publisher that sent the
  property still gets `0x33`.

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
  publishers and `@moq/publish` declare it. A 0.22 publisher writes no root
  `archive` or record tracks, so a released HLS gateway or archive reader finds
  nothing to serve, and a 0.22 HLS or DASH export lists no renditions for a
  released publisher, which never writes `sync.interval`. Neither side reads
  the other's shape, so upgrade HLS exporters and their publishers together.

- **hang-04 catalogs are not a drop-in for hang-03 peers.** Upgrade
  publishers and readers together, or accept these losses:
  - Wall clock: a released publisher writes a root `clock`, which a 0.22 reader
    ignores, and a 0.22 publisher writes `sync.clock`, which a released reader
    ignores. Either way the reader has no wall-clock mapping (latency display,
    wall-clock sync).
  - Disabled renditions: a released publisher writes video `stalled: true`,
    which 0.22 ignores. 0.22 writes `enabled: false` on video and audio, which
    a released reader ignores, so it may select a disabled rendition.
  - Compressed catalog: `catalog.json.z` is gone. A released reader configured
    for it (Rust `catalog::Consumer::compressed`, JS `Catalog.TRACK_COMPRESSED`,
    `@moq/watch` `catalog-format="hangz"`) finds no track; switch it to
    `catalog.json`, which is compressed in transport on moq-lite 07 only and
    served inflated to older versions.
  - Data track compression: a released publisher's JSON or binary track with
    `"compression": "deflate"` keeps app-level DEFLATE frames that a 0.22
    reader neither recognizes nor inflates. Move those publishers to track
    compression before upgrading readers.
  - `track` and entry `version`: a 0.22 publisher whose entry names a track
    other than its ID writes `track` and `version: 4` on that entry. A released
    reader ignores both and subscribes to the ID, so don't publish a differing
    `track` while released readers remain. A 0.22 reader refuses a root
    `version` above 4 and skips an entry whose `version` is above 4.
  - Strict parsing: a 0.22 reader refuses the whole catalog for a malformed
    rendition, a `null` or mistyped section, a repeated member, or one ID used
    for both video and audio, where a released reader skipped or defaulted it.
    Released JS also accepted the legacy `{ track, config }` section forms and
    released Rust read `displayRatioWidth`/`displayRatioHeight`; 0.22 refuses
    the former and ignores the latter. Fix such publishers before upgrading
    readers.
  - New container kinds: a released reader sees `raw` and `cts` as unknown
    containers and skips the rendition; publish another container alongside
    for released readers.
  - Catalog timing: a 0.22 catalog track is timed in milliseconds with a 30 s
    max age, and each frame's timestamp is when it takes effect. A released
    reader reads the newest as before.
  - Catalogs from `main` builds between the releases may carry `media`,
    `identity`, `instance`, video `warmup`, `contributions`, or a root `m2ts`;
    none is hang-04, and a 0.22 reader ignores them. Upgrade those publishers.

- **moq-archive writes format version 2** (#8932). The released moq-archive
  wrote version 1, and a 0.22 reader accepts only version 2. Before switching
  an archive writer, keep a released (version 1) reader to serve the
  recordings you retain, and point the version 2 writer at a fresh prefix
  rather than one holding version 1 objects. Archives from `main` builds of the
  earlier experimental layouts need a fresh prefix too.

- **Announce restarts.** On moq-lite 07 another identity at a path starts
  before the one it replaces ends, and `ANNOUNCE_UPDATE` carries a higher epoch
  of the same one. lite-06's `ANNOUNCE_RESTART` is named `ANNOUNCE_UPDATE`, as
  it always meant. Elsewhere, a restart is still an end then a start
  (`PUBLISH_NAMESPACE_DONE` then `PUBLISH_NAMESPACE` on moq-transport), where a
  released node sent an update, or nothing for an identical reconnect.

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
  receive** (#9954, #4822). Tracks from moq-lite before 05, and moq-transport
  tracks without `ID_TIMESCALE` arrive untimed instead of
  stamped with their arrival time. moq-lite 05 and 06 number groups by
  sequence and can't encode absence, so an untimed track goes out there
  declared in milliseconds with every frame stamped 0, and their receivers
  drop every frame and datagram timestamp: a track received over moq-lite 05
  or 06 arrives untimed, timed ones included, keyed by its wire sequence; see
  [untimed tracks](/concept/moq-lite#subscriptions). That includes every track
  a 0.22 relay received over moq-lite 01 to 06 or over moq-transport without a
  timescale, which a released relay forwarded with their original or
  arrival-stamped times. A raw track that relies on the transport timestamp
  (raw `moq-ffi` tracks, hang's `raw` and `cts` containers) loses it across any
  moq-lite 05 or 06 hop, while containers that carry their own time (legacy,
  LOC, CMAF) are unaffected: keep publishers and every relay hop on moq-lite
  07, the default, to keep transport time. A new subscriber with no start on
  an untimed track starts at the latest group.

- **Max age and max delay count wall-clock time too** (#5548). A superseded
  group is stale once its successor arrived a full budget ago, as well as by
  media time, so an untimed track is no longer exempt. With the default
  subscription (`Start::LATEST`) and a publisher's default zero max age, an
  untimed subscriber starts at the latest group and skips each superseded one;
  give it a live budget to replay or tolerate reordering.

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
