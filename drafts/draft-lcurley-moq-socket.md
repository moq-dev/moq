---
title: "Client/Server Sockets over MoQ"
abbrev: "moq-socket"
category: info

docname: draft-lcurley-moq-socket-latest
submissiontype: IETF  # also: "independent", "editorial", "IAB", or "IRTF"
number:
date:
v: 3
area: wit
workgroup: moq

author:
 -
    fullname: Luke Curley
    email: kixelated@gmail.com

normative:
  moqt: I-D.ietf-moq-transport
  moql: I-D.lcurley-moq-lite

informative:
  RFC9000:
  RFC9293:
  moqhidden:
    title: "MoQ Hidden Extension"
    target: https://datatracker.ietf.org/doc/draft-lcurley-moq-hidden/
    author:
      -
        ins: L. Curley
        name: Luke Curley
    date: false

--- abstract

This document describes how to build point-to-point client/server sockets over MoQ Transport {{moqt}} and moq-lite {{moql}} without any wire extensions.
Endpoints advertise hidden role namespaces (`.server` and `.client`) and establish bidirectional sessions as pairs of unlisted tracks through a mutual subscription handshake.
Because every session uses ordinary tracks, it traverses unmodified relays and CDNs, reuses namespace-prefix authorization, and supports arbitrary framing per direction.
This document specifies the rendezvous and replay-protection convention, then a reliable byte stream (TCP) mapping and the flow-control and relay-caching considerations it raises.

--- note_Note_to_Readers

