# 0.22 migration ledger: @moq/net, @moq/clock, retired @moq/pattern, and the wire

## js/net (@moq/net 0.4.8 -> 0.22)

Baseline checked against `origin/release:js/net` (0.4.8, `api/index.api.md` there) and HEAD `js/net/api/index.api.md`. Many `## Unreleased` entries describe API added and reshaped on `main` after 0.4.8 (publications, prepared answers, `requests()`, `Auth.*`, `Instance`, `Track.Anchor`, `Track.Delay`, `maxDelay`, sockets). Each is either rewritten against what 0.4.8 shipped or dropped below.

### Corrections to `## Unreleased`

- "Socket endpoints are available": drop. Sockets were added and removed on `main` before any release ([#9029](https://github.com/moq-dev/moq/pull/9029), [#8772](https://github.com/moq-dev/moq/pull/8772)).
- "WebSocket receive windows match Rust": [#9329](https://github.com/moq-dev/moq/pull/9329) raised the per-stream default again. Replace with:
  > The fallback now grants 4 MiB per connection and 4 MiB per stream, up from 1 MiB and 256 KiB. Set `websocket.receiveWindow` and `websocket.streamReceiveWindow` in connection options to tune these byte budgets or retain the old limits. Both accept positive safe integers, like `websocket.maxStreams`. `@moq/qmux`'s standalone defaults are unchanged.
- "moq-transport datagram tracks": datagrams have no sequence since [#9965](https://github.com/moq-dev/moq/pull/9965). Replace with:
  > Datagram tracks now work over moq-transport using SUBSCRIBE and OBJECT\_DATAGRAM. A datagram goes out with its timestamp's value as the Group ID and Object ID zero; one received from moq-transport arrives untimed, keyed by its Group ID. One upstream subscription serves both kinds of a name, including through relays. Stream and datagram consumers keep only their requested kind; nonzero Object IDs are dropped by datagram consumers. No application API changes are required beyond "Datagrams are their own track kind".
- "Datagrams use separate track types ([#7846](https://github.com/moq-dev/moq/pull/7846))": `append`/`insert` became `write` and the sequence is gone ([#9965](https://github.com/moq-dev/moq/pull/9965)); `createDatagrams` returns `undefined` on a held name ([#9150](https://github.com/moq-dev/moq/pull/9150)); lite-07 text is unpublished. Folds in "Datagrams outside the group range are skipped (#4982)". Replace with:
  > ### Datagrams are their own track kind ([#7846](https://github.com/moq-dev/moq/pull/7846), [#9965](https://github.com/moq-dev/moq/pull/9965))
  >
  > A stream track no longer carries datagrams. Create a datagram track with `broadcast.createDatagrams(name, info)`, which returns a `Datagram.Producer`, or `undefined` while a live datagram track holds the name, and read one with `broadcast.datagrams(name)`. Datagrams are keyed by timestamp and have no sequence: the same timestamp always carries the same payload, so give each new datagram a fresh one.
  >
  > | 0.4 | 0.22 |
  > | --- | --- |
  > | `track.appendDatagram(timestamp, payload)` (returned a sequence) | `datagrams.write({ timestamp, payload })` |
  > | `track.insertDatagram(sequence, timestamp, payload)` | `datagrams.write({ timestamp, payload })` |
  > | `subscriber.recvDatagram()`, `ordered.recvDatagram()` | `broadcast.datagrams(name).recv()` |
  > | `Track.Datagram { sequence, timestamp, payload }` | `Datagram.Datagram { timestamp, payload }` |
  >
  > ```ts
  > // Before
  > const track = broadcast.createTrack("telemetry");
  > track.appendDatagram(Time.Timestamp.fromMillis(Date.now()), payload);
  >
  > // After
  > const datagrams = broadcast.createDatagrams("telemetry", { timescale: Time.Timescale.MILLI });
  > datagrams?.write({ timestamp: Time.Timestamp.fromMillis(Date.now()), payload });
  > ```
  >
  > A stream track and a datagram track may share a name. Datagram consumers start live, have only a priority (`setPriority`), and have no range, order, fetch, or cache, so a range never filters them. `finish()` drains existing readers; `close()` without a finish fails them at once. Close consumers when done. A datagram consumer binds to the broadcast's serving source when opened and does not move to a replacement route.
  > moq-lite-05/06 keep their datagram format and carry both kinds of a name on one SUBSCRIBE, so create a datagram track before or with its same-name stream track there. moq-lite-01 to 04 refuse datagram requests. A datagram received over moq-lite-05/06 or moq-transport arrives untimed, keyed by its sequence.
- "Announcements are a listing ([#7678](https://github.com/moq-dev/moq/pull/7678))": 0.4.8 shipped `Announce.Update` with `"announced" | "updated" | "retracted"`, not `start`/`end`; `captures` went in [#9800](https://github.com/moq-dev/moq/pull/9800), and the default listing narrowed in [#7266](https://github.com/moq-dev/moq/pull/7266). Folds in "Announce streams yield `start`, `update`, `end`, and `restart` events". Replace with:
  > ### Announcements are a listing ([#7678](https://github.com/moq-dev/moq/pull/7678), [#9151](https://github.com/moq-dev/moq/pull/9151))
  >
  > `Announce.Consumer` yields `Announce.Event`, which is `{ kind: "present" | "absent" } & Announce.Announce` (`prefix`, `route: Origin.RouteInfo`). `Announce.Update`, `Announce.Kind`, and `Announce.isActive` are gone, and so is `captures`: derive what it held from `prefix`.
  > Map `"announced"` to `"present"` and `"retracted"` to `"absent"`, and drop `"updated"` branches: a route's cost changing is not reported, and another publisher instance taking a path over keeps it present. To move to each new instance's broadcast, hold `origin.follow(path)` and read its `active`.
  > `announced(prefix?, options?)` lists only paths at or under `prefix`; pass `{ covering: true }` to also list a claim above it, as routing does. `Announce.Consumer.close()` takes no error and releases only that handle. The new `synced` getter turns true once the initial listing has arrived.
  >
  > ```ts
  > // Before
  > for await (const update of origin.announced(Path.Pattern.subtree(prefix))) {
  > 	if (Announce.isActive(update.kind)) watch(update.prefix);
  > 	else unwatch(update.prefix);
  > }
  > // After
  > for await (const event of origin.announced(prefix)) {
  > 	if (event.kind === "present") watch(event.prefix);
  > 	else unwatch(event.prefix);
  > }
  > ```
- "One `Origin.Route` handle replaces publications, claims, and prepared answers": 0.4.8 never had `Origin.Publication`, `Origin.Prepared`, `Origin.Requests`, or `requests()`; it had `createBroadcast` plus `Broadcast.Producer.announce`, and `dynamic()`. `routePrefix` became `claim` ([#8292](https://github.com/moq-dev/moq/pull/8292)) and `instance` became `identity` ([#9720](https://github.com/moq-dev/moq/pull/9720), [#8296](https://github.com/moq-dev/moq/pull/8296)). Folds in "Request handlers are `requests()` (#6752)", "Publication handles own announcement control", and "A claim answers by publishing (#5678)". Replace with:
  > ### One `Origin.Route` handle owns what you publish ([#7806](https://github.com/moq-dev/moq/pull/7806), [#8292](https://github.com/moq-dev/moq/pull/8292))
  >
  > `Origin.Producer.createBroadcast`, `dynamic`, and `broadcasts`, `Broadcast.Producer.announce` and `unannounce`, `Origin.Dynamic`, `Origin.Hop`, `Origin.isAnonymous`, and the `Route.default`, `Route.normalize`, and `Cost.zero` helpers are gone.
  > `origin.route(path, options?)` creates an `Origin.Route` that owns a new broadcast (`route.broadcast`). A route is visible at once unless created with `{ hidden: true }`; `announce()` and `withdraw()` toggle it, `announced` says which, and `close()` retracts it and closes its broadcast, as closing the broadcast does. `setCost(cost)` re-prices it.
  > `origin.claim(prefix, options?)` replaces `dynamic(prefix, route)` and returns an `Origin.Claim`: iterate `claim.requested()` as before, and answer each `Origin.Request` with `request.serve(source)` (was `accept(source)`), `request.reject(err)`, or `request.route(options?)`, which publishes a new broadcast at the requested path. A job's route carries its own identity, and announcing it (a hidden one on `announce()`) releases the waiting requesters, which resolve the job; closing it first refuses them as `Unroutable`. A remote `request(path)` that resolved through the claim is reset once the job announces, so remote readers should `follow(path)`. `claim.setCost(cost)` replaces `Dynamic.update(route)`.
  > `Origin.RouteOptions` (`cost`, `hidden`, `auth`, `identity`) replaces the `{ cost, hops }` route argument; hops are no longer set or read. The `Origin.Route` interface an announcement carried is now the read-only `Origin.RouteInfo` (`available`, `cost`, `identity`).
  > Closing a handle from `origin.scope()` releases only that handle's broadcasts and routes; only the `new Origin.Producer()` handle closes the origin ([#6502](https://github.com/moq-dev/moq/pull/6502)).
  >
  > ```ts
  > // Before
  > const broadcast = origin.createBroadcast(path);
  > broadcast.createTrack("catalog.json");
  > broadcast.announce({ cost: 5n });
  > broadcast.unannounce();
  >
  > const dynamic = origin.dynamic(prefix);
  > for await (const request of dynamic.requested()) request.accept(held);
  >
  > // After
  > const route = origin.route(path, { hidden: true, cost: 5n });
  > route.broadcast.createTrack("catalog.json");
  > route.announce();
  > route.withdraw();
  >
  > const claim = origin.claim(prefix);
  > for await (const request of claim.requested()) request.serve(held);
  > ```
  >
  > Drop the separate `announce()` call when nothing needs filling first: `origin.route(path)` is already visible.
- "Opens wait their turn for stream credit ([#7894](https://github.com/moq-dev/moq/pull/7894))": drop. `NoStreamCredit`, `OpenOptions`, and `Writer.tryOpen` were never exported by 0.4.8; the waiting behavior is in "Track requests wait for their answer instead of timing out".
- "Relative group anchors are `bigint`": drop. `Track.Anchor` was added on `main` and removed in [#9265](https://github.com/moq-dev/moq/pull/9265) and [#9316](https://github.com/moq-dev/moq/pull/9316); the IETF codec types are internal.
- "Authored tracks default to a zero `maxAge` ([#7729](https://github.com/moq-dev/moq/pull/7729))": 0.4.8's default was `DEFAULT_MAX_AGE_MS` (5 s), not no limit; `Track.Request.accept` and `Track.infoDefaults` are gone ([#8929](https://github.com/moq-dev/moq/pull/8929), [#8296](https://github.com/moq-dev/moq/pull/8296)); `maxAge` is a `Clock.Duration` ([#8295](https://github.com/moq-dev/moq/pull/8295)). Folds in "`Track.Info.maxAge` is optional (#4242)". Replace with:
  > ### Authored tracks default to a zero `maxAge` ([#7729](https://github.com/moq-dev/moq/pull/7729), [#4242](https://github.com/moq-dev/moq/pull/4242))
  >
  > `Broadcast.Producer.createTrack` and `Track.Producer.accept` take a `Track.InfoInit`. An omitted `maxAge` is now zero instead of 5 seconds, and `Track.DEFAULT_MAX_AGE_MS` is gone: a superseded group is stale as soon as its successor arrives, so readers get only the live edge. The newest group never goes stale, so a track that writes one snapshot stays readable to a late joiner.
  > `maxAge` is a `Clock.Duration | null`: pass `null` for no publisher limit, or a window. A track whose readers reach back for superseded groups (a live range's `max`, a fetch, or a range from a time) sets it when it creates the track. A received `Track.Info` reports `maxAge: null` for none and serves onward unchanged.
  >
  > ```ts
  > // Before: 5 s by default
  > broadcast.createTrack("history");
  > // After
  > broadcast.createTrack("history", { timescale: Time.Timescale.MILLI, maxAge: Clock.Duration.secs(5) });
  > ```
- "IETF FETCH serves on-demand history ([#7794](https://github.com/moq-dev/moq/pull/7794))": `Track.Fill` is gone ([#9228](https://github.com/moq-dev/moq/pull/9228)), and 0.4.8 had no responders to keep. Replace with:
  > A single-group IETF FETCH asks `track.requests()` for groups the publisher's cache no longer holds, or never held, through the same `Track.FillGroups` responder (`await requests.requestedFill()`) as moq-lite. Multi-group IETF FETCH remains unsupported.
- "Group sequences are `bigint` ([#7681](https://github.com/moq-dev/moq/pull/7681))": groups are now addressed by their start, not a sequence ([#9027](https://github.com/moq-dev/moq/pull/9027), [#8638](https://github.com/moq-dev/moq/pull/8638)), and created from their first frame ([#9848](https://github.com/moq-dev/moq/pull/9848)); `Track.Datagram`, `insertDatagram`, and `appendDatagram` are gone, and `Track.Demand.wanted` is a boolean. Also folds the `writeGroup` line of "Names say one thing". Replace with:
  > ### Groups are keyed by their start and created from their first frame ([#9027](https://github.com/moq-dev/moq/pull/9027), [#9848](https://github.com/moq-dev/moq/pull/9848), [#7681](https://github.com/moq-dev/moq/pull/7681))
  >
  > A group's key is its start: the first frame's timestamp in the track's timescale, or a key of your choosing on an untimed track. Keys are `bigint` and sparse, so never count groups by subtracting keys. `Group.Producer`/`Consumer.sequence` and `Group.Info.sequence` are `start`; `Track.Position.group` (was `Track.Location.group`), the `group` of `Ordered.readFrame()`, and `Track.Consumer.fetchGroup(key)` are `bigint`.
  > A group is created with its first frame: `appendGroup()` followed by a write is `appendGroup(frame)`, and `writeGroup(new Group.Producer(n))` is `createGroup(frame)`. Both return the `Group.Producer` for the rest of the frames. `appendFrame(info)` and `createFrame(info)` stream a large first frame instead. On an untimed track every frame's timestamp is `Time.Timestamp.unscaled(key)` at its group's key.
  > `appendGroup` refuses a start at or before a group the track holds with `TimestampMismatch`, and records every key between it and the previous append as skipped. `createGroup` places a group at any key, replacing a group that holds it. Say which keys will never hold a group with `skipGroups(start, end)`, or that a held group is lost with `dropGroups(start, end)`.
  > The same broadcast, track, and group start always carry the same content: a publisher that restarts keeps its starts moving forward or publishes under a new identity or name.
  >
  > ```ts
  > // Before
  > const group = track.appendGroup();
  > group.writeFrame({ payload, timestamp });
  > group.close();
  > // After
  > const group = track.appendGroup({ payload, timestamp });
  > group.finish();
  > ```
  >
  > Write literals with an `n` and compare bigints with `===` against another bigint: `5n === 5` is `false`. `Math.min`/`Math.max` refuse a bigint and `JSON.stringify` throws on one. Frame indices stay `number`.
- "`Subscription.maxDelay` is `delay: Track.Delay` ([#7597](https://github.com/moq-dev/moq/pull/7597))": 0.4.8 had `maxAge`, `groups`, and `priority` on `Track.Subscription`, never `maxDelay` or `delay`; `Track.Delay`, `Track.Anchor`, and the subscription's `priority` and `order` are gone ([#9409](https://github.com/moq-dev/moq/pull/9409), [#9316](https://github.com/moq-dev/moq/pull/9316), [#9265](https://github.com/moq-dev/moq/pull/9265), [#9719](https://github.com/moq-dev/moq/pull/9719)). Folds in "`Subscription.groups` is `ranges` (#6949)", "`maxDelay: null` sets no subscriber limit (#7403)", and "Subscriber staleness is `maxDelay`". Replace with:
  > ### A subscription asks for `ranges` ([#6949](https://github.com/moq-dev/moq/pull/6949), [#9316](https://github.com/moq-dev/moq/pull/9316), [#9409](https://github.com/moq-dev/moq/pull/9409), [#9719](https://github.com/moq-dev/moq/pull/9719))
  >
  > `Track.Subscription` is `{ ranges?: Track.Range[] }`. Its `maxAge`, `groups`, and `priority` are gone, and passing `maxAge`, `maxDelay`, `delay`, `groups`, `priority`, or `order` throws a `TypeError`.
  > A `Track.Range` is `{ start?, end?, priority?, order? }`. `start` is a time (a `bigint` in the track's timescale, the group containing it), `{ live: { min, max } }` for a live join, or omitted for the oldest group the publisher holds. `end` is a time whose group is included, or omitted to follow the live edge. `priority` (`-128..=127`, default 0) and `order` (`"descending"` by default, or `"ascending"`) are per range.
  > A live join (`Track.Live`) starts `min` behind the live edge (`Clock.Duration.ZERO` for the latest group, `null` to reach back past every group), and a superseded group it reaches stays deliverable for `max`, by media time or wall clock: omitted is zero, `null` leaves only the publisher's `Track.Info.maxAge`. Only a live join goes stale; time and oldest starts are history, delivered in full.
  > `subscribe()` with no options, or `Track.Subscription.default()`, is one live join at the latest group with a zero `max`, the same as 0.4's default.
  >
  > | 0.4 | 0.22 |
  > | --- | --- |
  > | `{}` | `{}` or `Track.Subscription.default()` |
  > | `{ maxAge: Milli(d) }` | `{ ranges: [{ start: { live: { min: null, max: Clock.Duration.millis(d) } } }] }` |
  > | `{ groups: { start: { included: a } } }` | `{ ranges: [{ start: a }] }`, `a` now a group start |
  > | `{ groups: { end: { excluded: b } } }` | `{ ranges: [{ end: b - 1n }] }` |
  > | `{ priority: p }` (`0..=255`) | `{ ranges: [{ start: { live: { min: Clock.Duration.ZERO } }, priority: p - 128 }] }` |
  >
  > A reader reads only its own ranges, whatever another subscriber widens the request to. Change them with `update({ ranges })`, which replaces every range. moq-lite before 07 and moq-transport carry one priority and order per subscription, the most urgent range's, and send a live join as an omitted start under the widest `max`.
- "`Subscription.groups` is `ranges` ([#6949](https://github.com/moq-dev/moq/pull/6949))": drop, folded into "A subscription asks for `ranges`".
- "Ordered subscriptions wait for owed groups": `delay.max` is a live range's `max` ([#9409](https://github.com/moq-dev/moq/pull/9409)). Replace with:
  > An ordered reader on a subscribed track now waits at a missing group while the feed may still deliver it, up to its live range's `max` by media time or wall clock. Local tracks still skip gaps, and the default zero `max` waits for nothing.
  > With `max: null` there is no subscriber deadline. Use a finite budget for bounded waiting: a moq-transport SUBSCRIBE signals no gaps, so an unlimited wait can last until the track ends. The publisher's `Track.Info.maxAge` still bounds the budget.
- "`maxDelay: null` sets no subscriber limit ([#7403](https://github.com/moq-dev/moq/pull/7403))": drop, folded into "A subscription asks for `ranges`" (`max: null`).
- "Paths fit moq-transport's 4096-byte namespace ([#6927](https://github.com/moq-dev/moq/pull/6927))": `Path.MAX_BYTES` was removed again ([#8088](https://github.com/moq-dev/moq/pull/8088)), and 0.4.8's `Path.MAX_PARTS` went in [#8929](https://github.com/moq-dev/moq/pull/8929). Replace with:
  > A broadcast path holds at most 4096 bytes, moq-transport's namespace limit, and 32 segments, so every path fits every wire, and an origin refuses a longer one. `Path.MAX_PARTS` is gone; keep paths within both limits.
  > A moq-transport namespace whose escaped path would exceed 4096 bytes is refused when decoded, and a SUBSCRIBE, TRACK\_STATUS, or PUBLISH whose namespace and track name exceed 4096 bytes together fails that request instead of being sent.
- "`Path.from` refuses empty segments ([#6648](https://github.com/moq-dev/moq/pull/6648))": `Path.decode` and `Path.encode` are no longer exported ([#8929](https://github.com/moq-dev/moq/pull/8929)); the lone-`\` rule ([#7037](https://github.com/moq-dev/moq/pull/7037)) and escaped-slash rule ([#8962](https://github.com/moq-dev/moq/pull/8962)) are missing. Replace with:
  > ### One strict path spelling ([#6648](https://github.com/moq-dev/moq/pull/6648), [#7037](https://github.com/moq-dev/moq/pull/7037), [#8962](https://github.com/moq-dev/moq/pull/8962))
  >
  > `Path.from` throws on a component with a leading, trailing, or doubled `/` instead of collapsing it, and on a `\` that escapes neither `\` nor `/`. `Path.normalizeRelative` throws on an empty segment or a lone `\` instead of collapsing it; `Path.resolve` throws and `Path.tryResolve` returns `undefined` on a stranded escape. A path off the wire with such a segment closes the session.
  > `Path.encode` and `Path.decode` are gone: build paths with `Path.from`, which joins components, where an empty component is the root.
  > A `\/` in a path is part of its segment, not a separator. Split a path with `Path.parts`, read a segment's content with `Path.unescape`, and spell one with `Path.escape`. `Path.head(path, n)` is new.
  >
  > ```ts
  > // Before
  > Path.from(`${prefix}/cam`);
  > Path.from("room/");
  > // After
  > Path.from(prefix, "cam");
  > Path.from("room");
  > ```
- "moq-transport drafts 14 through 17, 19, and 21 are removed ([moq-dev/moq#6753](https://github.com/moq-dev/moq/pull/6753), [moq-dev/moq#6754](https://github.com/moq-dev/moq/pull/6754))": the operator text now lives in the wire section. Replace the body with:
  > Peers must speak moq-transport draft 18, 20, or 22, or moq-lite; see "moq-transport drafts 14 to 17, 19, and 21 are removed" in the wire notes. A `versions` list naming a removed draft (`"moq-transport-14"`) throws `TypeError: unsupported version`. Draft 23 is offered only when named (`"moq-transport-23"`). The moql SETUP (no ALPN, or `moql`) negotiates only moq-lite versions.
- "Request handlers are `requests()` ([#6752](https://github.com/moq-dev/moq/pull/6752))": drop. 0.4.8's `dynamic()` maps straight to `claim()` in "One `Origin.Route` handle owns what you publish".
- "Names say one thing ([#6751](https://github.com/moq-dev/moq/pull/6751))": `Auth.Auth` never shipped, and `writeGroup` is covered by the groups note. Replace with:
  > `Bandwidth.Reservation.grant` is `rate`, and a connection's `bandwidth` allocator is `allocator`, mirroring Rust's `Session::allocator()`. An unwatched reservation reports its would-be share rather than `undefined` ([#6781](https://github.com/moq-dev/moq/pull/6781)); `undefined` now means only that there is no estimate, so check the track's `demand().wanted` to hold while unwatched. `Bandwidth.Demand` is gone: `Allocator.reserve` takes the track's `Track.Demand` from `producer.demand()`.
- "One lifecycle vocabulary ([#6750](https://github.com/moq-dev/moq/pull/6750))": `Announce.Producer`, `Group.Demand`, `Broadcast.Demand`, and `Lister` were never exported by 0.4.8 and `Group.Demand`/`Broadcast.Demand` are gone; 0.4.8 had `final()`, not `end()`; `finish()` now returns a `Finished` handle ([#8276](https://github.com/moq-dev/moq/pull/8276)); a local session close now errors received tracks ([#7081](https://github.com/moq-dev/moq/pull/7081)). Replace with:
  > ### One lifecycle vocabulary ([#6750](https://github.com/moq-dev/moq/pull/6750), [#8276](https://github.com/moq-dev/moq/pull/8276))
  >
  > `Group.Producer.close(abort?)` and `Track.Producer.close(abort?)` split by meaning: call `finish()` for a clean end. On a group, `finish()` is terminal and returns a `Group.Finished`; `abort()` takes no error and gives the copy up for now (its readers end with `Cancel`), `skip()` declares it never produced, and either is a no-op after `finish()`. On a track, `finish()` declares the end and returns a `Track.Finished` that can still create a late group below it, so groups below the end stay writable; then call `close()` to release the producer, which aborts with a `Cancel` stream error if no end was declared. The returned handles may be ignored.
  > `Track.Producer.finishAt(end)` takes a `Track.Position` (`{ group, frame }`), the first position never produced, instead of a sequence number.
  > `Group.Consumer.close()` takes no error and releases only that handle.
  > The last `Broadcast.Consumer.close()` no longer closes a produced broadcast; only its producer's `close()` does. A broadcast created on an origin closes when a new route supersedes it at its path, or when the origin or scope that created it closes, even while a consumer handle holds it. Tracks already subscribed keep serving until they end.
  > `Track.Producer.closed` and `Track.Demand.closed` settle once the outcome is final: `null` when the declared end is reached with every group below it finished, even while the producer stays open, or the abort error.
  > After a local `close()` of a session, received tracks and their unfinished groups end with a `SessionCode.Cancel` session error, as on a remote close, instead of cleanly ([#7081](https://github.com/moq-dev/moq/pull/7081)).
  >
  > ```ts
  > // Before
  > group.close();
  > track.close();
  > // After
  > group.finish();
  > track.finish();
  > track.close();
  > ```
- "Publication handles own announcement control": drop. `Origin.Publication` was added and removed on `main`; see "One `Origin.Route` handle owns what you publish".
- "`Varint.sizeLeadingOnes` is gone": more of `Varint` left in [#8929](https://github.com/moq-dev/moq/pull/8929). Replace with:
  > ### `Varint` keeps only QUIC varints ([#8929](https://github.com/moq-dev/moq/pull/8929))
  >
  > `Varint` exports only `encode`, `decode`, and `decodeBigInt`. `Varint.size(v)` is `Varint.encode(v).length`. `MAX_U6`, `MAX_U14`, `MAX_U30`, and `MAX_U53` are gone: inline the constants (`MAX_U53` is `Number.MAX_SAFE_INTEGER`). `encodeTo`, `encodeLeadingOnes`, `encodeLeadingOnesTo`, `decodeLeadingOnes`, and `sizeLeadingOnes` were moq-transport wire internals and have no public replacement.
- "A listing says whether a removed track finished (#6399)": drop. `Broadcast.Consumer.tracks()` and `Broadcast.TracksEvent` are new since 0.4.8.
- "`Track.Producer.largest()` is a getter": drop. `Track.Producer.largest()` is new since 0.4.8; the reader-side change is in "Track readers follow `largest()` instead of reading `latest()`".
- "Priorities are signed (#6142)": the subscription's priority moved onto each range ([#9719](https://github.com/moq-dev/moq/pull/9719)), and the wire message classes are internal. Replace with:
  > `Track.Info.priority`, `Track.Range.priority`, and `FetchGroupOptions.priority` take `-128..=127`, higher first, and 0 is the unset midpoint; anything outside throws a `RangeError`.
  > The track's default was 127, the midpoint, and the subscription's was 0, the least urgent; both are 0 now.
  > To keep a value's moq-lite byte, subtract 128 from it: 255 becomes 127, 128 becomes 0, and 0 becomes -128.
- "A dropped or cut group ends its reader with an error (#6143)": [#9847](https://github.com/moq-dev/moq/pull/9847) made `Ordered.readFrame` read past a failed group. Replace with:
  > A group the publisher cut, or named dropped, after a `Track.Subscriber` saw it is now handed out by `recvGroup`, and its reads reject with the publisher's `StreamError`; before, it was skipped or ended cleanly. A group already held rejects the same way when the drop lands, even while its stream is still arriving. On lite-05 and lite-06 the code is always `StreamCode.Old`.
  > Treat a rejected group read as the loss of that group and keep reading the track. `Ordered.readFrame()` reads past a group that failed for any reason, a publisher's abort included, where it used to end the track with that error ([#9847](https://github.com/moq-dev/moq/pull/9847)); read with `Ordered.nextItem()` to see each loss as a `{ kind: "gap" }` item.
- "A claim answers by publishing (#5678)": drop. `Origin.Prepared` was added and removed on `main`; see "One `Origin.Route` handle owns what you publish".
- "`largest()` reports within a reader's `setGroups` bounds": `setGroups` and `withGroups` became `withRange` ([#6138](https://github.com/moq-dev/moq/pull/6138)), which is internal since [#10682](https://github.com/moq-dev/moq/pull/10682). Replace with:
  > ### `setGroups` and `withGroups` are removed ([#6138](https://github.com/moq-dev/moq/pull/6138), [#10682](https://github.com/moq-dev/moq/pull/10682))
  >
  > `Track.Subscriber` and `Track.Ordered` no longer narrow a reader in place. To skip groups below a floor, check `group.start` in the read loop, which keeps the subscription's live range and age budget; set `ranges` with `update({ ranges })` only to change what is requested, such as asking for history. `largest()` reports the track's largest only while it is within the reader's ranges: a read for one outside them waits until `update` moves the ranges over it.
- "Lite-07 accounts for groups with `SUBSCRIBE_DROP`": drop. `SubscribeEnd` is an internal codec type and no release published moq-lite-07.
- "Track demand reports the wanted group (#5930)": [#9054](https://github.com/moq-dev/moq/pull/9054) made `wanted` a boolean and `refresh` an object; [#7036](https://github.com/moq-dev/moq/pull/7036) made broadcast and group demand internal, so "Broadcast and group demand keep `used` and `unused()`" is false. Folds in "Demand is read through `demand()`". Replace with:
  > ### Track demand is read through `demand()` ([#5930](https://github.com/moq-dev/moq/pull/5930), [#9054](https://github.com/moq-dev/moq/pull/9054))
  >
  > `Track.Producer.used` and `unused()` are gone. `producer.demand()` returns a `Track.Demand`: `wanted` is a `Getter<boolean>`, true while anyone subscribes, `refresh` a `Getter<boolean>`, true while a reader asks for a new group, and `closed` settles with the track. Watch `demand().wanted` where you watched `used`, and wait for it to turn false where you awaited `unused()`.
  > `Track.Info.refresh` (`{ ratio, interval }`, set through `Track.InfoInit.refresh`) opts a track in to new groups on request: a live join asks for one when the newest group outgrows `ratio` times its first frame, and `subscriber.refresh()` asks on demand. A publisher appends a group while `demand().refresh` is true.
  >
  > ```ts
  > // Before
  > await producer.unused();
  > // After
  > const demand = producer.demand();
  > await new Promise<void>((resolve) => {
  > 	const stop = demand.wanted.subscribe((wanted) => {
  > 		if (!wanted) { stop(); resolve(); }
  > 	});
  > });
  > ```
- "An expired group fails with `Old` even when drained (#5944)": `maxDelay` is a live range's `max`. Replace with:
  > A reader parked at the end of an unfinished group whose live range's `max` gives up now rejects with a `StreamError` of code `StreamCode.Old`, even after reading every frame, where `readFrame()` used to resolve `undefined`. Handle it like any other skipped group.
- "Track readers follow `largest()` instead of reading `latest()` (#5725)": 0.4.8's `largest()` returned `Track.Location`, now `Track.Position`; `final()` and `tryRecvGroup()` also went. Replace with:
  > ### Track readers follow `largest()` instead of reading `latest()` and `final()` ([#5725](https://github.com/moq-dev/moq/pull/5725), [#6470](https://github.com/moq-dev/moq/pull/6470), [#8929](https://github.com/moq-dev/moq/pull/8929))
  >
  > `latest()` and `final()` on `Track.Subscriber` and `Track.Ordered` are gone, and `Subscriber.largest()` is no longer a synchronous snapshot. Await `largest()`, which resolves to a `Track.Position` (was `Track.Location`, same `group` and `frame` fields, `group` now a `bigint`): the current location at once, then each newer one, and `undefined` once the track ends. A new group raises it at frame 0 before any frame lands.
  > `finished()` resolves to the track's exclusive end as a `Track.Position` instead of a sequence number; await it where you read `final()`.
  > `Track.Subscriber.tryRecvGroup()` is gone: use `recvGroup()`, or `ordered().tryNextGroup()` for a non-blocking read in key order.
- "A timed track refuses a group that rewinds (#5803)": [#9028](https://github.com/moq-dev/moq/pull/9028) checks moq-transport groups too (their time is the Group ID), and since [#9954](https://github.com/moq-dev/moq/pull/9954) a moq-lite-05/06 copy arrives untimed. Replace with:
  > A local write whose first frame starts before a lower group's, or after a higher one's, throws `TimestampMismatch`, and so does a frame whose timestamp is below its group's previous frame. A group received over moq-lite-07 or moq-transport is checked the same way; a moq-transport group's time is its Group ID.
  > A track received over moq-lite-05/06 arrives untimed (`Track.Info.timescale` is `null`), timed tracks included, so its frames carry `Time.Timestamp.unscaled(key)` at their group's key and nothing about it is checked. See "A track received over moq-lite-05/06 arrives untimed" in the wire notes.
  > A publisher whose timeline restarts publishes a new broadcast instead.
- "`Auth.Auth` is `Auth.Handle`, and `Auth.Token` is `Auth.Auth` (#5695)": drop. The `Auth` namespace is new since 0.4.8.
- "Superseded groups age by wall clock too (#5548)": the example uses `maxDelay` and `Milli`, both gone. Replace with:
  > A superseded group is stale once its successor arrived a full live `max` ago, as well as by media time.
  > Untimed tracks are no longer exempt: with the default zero `max`, an untimed subscriber starts at the latest group and skips each superseded one.
  > Give it a budget to replay or tolerate reordering.
  >
  > ```ts
  > const sub = track.subscribe({ ranges: [{ start: { live: { min: null, max: Clock.Duration.secs(1) } } }] });
  > ```
- "Time units and timers come from `@moq/clock` (#5706)": `@moq/clock` has no `Nano`/`Micro`/`Milli`/`Second`; durations became `Clock.Duration` objects ([#8295](https://github.com/moq-dev/moq/pull/8295)). Replace with:
  > ### Durations are `Clock.Duration` ([#5706](https://github.com/moq-dev/moq/pull/5706), [#8295](https://github.com/moq-dev/moq/pull/8295))
  >
  > `Time.Nano`, `Time.Micro`, `Time.Milli`, and `Time.Second` are gone. Every duration `@moq/net` takes or reports (`Track.Info.maxAge`, a live range's `min` and `max`, `Connection.Backoff`, `WebSocketProps.delay`, `Handover.handover`, `Probe.rtt`, `Stats.rtt`) is a `Clock.Duration`, and every monotonic time a `Clock.Instant`, from `@moq/clock`, which `@moq/net` re-exports as `Clock`. Frame timestamps stay `Time.Timestamp`.
  >
  > | 0.4 | 0.22 |
  > | --- | --- |
  > | `Time.Milli(5)`, `x as Time.Milli` | `Clock.Duration.millis(5)` (also `micros`, `secs`, `nanos`) |
  > | `d` read as a number | `d.asMillis()` (or another unit) |
  > | `a < b`, `a === b` | `a.lt(b)`, `a.eq(b)` |
  > | `Time.Milli.zero` | `Clock.Duration.ZERO`, tested with `d.isZero()` |
  >
  > A duration never converts to a number implicitly and refuses `JSON.stringify` and `postMessage`: send a number in an explicit unit. Negative or non-finite values throw.
- "`follow(path)` replaces `request(path, { announced: true })`, and `broadcasts()` is gone ([#7173](https://github.com/moq-dev/moq/pull/7173), [#7476](https://github.com/moq-dev/moq/pull/7476))": the example matches `"start"`/`"restart"`, which no release had, and pins use `identity`. Replace with:
  > `RequestOptions.announced` is removed: replace `request(path, { announced: true })` with `follow(path)`, which returns an `Origin.Following`.
  > An unpinned `follow(path)` stays open across publisher instances: its `active` moves to each new instance's broadcast and clears between them, instead of ending with `Unroutable`. Read `active` reactively and close the follower when done, or use `request(path)` to stay on one instance. A follower needs discovery: a session without it never serves one.
  > `Origin.Requesting.unroutable` is gone ([#6470](https://github.com/moq-dev/moq/pull/6470)): follow `active` for what serves the path and `closed` for a refusal, or `await request.broadcast()`, which resolves with the broadcast or rejects with why none came ([#8953](https://github.com/moq-dev/moq/pull/8953)). The request still owns the broadcast, so close it when done.
  > `Origin.Producer` and `Origin.Consumer` drop `broadcasts(scope)`; iterate `announced(prefix)` instead.
  >
  > ```ts
  > for await (const event of origin.announced(prefix)) {
  > 	if (event.kind === "present") { ... }
  > }
  > ```
- "Announce streams yield `start`, `update`, `end`, and `restart` events": drop. No release yielded these kinds; folded into "Announcements are a listing".
- "Routes carry an instance and a per-instance epoch (#4942, [#7489](https://github.com/moq-dev/moq/pull/7489))": `Instance` became `Identity` ([#9720](https://github.com/moq-dev/moq/pull/9720)), and the publisher names it through `RouteOptions.identity` ([#8296](https://github.com/moq-dev/moq/pull/8296), [#7806](https://github.com/moq-dev/moq/pull/7806)). Replace with:
  > ### Routes carry an identity ([#4942](https://github.com/moq-dev/moq/pull/4942), [#7489](https://github.com/moq-dev/moq/pull/7489), [#9720](https://github.com/moq-dev/moq/pull/9720))
  >
  > Every route carries an `Identity`: non-empty text naming one continuous run of group starts at its path. Every route mints a random one and keeps it across `withdraw()` and `announce()`, so most publishers set nothing.
  > A publisher that continues its group starts across restarts names a stable one with `origin.route(path, { identity: { id: Identity.parse(text), epoch } })`, raising `epoch` on each run.
  > Read `RouteInfo.identity` and `Broadcast.Consumer.identity`, and print one with `Identity.text(identity)`; pin a request or follower to one with `request(path, { identity })` or `follow(path, { identity })`. Only moq-lite-07 carries an identity; moq-lite-06 and moq-transport mint one per announcement.
- "Publishing never invents a timestamp (#5070)": `readBool` also went ([#8296](https://github.com/moq-dev/moq/pull/8296)), and an untimed write now takes an unscaled key ([#8638](https://github.com/moq-dev/moq/pull/8638)). Replace with:
  > `Group.Producer` and `Track.Producer` drop `writeString`, `writeJson`, and `writeBool`, and `Group.Consumer` and `Track.Ordered` drop `readBool`.
  > Encode the payload yourself and write it as a frame with an explicit timestamp: a time on a timed track, `Time.Timestamp.unscaled(key)` on an untimed one. Read a boolean as `(await readFrame())?.payload[0] === 1`.
  >
  > ```ts
  > track.writeFrame({ payload: new TextEncoder().encode(JSON.stringify(value)), timestamp });
  > ```
- "A track is timed or untimed (#4968)": `timescale` is `null`, not omitted, when absent ([#8296](https://github.com/moq-dev/moq/pull/8296)); `infoDefaults()` and `Track.Datagram` are gone; frame timestamps are required again ([#8638](https://github.com/moq-dev/moq/pull/8638)). Replace with:
  > `Track.Info.timescale` is `Time.Timescale | null`, and a track created without one is untimed: 0.4 defaulted to milliseconds. Declare a timescale, such as `{ timescale: Time.Timescale.MILLI }`, on every track you stamp. `Track.infoDefaults()` is gone: pass the init to `createTrack` or `accept` and read the resolved `info()`. A received `Track.Info` uses `null` for an absent `timescale`, `maxAge`, or refresh field.
  > Every frame still carries a `Time.Timestamp`. On an untimed track it is `Time.Timestamp.unscaled(key)` at its group's key, whose `scale` is `undefined`; `as`, `asMillis`, and `asMicros` throw on it, and `key` reads it back. A write whose timedness does not match its track throws `Error.TimestampMismatch`.
- "Subscriber staleness is `maxDelay`": drop, folded into "A subscription asks for `ranges`".
- "`Track.Info.maxAge` is optional (#4242)": drop, folded into "Authored tracks default to a zero `maxAge`".
- "Demand is read through `demand()`": drop, folded into "Track demand is read through `demand()`" (`producer.unused()` is a wait on `demand().wanted`).
- "A replacement track owns its start sequence (#5068)": [#6428](https://github.com/moq-dev/moq/pull/6428) dropped the `duplicate sequence` throw, [#9223](https://github.com/moq-dev/moq/pull/9223) made `createGroup` replace a held start, and [#9150](https://github.com/moq-dev/moq/pull/9150) made `createTrack` return `undefined`. Replace with:
  > `Broadcast.Producer.insertTrack` is removed; create the track with `broadcast.createTrack(name, info)`, which returns `undefined` instead of throwing while a live track holds the name, and answers a queued request for it. A replacement track remembers nothing of an earlier producer of the name: keep its group starts moving forward.
- "Route cost is a `bigint` (#4661)": `Route` is now `RouteInfo`/`RouteOptions`, and `Cost.zero` is gone. Replace with:
  > `Origin.Cost` is one `bigint` instead of separate `warm` and `cold` numbers, read from `RouteInfo.cost` and set with `RouteOptions.cost` or `setCost`. Pass one value, such as `cost: 10n`, and `0n` for `Cost.zero`.
- "Datagrams outside the group range are skipped (#4982)": drop. Datagram consumers have no range since [#7846](https://github.com/moq-dev/moq/pull/7846); folded into "Datagrams are their own track kind".
- [#10682](https://github.com/moq-dev/moq/pull/10682) made `withRange` and `Track.Bound` internal and removed `@moq/net/zod`. In the `## Unreleased` text: drop `Track.Bound` from the `bigint` group-sequence list; replace "`withRange` only narrows them; widen with `update({ ranges })`." with "Change them with `update({ ranges })`."; drop the sentence "A `withRange` cap holding a group back keeps the read open, since the cap may rise."; and drop ", and `@moq/net/zod` drops `write`".

### Missing notes

#### Connections ([#8296](https://github.com/moq-dev/moq/pull/8296), [#8953](https://github.com/moq-dev/moq/pull/8953), [#8954](https://github.com/moq-dev/moq/pull/8954), [#6756](https://github.com/moq-dev/moq/pull/6756), [#8265](https://github.com/moq-dev/moq/pull/8265), [#6669](https://github.com/moq-dev/moq/pull/6669), [#8478](https://github.com/moq-dev/moq/pull/8478), [#9038](https://github.com/moq-dev/moq/pull/9038))

`Connection.Established` is `Connection.Session`, which `Connection.connect` and `Connection.accept` resolve. Its `close()` returns a promise, `closed` is a `GetPromise`, and `discovery` is gone.

| 0.4 | 0.22 |
| --- | --- |
| `new Connection({ delay: { ... } })` | `new Connection({ backoff: { ... } })` |
| `Connection.Goaway` (the `goaway` option's type) | `Connection.Handover`; `Connection.Goaway` is now the received GOAWAY |
| `linger` option | removed: a shared connection closes 2 s after its last handle leaves |
| `connection.bandwidth` | `connection.allocator` |
| `Connection.Transport` `"webrtc"` | removed; a supplied transport reports `"webtransport"` |

`Connection.Backoff` fields are `Clock.Duration`s with new meanings: `timeout` defaults to `null`, no limit, and `0` now gives up at the first failure where it meant unlimited, so migrate `timeout: 0` to `null`. `max: null` leaves the delay uncapped and `0` retries at once. `healthy` (default 1 s) is how long a session must stay up to reset the delay. A negative or non-finite value throws `RangeError`, and a shared connection given `backoff` throws.

A connection whose first walk reaches no session now ends with that error instead of retrying: restart it yourself if the relay may not be up yet. Once connected, every failure retries with backoff. `status` reads `connected` only once the peer accepts the session's credential, not when the transport handshake finishes.

#### Paths take prefixes, not patterns ([#9800](https://github.com/moq-dev/moq/pull/9800), [#9251](https://github.com/moq-dev/moq/pull/9251))

`@moq/net` no longer depends on `@moq/pattern`. `Path.Pattern`, `Path.Patterns`, `Path.Segment`, `Path.Specificity`, `Path.compareSpecificity`, and `Path.InvalidPattern` are gone; `Path.Prefix`, `Path.Prefixes`, and `Path.InvalidPrefix` replace them, also exported from the new `@moq/net/prefix` entrypoint with `escape`, `unescape`, and `parts`.

- `announced(scope?: Path.Pattern)` on `Connection`, `Origin.Producer`, and `Origin.Consumer` is `announced(prefix?: Path.Valid)`: `announced(Path.Pattern.subtree(p))` becomes `announced(p)`. A shape a prefix cannot express, such as `*/camera`, lists the enclosing prefix and filters locally.
- `Origin.Producer.scope(root, patterns)` takes `Path.Prefixes`: build `new Path.Patterns([Path.Pattern.subtree("foo")])` as `Path.Prefixes.parse(["foo"])`, and `Path.Pattern.all()` as `Path.Prefixes.all()`.
- `route`, `claim`, `request`, `follow`, and `announced` throw on a path holding `*` or more than 32 segments, and a peer's announcement of such a path is skipped.

#### Track and group reader API ([#8929](https://github.com/moq-dev/moq/pull/8929), [#7411](https://github.com/moq-dev/moq/pull/7411), [#9027](https://github.com/moq-dev/moq/pull/9027), [#8296](https://github.com/moq-dev/moq/pull/8296))

- `Group.Consumer.readFrameSequence()` and `tryReadFrameSequence()` are `readFrameIndex()` and `tryReadFrameIndex()`, returning `index` where they returned `sequence`.
- `Group.Producer.isClosed` and `Group.Consumer.isClosed` are gone: use `group.closed.peek() !== undefined`, and `done` to ask whether a consumer has anything left to read.
- `Group.MAX_GROUP_CACHE_BYTES` and `Group.MAX_GROUP_FRAMES` are gone: a group retains a 32 MiB live tail without limiting its frame count, and a reader that falls behind the tail fails with `StreamCode.Evicted`. A plain frame no longer throws `FrameTooLarge`.
- `Track.Request` is no longer exported; nothing public returned one.
- `Track.Consumer.info(options?)` accepts `{ signal }` to stop waiting.

#### Session and stream codes ([#8955](https://github.com/moq-dev/moq/pull/8955), [#6612](https://github.com/moq-dev/moq/pull/6612), [#9848](https://github.com/moq-dev/moq/pull/9848))

`SessionCode.KeyValueFormatting` and `StreamCode.NoCapacity` are gone: compare a code from an older peer against its number. A relay refusing an expired token now closes with `SessionCode.Expired` and a malformed one with `SessionCode.MalformedAuthToken`, where it used `Unauthorized`; treat all three as refusals. A request a publisher cannot serve resets with `StreamCode.NotSupported` (the number `NoCapacity` had). New codes: `SessionCode.TooManyRequests`, `Unsupported`; `StreamCode.Skip`, `TimestampMismatch`, `Unauthorized`, `Unroutable`. Rather than matching codes, ask `Error.retry(err)`, which returns `Error.Retry.Never`, `Same`, or `Reroute`.

#### An arrival read serves held groups newest first ([#9529](https://github.com/moq-dev/moq/pull/9529))

When a `Track.Subscriber` holds several groups at once, a backlog or a replayed cache, `recvGroup()` now returns them in the subscription's group order, newest first by default, where 0.4 returned them lowest first. A reader that keeps up sees no change. To keep oldest first, ask `order: "ascending"` on the range, or read through `ordered()`.

```ts
track.subscribe({ ranges: [{ start: { live: { min: null, max: budget } }, order: "ascending" }] });
```

#### `@moq/net/zod` is removed ([#8929](https://github.com/moq-dev/moq/pull/8929), [#10682](https://github.com/moq-dev/moq/pull/10682))

The `@moq/net/zod` entrypoint and its `@zod/mini` peer dependency are gone: read the frame with `readFrame()` and parse it with your own schema.

### Disposition

- Covered by `## Unreleased` (as corrected above): #9965, #9954, #9847, #9719, #9720, #9409, #9316, #9265, #9329, #9223, #9150, #9054, #8962, #8638, #8295, #8293, #8292, #8276, #8088, #8007, #7959, #7939, #7884, #7883, #7846, #7806, #7793, #7729, #7702, #7681, #7678, #7609, #9151, #8961, #7597, #7489, #7476, #7403, #7266, #7173, #7081, #7077, #7037, #7036, #6996, #6978, #6949, #6927, #6795, #6753, #6754, #6752, #6751, #6750, #6744, #6648, #6502, #6496, #6470, #6445, #6441, #6428, #6142, #6138, #6111, #5979, #5930, #5924, #5725, #5706, #5548, #5466, #5314, #5087, #5070, #5068, #4982, #4968, #4942, #4917, #4904, #4708, #4661, #4384, #4261, #4242, #4152, the unnumbered "watch track demand through demand() alone", #6781, #8953
- Covered by the Missing notes above: #9848, #9800, #9529, #9251, #9038, #9027, #8955, #8954, #8929, #8618, #8478, #8296, #8265, #7411, #6756, #6669, #6612
- No note needed:
  - moq-lite-07 wire or internal codec only: #9687, #9686, #9565, #9444, #9357, #9155, #9082, #9053, #8987, #8965, #8908, #8840, #8838, #8837, #8835, #8827, #8732, #8731, #8699, #8616, #8615, #8545, #8457, #8443, #8375, #8366, #8063, #7872, #7675, #7670, #7435, #6994, #6233, #5983, #9586, #9467
  - API added and changed or removed on `main`, never in 0.4.8: #9967 (`arrived`; `created` is additive), #9979 and #9515 (`Connection.Dials`), #9490 (`Track.Live`), #9228 and #7696 (`requests()`, `FillGroups`), #9196 (`Subscriber.start`, `nextInRange`), #9029, #8772, #8741, #8115 (sockets), #8516, #6109, #5695, #6177 (`Auth`), #8444, #7239 (internal `extensions`), #7894, #7854 (`OpenOptions`, `Track.Anchor`), #7349 (`finishAt` error argument), #6747, #6660, #6151 (`Broadcast.finish`), #6446, #5678 (`Prepared`), #6440 (`Track.Producer.largest`), #4916 (announce `live` marker), #4032, #8266 (`compression` is additive), #6614 (`HopSchema`, then removed)
  - additive or internal: #7951, #7557, #7090, #6904, #7257, #6419, #6026, #4876, #8330, #8396, #7753, #6906, #6477
  - behavior fixes with no migration: #9495, #8881, #8595, #6608, #6467, #6452, #6530 (covered by the discovery entry), #4741, #4437, #5083 (Rust timescale default), #4820 (new `TooManyRequests` code, in the codes note), #4969, #6828 and #3939 (wire section), #9794 (lite-07 and draft-23 only; the in-group check is in the rewind entry)
  - other packages only: #9921, #9807, #9550, #8984, #8942, #8938, #8928, #8461, #8434, #8220, #6222 and #8078 (`@moq/clock` test clock), #6843 (Rust `Path` lifetime), #8054, #7736, #6644, #6054, #4226, #8671 (`Manual` was never in `@moq/net`; `sorted-btree` dropped)

## js/pattern (@moq/pattern 0.2.1 -> retired)

`js/pattern` is deleted on HEAD and its `MIGRATE.md` went with it ([#9800](https://github.com/moq-dev/moq/pull/9800)). No 0.22 `@moq/pattern` ships. The note below belongs in `js/net/MIGRATE.md` next to "Paths take prefixes, not patterns".

### Corrections to `## Unreleased`

None (the file was empty and is gone).

### Missing notes

#### `@moq/pattern` is retired; use `@moq/net/prefix` ([#9800](https://github.com/moq-dev/moq/pull/9800), [#9251](https://github.com/moq-dev/moq/pull/9251))

`@moq/pattern` gets no further releases. Grants and announcement scopes are path prefixes: a prefix covers its path and every path below it, segment by segment, and never holds a wildcard. Import `Prefix`, `Prefixes`, `InvalidPrefix`, `escape`, `unescape`, and `parts` from `@moq/net/prefix` (also `Path.Prefix`, `Path.Prefixes`, `Path.InvalidPrefix` from `@moq/net`).

| `@moq/pattern` 0.2.1 | `@moq/net/prefix` |
| --- | --- |
| `Pattern.subtree(p)` | `Prefix.parse(p)` |
| `Pattern.all()` | `Prefix.all()` |
| `new Patterns([...])` | `new Prefixes([...])`, or `Prefixes.parse(texts)` |
| `new Patterns([Pattern.all()])` | `Prefixes.all()` |
| `InvalidPattern` | `InvalidPrefix`, code `"wildcard"` or `"path"` |
| `Pattern.rebase(root)` returning `Patterns` | `Prefix.rebase(root)` returning `Prefix \| undefined` |
| `Patterns.overlaps(pattern)` | `Prefixes.overlaps(path)` |

`Pattern.parse` of a `*`, `**`, or partial segment has no replacement: `Prefix.parse` throws `InvalidPrefix` with code `"wildcard"`. To list, use the enclosing prefix and filter paths yourself; to grant, list each authorized prefix, since an enclosing prefix grants its whole subtree. `Pattern.literal(path)` has none either, since a prefix covers its subtree: compare the path. `captures`, `specificity`, `contains`, `asPrefix`, `head`, `hasGlobstar`, `isLiteral`, `intersect` on a single pattern, `Pattern.from`, `Pattern.empty`, `MAX_SEGMENTS`, `MAX_INTERSECTIONS`, `Segment`, `Specificity`, `compareSpecificity`, and `IntersectionError` are gone.

### Disposition

- Covered by the Missing notes above: #9800, #9251
- No note needed: #9720 (renames `Instance`, which `@moq/pattern` never exported), #8962 (escaped-slash rule, in js/net "One strict path spelling"), #6906 (docs), #6477 (CI API diff)

## js/clock (@moq/clock unpublished -> 0.22.0)

New package; its `## Unreleased` "First release" entry stands. What moves to it from `@moq/net` is in js/net "Durations are `Clock.Duration`".

### Disposition

- Covered by js/net notes: #5706, #8295 ("Durations are `Clock.Duration`")
- No note needed (unpublished package, intermediate shapes never released): #8671, #8434, #8078, #7027 (Rust `moq-clock` move), #6906, #6477, #6624, #6222, #5070 and #4968 (js/net notes cover the `@moq/net` side), #4942 (js/net "Routes carry an identity")

## js/common (private)

`js/common` is private build tooling, never published.

### Disposition

- No note needed: #8722, #8078, #7257, #6906, #6525, #6477 (private package)

## wire (published protocol versions)

What a peer running a published version (moq-lite-01 to 06, moq-transport drafts) sees when it talks to a 0.22 relay or client. lite-07 (`moq-lite-07`) is new in 0.22, so it gets no note. The hang catalog, archive, and stats formats are covered by their own packages.

### Missing notes

#### moq-transport drafts 14 to 17, 19, and 21 are removed ([#6753](https://github.com/moq-dev/moq/pull/6753), [#6754](https://github.com/moq-dev/moq/pull/6754))

Rust and JavaScript offer moq-transport drafts 18, 20, and 22 by default. Draft 23 is offered only when named (`moq-transport-23`), since its port is incomplete. The `moq-00`, `moqt-15`, `moqt-16`, `moqt-17`, `moqt-19`, and `moqt-21` ALPNs are no longer offered or accepted, and a SETUP without a version ALPN (`moql`, or WebTransport with no subprotocol) negotiates moq-lite only, where it used to accept draft 14 too. A peer that offers only removed drafts fails the handshake.

Before upgrading relays, move every peer pinned to a removed draft to draft 18, 20, or 22, or to a moq-lite version. A version list naming a removed draft (`moq-transport-14` and so on) is refused with a `TypeError` in `@moq/net` and at parse in Rust.

#### A track received over moq-lite-05/06 arrives untimed ([#9954](https://github.com/moq-dev/moq/pull/9954), [#4822](https://github.com/moq-dev/moq/pull/4822), [#5548](https://github.com/moq-dev/moq/pull/5548))

moq-lite-05 and 06 number groups by sequence and carry no trusted media time, since an older publisher stamps an untimed track there with its send times. A 0.22 node now keys each group of a copy received over them by its wire sequence and drops every frame and datagram timestamp, so the track arrives untimed, timed tracks included, and its groups age by when they arrived (max age and max delay count wall-clock time as well as media time). A time range or fetch on such a copy goes upstream by sequence, like any other copy.

What the other side sees:

- A lite-05/06 subscriber of a 0.22 relay gets real timestamps for a timed track (local, or received over lite-07 or a timed moq-transport track). An untimed track, which lite-05/06 cannot declare, goes out declared in milliseconds with every frame stamped 0. That includes every track the relay received over moq-lite-01 to 06 or over moq-transport without a timescale, which a released relay forwarded with their original or arrival-stamped times.
- A raw track that relies on the transport timestamp (raw `moq-ffi` tracks, hang's `raw` and `cts` containers) loses it across any lite-05/06 hop. Containers that carry their own time in the payload (legacy, LOC, CMAF) are unaffected. To keep transport time, keep publishers and every relay hop on moq-lite-07, the default.
- An untimed subscriber with the default zero max delay starts at the newest group and skips each superseded one; ask for a nonzero max age to replay or ride out reordering.

#### Group IDs are group starts ([#8638](https://github.com/moq-dev/moq/pull/8638), [#9848](https://github.com/moq-dev/moq/pull/9848), [#8918](https://github.com/moq-dev/moq/pull/8918))

A 0.22 publisher keys each group by its first frame's timestamp in the track's timescale (or a growing number on an untimed track) and puts that key on the wire as the group sequence on moq-lite-01 to 06 and as the Group ID on moq-transport. Group IDs are therefore sparse, not consecutive. The keys between two groups are reported as dropped on lite-05/06 (`SUBSCRIBE_DROP`), carried as a Prior Group ID Gap (`0x3c`) on object 0 over moq-transport, and not reported on lite-01 to 04. A peer must not count groups by subtracting IDs; a released `@moq/hang` player logs the gaps as drops until it upgrades.

Over every moq-transport draft (18, 20, 22, and 23), time rides the IDs per [moq-timestamp](/draft/moq-timestamp) ([#9794](https://github.com/moq-dev/moq/pull/9794), [#10632](https://github.com/moq-dev/moq/pull/10632)): a timed track declares `ID_TIMESCALE` (`0x40B70`), and each object's time is `Group ID + Object ID - TIMESTAMP_TIE` (`0x40B72`), so Object IDs are sparse. A 0.22 node no longer writes or reads the per-object Timestamp property (`0x10`) or the `TIMESCALE` Track Property (`0x08`), which are LOC's. A Rust relay forwards unknown track and object properties opaquely; `@moq/net` drops them, `0x08` and `0x10` included, so a JavaScript republisher sends only `ID_TIMESCALE` ([#10640](https://github.com/moq-dev/moq/issues/10640) tracks forwarding them). Between our own releases over moq-transport:

- A released subscriber receives no Timestamp property and stamps the 0.22 publisher's objects with their arrival time. It also expects consecutive Object IDs within a group, so a timed group whose IDs skip (0, then 33) may fail or end early, and on draft 18 it refuses a bounded FETCH that ends before its End Location.
- A 0.22 subscriber reads a released publisher's `TIMESCALE` (`0x08`) as opaque, so its tracks arrive untimed.

Link our own nodes over moq-lite, or upgrade both ends of a moq-transport link together.

A moq-transport subscriber's relative start filter or relative joining FETCH is served for the current or next group and refused with `NOT_SUPPORTED` for one counting further back, since no arithmetic on starts counts groups ([#9265](https://github.com/moq-dev/moq/pull/9265)).

#### Datagrams are keyed by timestamp ([#9965](https://github.com/moq-dev/moq/pull/9965), [#7752](https://github.com/moq-dev/moq/pull/7752), [#7846](https://github.com/moq-dev/moq/pull/7846), [#7959](https://github.com/moq-dev/moq/pull/7959), [#4982](https://github.com/moq-dev/moq/pull/4982))

A datagram track is a track kind apart from a stream track of the same name, with its own keys. lite-05/06 keep their datagram format and carry both kinds of a name on one SUBSCRIBE, and moq-transport carries datagrams as `OBJECT_DATAGRAM` with Object ID 0. A datagram a 0.22 node originates goes out with its timestamp value as the lite-05/06 sequence or moq-transport Group ID; a relayed one keeps the sequence it arrived with. So a subscriber of a name with both kinds can see a datagram and a group with the same sequence, and datagram sequences are sparse. A subscriber's group range bounds the stream groups only: the datagrams sent beside them come from the live datagram track, so a peer needing the same bounds on datagrams filters them itself. A FETCH never returns a datagram (`NOT_FOUND` on lite-05/06). moq-lite-01 to 04 refuse datagram requests.

#### Priorities keep their byte, with a new default ([#6142](https://github.com/moq-dev/moq/pull/6142))

The wire priority is still one byte with the same urgency on both protocols: moq-lite carries `p + 128` and moq-transport `127 - p` for an API priority `p` in -128..=127. The unset priority now goes out as 128 on moq-lite (was 127) and 127 on moq-transport (was 128), and hang's media priorities sit above it. Mixed versions differ only in how an unset priority ranks against a set one, so upgrade publishers and players in either order.

#### Announcements on lite-06 and moq-transport ([#5087](https://github.com/moq-dev/moq/pull/5087), [#4942](https://github.com/moq-dev/moq/pull/4942), [#4661](https://github.com/moq-dev/moq/pull/4661))

- When another publisher instance takes over a path, a 0.22 node sends an end then a start (`PUBLISH_NAMESPACE_DONE` then `PUBLISH_NAMESPACE` on moq-transport), where a released one sent an update, or nothing for an identical reconnect. lite-06's `ANNOUNCE_RESTART` (`0x2`) is renamed `ANNOUNCE_UPDATE` in the draft, with the same encoding.
- Only moq-lite-07 carries a route's identity, so a lite-06 or moq-transport session mints one per announcement. A route reached over them does not resume across routes: cluster links on lite-06, including GOAWAY redials, lose seamless failover until every hop speaks lite-07.
- Route cost is one value. Upgraded nodes write lite-06's cold cost as 2^62-1, so an older relay that still ranks on `(warm, cold)` breaks equal-warm ties against routes that crossed an upgraded node. This ends once the fleet is upgraded.

#### Stricter paths and bounds ([#6648](https://github.com/moq-dev/moq/pull/6648), [#7037](https://github.com/moq-dev/moq/pull/7037), [#6927](https://github.com/moq-dev/moq/pull/6927), [#8962](https://github.com/moq-dev/moq/pull/8962), [#4820](https://github.com/moq-dev/moq/pull/4820))

A released node collapsed malformed paths; a 0.22 node refuses them:

- moq-lite, every version: a path with an empty segment (leading, trailing, or doubled `/`), a `\` that escapes neither `\` nor `/`, or more than 4096 bytes closes the session with `PROTOCOL_VIOLATION`. A control message longer than 65,535 bytes is refused (it was 64 MiB), except lite-01/02's `ANNOUNCE_INIT`.
- moq-transport: a namespace tuple field ending in `/` closes the session with `PROTOCOL_VIOLATION`, a namespace whose escaped path exceeds 4096 bytes is refused on decode, and a SUBSCRIBE, TRACK\_STATUS, FETCH, or PUBLISH whose namespace and track name exceed 4096 bytes together fails that request.
- A peer past the session's announcement cap (100,000 by default) loses the session with `TOO_MANY_REQUESTS` (`0x7`).

#### New close and reset codes ([#6612](https://github.com/moq-dev/moq/pull/6612), [#9848](https://github.com/moq-dev/moq/pull/9848), [#6828](https://github.com/moq-dev/moq/pull/6828))

- A relay refusing an expired token closes the session with `EXPIRED_AUTH_TOKEN` (`0x18`), and an unparseable one with `MALFORMED_AUTH_TOKEN` (`0x16`), where it used `UNAUTHORIZED` (`0x2`). Released Rust and JS clients stop redialing only on `UNAUTHORIZED`, so they keep redialing on their backoff with the refused token. Upgraded clients read no close code: they stop when a refusal comes before any session was established (in JS, for the configured `url`, counting sessions reached through its redirects), and redial on their backoff after any close of a session that was, such as a token expiring mid-session (`rs/moq-net/src/reconnect.rs`, `js/net/src/connection/reload.ts`). So upgrading stops the redials only for a token refused up front; otherwise replace the refused credential. A `?jwt=` in the dial URL wins over tokens supplied separately, so change or remove it and reconnect. Replace separate tokens on the live handle (Rust `Connection::tokens()`, the JS `tokens` signal) or through a `Dials` signer (decided 2026-12-01, keeping the new codes; the upgrade guide says so).
- A request a 0.22 publisher cannot serve resets its stream with `NOT_SUPPORTED` (`0x30`) instead of `INTERNAL`. A released `@moq/net` reads `0x30` as `NoCapacity`; released Rust reads it as an unknown code.
- A protocol-less session (no version ALPN) now also negotiates moq-lite-03 to 07 in SETUP. A released `@moq/net` `accept` server stalls a new protocol-less client that offers them until the connect timeout; list only `moq-lite-02` and older on such a client, or upgrade the server.

### Disposition

- Covered by the Missing notes above: #6753, #6754, #9954, #6996 (superseded by the untimed note), #4822, #5548, #8638, #9848, #9265, #9965, #7752, #7846, #7959, #4982, #6142, #5087, #4942, #4661, #6648, #7037, #6927, #8962, #6843 (its 16 KiB bound is now 4096 bytes), #4820, #6612, #6828
- No note needed:
  - lite-07 only: #9719, #9720, #9687, #9686, #9565, #9490, #9444, #9467, #9409, #9316, #9155, #9082, #9054, #9053, #8987, #8965, #8908, #8835, #8827, #8840, #8837, #8838, #8731, #8732, #8699, #8616, #8615, #8545, #8457, #8487, #8458, #8366, #8293 (older encodings unchanged), #8220, #8063, #7670, #7764, #7872, #7675, #7597, #7489, #7435, #7349, #6994, #6233, #5983
  - moq-transport-23 (new, opt-in) and lite-07 only: #9794
  - never released on any published version: #8444 (moq-transport in-band AUTH), #6228 (moq-transport FLATE, additive)
  - compatible with published peers: #6177 (the first token still rides the URL query for lite before 07), #6465 (subscribers send Frame Start 0; publishers still honor frame bounds), #6168 (bounds only timestamps lite-05/06 could not carry), #6614 (a hop past 2^62-1 goes out as 0 on lite-01..06; loop detection only), #4969 (relays stop stamping a random hop; no format change), #4242 (no publisher limit encoded as 2^53-1 on lite-05/06, which older readers read as finite), #7729 (wire unchanged; API default, other packages), #4917 (naming only), #4741 (relay resume behavior; no format change), #8375 (announcement availability; no format change), #6452 (relay tie-break), #5770 (datagram scheduling; no wire change), #4032 (API only)
  - already shipped in a release: #3939 (`moq-lite-06` ALPN)
  - docs only: #7196, #9268
  - hang catalog or container format (other group): #9807, #9553, #9264, #9069, #8951, #8977, #8907, #8920, #8960, #7943, #7652, #7942, #7035, #6937, #6783, #6595, #6453, #5806, #5815, #5543, #5967, #6005, #4915, #4826, #8298, #7836, the two unnumbered moq-mux commits "group starts strictly increase" and "group starts are monotonic, not a live-edge floor"
  - archive format (other group): #6160, #5715, #5720, #4034
  - moq-json or compressed catalog and stats tracks (other group): #5941, #7046
  - auth tokens, grants, and auth HTTP contract (other group): #9251, #7211, #7733
  - e2ee or crypto drafts, unpublished (other group): #8947, #8855, #6665, #6666, #6622, #5876, #5313

## Decisions

Decided 2026-12-01 (maintainer, /quest-run); the [delta pass](/quest/m3/release/migrate-audit.md) records each.

- Keep `EXPIRED_AUTH_TOKEN` (`0x18`) and `MALFORMED_AUTH_TOKEN` (`0x16`) on every version, and document when clients keep redialing on a refused token and that replacing the credential stops it: the "New close and reset codes" note and [the upgrade guide](/doc/setup/upgrade.md). Rejected: sending `UNAUTHORIZED` (`0x2`) to older clients.

## Notes for the cut

- Several js/net `## Unreleased` entries describe API that was added and then reshaped on `main` after 0.4.8 (`Origin.Publication`, `Origin.Prepared`, `requests()`, `Auth.*`, `Instance`, `Track.Anchor`, `Track.Delay`, `maxDelay`, sockets, `arrived`). The corrections rewrite each against what 0.4.8 shipped and drop the rest.
- [#8918](https://github.com/moq-dev/moq/pull/8918) (moq-transport carries Group IDs verbatim and drops the Timestamp property `0x10`) is not in the input (no `!`) but changes published drafts; the wire note "Group IDs are group starts" covers it.
- Stream code `0x30` was `NO_CAPACITY` in release's lite draft and in released `@moq/net` (one re-resolution); `main` reassigned it to `NOT_SUPPORTED`. Released Rust never implemented `NO_CAPACITY`, so the only effect is a released JS client retrying another route once. Noted in the wire codes note; no decision needed.
- js/net `## 0.3 -> 0.4` says `publication.announce()`, but 0.4.8 shipped `broadcast.announce()`. Historical section; left alone.
- The js/pattern note has no `MIGRATE.md` to live in; place it in `js/net/MIGRATE.md` under the 0.22 section.
- Pending m2 work (net-and-clock.md: `SessionCode.app`, an `Error` namespace rename, `Duration | null` timeouts, `@moq/clock` `until`/`Unsettled`) was skipped per the brief; if it lands before the cut, recheck "Session and stream codes", "Connections", and "Durations are `Clock.Duration`".
- Wire Disposition also lists #6754, #7959, and #9954, which the input tags only js/net, because they change published wire behavior; they are dispositioned once in each section.
