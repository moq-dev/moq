---
title: Standards
description: How this project relates to the IETF moq-transport, MSF, and LOC drafts
---

# Standards

The [IETF MoQ working group](https://datatracker.ietf.org/group/moq/about/)
standardizes Media over QUIC. This project tracks that work and interoperates
with it, while shipping a simpler profile you can use today.

| Spec | Scope | Here |
| --- | --- | --- |
| [moq-transport](https://datatracker.ietf.org/doc/draft-ietf-moq-transport/) | The IETF pub/sub protocol | Drafts 18, 20, and 22 negotiated by ALPN, and draft 23 in Rust and JavaScript when asked for; [moq-lite](/concept/moq-lite) is a forward-compatible subset |
| [MSF](https://datatracker.ietf.org/doc/draft-ietf-moq-msf/) | The IETF catalog format | Read and written; broadcasts ending in `.msf` select it |
| [LOC](https://datatracker.ietf.org/doc/draft-ietf-moq-loc/) | The IETF low-overhead container | Supported as a hang container kind |
| [moq-lite](/draft/moq-lite), [hang](/draft/moq-hang), [e2ee](/draft/moq-e2ee), and friends | This project's own drafts | Normative for the implementation, published to the datatracker from [`drafts/`](https://github.com/moq-dev/moq/tree/main/drafts) |

## moq-transport

Our moq-transport support is frozen at what a third-party implementation needs
to exchange live media with ours: `SETUP`, the standard `AUTHORIZATION TOKEN`,
live `PUBLISH_NAMESPACE` and `SUBSCRIBE`, a joining `FETCH`, and relay
forwarding between moq-transport and moq-lite sessions, including across our
relays, plus the extensions below that a third party speaks. Features past that
scope, such as an in-band `AUTH` exchange, are refused
rather than added; [moq-lite](/concept/moq-lite) is where new features land.

moq-transport is the full protocol: namespaces that several publishers may
share, sub-groups, object metadata and gaps, ranged `FETCH`, push, and
pausing. moq-lite keeps the parts a CDN can implement without conflicts and
maps everything else to "not supported" or a harmless equivalent. The
[moq-lite page](/concept/moq-lite#what-moq-lite-leaves-out) lists what the
subset drops. What a peer actually observes against this implementation:

- **Pull.** Subscribers ask. Single-track `PUBLISH` offers are declined, unless they answer our `SUBSCRIBE_TRACKS` (below); announce a namespace and serve the resulting subscriptions, or have a single-session reader consume a named broadcast directly (`Session::consume_broadcast` / `session.consumeBroadcast`) to send `SUBSCRIBE`, `FETCH`, and `TRACK_STATUS` without waiting for `PUBLISH_NAMESPACE` or `SUBSCRIBE_NAMESPACE` (interoperating with stock `moq-transport` servers that refuse discovery). Announcements go out unsolicited. A client asks only for the prefixes its readers watch, and a server or relay link for every prefix it may discover. We never hold two overlapping requests at a peer that did not declare solicit: a broader one replaces the narrower ones once they are closed. The solicit `SETUP` option makes us wait to be asked. Without it, a peer also gets each match as a `NAMESPACE` on its `SUBSCRIBE_NAMESPACE` stream, so it hears the namespace twice. We never send `PUBLISH`.
- **We list no tracks by `PUBLISH`.** Rust and JavaScript refuse each `SUBSCRIBE_TRACKS` with `NOT_SUPPORTED`, and the session stays up. Our own peers list tracks over moq-lite instead.
- **A Rust TRACKS listing sends `SUBSCRIBE_TRACKS` upstream, only on demand.** Listing a broadcast from a moq-transport peer sends `SUBSCRIBE_TRACKS` with `FORWARD=0` while someone lists it, never on connect, announce, or subscribe, so a peer that refuses, resets, or ignores it affects only that listing. Each listed track's paused `PUBLISH` is its upstream copy, which a reader resumes rather than subscribing again. Only a `PUBLISH_DONE` with `TRACK_ENDED` removes a listed track, and it lists as finished; any other end fails the listing, and readers list again. Our own moq-transport publishers refuse it, so a Rust listing of one fails.
- **History is served in ranges.** Rust answers a multi-group `FETCH` in ascending group order, from its cache where it holds the range whole, else filling the missing groups from a moq-lite-07 or moq-transport upstream; a copy from a moq-lite-05/06 upstream refuses a range it does not hold whole, and a descending range is refused. A range bound inside a group's span ends at the groups it reaches. JavaScript answers single-group `FETCH` requests. On draft 18, a Next Object subscription starts after Largest Object. Send a joining `FETCH` on that subscription to get the current group’s head, even if `PUBLISH_DONE` arrives first. Keep the subscription stream open until the head arrives. From draft 20, request a fill instead. A whole-group FETCH waits for an older group still arriving to finish. On every supported draft, an explicit whole-group FETCH or a range past the live group's edge is refused. On drafts 20, 22, and 23, either publisher can return a live prefix through Largest Object for a FETCH whose filter leaves that end implicit (Relative 1, Absolute without an end, or Unfiltered) when the track originates here or arrives over moq-lite; JavaScript does so for one group. Rust refuses such a FETCH with `NOT_SUPPORTED` on a track arriving over moq-transport until that track ends at its newest group, since the upstream's Largest Object can move past what the copy holds. Within a range, Rust marks keys never produced with End of Non-Existent Range and keys it cannot vouch for with End of Unknown Range, and as a subscriber passes over the first and refuses the second for now. On draft 23, Rust and JavaScript subscribers require an End of Group or End of Track marker when an answer to a whole-group FETCH ends at Largest Object. Both implementations accept and ignore `FILL_TIMEOUT`, including zero. An explicit absolute subscription start is served from that group on every supported draft, so a reader keeps its prefix even when its answer arrives late. A `SUBSCRIBE` without a Location Filter joins the live group rather than replaying history. A subscriber that wants the track from group 0 sends exactly that filterless `SUBSCRIBE`, the same on every draft, and fetches the groups below the answer's Largest Object with one range `FETCH`, which Rust now answers in group order. A reader from the oldest group asks the same whenever its max delay keeps more than the latest group; with the default of zero it joins live. A live JavaScript subscription joins at the current group: on draft 18 it fetches the group's head with a Relative Joining `FETCH`, and from draft 20 asks for it with a fill. Subscribers still request ranges upstream, one per run of missing groups; a third-party publisher can answer those ranges and mark their gaps. When a reader fetches one group or misses just that group, Rust and JavaScript subscribers request it in its own `FETCH`, even if a publisher refused a wider range containing it. A Rust reader that only fetches learns the track from `TRACK_STATUS`, so a finished track stays fetchable. When `TRACK_STATUS` is refused, whatever the code, it learns the track from the `FETCH_OK` of a fetch it sent alongside instead, since many relays answer `FETCH` but not `TRACK_STATUS`; only once every such fetch ends unanswered does the refusal fail the request, never falling back to a `SUBSCRIBE`. A bounded subscription asks no fetch until the track is known, so on its own it still fails on the refusal; one sharing the track with a fetch learns it from that fetch. Before draft 23 a `FETCH_OK` carries no Largest Object, so a bounded subscription learned this way, which cannot tell it ends below the track's live edge, still subscribes; fetching a group does not. JavaScript does not yet, and fails the read on the refusal.
- **A requester's FIN.** On draft 18 a requester finishing its stream cancels its request, except after `TRACK_STATUS` or `FETCH`: there the FIN only ends the requester's input and the request is still answered. Nothing can follow a `TRACK_STATUS`, and a relay proxying a `FETCH` may finish its stream as soon as the request is out. From draft 20 a FIN never cancels. A reset or `STOP_SENDING` cancels on every draft.
- **Compression.** Rust peers exchange compressed tracks when both offer the [Flate extension](/draft/moq-flate). Other peers receive one shared inflated copy. A publisher that seals the compression declaration makes that fallback unavailable: an incompatible peer is refused, preserving the sealed metadata. JavaScript does not offer the IETF extension.
- **Timing.** On every supported draft (18, 20, 22, and 23), a track that declares `ID_TIMESCALE` (`0x40B70`) ([MoQ ID Timestamps](/draft/moq-timestamp)) is timed: Group IDs are group start times and Object IDs encode per-object decode timestamps via `DTS = Group ID + Object ID - TIMESTAMP_TIE` (`0x40B72`, omitted when zero). A timestamp outside the representable range refuses that group. LOC's `TIMESCALE` (`0x08`) track property and `TIMESTAMP` (`0x10`) object property never conflict with it. Rust relays forward both opaquely, as they do every unknown track and object property; `@moq/net` drops them, `0x08` and `0x10` included ([#10640](https://github.com/moq-dev/moq/issues/10640) tracks forwarding them). A track whose `SUBSCRIBE_OK` or `PUBLISH` declares no `ID_TIMESCALE` is untimed. A `SUBSCRIBE` or `FETCH` with `INCLUDE_PROPERTIES=0` gets no `ID_TIMESCALE` in its `SUBSCRIBE_OK` or `FETCH_OK`, so it reads the track untimed. A Rust reader that never subscribed takes the units from `TRACK_STATUS`, or from a `FETCH_OK` when `TRACK_STATUS` is refused, and still asks for the properties whenever it subscribes to or fetches a timed track.
- **Strict SETUP and parameters.** Repeated unknown `SETUP` options, GREASE included, are accepted if well-formed; a repeated known option is rejected. A `GROUP_ORDER` other than Ascending (1) or Descending (2) closes the session. An unknown message parameter, or one defined only for another message, closes the session. The session also closes for a server `SETUP` carrying `PATH` or `AUTHORITY`, a client `GOAWAY` naming a new session on the control stream, a namespace field ending in `/` (an empty path segment), or a request cut short by FIN. A valid `GOAWAY` after the first is ignored, and one on a request stream is skipped.
- **One `SETUP` credential**, forwarded to the [auth server](/bin/relay/auth#the-contract) unverified. A second `SETUP` token closes the session. We advertise no token cache, so an alias reference in `SETUP` closes it with `PROTOCOL_VIOLATION`, one on a request with `UNKNOWN_AUTH_TOKEN_ALIAS`, and a registration on a request with `AUTH_TOKEN_CACHE_OVERFLOW`. Where the Rust side authorizes the peer or verifies tokens, a token on a `SUBSCRIBE`, `FETCH`, `TRACK_STATUS`, or `SUBSCRIBE_NAMESPACE`, or on a `REQUEST_UPDATE` for one, is a session credential: each distinct one is verified once per session, and its grant joins the session's scope like an in-band token's, outliving the request that carried it. A later request under it is admitted with or without a token, and a newer one renews every request at once, paused ones included. It only adds to the scope: a request the scope already covers is served at once while its token verifies, and a refused token, or one nothing verifies, refuses only a request nothing else covers, as a tokenless one would be. The scope keeps the newest granted one, so a newer one's grant withdraws the one before. It leaves the scope when it expires, is refused at revalidation, or the session ends, and requests nothing else covers then end ([relay auth](/bin/relay/auth#in-band-renewal)). A token on a `PUBLISH_NAMESPACE` or `PUBLISH` is a route token: verified once while any open request on that session names it, its grant authorizes only requests naming it, even where the session already covers them, and never widens the session. A route token is refused with `NOT_SUPPORTED` when nothing verifies it, when it is empty, or when its Token Type is anything but 0 (out of band). A side that does neither, JavaScript included, ignores the token. Rust refuses a request carrying more than one distinct token with `NOT_SUPPORTED`, since it verifies one; JavaScript, which verifies none, ignores them all. A token-authorized `SUBSCRIBE` still stays within the grant the peer gave us. A token-authorized `PUBLISH_NAMESPACE` needs a grant covering everything beneath the namespace, and the tracks we subscribe under it rely on that announce instead of our limit, ending with it. An update on a route-token request moves it to the token it carries; the old token ends with its last naming request. A token-less `PUBLISH_NAMESPACE` our limit does not cover is refused `UNAUTHORIZED`, and one the limit stops covering ends; the publisher re-announces once it widens. A route token's expiry or revocation ends every request naming it. The relay reports the lease end to its auth server, and a later request naming the token verifies it again. A refused route-token renewal ends the request it renewed. Rust and JavaScript dialers carry their connection credential on each `SUBSCRIBE`, `FETCH`, `TRACK_STATUS`, and `SUBSCRIBE_NAMESPACE`, unless a per-dial signer (`Dials`) made it, and when it changes renew each live subscription and `SUBSCRIBE_NAMESPACE` that carried it with `REQUEST_UPDATE`; an unfinished `FETCH` keeps the token it went out with. Rust and JavaScript send the token a route names (`Route::auth`) on its `PUBLISH_NAMESPACE`, and swapping it renews the request with `REQUEST_UPDATE`; the inline `NAMESPACE` that answers a solicited `SUBSCRIBE_NAMESPACE` carries no token. A token added to a reconnecting connection's auth handle rides every session it makes, so the announcement keeps it across a reconnect; one added to a single session's handle ends with that session. Rust honors a token on any supported request; discovery reveals only paths it grants, and a joining `FETCH` keeps following its subscription. A request repeating a token is refused with `MALFORMED_AUTH_TOKEN`. Additional session tokens in band need [moq-lite-07](/concept/moq-lite#authorization); moq-transport has no AUTH exchange.
- **Pause delivery.** `FORWARD=0` on a `SUBSCRIBE` or its update drops the subscription, closing its data streams and holding nothing upstream, while the request and its slot stay. `FORWARD=1` subscribes again as a new `SUBSCRIBE` with the same filter would, so nothing carries across the pause: its `REQUEST_OK` names the live edge it joined at. A paused update may change only priority.
- **Refused, not fatal.** A legal request this stack does not serve is rejected on its own and the session stays up: `SUBSCRIBE_TRACKS`, the ranges above that Rust does not serve, and joining requests reaching before the joined group get `NOT_SUPPORTED`. Range Filters get `INVALID_FILTER` from draft 20 because the advertised filter limit is zero. From draft 20, namespaces whose first tuple field is exactly `.` or `.session` get `DOES_NOT_EXIST` before application lookup; other dot prefixes still reach the application. Subscription updates accept priority and delivery timeouts. Rust also carries range changes, keeps bounded subscriptions updatable, renews request tokens, and judges `NEW_GROUP_REQUEST` as a join (see dynamic groups below). From draft 20, Rust serves a fill spanning several groups oldest first, while a newest-first one or one counting groups back from Largest Object fails on its separate fetch stream with its subscription still open; a largest-group fill hands its head to the live subgroup tail. Other supported-but-unimplemented preferences end that subscription; a `TRACK_PROPERTY_FILTER` there closes the session with `PROTOCOL_VIOLATION`, since it belongs only to `SUBSCRIBE_TRACKS`. A namespace update may change its prefix; suffixes after the acknowledgement are relative to that new prefix.
- **Objects and datagrams.** Only subgroup 0 is accepted: a stream for any other subgroup, whether its header gives the ID or takes it from the first Object ID, is stopped and the session stays up. Rust relays preserve Object IDs, gaps, object properties, FIRST\_OBJECT, and END\_OF\_GROUP status objects between moq-transport peers for subgroup 0, including across a moq-lite-07 hop between two relays using an internal wire bridge. Plain Rust readers and other moq-lite peers see consecutive frames. moq-transport maps a [datagram track](/concept/moq-lite#datagrams) to `SUBSCRIBE` and `OBJECT_DATAGRAM`, with its timestamp (in the track's units) as the group ID (a datagram relayed from a moq-lite-05/06 or moq-transport hop keeps the key it arrived under) and object ID 0, and only a name with no stream track of its own: a name with both kinds carries its stream track alone, since the two share one key space there. One upstream subscription serves both kinds of a name. Stream consumers receive only stream objects, and datagram consumers receive only object 0 datagrams, including through relays. An undefined Object Status or malformed datagram framing closes the session. Unreadable object properties drop only that datagram. Our own groups end with an END\_OF\_GROUP status object only when the group finished whole, and never claim their end in the subgroup header. JavaScript has one group end, `finish()`, which counts as whole, so a JavaScript forwarder also claims the end of a group a third party ended with a plain FIN; Rust keeps that group unclaimed. Their object 0 carries a Prior Group ID Gap naming the keys the publisher skipped just below (`append_group`, `group::Producer::skip`, or a `Requests` handle's `skip_groups`), a best-effort hint that a peer may ignore; a fetch or datagram carries none. A received Prior Group ID Gap on a subgroup stream skips those keys on the track, and stays among the object's properties. Property 0x06 stays opaque; it is dropped between draft 18 and later drafts, or refused when immutable, because draft 20 assigns it to SUBGROUP\_DELIVERY\_TIMEOUT. A status object carrying properties is refused. A `FETCH` has no status objects, so its response ends at the last frame. A group cannot resume across route changes by frame ordinal once Object IDs skip ahead of the ordinals on either route; recovery refuses it instead of splicing different objects.
- **Dynamic groups.** A track advertises `DYNAMIC_GROUPS` when its publisher sets a refresh ratio, and a track received with `DYNAMIC_GROUPS` gets a ratio of 0. A `NEW_GROUP_REQUEST` counts as one more subscriber joining, which a `SUBSCRIBE` already is: it asks for a new group only when the newest group's bytes after its first frame exceed the ratio times the first frame. Joins coalesce until the asked-for group arrives. A Rust relay sends `NEW_GROUP_REQUEST` upstream, on the `SUBSCRIBE` or in a `REQUEST_UPDATE`, once a join wants a group past the newest it holds; a relay holding nothing yet asks for none. On a track without a ratio, an update carrying one ends the subscription with `UPDATE_FAILED`. A moq-lite-07 hop carries the same demand natively: the ratio in `TRACK_INFO` and the asked-for group in `SUBSCRIBE_UPDATE`. Earlier moq-lite versions carry neither, so a track received over one never refreshes.
- **Priority.** Higher is served first. This stack's priorities run from -128 to 127 with 0 unset, and go out on the IETF wire, which ranks lower first, as `127 - priority`: an unset priority is IETF 127. An omitted subscriber or publisher priority reads as the drafts' default of IETF 128, one step below unset, so a relay forwards it unchanged. A relay's upstream subscription carries the highest priority its subscribers ask for and updates it as they come and go; its group order stays as the `SUBSCRIBE` asked, since no draft lets an update change it.
- **Size.** An object extension block larger than 64 KiB ends that subgroup stream. The session stays up. This cap is ours, not the draft's.
- **Draft 23 is opt-in and partial.** Rust and JavaScript offer or accept it only where it is named (`--connect-version moq-transport-23` and `--listen-version moq-transport-23` in Rust, `versions: ["moq-transport-23"]` in `@moq/net`); nothing negotiates it by default. A draft-23 session carries namespace discovery, live `PUBLISH_NAMESPACE` and `SUBSCRIBE`, and range `FETCH` in that draft's encodings. It still closes with `PROTOCOL_VIOLATION` where draft 23 names a narrower code, does not follow `REDIRECT`, reads a Gone range without storing it, and keeps control messages within 65535 bytes whatever larger size a peer offers.

Several project drafts extend the IETF wire without breaking it, since `SETUP`
ignores unknown parameters: [cluster](/draft/moq-cluster) routing hop lists,
[solicit](/draft/moq-solicit) to make announcements opt-in,
[hidden](/draft/moq-hidden) to keep `.`-named namespaces out of discovery, and
[namespace-count](/draft/moq-namespace-count) to count the `NAMESPACE` messages
before a `SUBSCRIBE_NAMESPACE` is synced.
Both libraries always offer solicit.
moq-transport carries no [publisher identity](/concept/moq-lite#publisher-identities),
so the receiving session mints one per announcement.

Bandwidth estimation is moq-lite only: moq-transport has no PROBE. On
[moq-lite-07](/draft/moq-lite#probe), Rust sessions request PROBE
only while an owned `recv_bandwidth()` consumer or a `viewers()` viewer is held.
The consumer reads the estimate, and a viewer reads its share of it; session
statistics do not request PROBE. The viewers' ceilings, summed, are the PROBE target, sent only
to a peer advertising `Increase`, which a native session over kuic with BBR3
does and a browser session does not yet.

Between two `moq-relay` instances on moq-lite-07, an internal relay-to-relay
bridge carries this moq-transport object state across the hop; peers that do not
speak it do not carry this state. It costs a moq-lite track nothing: only a track a moq-transport
publisher made carries the state, so the groups of any other cross the hop byte for
byte.
[moq-e2ee](/draft/moq-e2ee), published and experimental, is not a transport extension. It encrypts
application payloads, so relays still forward named tracks they cannot read.
See [Encryption](/concept/hang#encryption).

### Deliberate deviations

These answers deliberately differ from the draft or exercise its implementation
choices. They follow the product model.

- **One publisher per path.** A broadcast path names one piece of content, so a
  `SUBSCRIBE` goes to one route, not to every publisher whose namespace matches.
  [Draft 16 §8.5](https://www.ietf.org/archive/id/draft-ietf-moq-transport-16.html#section-8.5)
  requires the relay to send that `SUBSCRIBE` to all matching publishers. See
  [choosing a route](/concept/identity#choosing-a-route) for how that one
  route is chosen. moq-transport carries no stream identity, so a relay mints
  one for each namespace it receives.

- **Plain readers leave object and track properties out.**
  [Draft 18 §2.5](https://www.ietf.org/archive/id/draft-ietf-moq-transport-18.html#section-2.5)
  says a relay that does not understand a property still forwards and caches
  it. Rust moq-transport relay paths do so, for object properties and for the
  track properties in `SUBSCRIBE_OK`, `FETCH_OK`, and `TRACK_STATUS_OK`; the public API, plain moq-lite, and
  JavaScript [leave other per-object metadata out](/concept/moq-lite#what-moq-lite-leaves-out).
  Immutable property blocks retain their bytes. Forwarding is refused when the
  negotiated drafts use incompatible key or integer encodings. Property 0x06 crosses
  between draft 18 and later drafts as it does on an object. A track carrying a
  Mandatory Track Property (0x4000-0x7FFF) is refused with `UNSUPPORTED_EXTENSION`
  instead.

- **`SUBSCRIBE_OK` before an old source answers.** moq-lite 01 through 04 have
  no track stream, so the relay cannot learn from that source whether the track
  exists before answering. A moq-transport subscriber gets `SUBSCRIBE_OK`
  before the source answers, and a missing track ends as `PUBLISH_DONE`, not
  `REQUEST_ERROR`.
  [Draft 16 §8.4](https://www.ietf.org/archive/id/draft-ietf-moq-transport-16.html#section-8.4)
  requires an established upstream subscription before `SUBSCRIBE_OK`. From
  moq-lite 05 the track stream answers first, and a missing track is refused
  before `SUBSCRIBE_OK`.

- **An unknown token alias closes the session.** No alias is ever registered,
  so a `DELETE` or `USE_ALIAS` token on a request names one that does not exist.
  [Draft 22 §8.9](https://www.ietf.org/archive/id/draft-ietf-moq-transport-22.html#section-8.9)
  rejects the message, but `UNKNOWN_AUTH_TOKEN_ALIAS` exists only as a session
  termination code, so we close the session with it when we decode one.

- **Deduplicated subscriptions and discovery.** Shared subscriptions and overlapping
  namespace prefixes are coalesced internally, so we never send `PREFIX_OVERLAP`. Only
  a redundant draft-18 `PUBLISH` answering our own `SUBSCRIBE_TRACKS` gets
  `DUPLICATE_SUBSCRIPTION`.

- **No subscriber max age.** moq-transport carries no live join's `max`, so a
  publisher serving a moq-transport subscriber preserves its retained backlog, and
  a relay asks upstream for none on its behalf. `OBJECT_DELIVERY_TIMEOUT` and
  `SUBGROUP_DELIVERY_TIMEOUT` are accepted and ignored: their per-object and
  post-FIN deadlines would also cut the newest group, so neither is a max-age budget.

- **A relay judges `NEW_GROUP_REQUEST` instead of forwarding it.**
  [Draft 22 §9.20.19](https://www.ietf.org/archive/id/draft-ietf-moq-transport-22.html#section-9.20.19)
  says a relay forwards it toward the publisher. Here every hop treats it as a
  join under the track's refresh ratio, against its own cache, and asks upstream
  only when the ratio calls for a new group. Every hop caches the same groups, so
  each reaches the same answer, and a request against a group still small enough
  to join is dropped rather than refreshed for every subscriber.

- **Rendezvous waits are capped at zero.** A `SUBSCRIBE` with a positive
  `RENDEZVOUS_TIMEOUT` gets `TIMEOUT` immediately if no publisher exists;
  absent or zero still gets `DOES_NOT_EXIST`.
  [Draft 22 §9.20.7](https://www.ietf.org/archive/id/draft-ietf-moq-transport-22.html#section-9.20.7)
  permits the publisher to cap the wait.

## MSF

The MoQ Streaming Format is a catalog, playing the role HLS playlists and SDP
do elsewhere. It overlaps with the [hang catalog](/concept/hang) and the two
will likely converge. The tools track draft-01 and hide the version on the
wire, so draft-00 catalogs still decode and init data always arrives inline.
Omit `namespace` for tracks on the catalog's own broadcast, especially when
a relay adds a prefix. Readers also recognize an exact match or a namespace
ending in the full nonempty catalog path on segment boundaries. They resolve
other namespaces from their connection root. For example, `composition` on
a catalog at `composition/composition` names the parent. Gateways still omit
such renditions when publishing MSF because older readers play them as local tracks.
The Rust readers (`moq-mux`, and so the CLI, HLS export, and native bindings)
take draft-02's `maxGroupDuration` as the broadcast's
[join interval](/concept/hang#catalog) when every audio and video track they
list (those in a packaging they support) declares a positive one, which [HLS export](/bin/hls) needs; publishers don't write it yet.
They list a caption or subtitle track in a packaging hang cannot carry, such as
`eventtimeline`, with an unknown container that players skip, rather than
refusing or dropping it. `@moq/watch` derives no join interval and skips such
tracks.

## LOC

The Low Overhead Container carries a timestamp and a few properties per frame
with none of CMAF's per-frame `moof` cost. It is close to hang's `legacy`
container and is selectable per track (`container=loc` in the
[GStreamer plugin](/bin/gstreamer)).

## Interop testing

`moq-cli` speaks every listed draft, picks the newest of drafts 18 to 22 the
relay also supports, and prints it in the logs. Draft 23 has to be named:
`--connect-version moq-transport-23`. Publish a test pattern and play it back:

```bash
ffmpeg -re -f lavfi -i testsrc=size=1280x720:rate=30 -f lavfi -i sine=frequency=440 \
    -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -c:a aac \
    -f mpegts -pes_payload_size 0 -muxdelay 0 - \
| moq --connect https://relay.example.com --broadcast test.hang import ts

moq --connect https://relay.example.com --broadcast test.hang export ts | ffplay -
```

Add `--connect-tls-insecure` for a self-signed relay on your own test
network (it accepts any certificate, so never point it at a remote relay) and
`RUST_LOG=info,moq_net=debug` to see the negotiated version. The limits above
are the ones that surprise another implementation.