This document is maintained at [github.com/moq-dev/moq](https://github.com/moq-dev/moq).
Submit an [issue](https://github.com/moq-dev/moq/issues) or [PR](https://github.com/moq-dev/moq/pulls) if this spec sucks and you want to fix anything.

--- middle

# Conventions and Definitions
{::boilerplate bcp14-tagged}

This document applies to both MoQ Transport {{moqt}} and moq-lite {{moql}}.
The moq-lite messages and fields it names are those of `moq-lite-07`.
It uses the following common terms:

Namespace:
: A Track Namespace in {{moqt}} or a Broadcast Path in {{moql}}.

Advertise:
: Announcing a namespace so relays can route subscriptions to it (`PUBLISH_NAMESPACE` or `NAMESPACE` in {{moqt}}; `ANNOUNCE_START` in {{moql}}).

Group ID:
: A Group's sequence number in {{moqt}} and moq-lite-06, or its start in moq-lite versions that address Groups by start, where socket tracks are scale-less (`Timescale = 0`) so starts are bare numbers.

Endpoint:
: A participant that accepts connections (a **server**), initiates connections (a **client**), or both, identified by an **Endpoint ID**.

Session:
: One point-to-point connection between a **dialer** and an **acceptor**, carried as two independent tracks, one published by each side.

Unlisted track:
: A track served on demand when requested by name, without advertising it in track listings or catalogs.


# Introduction

MoQ is built for 1-to-N, pull-based delivery: a publisher advertises a namespace and subscribers pull tracks through relays that cache and fan out groups.
Many applications on the same network also need 1-to-1 client/server flows, such as RPCs, remote control, device access, or TCP tunnels.

Adding a dedicated bidirectional primitive to MoQ requires every hop to implement new wire messages, routing, flow-control, and authorization rules, and locks traffic into one delivery model (either ordered bytes or a bespoke frame format).
Instead, client/server flows can run directly over existing MoQ tracks:

- No protocol extensions are required; sessions traverse unmodified relays and CDNs.
- Ordinary namespace-prefix grants control which endpoints may listen and which may dial.
- Each half of a session is a full MoQ track, so a protocol chooses its own framing, prioritization, and expiration per direction.

The trade-off is one extra round trip during session setup (for mutual verification) and a namespace advertisement per active client.
The rest of this document specifies the namespace layout, handshake, replay defenses, a TCP mapping, and the flow-control behavior required for bulk streams through caching relays.


# Namespaces and Roles {#namespaces}

## Endpoint IDs

Every endpoint has an Endpoint ID consisting of a single non-empty path segment containing neither `/` nor `\`.
A server typically uses a well-known name; a client uses an identity-derived or randomly generated ID.

## Layouts

Each endpoint uses up to two namespaces, one per role, placed under the reserved segments `.server` and `.client`:

Role layout:
: A **server namespace** `<prefix>/.server/<id>` and a **client namespace** `<prefix>/.client/<id>`, where `<prefix>` is a service-defined namespace prefix (possibly empty).
  Putting the role before `<id>` lets simple prefix grants separately authorize listeners and dialers.

Owned layout:
: A server namespace `<prefix>/<id>/<service>/.server` and a client namespace `<prefix>/<id>/<service>/.client`, used when each endpoint already holds a grant covering everything beneath `<prefix>/<id>`.

An acceptor advertises its server namespace followed by one more segment, its **incarnation**: 64 bits of cryptographically random entropy (16 lowercase hexadecimal characters), chosen afresh whenever the acceptor starts without the replay state of its previous incarnation ([Replay Protection](#replay)), such as at every process start.

All endpoints participating in a service MUST agree on the layout.
The examples below use the role layout; the owned layout is identical except for the namespace paths.

## Hidden Namespaces and Discovery

The leading `.` in `.server` and `.client` hides these namespaces from discovery of `<prefix>`: in {{moqt}} with the Hidden extension {{moqhidden}}, and in moq-lite versions that have hidden paths.
Applications listing broadcasts under `<prefix>` therefore do not see socket endpoints, while relays route explicit subscriptions to them normally.
Without those extensions the role namespaces are listed like any other.
Hiding is a discovery convenience, not access control ([Security Considerations](#security)).

An endpoint waiting for a peer's namespace MUST request discovery of a prefix that contains the role segment, such as the peer's server or client namespace itself, or opt in to hidden namespaces; a request for `<prefix>` alone never reports them.

An endpoint SHOULD advertise each role namespace lazily:

- Advertise its client namespace on its first dial, not at startup.
- Advertise its server namespace and incarnation when it starts accepting dials.

A pure client therefore never advertises a server namespace, and a pure server never advertises a client namespace.


# Session Handshake {#handshake}

## Track Naming

Both halves of a session use the exact same unlisted track name, once in the dialer's client namespace and once under the acceptor's incarnation:

~~~
<protocol>/<dialer>/<acceptor>/<incarnation>/<session>
~~~

`<protocol>`:
: A single path segment naming the framing carried on both tracks.
  This document defines `stream` ([TCP](#tcp)).

`<dialer>` and `<acceptor>`:
: The Endpoint IDs of the initiating client and the listening server.

`<incarnation>`:
: The acceptor incarnation the dial targets.

`<session>`:
: `<timestamp>-<random>`, where `<timestamp>` is the dialer's wall-clock time in whole seconds since the Unix epoch (lowercase hexadecimal) and `<random>` is 128 bits of cryptographically random entropy (32 lowercase hexadecimal characters).

Every segment MUST be non-empty and contain neither `/` nor `\`.
Session tracks MUST NOT be advertised in catalogs or track listings.

## Establishing a Session

~~~
Dialer A (.client/A)                            Acceptor B (.server/B/I)
  |                                               |
  |  (serve T on .client/A)                       |
  |--- SUBSCRIBE .server/B/I, track T ----------->|
  |                                               | (validate T, admit
  |                                               |  it once)
  |<-- SUBSCRIBE .client/A, track T --------------|
  |  (confirm A dialed T to B)                    |
  |--- SUBSCRIBE_OK / SUBSCRIBE_START ----------->|
  |                                               | (serve T)
  |<-- SUBSCRIBE_OK / SUBSCRIBE_START ------------|
  |                                               |
  |<========== independent MoQ tracks ==========>|
~~~

1. **Dial:** Dialer `A` waits until `B` advertises an incarnation `I` under its server namespace (the most recently advertised, if several), mints `<session>`, starts serving `T = <protocol>/<A>/<B>/<I>/<session>` in its client namespace, and sends `SUBSCRIBE` for `T` (with `Start = None` in {{moql}} or earliest object in {{moqt}}) to `<prefix>/.server/<B>/<I>`.
2. **Validate:** Acceptor `B` receives the incoming `SUBSCRIBE` on its current incarnation and checks:
   - The track name parses into five valid segments with `<acceptor> == B`, `<incarnation>` naming `B`'s current incarnation, and `<dialer> != B`. Otherwise `B` rejects with `NOT_FOUND` (`DOES_NOT_EXIST` in {{moqt}}).
   - `<protocol>` is recognized and matches what the listener expects. Otherwise `B` rejects with `NOT_SUPPORTED` or a protocol-mismatch application error code.
   - `T` passes admission ([Replay Protection](#replay)). Otherwise `B` rejects with a non-retryable application error code.
3. **Callback:** To accept, `B` sends `SUBSCRIBE` (with `Start = None` / earliest object) to `A`'s client namespace for the same track name `T`.
   Because `A`'s advertisement can race with its dial across relays, `B` SHOULD wait for `A`'s client namespace to become advertised for as long as `A`'s `SUBSCRIBE` remains open.
4. **Confirm:** `A` answers a subscription to `T` only while its dial of `T` is active, and rejects any other request with `NOT_FOUND` (`DOES_NOT_EXIST` in {{moqt}}).
   Once the callback is answered, `B` knows the holder of publish authority for `A`'s client namespace actually dialed `B` with `<session>`, and `B` starts serving its half `T`, which answers `A`'s `SUBSCRIBE`.
5. **Open:** Each endpoint writes to its own track as soon as it serves it, and reads from the peer's track once its subscription is answered.

Subscribing with `Start = None` (or earliest object in {{moqt}}) lets each side answer an empty Track immediately (`SUBSCRIBE_START(Empty)` in {{moql}}, `SUBSCRIBE_OK` in {{moqt}}) without writing a placeholder Group before application data arrives.
An empty answer establishes the subscription without determining the initial Group ID or signaling EOF.

## Cancellation and Retries

If the dialer cancels its `SUBSCRIBE` before acceptance, the acceptor abandons the pending dial and cancels its callback `SUBSCRIBE`.
If the dialer observes the acceptor cancel its callback before the acceptor answers the dialer's `SUBSCRIBE`, the dialer abandons the dial, cancels its outstanding `SUBSCRIBE`, and stops serving `T`.
If the dial fails as unroutable before `B` requests `A`'s half, `A` MAY retry with a freshly minted `<session>` once `B` advertises an incarnation.

Once a session is rejected or either half is reset, endpoints MUST signal it with an application error code that relays do not retry; a clean half-close ([TCP](#tcp)) is not a reset.
Retrying an ended half causes a relay to re-send `SUBSCRIBE` to the acceptor, which is indistinguishable from a new dial without replay protection.


# Replay Protection {#replay}

Relays may retry a subscription when an intermediate hop drops.
If an acceptor has already closed its half while the dialer's half is still open, a relay retrying `SUBSCRIBE` to the acceptor would cause it to accept the same session a second time and replay the dialer's buffered bytes into a new connection.

An acceptor MUST accept each session at most once, using bounded memory:

1. **Freshness window:** Choose a clock-skew budget `DIAL_AGE` (for example 60 to 120 seconds, covering clock skew between endpoints plus queueing delay).
   Reject any dial where `|now - timestamp| > DIAL_AGE`.
2. **Admission:** Before the callback, atomically check freshness, the floor, and capacity, and insert `T` with its `<timestamp>` into the accepted set unless already present.
   Reject a dial whose `T` is already present, including one still awaiting its callback, so concurrent copies of a dial cannot both pass.
   An entry stays even if its callback fails; the dialer retries with a fresh `<session>`.
3. **Bounded eviction and monotonic floor:** Evict entries whose `<timestamp>` is older than `now - DIAL_AGE`.
   Maintain a monotonic `floor` equal to the largest evicted `<timestamp>`, and reject any dial with `<timestamp> <= floor`.
   The floor ensures that stepping the acceptor's wall clock backward cannot make a forgotten session appear fresh again.
4. **Capacity:** An acceptor MUST cap the accepted set and reject new dials while it is full, rather than evicting an entry that is still within `DIAL_AGE`.
5. **Incarnation:** The accepted set and floor belong to one incarnation.
   An acceptor that starts without them advertises a new incarnation and never serves the old one again, so a dial retried toward a previous incarnation is unroutable, and one that reaches the new incarnation names the old one and is rejected, rather than accepted twice.

Every rejection uses a non-retryable application error code.
State is therefore bounded by the cap, never by the lifetime number of sessions or by the acceptor's clock.

Naming both `<dialer>` and `<acceptor>` in the track name independently prevents cross-acceptor replay: if `B` attempts to replay `A`'s dial to a third endpoint `C`, `C` rejects `<acceptor> != C`, and `A` never served a track naming `C`.


# TCP over MoQ (`stream`) {#tcp}

A reliable, ordered byte stream with TCP semantics {{RFC9293}} maps onto a session with `<protocol> = "stream"`.

## Track Configuration and Framing

- **Subscription:** Both sides subscribe reliably from the start of the track, and publish and subscribe without age-based expiration, so late Groups are waited for rather than skipped.
- **Groups:** Each half carries one long-lived Group for the life of the connection, or rolling Groups ([Traversing Uncooperative Relays](#uncooperative)).
  The initial Group ID SHOULD be chosen randomly (for example a uniform 32-bit integer), and each later Group takes the next consecutive Group ID.
  The initial Group is the lowest Group ID published, regardless of arrival order.
  Readers read Groups in ascending Group ID order whatever order they arrive in, each through its end marker before the next.
- **Initial Group in {{moql}} with `SUBSCRIBE_SKIP`:** As soon as the writer opens the initial Group, it sends `SUBSCRIBE_SKIP` for any lower IDs still in range.
  The reader waits for Range Start and any leading `SUBSCRIBE_SKIP` spans to account for all lower IDs before delivering bytes.
  A leading `SUBSCRIBE_DROP` or `SUBSCRIBE_OLD` resets the connection because it could hide a lost initial Group.
- **Frames:** Each non-empty write produces one Frame.
  Writes larger than a bounded maximum frame size `MAX_FRAME` (64 KiB is a practical default matching typical socket copy buffers) MUST be split into multiple frames to limit per-frame serialization latency and relay cache slot granularity.
  Readers SHOULD return bytes as chunks of a frame arrive rather than buffering an entire frame.

## Half-Close (FIN) and Reset (RST)

Group end marker:
: A writer ends every Group with an empty Frame, its end marker, and writes no other empty Frame.
  The marker survives every hop, whereas a Group stream's own end does not distinguish a whole Group from a relay's partial copy in every version.
  A Group that ends without its marker, and a Group ID at or after the initial Group skipped or dropped before the Track's end, are a connection reset.

Clean half-close (FIN):
: A writer ends its current Group with its end marker and finishes the Track cleanly.
  Before the first write, it simply finishes the empty Track without opening a Group (`SUBSCRIBE_END` with Group `0` in {{moql}}).
  The peer reports EOF only once the Track has ended cleanly and it has read every Group from the initial Group up to the Track's end through its end marker; the end of a Group alone is never EOF.
  The reverse half remains open.

Abrupt reset (RST):
: To reset the stream, an endpoint aborts its write Track with a non-retryable application error code (in {{moql}}, codes `0x40` and above, e.g., `0x40` for an unspecified reset, never wire `0x0` which is retryable `INTERNAL_ERROR`; in {{moqt}}, `REQUEST_ERROR` with `Retry Interval = 0` for rejections).
  Any error on either half resets the entire byte stream: the endpoint aborts its own write half and reports a connection reset to both readers and writers.
  Dropping a byte stream before cleanly shutting down its write half MUST emit a reset rather than finishing the track.


# Flow Control Considerations {#flow-control}

Byte streams highlight a core mismatch between live media relays and TCP: media relays cache groups to decouple fast publishers from slow or late viewers, whereas TCP needs lossless end-to-end backpressure with bounded per-hop memory.

## Hop-by-Hop QUIC Backpressure {#backpressure}

QUIC {{RFC9000}} stream flow control operates per hop, not end to end.
If a relay reads an upstream Group stream at full speed into a large memory buffer regardless of downstream progress, a slow receiver causes the relay to fill its cache and evict frames (`EVICTED`), breaking the byte stream.

End-to-end backpressure emerges without wire changes when every relay along the path **paces** upstream reads against its fastest active reader:

- Each hop stops reading from an upstream Group stream once buffered bytes ahead of its fastest reader reach one pacing window (bounded by the transport's stream receive window).
  To prevent paused Group streams from starving other streams of QUIC connection receive credit, the hop bounds the total connection credit held by paused streams (for example half of the connection receive window) and prioritizes the earliest unread Group so later Groups cannot starve the one the reader is waiting on.
- With rolling Groups, each hop also bounds unread bytes across the entire Track, including finished Groups, and reserves room for the earliest unread Group.
  A per-Group window alone lets a stalled reader accumulate a window for every new Group.
- For a 1-to-1 socket track there is only one reader, so "fastest reader" is that reader.
- Backpressure therefore propagates hop by hop back to the sender, which pauses writes until the peer drains its stream.

A byte stream is lossless only across hops that pace this way and retain every unread byte within their pacing window.

## Relay Cache Footprint

Media relays commonly retain up to a full media group in memory (for example 32 MiB to cover a high-bitrate 4K group of pictures) so a subscriber joining mid-group receives the keyframe.
A 1-to-1 byte stream never has mid-group joiners; keeping 32 MiB of already-delivered frames behind the sole reader multiplies memory usage across every hop.

To keep 1-to-1 flows lightweight without hurting media mid-group joins:

- Relays SHOULD shed frames already consumed by all active readers when mid-group caching is not required, keeping only a flow-control window (for example 1 to 4 MiB) rather than the full media group cap.
- Byte-stream tracks MUST NOT set a time-based cache expiration (such as `Publisher Max Age` in {{moql}} or `MAX_CACHE_DURATION` in {{moqt}}), which would expire idle or slow-reader Groups; where a transport supports a per-track byte retention bound, tracks SHOULD request the smallest bound compatible with their flow-control window.
- Local writers SHOULD use a modest pacing window ahead of their reader (for example 1 to 2 MiB) when configurable, rather than a large media cache window.

## Traversing Uncooperative Relays {#uncooperative}

A generic relay may enforce a hard per-group size cap, aborting a multi-gigabyte single group with `GROUP_TOO_LARGE`.
Rolling Groups meet such caps: instead of one Group for the entire connection, the writer ends the current Group with its end marker and opens the next consecutive Group ID after every N bytes (for example 1 MiB).
Relays that only evict whole Groups can then reclaim finished Groups once the reader has consumed them.

Rolling Groups do not make a relay retain unread data: one that reads ahead of its reader can still evict or expire an unread Group even when every Group fits the cap.
The reader then sees a missing or truncated Group and resets the connection ([Half-Close](#tcp)), so byte streams still need relays that pace as described in [Hop-by-Hop QUIC Backpressure](#backpressure).

## Dead-Reader Detection

If the peer stops reading (drops its subscription) without closing its write half, flow control stops advancing.
Once the peer's subscription has been established, a writer MUST monitor subscriber demand on its write track and treat the loss of all subscribers as a connection reset rather than blocking indefinitely.


# Security Considerations {#security}

## Authorization

Hidden namespaces (`.server`, `.client`) provide no confidentiality or access control.
Relays MUST apply the same publish and subscribe authorization to hidden namespaces as to any other.
Separating `.server/` from `.client/` allows prefix grants to restrict which identities may serve a given Endpoint ID and which may dial it.

## Spoofing and Replay

The callback `SUBSCRIBE` to the dialer's client namespace verifies that an entity authorized to publish it actually initiated the dial.
An attacker who cannot publish under `<prefix>/.client/<A>` cannot complete a handshake claiming Endpoint ID `A`.

Embedding both `<dialer>` and `<acceptor>` in the track name prevents a malicious acceptor `B` from replaying `A`'s dial to a third endpoint `C`.
The timestamped `<session>`, `DIAL_AGE` window, atomic admission, monotonic floor, and per-incarnation server namespace ([Replay Protection](#replay)) prevent an acceptor from accepting the same session twice across relay retries and restarts.

## Confidentiality and Untrusted Relays

The 128-bit random component of `<session>` prevents off-path peers from guessing active session track names.
Implementations SHOULD NOT log full session track names.

Relays forward plaintext MoQ payloads and, if they control namespace grants, can observe or impersonate endpoints.
When relays are not trusted for confidentiality or endpoint identity, applications MUST authenticate peers and encrypt payloads end to end inside the session (for example using TLS or Noise over a `stream` session).

## Resource Exhaustion

An attacker authorized to subscribe to an acceptor's server namespace can open many dials without completing them, each holding an accepted-set entry until it ages out.
Acceptors SHOULD bound the queue of pending unaccepted dials, remove dials whose subscriber cancels, and rate-limit handshakes per dialer.


# IANA Considerations

This document makes no IANA requests.


--- back

# Acknowledgments
{:numbered="false"}

This document was drafted with the assistance of Gemini, an AI assistant by Google, and Claude, an AI assistant by Anthropic.
