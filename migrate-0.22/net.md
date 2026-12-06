# 0.22 migration ledger: moq-net and retired moq-pattern

## rs/moq-net (moq-net 0.3.24 -> 0.22)

Baseline facts checked on `origin/release` (moq-net 0.3.24), which several corrections rely on: no `async` feature; `lite` and `ietf` modules private; `Version` an enum with `Lite`/`Ietf` variants; no `auth`, `reconnect`, `session::Limits`, `server::Admission`, track listing (`TracksEvent`, `Lister`), `track::Fill`, route identity or epoch, `origin::Following`, `group::Demand`, `transport::Stats`/`Metrics`, `stats::Refusal`, `time::now()`, `Session::bandwidth`/`allocator`, `Error::NoStreamCredit`, `Error::NotFetchable`, or socket endpoints. Release did have `track::Dynamic::requested_group` returning `group::Request`, `Subscription { priority: u8, max_age, start, end }`, `track::Info::max_age: Duration` defaulting to `DEFAULT_MAX_AGE` (5 s), `moq_net::{Hop, Hops, InvalidHop, Role, Timed, Datagram, VarInt, Pattern, Patterns, InvalidPattern, AsPath, PathOwned}`, `pub use bytes`, `kio`, and `web_transport_trait`, `time::Instant` (std), `Error::{SessionClosed, FrameOpen, TooManyParameters}`, and moq-lite-06.

### Corrections to `## Unreleased`

Drops (no release had the subject, or a later entry carries the net change):

- "`track::Fill::wanted_changed` waits for a reader to pick up the group served before": drop. No release had `track::Fill` (now `track::FillGroups`, [#8961](https://github.com/moq-dev/moq/pull/8961), [#9228](https://github.com/moq-dev/moq/pull/9228)); its serving rule moves into the Missing note "A track's request handler serves runs of missed groups".
- "Snapshots split connected sessions into idle and active": drop, additive, and `stats::Activity::WINDOW` was removed again ([#8088](https://github.com/moq-dev/moq/pull/8088)).
- "`track::Consumer::unmetered` reads outside any stats session": drop, additive; no migration.
- "Origins prove a route key ([#7937](https://github.com/moq-dev/moq/pull/7937))": drop. No release had `origin::Config::route_key` or `poll::Session::export_keying_material`; [#8987](https://github.com/moq-dev/moq/pull/8987) and [#9053](https://github.com/moq-dev/moq/pull/9053) removed them.
- "moq-transport datagram tracks": drop. [#7959](https://github.com/moq-dev/moq/pull/7959) restored the moq-transport datagram path release already had; the API change is "Datagrams are their own track kind", corrected below, which now also states the Group ID.
- "Admission completion records its own time": drop. `server::Admission` (from `server::Activity`, [#7858](https://github.com/moq-dev/moq/pull/7858), renamed in [#8266](https://github.com/moq-dev/moq/pull/8266)) is new since release.
- "Opens wait their turn for stream credit ([#7894](https://github.com/moq-dev/moq/pull/7894))": drop. Release had no `Error::NoStreamCredit` ([#6409](https://github.com/moq-dev/moq/pull/6409) added it later) or `poll::Session::poll_open_request`, and [#8267](https://github.com/moq-dev/moq/pull/8267) removed `transport::StreamCredit`, `transport::Dir`, and `poll::Session::stream_credit`.
- "`Following` waits out a refusal ([#7836](https://github.com/moq-dev/moq/pull/7836))": drop. `origin::Following` is new since release; the corrected "Announcements are a listing" entry states its behavior.
- "A zero `Allocator::set_target` leaves the peer's PROBE target ([#7090](https://github.com/moq-dev/moq/pull/7090))": drop, no release had `Allocator::set_target` or `bandwidth::Viewers`; both are additive.
- "`group::on_track` is `track::Info::rescale` ([#7702](https://github.com/moq-dev/moq/pull/7702))": drop, no release had `group::on_track` ([#7614](https://github.com/moq-dev/moq/pull/7614) added it); `rescale` is additive.
- "`Subscription::max_delay` is `delay: track::Delay` ([#7597](https://github.com/moq-dev/moq/pull/7597))": drop. `track::Delay`, `Subscription::delay`, and `with_delay` were removed by [#9409](https://github.com/moq-dev/moq/pull/9409); folded into "Subscriptions are ranges".
- "Local readiness takes the next frame ([#7624](https://github.com/moq-dev/moq/pull/7624))": drop, no release had `group::Producer::{poll_ready, ready}`.
- "`poll_reset` reports an eviction ([#7624](https://github.com/moq-dev/moq/pull/7624))": drop, no release had `RecvStream::poll_reset`; folded into "Receive streams are read through leases".
- "`stats::Refusal` is `stats::RefusalKind`, and `time::now` is gone (#6510)": drop. Release had neither a `stats::Refusal` nor a `time::now()` (its `time` module exported only `Instant`, `Driver`, and `run`).
- "A listing says whether a removed track finished (#6399)": drop. Release had no track listing (`broadcast::TracksEvent`, `Lister`), and [#8908](https://github.com/moq-dev/moq/pull/8908) reshaped it again.
- "`track::Producer::largest()` is a getter": drop, intermediate history: release had `latest()`, and "Track readers follow `largest()` instead of reading `latest()` (#5725)" already says a `Producer`'s `largest()` reads the edge without waiting.
- "Lite-07 accounts for groups with `SUBSCRIBE_DROP`": drop. The `lite` module was private in release (`lite::SubscribeEnd` and `Version::has_stream_count` were never nameable), and moq-lite-07 is unpublished.
- "A claim answers by publishing (#5678)": drop. `prepare`/`Prepared::publish` never shipped; release's `origin::Producer::dynamic` to `origin::Claim` is in the corrected "One `origin::Route` handle" entry.
- "Anchors can name a time (#6074)": drop. `track::Anchor` never shipped ([#9265](https://github.com/moq-dev/moq/pull/9265) removed it); `Start::Time` is in "Subscriptions are ranges".
- "`auth::Token` is `auth::Auth` (#5695)": drop. Release had no `auth` module.
- "Announcements are `Start`, `Update`, `End`, and `Restart` events": drop. Overturned by [#7678](https://github.com/moq-dev/moq/pull/7678); the corrected "Announcements are a listing" entry maps release's `announce::Update` directly.
- "Subscriber staleness is `max_delay`": drop. `max_delay` never shipped ([#7597](https://github.com/moq-dev/moq/pull/7597), [#9409](https://github.com/moq-dev/moq/pull/9409)); folded into "Subscriptions are ranges" (`Start::Live { max }`).
- "Datagrams are unfetchable and bounded by the group range (#4982)": drop. `Error::NotFetchable` was added and removed after release ([#7752](https://github.com/moq-dev/moq/pull/7752)); no group is a datagram.

Rewrites:

- "A timed track refuses a group that rewinds (#5803)": [#9028](https://github.com/moq-dev/moq/pull/9028) checks moq-transport groups too (their time is their Group ID), [#9848](https://github.com/moq-dev/moq/pull/9848) keys groups by their first frame's time, and [#9954](https://github.com/moq-dev/moq/pull/9954) drops lite-05/06 timestamps, so the unchecked sentence and "serves both on" are wrong. Replace with:
  > ### A timed track never rewinds; moq-lite-05/06 copies arrive untimed (#5803, [#9028](https://github.com/moq-dev/moq/pull/9028), [#9954](https://github.com/moq-dev/moq/pull/9954))
  >
  > A group's key is its first frame's timestamp, so group order is media order: `append_group` at or below a group the track holds fails with `TimestampMismatch`, and `@moq/net` throws it the same way. A group received over moq-lite-07 or moq-transport is keyed and checked the same way; a moq-transport group's time is its Group ID.
  > moq-lite-05/06 carry no media time: a track received over them arrives untimed (`timescale: None`), timed tracks included, its groups keyed by their wire sequence and each frame and datagram stamped `Timestamp::unscaled(key)`. `track::Info::legacy` is gone. A timed track still sends its real timestamps over them, and a scale-less one sends 0.
  > Read media time from the payload (hang's legacy, LOC, and CMAF containers carry it), or connect over moq-lite-07 end to end: hang's `raw` and `cts` containers read the transport timestamp and need it.
  > A publisher whose timeline restarts, such as an HLS `EXT-X-DISCONTINUITY` that resets decode times, publishes a new broadcast instead.

- "Frames carry their arrival time": `Frame::arrived()` became the public field `Frame::created` ([#9967](https://github.com/moq-dev/moq/pull/9967), [#10034](https://github.com/moq-dev/moq/pull/10034)). Replace with:
  > ### Frames carry when they were created (#6249, [#9967](https://github.com/moq-dev/moq/pull/9967), [#10034](https://github.com/moq-dev/moq/pull/10034))
  >
  > `frame::Frame` gains a public `created: moq_net::time::Instant` field: when the frame was created in this node's cache, as its last byte landed. A struct literal must name it: write `Frame::new(timestamp, payload)`, which sets it to `Instant::ZERO`, or `Frame { timestamp, payload, created: Instant::ZERO }`. Writing a frame to a group stamps `created` and replaces whatever you set.
  > `group::Consumer::created()` returns when the group was created at this hop, before its first frame.
  >
  > ```rust
  > // Before
  > let frame = Frame { timestamp, payload };
  > // After
  > let frame = Frame::new(timestamp, payload);
  > ```

- "Subscriptions carry group ranges (#5732)": describes intermediate API (`Range::live()`, `Range::oldest()`, `Range::groups(..)`, `with_groups`) that [#9265](https://github.com/moq-dev/moq/pull/9265), [#9316](https://github.com/moq-dev/moq/pull/9316), [#9409](https://github.com/moq-dev/moq/pull/9409), [#9490](https://github.com/moq-dev/moq/pull/9490), and [#9719](https://github.com/moq-dev/moq/pull/9719) replaced. It absorbs the four dropped subscription entries above. Replace with:
  > ### Subscriptions are ranges, each with its own start, priority, and order ([#5732](https://github.com/moq-dev/moq/pull/5732), [#9316](https://github.com/moq-dev/moq/pull/9316), [#9409](https://github.com/moq-dev/moq/pull/9409), [#9719](https://github.com/moq-dev/moq/pull/9719))
  >
  > `track::Subscription` holds only `ranges: Vec<track::Range>`. Its `priority`, `max_age`, `start`, and `end` fields and the `with_priority`, `with_max_age`, `with_start`, `with_end`, and `with_groups` builders are gone: build one with `Subscription::default().with_ranges([...])`.
  >
  > A `track::Range { start, end, priority, order }` starts at a `track::Start`:
  >
  > - `Start::Oldest`: every group the publisher still holds.
  > - `Start::Time(t)`: the group containing time `t`.
  > - `Start::Live { min, max }`: a join `min` behind the live edge, whose groups go stale once `max` behind it. `None` is no limit for either. `Start::LATEST` is `Live { min: Some(ZERO), max: Some(ZERO) }`.
  >
  > `end` includes the group containing that time, or `None` follows the live edge. Both bounds are times in the track's timescale, since a group is keyed by its start (see "Groups are keyed by their start and created from their first frame"); on a scale-less track they are bare group keys. A range starts and ends at whole groups, so a frame position no longer bounds a subscription.
  > Only a `Live` range's groups go stale. `Oldest` and `Time` ranges are history, delivered whole within the publisher's `max_age`.
  >
  > | Before | After |
  > | --- | --- |
  > | `Subscription::default()` | unchanged: one `Range::from(Start::LATEST)` |
  > | `.with_max_age(d)` | `.with_ranges([Range::from(Start::Live { min: None, max: Some(d) })])` |
  > | `.with_groups(a..)` or `.with_start(Position::group(a))` | `.with_ranges([Range { start: Start::Time(a), ..Range::ALL }])` |
  > | `.with_groups(a..=b)` | `.with_ranges([Range { start: Start::Time(a), end: Some(b), ..Range::ALL }])` |
  > | `.with_priority(p)` | `.with_priority(p)` on each `Range`, an `i8` (see "Priorities are signed") |
  > | `subscription.max_age` | the `max` of each `Start::Live` range |
  >
  > Here `a` and `b` are group starts. `Range::ALL` is every held group following the live edge; `Range::default()` is `Range::from(Start::LATEST)`.
  > `Range::order` (`track::Order::Descending`, newest first, by default, or `Ascending`) picks which pending group goes out first and the order `recv_group` hands them out in (see "A backlog is read newest first").
  > To change a subscription, `Subscriber::update` it with new ranges; changing only a live join's `max`, or a range's priority or order, keeps where it joined.
  > moq-lite before 07 and moq-transport still carry one priority, order, and max age per subscription: the highest priority any range asks (newest first if any range at it does), and no max age while a history range is asked, otherwise the widest `max`.

- "Superseded groups age by wall clock too (#5548)": its budget and example name `max_delay`/`with_max_delay`, which never shipped ([#9409](https://github.com/moq-dev/moq/pull/9409)). Replace with:
  > ### Superseded groups age by wall clock too (#5548)
  >
  > A superseded group is stale once its successor arrived a `Start::Live` range's `max` ago, as well as by media time.
  > Untimed tracks are no longer exempt: with the default subscription (`Start::LATEST`), an untimed subscriber starts at the latest group and skips each superseded one.
  > Give it a budget to replay or tolerate reordering, or read history from `Start::Oldest` or `Start::Time`, whose groups never go stale.
  >
  > ```rust
  > let live = track::Range::from(track::Start::Live { min: None, max: Some(Duration::from_secs(1)) });
  > let sub = track::Subscription::default().with_ranges([live]);
  > ```

- "A bounded subscription ends once its ranges are read": names `Range::groups(n..)`, `delay.max`, and a `max_delay: None` reader, none of which shipped, and [#9686](https://github.com/moq-dev/moq/pull/9686) removed the one-second wait on local tracks. Replace "A reader that wants to widen its ranges later keeps one open, such as `Range::groups(n..)`, and narrows its reads with `with_range`, whose cap never ends a read." with:

  > A reader that wants to widen its ranges later keeps one open (`end: None`), and skips groups it already read by filtering `group.start` in its read loop.

  replace "A missing group the live feed may still deliver is waited for at most one second ... until the track ended." (two sentences) with:

  > A local track's gap is never timed out: a reader waits at it until the producer says it will not fill it (`skip_groups`, `drop_groups`, an `append_group` past it, or `finish_at`), a `requests()` handler fills it, or a live range's `max` makes it stale. A copy received over moq-lite before 07 or moq-transport, whose wire never names every group, waits for a missing group as long as the readers' widest live `max`, bounded by the track's max age, or one second when neither bounds it.

  and replace "A first request whose ranges all have an absolute start and end asks TRACK\_STATUS" with "A first request whose ranges all have a `Start::Time` start and an end asks TRACK\_STATUS".

- "Track demand reports the wanted group (#5930)": [#9054](https://github.com/moq-dev/moq/pull/9054) made `wanted()` a `bool` and moved "open a group when a reader needs one" to `Demand::refresh`; `Info::refresh` is a `track::Refresh`, not a ratio. Replace with:
  > ### Track demand reports whether the track is wanted ([#5930](https://github.com/moq-dev/moq/pull/5930), [#9054](https://github.com/moq-dev/moq/pull/9054))
  >
  > `track::Demand::used`, `unused`, `is_used`, `poll_used`, and `poll_unused` are gone.
  > `wanted()` returns `true` while anyone consumes the track: a subscription, query, or fetch, or a group one of them handed out that a reader has not finished.
  > `wanted_changed().await` (or `poll_wanted_changed`) returns it at once on the first call, then on each change, and errors once the track closes. A clone of a `Demand` watches on its own.
  >
  > ```rust
  > // Before
  > demand.used().await?;
  > demand.unused().await?;
  > // After
  > while !demand.wanted_changed().await? {}
  > while demand.wanted_changed().await? {}
  > ```
  >
  > To open a group when a reader needs one (a track's first group, or a fresh one for a live joiner), await `demand.refresh()` (or `poll_refresh`) and open a group, a keyframe or a snapshot, each time it is ready.
  > `track::Info::refresh` is a `track::Refresh` that opts a track in: `with_refresh(Refresh::default().with_ratio(n))` asks for a new group once a joiner's deltas outweigh `n` times the first frame, and `with_interval(d)` lets readers ask for one at most every `d`. The default asks for nothing past the first group.
  > Readers ask with `Subscriber::refresh()`, `Ordered::refresh()`, or `Control::refresh()`, each returning a `track::Refreshing` that resolves once the request is sent.

- "Demand is read through `demand()`": `track.demand().unused().await?` and `poll_unused` are overturned by [#7036](https://github.com/moq-dev/moq/pull/7036) (`wanted`), `group::Request` is gone, and it misses `bandwidth::Producer`. Replace with:
  > ### Demand is read through `demand()` ([#4708](https://github.com/moq-dev/moq/pull/4708), [#7036](https://github.com/moq-dev/moq/pull/7036))
  >
  > `track::Producer`'s `is_used`, `used`, `unused`, and `poll_unused`, `group::Producer`'s `used` and `unused`, and `bandwidth::Producer`'s `is_used`, `used`, `unused`, `poll_used`, and `poll_unused` moved to the handle each producer's `demand()` returns.
  > `wanted()` replaces `is_used()`, and a loop over `wanted_changed()` (or `poll_wanted_changed`), which returns the new value on each change and errors once the producer closes, replaces `used()` and `unused()`.
  > `track::Request` and `track::Requests` watch demand through their own `demand()` the same way.
  >
  > ```rust
  > // Before
  > track.used().await?;
  > track.unused().await?;
  > // After
  > let mut demand = track.demand();
  > while !demand.wanted_changed().await? {}
  > while demand.wanted_changed().await? {}
  > ```

- "`broadcast::Demand` reads like `track::Demand`": its last paragraph says `track::Demand::wanted` stays `Some` (a `bool` since [#9054](https://github.com/moq-dev/moq/pull/9054)) and names `track::Producer::abort_unused` (removed, [#9550](https://github.com/moq-dev/moq/pull/9550)). Replace that paragraph with:
  > A group a subscription or fetch handed out now keeps its track wanted until the group finishes and a reader reads its end (a range cap is not the end): until then `track::Demand::wanted` stays `true`. Drop the group, or read it to its end, to let the demand go.

- "Session stats are keyed by label, not auth root (#5731)": [#8266](https://github.com/moq-dev/moq/pull/8266) made `Handle::session` take a `stats::SessionInfo`, and [#9384](https://github.com/moq-dev/moq/pull/9384) keeps a root beside the label. Replace with:
  > ### Session stats are keyed by label ([#5731](https://github.com/moq-dev/moq/pull/5731), [#8266](https://github.com/moq-dev/moq/pull/8266), [#9384](https://github.com/moq-dev/moq/pull/9384))
  >
  > `stats::Handle::session` takes a `stats::SessionInfo` naming the session's stats label where it took the auth root; add `.with_root(root)` to keep the root it is scoped to. Pass the empty path as the label for a session without one.
  > `Session::set_tier(tier)` is `Session::retag(tier, label)`, which also moves the session to a new label; its root stays.
  > A registry reports one `SessionEntry` per tier, root, and label: `label` is new beside `root`.
  > The stats tracks key presence by label too: `[<tier>/]sessions.json` entries are keyed by label, and presence is `<label>/presence.json`.
  >
  > ```rust
  > // Before
  > let session = handle.session(&root);
  > session.set_tier(tier);
  > // After
  > let session = handle.session(SessionInfo::new(label.clone()).with_root(root));
  > session.retag(tier, label);
  > ```

- "One `origin::Route` handle replaces publications and claims": its Before column names intermediate API (`origin::Publication`, `origin::Requests`, `route_prefix`, `prepare`/`publish`, `Route::with_instance`) no release had; [#8292](https://github.com/moq-dev/moq/pull/8292) made a prefix route an `origin::Claim`, [#8063](https://github.com/moq-dev/moq/pull/8063) added a claim's exact job routes ([#10495](https://github.com/moq-dev/moq/pull/10495) gave each job its own identity), [#8293](https://github.com/moq-dev/moq/pull/8293) and [#9053](https://github.com/moq-dev/moq/pull/9053) removed `RouteInfo::{hops, is_anonymous, source}` and `Cost::{MAX, DRAIN}`, and [#9720](https://github.com/moq-dev/moq/pull/9720) renamed instance to identity. Replace with:
  > ### One `origin::Route` handle owns each publication ([#7806](https://github.com/moq-dev/moq/pull/7806), [#8292](https://github.com/moq-dev/moq/pull/8292))
  >
  > On the publishing side ownership runs origin → route → broadcast. `origin::Producer::{create_broadcast, publish, dynamic}`, `broadcast::Producer::{announce, unannounce}`, and `origin::Dynamic` are gone.
  > `origin.route(path, options)` returns an `origin::Route` that owns its broadcast. Dropping its last clone retracts it, and so does closing its broadcast; a broadcast producer alone no longer keeps it announced, so hold the route for as long as the content should stay up.
  > A prefix served on demand is an `origin::Claim`, from `origin.claim(prefix, options)`.
  >
  > | Before | After |
  > | --- | --- |
  > | `origin.publish(path, Route::default())` | `origin.route(path, RouteOptions::default())?`, then `route.broadcast()` |
  > | `origin.create_broadcast(path)?` then `broadcast.announce(route)?` | `origin.route(path, RouteOptions::hidden())?` then `route.announce()?` |
  > | `broadcast.unannounce()` | `route.withdraw()` |
  > | `Route::default().with_cost(c)` | `RouteOptions::default().with_cost(c)`, or `route.set_cost(c)?` |
  > | `origin.dynamic(prefix, route)?` | `origin.claim(prefix, RouteOptions::default())?` |
  > | `dynamic.update(route)?` | `claim.set_cost(c)?` |
  > | `dynamic.requested_broadcast().await?` (`Result`) | `claim.requested().await` (`Option`, `None` once the claim is retracted or the origin's `Driver` dropped) |
  > | `request.accept(broadcast)` | `request.serve(broadcast)` |
  >
  > A request can also be answered with an exact route of its own: `request.route(RouteOptions::hidden())?`, fill `route.broadcast()`, then `route.announce()?`. Created visible, it announces at once and answers the waiting requesters. Unless its options name an identity, it mints its own, a stream of its own: a reader that resolved the path through the claim restarts onto the job, so a remote reader should `follow(path)`, and the claim keeps its identity as its jobs start and end. Dropping a `Request` or a hidden job route before it announces refuses the request.
  > A route and a claim keep their identity across `withdraw()` and `announce()`: re-announcing continues the same stream, and a new run is a new route.
  >
  > The route metadata a reader receives is `origin::RouteInfo` (was `origin::Route`, a struct with public `hops` and `cost`). Read it with `identity()`, `cost()`, and `available()`; applications cannot build or edit one. `Route::{with_hops, with_cost, is_anonymous, source}`, the public `hops` field, `origin::Source`, and `Cost::{MAX, DRAIN}` are gone: a route's hop chain is internal, and a draining route keeps its cost and ranks last.
  >
  > ```rust
  > // Before
  > let broadcast = origin.create_broadcast("live/alice")?;
  > broadcast.create_track("catalog.json", info)?;
  > broadcast.announce(Route::default().with_cost(5))?;
  > // After
  > let route = origin.route("live/alice", RouteOptions::hidden().with_cost(5))?;
  > route.broadcast().create_track("catalog.json", info);
  > route.announce()?;
  > ```

- "Announcements are a listing; `follow` reports the path going offline ([#7678](https://github.com/moq-dev/moq/pull/7678))": its Before code is intermediate (`announce::Event::Start`/`Restart`), and [#8369](https://github.com/moq-dev/moq/pull/8369), [#8063](https://github.com/moq-dev/moq/pull/8063), and [#8375](https://github.com/moq-dev/moq/pull/8375) reshaped `routes()`, so "a hidden `origin::Routes` stream ... keeps the old five variants" is wrong. Replace with:
  > ### Announcements are a listing; `follow` tracks who serves a path ([#7678](https://github.com/moq-dev/moq/pull/7678), [#8369](https://github.com/moq-dev/moq/pull/8369))
  >
  > `origin::Consumer::announced()` lists paths: it yields `announce::Event::Present(Announce)` or `Absent(Announce)` in place of `announce::Update { prefix, captures, route, kind }`, and `announce::Kind` is gone. An `announce::Announce` carries `prefix` and `route` (an `origin::RouteInfo`); `captures` went with patterns ([#9800](https://github.com/moq-dev/moq/pull/9800)).
  > Map `Kind::Announced` to `Present` and `Kind::Retracted` to `Absent`, and drop `Kind::Updated` handling: a route's cost changing, or another identity taking the path over, keeps it present. `Absent` also reports a path this origin lost (its session closed), not only one its publisher withdrew. `announce::Event` is `#[non_exhaustive]`.
  > Resolve a listed path with `consumer.request(path, None)`, or hold `consumer.follow(path, None)?`, whose `available()` returns `Result<Option<broadcast::Consumer>, Error>`: each `Some` is the broadcast of whichever identity serves the path next, and `None` reports the path going offline (or, when pinned to an identity, another one taking it over). The first call never returns `None`. After a resolution failure, such as a handler refusing the path, the next `available()` waits for the serving route to change instead of asking the same handler again, so keep the follower rather than dropping it.
  >
  > ```rust
  > // Before
  > while let Some(update) = announced.next().await {
  >     if update.kind.is_active() {
  >         play(consumer.request_broadcast(&update.prefix).await?);
  >     }
  > }
  > // After
  > while let Some(event) = announced.next().await {
  >     if let announce::Event::Present(a) = event {
  >         let mut following = consumer.follow(&a.prefix, None)?;
  >         while let Some(broadcast) = following.available().await? {
  >             play(broadcast);
  >         }
  >     }
  > }
  > ```
  >
  > A relay or stats exporter that forwards every route change reads `consumer.routes()`, an `origin::Routes` stream of `origin::RouteEvent { kind, announce }`, where `kind` is an `origin::RouteKind`: `Start`, `Update` (cost, epoch, or availability changed in place), `Restart` (another identity serves the prefix), `End` (the origin withdrew it), or `Offline` (this origin let go of it: its session closed or every path was lost). `RouteKind` is `#[non_exhaustive]`; treat `Offline` like `End` to keep the old behavior. `RouteInfo::available()` is false while the network has lost every path to the route's origin but may recover one: the announcement stays, ranked last, and requests through it may fail until it turns available again.

- "Routes carry an instance and a per-instance epoch (#4942, [#7489](https://github.com/moq-dev/moq/pull/7489))": release had no route instance or epoch; `Route::with_instance` and `Route::instance` never shipped ([#7806](https://github.com/moq-dev/moq/pull/7806)), [#8366](https://github.com/moq-dev/moq/pull/8366) made minting a typed flag, and [#9720](https://github.com/moq-dev/moq/pull/9720) renamed `Instance` to `Identity`. Replace with:
  > ### Routes carry an identity and a per-identity epoch ([#4942](https://github.com/moq-dev/moq/pull/4942), [#7489](https://github.com/moq-dev/moq/pull/7489), [#9720](https://github.com/moq-dev/moq/pull/9720))
  >
  > Every route carries an `Identity`: non-empty text of at most 256 UTF-8 bytes naming one continuous run of group keys at its path, like a cloud instance ID that survives a reboot.
  > A route mints a random one when it is created and keeps it across withdraw, re-announce, and reconnect, so most publishers set nothing.
  > A publisher that continues its group keys across restarts may name a stable one with `RouteOptions::default().with_identity(identity, epoch)`, raising `epoch` on each run; within one identity only the highest epoch is eligible.
  > Read it with `Route::identity()`, `RouteInfo::identity()`, and `broadcast::Info::identity`; the epoch is never readable.
  > A session of moq-lite 06 or older, or moq-transport, whose wire carries no identity, mints one per announcement; `Identity::is_minted()` is true only for those. Parsing text always builds a named identity, which never equals a minted one.
  > `origin::Consumer::request(path, identity)` and `follow(path, identity)` take `None` to accept whichever identity wins the path, or an `Identity` to refuse every other one.

- "A path resolves with `request` or `follow` ([#6445](https://github.com/moq-dev/moq/pull/6445), [#7172](https://github.com/moq-dev/moq/pull/7172))": names `Pattern::literal` (gone, [#9800](https://github.com/moq-dev/moq/pull/9800)), `Prepared` (gone, [#7806](https://github.com/moq-dev/moq/pull/7806)), and `Instance` ([#9720](https://github.com/moq-dev/moq/pull/9720)), and misses `Requesting::poll_ok` taking `&mut self`. Replace with:
  > ### A path resolves with `request` or `follow` ([#6445](https://github.com/moq-dev/moq/pull/6445), [#7172](https://github.com/moq-dev/moq/pull/7172))
  >
  > | Before | After |
  > |---|---|
  > | `origin::Consumer::request_broadcast(path)` | `request(path, None)` |
  > | `origin::Consumer::routed_broadcast(path)` | `request(path, None)` to resolve one identity, or `follow(path, None)?` to follow the path across identities |
  > | `origin::Consumer::routed(path)`, then `request_broadcast(path)` | `follow(path, None)?.available().await` |
  > | `origin::Consumer::routed(path)` to read the `Route` | `announced()`, keeping the `announce::Event::Present` whose `prefix` is the path |
  >
  > `request(path, identity)` resolves one publisher identity. It owns the discovery of its path and retries as the routes covering the path change, so it no longer fails at once when no route covers the path yet: it fails with `Error::Stream(StreamError::Unroutable)` only once discovery has synced with no covering route.
  > Drop a `routed` wait or an `announced()` stream held only so a request could resolve.
  > A selected handler's explicit refusal, including a dropped `origin::Request`, is final; a request no longer waits for the routes to move after one.
  > `follow(path, identity)` returns an `origin::Following`, whose `available()` yields the broadcast each identity serving the path in turn.
  > `Requesting` is the owned task `request` returns: `Requesting::is_queued` is gone, and `poll_ok` takes `&mut self`.
  > A route updated to another identity refuses the requests its handler still holds with `StreamError::Unroutable`.

- "Request handlers are `requests()` ([#6752](https://github.com/moq-dev/moq/pull/6752))": the origin half is overturned ([#7806](https://github.com/moq-dev/moq/pull/7806), [#8292](https://github.com/moq-dev/moq/pull/8292)). Replace its body with:
  > Rename `broadcast::Producer::dynamic()`, `track::Producer::dynamic()`, and `track::Request::dynamic()` to `requests`, and their handles `broadcast::Dynamic` and `track::Dynamic` to `broadcast::Requests` and `track::Requests`.
  > `origin::Producer::dynamic(prefix, route)` and `origin::Dynamic` are `origin::Producer::claim(prefix, options)` and `origin::Claim`; see "One `origin::Route` handle owns each publication". How a `track::Requests` handler serves misses changed too: see "A track's request handler serves runs of missed groups".

- "Datagrams are their own track kind ([#7752](https://github.com/moq-dev/moq/pull/7752))": `datagram::Producer::{append, insert}` and the per-track sequence were replaced by `write(Datagram)` keyed by timestamp ([#9965](https://github.com/moq-dev/moq/pull/9965)), `moq_net::Datagram` moved to `moq_net::datagram` ([#8088](https://github.com/moq-dev/moq/pull/8088)), `create_datagrams` returns `Option` ([#9150](https://github.com/moq-dev/moq/pull/9150)), and release had no `NotFetchable`. Replace with:
  > ### Datagrams are their own track kind, keyed by timestamp ([#7752](https://github.com/moq-dev/moq/pull/7752), [#9965](https://github.com/moq-dev/moq/pull/9965))
  >
  > A stream track no longer carries datagrams. `track::Producer::{append_datagram, insert_datagram}` and `track::Subscriber/Ordered::{poll_recv_datagram, recv_datagram}` are removed; a datagram track is created and read through the broadcast, in a namespace apart from stream tracks.
  > A datagram has no sequence: `moq_net::Datagram { sequence, timestamp, payload }` is `moq_net::datagram::Datagram { timestamp, payload }`, built with `Datagram::new(timestamp, payload)` and keyed by its timestamp. Give each datagram of a track its own timestamp, and the same timestamp always the same payload. On a scale-less track pass `Timestamp::unscaled(key)`.
  >
  > ```rust
  > // Before
  > let mut track = broadcast.create_track("audio", info)?;
  > track.append_datagram(timestamp, payload)?;
  > let mut sub = consumer.track("audio")?.subscribe(None).await?;
  > let datagram = sub.recv_datagram().await?;
  > // After
  > let mut audio = broadcast
  > 	.create_datagrams("audio", datagram::Info::default().with_timescale(scale))
  > 	.expect("no live datagram track holds the name");
  > audio.write(Datagram::new(timestamp, payload))?;
  > let mut reader = consumer.datagrams("audio")?;
  > let datagram = reader.recv().await?;
  > ```
  >
  > `create_datagrams` returns `None` while a live datagram track holds the name. A `datagram::Consumer` is live from when it is created, has a priority (`set_priority`) and no ranges, and ends with `Ok(None)` on the producer's `finish`. A `broadcast::Requests` handler serves requested datagram tracks through `Requests::datagrams()`. Stats count a datagram in `datagrams` and `bytes` only, not as a group, and `stats::Content` has no `datagrams`.
  > Over moq-transport a datagram's Group ID is its timestamp's value and its Object ID is zero; stream and datagram consumers of one name keep only their own kind.

- "Each group has one writer (#6020)": groups are created from their first frame ([#9848](https://github.com/moq-dev/moq/pull/9848)) and `finish` consumes the writer ([#8276](https://github.com/moq-dev/moq/pull/8276)). Replace "`finish` now takes `&mut self`." with "`finish` takes the writer by value and returns a `group::Finished` (see "Finishing a track or group returns a `Finished` handle")." and replace the last line with:
  > `group::Producer` is `#[must_use]`, so a discarded `track.append_group(frame)?;` warns: finish the group, or hold the writer while it stays open.

- "A replacement track owns its start sequence (#5068)": overturned by start-keyed groups ([#6428](https://github.com/moq-dev/moq/pull/6428), [#8638](https://github.com/moq-dev/moq/pull/8638), [#9848](https://github.com/moq-dev/moq/pull/9848)): `append_group` no longer returns `Error::Duplicate` on a replacement, `append_datagram` is gone, and `create_group(group::Info { sequence })` no longer exists. Replace with:
  > ### A replacement track keeps its group starts moving forward
  >
  > The broadcast remembers nothing of an earlier producer of a track's name. A group's start is its first frame's timestamp, so a recreated track writing its current media time continues past the earlier producer's groups. Reusing a start corrupts the broadcast for its readers: keep starts moving forward, or publish under a new track name or identity.

- "Ending a track aborts its open groups (#6111)": `abort_unused` is gone and dropping the last producer changed ([#9550](https://github.com/moq-dev/moq/pull/9550)). Replace with:
  > ### Ending a track aborts its open groups (#6111)
  >
  > Aborting a track (`abort`) now aborts its unfinished groups with the same error, so their readers end with it and their writers fail.
  > Dropping the last `track::Producer` without a finish is covered by "`track::Producer::abort_unused` is gone: drop the producer".

- "Priorities are signed, with 0 unset (#6142)": `track::Subscription::priority` moved to each range ([#9719](https://github.com/moq-dev/moq/pull/9719)) and `group::Request` is `track::FillGroups` ([#6171](https://github.com/moq-dev/moq/pull/6171), [#9228](https://github.com/moq-dev/moq/pull/9228)). Replace its first line with:
  > `track::Info::priority`, `track::Range::priority`, `group::Fetch::priority`, and `track::FillGroups::priority()` (was `group::Request::priority()`) are `i8`, higher first, and 0 is the unset midpoint.

- "Readers at a shed frame ask a `track::Requests` handler for a flight ([#7944](https://github.com/moq-dev/moq/pull/7944))": `track::Fill` is `track::FillGroups`, whose `is_wanted` takes the group's key ([#8961](https://github.com/moq-dev/moq/pull/8961), [#9228](https://github.com/moq-dev/moq/pull/9228)). Replace its body with:
  > A reader that reaches a frame its group copy shed no longer gets `Error::Evicted` when the track has a live `track::Requests` handle: the handler receives a `track::FillGroups` of that one group from that frame (`FillGroups::start`), or from frame 0 on a compressed track, even though the group is still cached and live.
  > Accept it as usual and write from that frame, waiting on `group::Producer::ready` so its readers pace it, and stop once `FillGroups::is_wanted(key)` is false and the group's `demand()` has no reader: they left it for the live copy.
  > A handler that cannot serve old frames refuses the fill (`FillGroups::refuse_groups`, or dropping it), and the reader gets `Evicted`. A track without a handler is unchanged.

- "Group batch operations and `poll_next_frame` are crate-private ([#7874](https://github.com/moq-dev/moq/pull/7874))": `group::Consumer::poll_next_frame` is public again ([#8741](https://github.com/moq-dev/moq/pull/8741)), as in release. Replace with:
  > ### Group batch operations are crate-private ([#7874](https://github.com/moq-dev/moq/pull/7874))
  >
  > `group::Consumer::{read_frames, poll_read_frames, keep_alive}`, `frame::Buffer`, and `group::Producer::write_frames` are gone. Replace batch reads with repeated `read_frame` or `poll_read_frame` calls, or read a frame in chunks with `next_frame` (`poll_next_frame`), and batch writes with repeated `write_frame` calls. Those reads refresh cache access.

- "Socket readers start at the beginning": socket sessions ([#7883](https://github.com/moq-dev/moq/pull/7883), [#8115](https://github.com/moq-dev/moq/pull/8115)) shipped in no release and left moq-net in [#9029](https://github.com/moq-dev/moq/pull/9029) (the `tcp` half in [#8772](https://github.com/moq-dev/moq/pull/8772)); only the moq-transport half changed from release. Replace with:
  > ### moq-transport subscriptions honor explicit starts ([#7883](https://github.com/moq-dev/moq/pull/7883))
  >
  > IETF subscribers and publishers honor an explicit start on every supported draft, keeping a prefix written before the answer arrived; a draft-18 publisher used to ignore it.
  > A start at the oldest group is a filterless SUBSCRIBE on every draft, and the groups below the answer's Largest Object come from one range FETCH.
  > A SUBSCRIBE that omits the filter still joins live, so third-party readers and relay caches see no change. No API change.

- "The `async` feature is opt-in ([#7607](https://github.com/moq-dev/moq/pull/7607))": add after its first sentence:
  > Without it the `goaway`, `setup`, `server`, and `session` modules are private too, since only sessions hand out their types.

- "Authored tracks default to a zero max age ([#7729](https://github.com/moq-dev/moq/pull/7729))": release's default was `DEFAULT_MAX_AGE` (5 s), not `None`, and `Delay` never shipped. Replace with:
  > ### Authored tracks default to a zero max age ([#7729](https://github.com/moq-dev/moq/pull/7729))
  >
  > `track::Info::default()` sets `max_age` to `Some(Duration::ZERO)` instead of `DEFAULT_MAX_AGE` (5 s): a superseded group is stale as soon as its successor arrives, so readers get only the live edge; the newest group never goes stale.
  > A track that relied on history keeps a window explicitly before it is created, such as `with_max_age(Duration::from_secs(5))` for the old default or `hang::container::MAX_AGE` for media, or unlimited history with `with_max_age(None)`.
  > A relay or cache bounds what it keeps with its own pool, not the publisher's default.
  > Readers asking for history ask with a history range (`Start::Oldest` or `Start::Time`), or a `Start::Live` range whose `max` covers it.
  > The wire is unchanged: a track received without a max age reads `None`, no limit.
  >
  > ```rust
  > // Before: 5 s of history by default
  > track::Info::default();
  > // After: the same, stated explicitly
  > track::Info::default().with_max_age(Duration::from_secs(5));
  > ```

- "A legacy announcement set fits one segment ([#7624](https://github.com/moq-dev/moq/pull/7624))": drop its last sentence ("`transport::MIN_RECEIVE_WINDOW` is now one 1 MiB segment, ..."); no release had `MIN_RECEIVE_WINDOW`.

- "Receive streams are read through leases (#5878)": the poll takes a `&kio::Waiter` ([#7042](https://github.com/moq-dev/moq/pull/7042)), the example's `poll_fn` closure cannot return the borrowed lease, `poll_reset` is part of the new trait, and `transport::Stats` is `Metrics`. Replace with:
  > ### Receive streams are read through leases ([#5878](https://github.com/moq-dev/moq/pull/5878))
  >
  > `transport::poll::RecvStream` now has `poll_lease(waiter, want)`, `set_priority`, and `stop`, plus the provided `poll_reset`, `poll_read_chunk`, and `read_chunk`.
  > `poll_read`, `poll_read_buf`, `poll_closed`, `read`, `read_buf`, `closed`, `Read`, `ReadBuf`, and `RecvClosed` are gone.
  > A lease borrows the stream's unreleased bytes as a `bytes::Buf`: reading moves past bytes for good, but they keep their flow-control credit until `Lease::release()`.
  > Bytes not read stay for the next lease, `Lease::chunks()` peeks without reading, and `is_fin` replaces `closed`.
  > A transport that can only hand out chunks implements `transport::poll::Chunks` (`poll_read_chunk` and `stop`) and wraps each stream in `transport::poll::Buffered`.
  > `poll_reset` completes when the peer resets the stream, the connection closes, or the receiver evicts the stream to free a stuck window: a leasing transport must report the eviction there, since a paused group stream is watched only through it.
  >
  > ```rust
  > // Before
  > let n = stream.read(&mut buf).await?;
  > // After: the next chunk of at most `buf.len()` bytes, `None` at the end
  > let chunk = stream.read_chunk(buf.len()).await?;
  > ```
  >
  > `transport::CloseKind` gained `Evicted`, which `Error::from_transport` maps to `Error::Evicted`.
  > `transport::Metrics` gained `streams_evicted()`, and `session::Stats` the matching `streams_evicted` field.

- "moq-net owns its transport traits": misses [#7042](https://github.com/moq-dev/moq/pull/7042)'s `&self` and waiter shape, and names `transport::Stats` (renamed `Metrics` by [#6751](https://github.com/moq-dev/moq/pull/6751)). Replace with:
  > ### moq-net owns its transport traits ([#4709](https://github.com/moq-dev/moq/pull/4709), [#7042](https://github.com/moq-dev/moq/pull/7042))
  >
  > `moq_net::web_transport_trait` is gone.
  > `transport::poll::{Session, SendStream, RecvStream}` carry their own `poll_*` methods, `transport::Error`, and `transport::Metrics`, and `Error::from_transport` takes a `transport::Error`. `metrics()` defaults to reporting nothing, and a transport reports bytes moved through the `transport::Wire` it returns from `wire()`.
  > Every `Session` method takes `&self`, and every poll takes a `&kio::Waiter` in place of a `&mut Context`: register the caller's waiter directly instead of holding a `kio::Park` per handle (a backend that keeps one waker per handle can poll through a `kio::Bridge`). `SendStream::poll_closed` takes `&self`.
  > A session is no longer `Clone`: to share one you also hand to a `Client` or `Server`, wrap it in `Arc`, which implements `Session`.
  > A custom transport implements these traits and reports `address()`: `transport::Address::Uri` when its handshake carries the request URI, or `Setup` when SETUP carries it.
  >
  > ```rust
  > impl moq_net::transport::poll::Session for MySession {
  > 	fn address(&self) -> moq_net::transport::Address {
  > 		moq_net::transport::Address::Uri
  > 	}
  > 	fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<Self::RecvStream, Self::Error>> {
  > 		self.inner.poll_accept_uni(waiter)
  > 	}
  > 	// poll_accept_bi, poll_open_uni, ...
  > }
  > ```

- "Custom transports open and send with `SendOptions` (#5770, #5872)": the signatures take `&self` and a waiter ([#7042](https://github.com/moq-dev/moq/pull/7042)). Replace the code block with:
  > ```rust
  > fn poll_open_uni(
  > 	&self,
  > 	waiter: &kio::Waiter,
  > 	options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
  > ) -> Poll<Result<Self::SendStream, Self::Error>> { ... }
  >
  > fn send_datagram(
  > 	&self,
  > 	payload: Bytes,
  > 	options: SendOptions<'_, <Self::SendStream as SendStream>::Group>,
  > ) -> Result<(), Self::Error> { ... }
  > ```

- "Custom transports declare send groups (#5711)": in its code block, replace `fn send_group(&mut self, _priority: i64) -> Option<Ungrouped> { None }` with `fn send_group(&self, _priority: i64) -> Option<Ungrouped> { None }` ([#7042](https://github.com/moq-dev/moq/pull/7042)).

- "Sessions box their transport (#6176)": names `Server::accept_request`, renamed `handshake` by [#8959](https://github.com/moq-dev/moq/pull/8959), and "on native" (WASM is gone, [#7475](https://github.com/moq-dev/moq/pull/7475)). Replace with:
  > ### Sessions box their transport (#6176)
  >
  > `Driver` and `server::Handshake` lose their transport type parameter: write `moq_net::Driver` and `moq_net::server::Handshake`.
  > `Client::connect_lite`, `Server::accept_lite`, and `Server::accept_request_lite` are gone; call `connect`, `accept`, or `handshake` (was `accept_request`), which accept every ALPN.
  > Every session takes a `transport::poll::Boxable` transport: the session, its streams, send groups, and errors are `Send + Sync`.
  > A `!Send` transport wraps itself in a type that checks the thread on use, such as `moq_uring::transport::Local`.
  > `Client::connect` returns `impl Future`, and `Server::handshake` a `server::Accept`, so call them as before with `.await`.

- "One lifecycle vocabulary ([#6750](https://github.com/moq-dev/moq/pull/6750))": the session-close error is `Error::Session(SessionError::Cancel)` since [#7081](https://github.com/moq-dev/moq/pull/7081), and `track::Producer::end()` never shipped (release had `final_sequence()`, see "Track ends use positions"). Replace its third line with:

  > A session closing, locally or by its peer, ends the tracks, open groups, and fetches it received with `Error::Session(SessionError::Cancel)` instead of a clean end: treat it as the session going away.

  and delete its last line ("`track::Producer::end()` is `finished()`.").

- "Track ends use positions": `end()` was renamed again ([#6750](https://github.com/moq-dev/moq/pull/6750)). Replace "`Producer::final_sequence()` is `end()` and returns `Option<Position>`" with "`Producer::final_sequence()` is `finished()` and returns `Option<Position>`".

- "Building a `Path` refuses empty segments ([#6648](https://github.com/moq-dev/moq/pull/6648))": origin entry points report `Error::Path(path::Error::EmptySegment)`, not `Error::EmptySegment` ([#8088](https://github.com/moq-dev/moq/pull/8088)); it misses [#7037](https://github.com/moq-dev/moq/pull/7037)'s escape rule; and `path::TooLong` and `Path::from_escaped` were never in a release. Replace with:
  > ### Building a `Path` refuses non-canonical spellings ([#6648](https://github.com/moq-dev/moq/pull/6648), [#7037](https://github.com/moq-dev/moq/pull/7037))
  >
  > `Path::new`, `Relative::new`, and `TryFrom` fail with `path::Error::EmptySegment` on a leading, trailing, or doubled `/` instead of collapsing or trimming it, and with `path::Error::InvalidEscape` on a `\` before anything but `\` or `/`, so a path has one spelling; the empty path is still the root. Origin entry points report these as `Error::Path(..)`, and `Path::from_static` panics on them.
  > Pass a prefix without a trailing `/`: `Path::from_static("room")` covers `room/cam`. Spell references without boundary slashes (`./source`, not `./source/`), escape a literal `\` as `\\`, and build a path from pieces with `Path::join` rather than `format!`, since an empty piece is the root and adds no segment.
  > `Path::head(n)` returns the path's first `n` segments.
  > moq-lite decoding, on every version, refuses a path with an empty segment or a lone `\` as a protocol violation, and moq-transport decoding refuses a namespace field ending in `/`, which escapes to one.

- "moq-transport drafts 14 through 17, 19, and 21 are removed ([moq-dev/moq#6753](https://github.com/moq-dev/moq/pull/6753), [moq-dev/moq#6754](https://github.com/moq-dev/moq/pull/6754))": `ietf::Version::*` was never nameable (the `ietf` module was private, and `Version` is opaque since [#8959](https://github.com/moq-dev/moq/pull/8959)), release had no `session::Limits`, and draft 23 is missing. Replace with:
  > ### moq-transport drafts 14 through 17, 19, and 21 are removed ([#6753](https://github.com/moq-dev/moq/pull/6753), [#6754](https://github.com/moq-dev/moq/pull/6754))
  >
  > The `moq-transport-14` through `-17`, `-19`, and `-21` versions no longer parse, their ALPNs are neither offered nor accepted, and a peer offering only those versions, by ALPN or in the moql SETUP, fails the handshake.
  > Peers must speak moq-transport draft 18, 20, or 22, or moq-lite. `Versions::all()` (the default) offers those and moq-lite 01 through 07; `moq-transport-23` is opt-in, named explicitly.
  > The moql SETUP (no ALPN, or `moql`) now negotiates only moq-lite versions.

- "`Path` and `Relative` have no lifetime": its `AsPath` bullet names `publish` and `create_broadcast`, gone since [#7806](https://github.com/moq-dev/moq/pull/7806). Replace "such as `publish`, `create_broadcast`, `scope`, `mount`, and `request`" with "such as `route`, `claim`, `scope`, `mount`, `request`, and `follow`".

- "Names say one thing ([#6751](https://github.com/moq-dev/moq/pull/6751))": several rows rename API no release had. Delete the `Session::bandwidth()`, `Client::with_bandwidth`, `auth::Auth`, and `transport::Stats` rows (release had none of them; `transport::Metrics` is in "moq-net owns its transport traits"), and delete the three paragraphs after the table (`group::Demand` is new since release and is in "Demand is read through `demand()`"; the `transport::Metrics` and `StatsUnavailable` text describes traits release never had).

- "Exports without a consumer are gone": three bullets are wrong at HEAD: [#8266](https://github.com/moq-dev/moq/pull/8266) removed `Version::{code, from_code}` and [#8959](https://github.com/moq-dev/moq/pull/8959) made `Version` opaque; [#7607](https://github.com/moq-dev/moq/pull/7607) restored `frame::Consumer::poll_read_all`; `frame::Buffer` is in "Group batch operations are crate-private". Replace the `Version`, `Server::with_origin`, `frame::Consumer::poll_read_all`, and `frame::Buffer` bullets with:
  > - `Version::{names, from_alpn, is_ietf, code, from_code}`: `Version` is an opaque struct, no longer an enum with `Lite` and `Ietf` variants. List versions with `Version::ALL` or `Versions::all().iter()`, parse a name such as `"moq-lite-06"` with `str::parse::<Version>()`, compare `alpn()` yourself, and use `!is_lite()` for `is_ietf()`.
  > - `Client::with_origin(origin)` and `Server::with_origin(origin)`: call `with_publisher(&origin).with_subscriber(origin)`.

- "IETF whole-group FETCH answers name the requested group ([#6199](https://github.com/moq-dev/moq/issues/6199))": drafts 14 through 17 are gone. Replace "On moq-transport drafts 14 through 18" with "On moq-transport draft 18".

- "Ranges filter each subscriber's reads (#5929)": drop its last sentence. `set_groups` became `with_range` ([#6138](https://github.com/moq-dev/moq/pull/6138)), which is crate-private since [#10682](https://github.com/moq-dev/moq/pull/10682).

- "`largest()` reports only upstream state, within a reader's `set_groups` bounds": rename the heading to "`largest()` reports only upstream state" and drop the `set_groups` bounds from the body: `set_groups` became `with_range` ([#6138](https://github.com/moq-dev/moq/pull/6138)), which is crate-private since [#10682](https://github.com/moq-dev/moq/pull/10682).

- "A client session asks only about what its readers watch (#6165)": `origin::Producer::peer()` and `upstream()` are `with_link(origin::Link::Peer)` and `with_link(origin::Link::Upstream)` ([#6470](https://github.com/moq-dev/moq/pull/6470)). Replace "a client fed into a `Producer::peer` or `Producer::upstream` handle" with "a client fed into an origin handle `with_link(origin::Link::Peer)` or `with_link(origin::Link::Upstream)`", and "should feed its client session `origin.upstream()` (or `peer()`)" with "should feed its client session `origin.with_link(origin::Link::Upstream)` (or `Link::Peer`)".

- "A track is timed or untimed": `Frame.timestamp`, `frame::Info.timestamp`, and `Datagram.timestamp` are a required `Timestamp` again ([#8638](https://github.com/moq-dev/moq/pull/8638)), as in release. Replace with:
  > ### A track is timed or untimed
  >
  > `track::Info.timescale` is `Option<Timescale>`, `None` for an untimed track, and an undeclared timescale no longer defaults to milliseconds; `Timescale` has no `Default`.
  > `group::{Producer, Consumer}::timescale()` return `Option<Timescale>`.
  > A frame or datagram on an untimed track still carries a `Timestamp`: `Timestamp::unscaled(key)`, its group's key with no scale, whose `scale()` is `None`.
  > A write whose timedness does not match its track fails with `TimestampMismatch`.
  > Tracks from moq-lite before 07 and moq-transport without `ID_TIMESCALE` arrive untimed instead of stamped with their arrival time.
  > To keep millisecond timestamps, pass `track::Info::default().with_timescale(Timescale::MILLI)` to `create_track`.

- "Data publishes keep optional timestamps": `moq_net::Timed` is gone ([#8638](https://github.com/moq-dev/moq/pull/8638)). Replace with:
  > ### `Timed` moved to moq-json ([#5560](https://github.com/moq-dev/moq/pull/5560), [#8638](https://github.com/moq-dev/moq/pull/8638))
  >
  > `moq_net::Timed` is removed. Use `moq_json::Timed { value, at }`, which has no clock type parameter and a required `at: Timestamp`: replace `Timed::from(v).at(t)` with `Timed::new(v, t)`.
  > On an untimed track `at` is `Timestamp::unscaled(key)`, the group key.

- "Timestamps stop at 2^61 - 1 (#6168)": since [#9954](https://github.com/moq-dev/moq/pull/9954) lite-05/06 copies carry no timestamps, so the stated reason is stale. Replace "the most lite-05/06 can carry as a group's first frame" with "the most every wire version can carry", and "A received timestamp past it fails the group as a malformed track." stays.

- "A bare track handle is not demand (#5820)": `track.query()` is `track.info()` ([#6751](https://github.com/moq-dev/moq/pull/6751)). Replace "such as `track.subscribe(None)` or `track.query()` to only learn its info" with "such as `track.subscribe(None)` or `track.info()` to only learn its info".

- "Dynamic broadcasts see requests when they are made (#5820)": release's method was `broadcast::Dynamic::requested_track`, now `broadcast::Requests::requested_track` ([#6752](https://github.com/moq-dev/moq/pull/6752)). Replace "`broadcast::Producer::requested_track` yields it" with "`broadcast::Requests::requested_track` (was `broadcast::Dynamic::requested_track`) yields it".

- "`cache::Pool::gc` takes a waiter": `gc` is `poll` ([#6470](https://github.com/moq-dev/moq/pull/6470)). Replace with:
  > ### `cache::Pool::gc` is `poll`, and takes a waiter
  >
  > Call `pool.poll(now, &waiter)` where you called `pool.gc(now)`, and call it again when the waiter wakes, since a parked read can arm an earlier deadline than the one returned.

- "Broadcast `abort` is removed (#4152)": `broadcast::Dynamic` is `broadcast::Requests` ([#6752](https://github.com/moq-dev/moq/pull/6752)). Replace "`closed()` on `Consumer` and `Dynamic` returns `()`" with "`closed()` on `broadcast::Consumer` and `broadcast::Requests` (was `Dynamic`) returns `()`".

- Error variants [#10682](https://github.com/moq-dev/moq/pull/10682) folded: in the `## Unreleased` text, write `Error::TimestampMismatch` as `Error::Stream(StreamError::TimestampMismatch)` (the `rescale` note and the untimed-track subscribe note), `Error::Unroutable` as `Error::Stream(StreamError::Unroutable)` (the `Prepared` publish note and the `request(path, instance)` note), and `Error::NavigationSegment` as `Error::Path(path::Error::Navigation)`.

### Missing notes

#### Groups are keyed by their start and created from their first frame ([#8638](https://github.com/moq-dev/moq/pull/8638), [#9848](https://github.com/moq-dev/moq/pull/9848), [#9967](https://github.com/moq-dev/moq/pull/9967))

A group's identity is where it starts in its track's timescale, not a sequence number: `group::Info { sequence }` is `group::Info { start }`, so `group.sequence` (through `Deref`) is `group.start`, and `track::Consumer::fetch_group(key, ..)` names a start. Keys can skip. A group a local producer writes starts at its first frame's timestamp, so every write takes a whole `frame::Frame` and a group is created with its first frame:

| Before | After |
| --- | --- |
| `track.append_group()?` then `group.write_frame(ts, data)?` | `track.append_group(Frame::new(ts, data))?` |
| `track.create_group(group::Info { sequence })?` | `track.create_group(Frame::new(ts, data))?` |
| `track.write_frame(ts, data)?` | `track.write_frame(Frame::new(ts, data))?` |
| `group.write_frame(ts, data)?` | `group.write_frame(Frame::new(ts, data))?` |

```rust
use moq_net::frame::Frame;

let mut group = track.append_group(Frame::new(keyframe_ts, keyframe))?;
group.write_frame(Frame::new(delta_ts, delta))?;
group.finish()?;
```

To stream a large first frame, `track::Producer::{append_frame, create_frame}` take a `frame::Info` and return a `frame::Producer`, whose `finish` hands back the group.
Starts strictly increase along `append_group`: one at or below a held group's start fails with `Error::Stream(StreamError::TimestampMismatch)`, and it skips every start below it the producer never created. `create_group` may create out of order, and replaces a group already at that start; `claim_group(frame)` creates it unless a live group holds the start, returning `None` then. Neither says anything about the gaps they leave: declare one with `skip_groups(range)` or `drop_groups(range)`, or serve it from a `requests()` handler. Creating a skipped start fails with `Error::Skipped`.
A scale-less track (no `timescale`) has no time: pass `Timestamp::unscaled(key)` as each frame's timestamp, every frame of a group carrying its group's key, with keys increasing as sequences did.
`Error::Stream(StreamError::NotSupported)` now resets a moq-lite stream with the new `NOT_SUPPORTED` code (`0x30`, `StreamError::NotSupported`) instead of `INTERNAL`; an older peer reads it as an unknown code.

`Timestamp` changes:

- `scale()` returns `Option<Timescale>`, `None` for `Timestamp::unscaled(key)`.
- `convert`, `as_scale`, `as_secs`, `as_millis`, `as_micros`, and `as_nanos` return `Result<_, TimeOverflow>`, failing on an unscaled timestamp; `Duration::from(ts)` is `Duration::try_from(ts)?`.
- `Timestamp` has no `Ord`: its `PartialOrd` compares across scales and leaves scaled and unscaled unordered. Replace `.max()`, `.min()`, and `.sort()` with `partial_cmp` or `sort_by`.
- `Timestamp::now()` is removed: stamp frames from your own clock, such as the media's presentation time.

#### A group's timestamps never decrease ([#9794](https://github.com/moq-dev/moq/pull/9794))

Writing a timed frame below its group's previous frame fails with `Error::Stream(StreamError::TimestampMismatch)`. Stamp frames in decode order: a stream with B-frames stamps decode time and carries presentation time in its payload. `group::Producer::latest()` returns the highest timestamp written so far.

#### `track::Position` is built with constructors ([#8638](https://github.com/moq-dev/moq/pull/8638), [#8931](https://github.com/moq-dev/moq/pull/8931))

`track::Position` is `#[non_exhaustive]`: replace a `Position { group, frame }` literal with `Position::new(group, frame)`, or `Position::group(group)` for a group's first frame.
`Position::after`, `after_group`, and `group_end` are removed: `after(g, f)` is `Position::new(g, f + 1)`, and `after_group(g)` is `Position::group(g + 1)`.
`group_end()` bounded a reader's groups; end the subscription's range at the last group to read (`Range::with_end`) instead.

#### `set_groups` is removed and `set_frames` is `with_range` ([#6138](https://github.com/moq-dev/moq/pull/6138))

`track::Subscriber::set_groups` and `track::Ordered::set_groups` are removed; nothing public narrows a reader in place ([#10682](https://github.com/moq-dev/moq/pull/10682) made their `with_range` replacement crate-private). To skip groups below a floor, filter `group.start` in the read loop, which keeps the subscription's live range and age budget; set the subscription's `ranges` (`update`) only to change what is requested, such as asking for history. `group::Consumer::set_frames` is `group::Consumer::with_range`.

```rust
// Before
subscriber.set_groups(5..);
// After
while let Some(group) = subscriber.recv_group().await? {
	if group.start < 5 {
		continue;
	}
	// ...
}
```

#### A backlog is read newest first ([#9529](https://github.com/moq-dev/moq/pull/9529))

`track::Subscriber::recv_group` (and `poll_recv_group`) holding several groups, such as a backlog or a replayed cache, now returns them in its range's `Order`, newest first by default (`Order::Descending`), where it returned them in arrival order. A reader that keeps up sees no change. To read oldest first, set `order: Order::Ascending` on the range (`Range::with_order(Order::Ascending)`), or read in key order with `ordered()`.
A moq-lite publisher sends held groups in the subscriber's order; lite-06 cannot carry ascending, so a lite-06 subscriber gets them newest first.

#### Finishing a track or group returns a `Finished` handle ([#8276](https://github.com/moq-dev/moq/pull/8276))

`group::Producer::finish` and `track::Producer::finish` take the producer by value and return `Result<group::Finished>` and `Result<track::Finished>`, where they took `&self` and returned `Result<()>`.
A finished handle can still be read (`consume`), and a `group::Finished` given up (`abort`); a `track::Finished` can also create an older group below the end (`create_group`, `create_frame`), `subscribe`, and serve `requests()`. Call these on the returned handle where you called them on the producer after finishing.
`track::Finished` is `#[must_use]`: dropping the last handle releases the track, so new readers no longer find it. Hold it for as long as late readers should.
A `track::Producer` is `Clone`: to finish while keeping a handle, finish a clone; the kept one refuses groups at or past the end with `Error::Closed`.

```rust
// Before
track.finish()?;
group.finish()?;
// After
let track = track.finish()?; // hold while late readers should find it
group.finish()?;
```

#### `track::Producer::abort_unused` is gone ([#9550](https://github.com/moq-dev/moq/pull/9550))

`track::Producer::abort_unused(err)`, which aborted a track nobody used and handed the producer back otherwise, is removed, and nothing replaces its conditional abort: a reader may join between an idle notification and the drop. Where delivery must continue uninterrupted, keep the producer and pause work while `demand()` reports it unwanted. Otherwise drop the producer, and delete the `Err(producer)` retry loop.
Dropping the last `track::Producer` without a finish now ends the track cleanly at its live edge while no reader wants it, where it used to abort with `Error::Dropped`. While a reader still wants a track a request served, the broadcast's live `requests()` handler is asked for it again and its open groups end with `Error::Old`; a track `create_track` made, or one with no handler, ends the reader with `Error::Dropped` (`Error::Stream(StreamError::Unroutable)` once its broadcast closed).
A re-requested track accepted with an `Info` other than the one it was first accepted with aborts with `Error::MalformedTrack`.

#### A track's request handler serves runs of missed groups ([#6171](https://github.com/moq-dev/moq/pull/6171), [#8017](https://github.com/moq-dev/moq/pull/8017), [#9228](https://github.com/moq-dev/moq/pull/9228))

`track::Dynamic::requested_group()`, which yielded one `group::Request` per missed group, is `track::Requests::requested_fill()`, which yields a `track::FillGroups`: a run of group keys readers miss, from `start()` (group and frame) to the exclusive `end()`. `group::Request` is gone.
Serve a fill one group at a time: `accept(key, info)` inserts that group and returns `Result<Option<group::Producer>>` (`None` if it was already answered or cached), `drop_groups(range)` says the source no longer has those groups, and `refuse_groups(range, err)` fails the readers waiting now without recording a loss. `priority()` and `order()` follow the readers as they change, and `frame_start(key)` replaces `group::Request::frame_start()`.
Loop on `while let Some(key) = fill.wanted_changed().await`, which yields the next group once the one served before reached a reader, so a handler writes at its fastest reader's pace and a bounded cache never evicts a group before it is read. `wanted()` names the next group owed without waiting. Serve the fills you take concurrently, since each waits on its own readers, and don't block that loop on `group::Producer::ready`: a reader reading in another order picks a group up but reads none of it until its older groups arrive. Dropping a fill names what is left dropped while a reader still waits.

```rust
// Before
while let Ok(request) = dynamic.requested_group().await {
    let group = request.accept(None)?;
    serve(request.sequence(), group);
}
// After
while let Ok(mut fill) = requests.requested_fill().await {
    spawn(async move {
        while let Some(key) = fill.wanted_changed().await {
            match fill.accept(key, None) {
                Ok(Some(group)) => serve(key, group),
                Ok(None) => {}
                Err(_) => fill.drop_groups(key..key + 1),
            }
        }
    });
}
```

#### `Fetch` and groups start at a group's first frame ([#6465](https://github.com/moq-dev/moq/pull/6465))

A group is the unit of decodability, so nothing public starts one partway: `group::Fetch::frame_start` and `with_frame_start` and `group::Producer::start_at` are gone. Fetch the whole group and skip frames locally with `group::Consumer::with_range(n..)`. A handler that serves a peer's partial request reads where to start from `FillGroups::frame_start(key)`, and `FillGroups::accept` starts the group there.

#### Scopes, grants, and stats exclusions take prefixes ([#9251](https://github.com/moq-dev/moq/pull/9251), [#9800](https://github.com/moq-dev/moq/pull/9800))

Scopes are path prefixes, not wildcard patterns. `moq_net::{Pattern, Patterns, InvalidPattern}` are gone; use `moq_net::{Prefix, Prefixes, InvalidPrefix}` (also under `moq_net::path`), and `moq_net::path::parts` to split a path into its decoded parts. A `Prefix` covers a path and every path beneath it, the empty prefix covers everything, and parsing one holding a `*` fails with `InvalidPrefix::Wildcard`.

- `origin::{Producer, Consumer}::scope(root, &prefixes)` takes `&Prefixes`, and `allowed()` returns `Prefixes`. For a shape a prefix cannot express, such as `*/camera` or `**/*.chat`, a discovery scope can use the enclosing prefix and filter `announce.prefix` yourself; an authorization scope must list each authorized prefix instead, since the enclosing prefix grants requests and publishing on its whole subtree.
- `announce::Announce` has no `captures`: derive what they held from `announce.prefix`.
- A path holding `*` fails with `Error::Path(path::Error::Wildcard)`, which carries no `InvalidPattern`.
- `stats::Config::with_exclude` takes a `Prefix`, and `stats::Config::exclude` is `Prefixes`.
- `request` and `follow` refuse a path whose rooted form exceeds 32 segments with `Error::BoundsExceeded`.

```rust
// Before
let scoped = origin.scope("room", &Patterns::from(Pattern::subtree("live")?))?;
let everything = Patterns::from(Pattern::all());
// After
let scoped = origin.scope("room", &Prefixes::from("live".parse::<Prefix>()?))?;
let everything = Prefixes::all();
```

#### `announced()` lists only routes in scope ([#7266](https://github.com/moq-dev/moq/pull/7266))

`origin::Consumer::announced()` and `routes()` report only routes at or beneath the consumer's scope. A route above it, such as a prefix route at `room` seen by a consumer scoped to `room/lobby`, is no longer listed, though requests still resolve through it.
Code that routes requests or forwards announcements asks for every route that could serve a path in scope with `consumer.covering()`. A consumer rooted at the origin root with no narrower scope sees no difference.

#### `Path::parts` never splits at an escaped `/` ([#8962](https://github.com/moq-dev/moq/pull/8962))

A `\/` in a path is part of its segment, not a separator, so `Path::parts`, `head`, `has_prefix`, `strip_prefix`, and relative resolution give different results for a path holding one; a path without `\` is unchanged.
`Path::parts` returns the named `path::Parts` iterator.
Code that split a broadcast path by hand at `/` uses `Path::parts` (or `path::parts` on a `&str`), and `path::unescape` to read a segment's content.
A prefix naming a moq-transport namespace field that holds `/` escapes it, as in `room/a\/b`.

#### Creating a track whose name is taken returns `None` ([#9150](https://github.com/moq-dev/moq/pull/9150))

`broadcast::Producer::create_track` and `reserve_track` return `Option` instead of `Result`: `None` while a live track holds the name, where they failed with `Error::Duplicate`. `unique_track` returns its `track::Producer` directly.

```rust
// Before
let track = broadcast.create_track("video", info)?;
// After
let track = broadcast.create_track("video", info).ok_or(Error::Duplicate)?;
```

#### Origin links, roles, the route hold, and a route's source ([#6470](https://github.com/moq-dev/moq/pull/6470), [#9053](https://github.com/moq-dev/moq/pull/9053), [#9477](https://github.com/moq-dev/moq/pull/9477))

`origin::Producer::peer()` is `with_link(origin::Link::Peer)`, and `upstream()` is `with_link(origin::Link::Upstream)`. The last call wins, so a `Peer` link no longer leaves an upstream handle upstream.
`moq_net::Role` is `moq_net::setup::Role`.
`origin::Config::update_hold` and `origin::DEFAULT_UPDATE_HOLD` are no longer public: the hold stays 300 ms, and only a route that arrived over a hop chain (moq-lite 03 to 06, moq-transport) waits it out. Drop any assignment to the field.
`origin::Source` and `Route::source()` are gone. To handle each broadcast once, on the node that ingests it, read `origin::Consumer::local()`, which hides every route a peer or upstream announced, including one announced in-process through a `Link::Peer` or `Link::Upstream` handle. To tell which session a route entered through, read `origin::RouteInfo::peer_node()`: the `NodeId` that session assigned its peer (what `Session::peer_node()` reports) when a session landed the route on a `Link::Peer` or `Link::Upstream` origin, else `None`. It attributes sessions and is not a local-only filter: a route announced in-process through a peer handle reads `None` too.

#### An origin has a Node ID, not a `Hop` ([#8007](https://github.com/moq-dev/moq/pull/8007), [#8959](https://github.com/moq-dev/moq/pull/8959), [#9467](https://github.com/moq-dev/moq/pull/9467), [#9477](https://github.com/moq-dev/moq/pull/9477))

`Hop`, `Hops`, `InvalidHop`, and `origin::HopLimit` are gone. Every node id is a `moq_net::NodeId`, which is never 0 (`NodeId::new(u64) -> Option<NodeId>`, `NodeId::get()`, and `From` both ways with `NonZeroU64`). An origin's is random for each run.

| Before | After |
| --- | --- |
| `origin::Config::new(Hop::new(id)?)`, `Config::new(Hop::random())`, `Config::from(hop)` | `origin::Config::default()`, which mints a random Node ID per `Producer` |
| `config.hop` | none: a Node ID kept across runs would merge them on moq-lite-07 |
| `config.max_hops = HopLimit::new(n)?` | `config.max_hops = NonZeroUsize::new(n).context(..)?`; above 32 acts as 32 |
| `origin.hop().id()` (`Producer` or `Consumer`) | `origin.node().get()` |
| `Client::with_peer_hop(hop)`, `server::Handshake::with_peer_hop(hop)` | `with_peer_node(NodeId)` |
| `server::Handshake::peer_hop()` (`Option<Hop>`) | `declared_node()` (`Option<NodeId>`): the id the peer declared for itself |
| none | `Session::peer_node()` (`NodeId`): the id this end assigned the peer, pinned by `with_peer_node` or random per session |

A route's hop chain is no longer readable (see `origin::RouteInfo`).

#### `Version` is opaque ([#8959](https://github.com/moq-dev/moq/pull/8959))

`Version` is a struct: `Version::Lite(_)` and `Version::Ietf(_)` are gone. Replace `matches!(v, Version::Lite(_))` with `v.is_lite()`, and a check for one draft with `v.as_str()` (not `v.alpn()`: lite-01 and lite-02 share an ALPN). `Version::ALL` lists every version this crate speaks.

#### A server bounds each accept with one deadline ([#8003](https://github.com/moq-dev/moq/pull/8003), [#8959](https://github.com/moq-dev/moq/pull/8959))

`Server` bounds each accept, from SETUP through the caller's admission and, on moq-lite 01/02, the SETUP reply, closing a connection that overruns it with `Error::Timeout`'s code. The default is `server::DEFAULT_TIMEOUT` (30 s), where release waited forever: call `Server::with_timeout(None)` to keep that.
`Server::accept_request` is `Server::handshake`, returning a `server::Accept`: `.await` it as before, or `poll` it. A caller that runs a transport handshake first computes `Server::deadline(arrived)`, bounds that handshake by it, and passes it on with `Accept::with_deadline`.
Race your admission decision against `Handshake::expired()` (or `poll_expired`), which refuses the session with the timeout once the deadline passes; `Handshake::ok` past the deadline fails with `Error::Timeout`.

#### A clean session close is `Error::Cancel` ([#6498](https://github.com/moq-dev/moq/pull/6498))

`Session::closed()`, and the error from `Session::close()`, is `Error::Cancel` for every clean close, whichever side closed, where a peer's clean close read as `Error::Session(SessionError::Cancel)`. When this side closed the session, `closed()` reports this side's reason: the `abort` error, or the protocol failure that ended it.

#### `Error::SessionClosed` and `SessionError::KeyValueFormatting` are gone ([#6482](https://github.com/moq-dev/moq/pull/6482), [#8955](https://github.com/moq-dev/moq/pull/8955))

Nothing produces `Error::SessionClosed`: a group cut because its session closed reads `Error::Session(SessionError::Cancel)` (see "One lifecycle vocabulary"). Drop its arm.
`SessionError::KeyValueFormatting` is removed: a peer closing with that code (0x4) reads as `SessionError::Unknown(0x4)`. Drop its arm.
Rather than matching variants, ask `Error::retry()`, which returns a `Retry`: `Same` (the source failed to deliver, so asking again may succeed), `Reroute` (only another route continues it), or `Never` (the answer judged the request, so it repeats).

#### GOAWAY is sent with `Session::goaway` ([#8954](https://github.com/moq-dev/moq/pull/8954))

`Session::drain()` and `goaway::Producer` are removed: replace `session.drain().send(goaway)?` with `session.goaway(goaway)?`.
`goaway::Goaway::with_timeout` takes `Option<Duration>`: `with_timeout(d)` is `with_timeout(Some(d))`, and a former `with_timeout(Duration::ZERO)`, which meant no deadline, is `with_timeout(None)`, since `Some(Duration::ZERO)` now closes at once.

#### Custom send streams mint offsets and reset at one ([#8739](https://github.com/moq-dev/moq/pull/8739), [#8845](https://github.com/moq-dev/moq/pull/8845), [#9565](https://github.com/moq-dev/moq/pull/9565))

A `transport::poll::SendStream` implementation declares `type Offset` and implements `offset()`, the position just past every byte written, and the required `reset_at(&offset, code)`: deliver every byte before `offset`, then reset (RESET\_STREAM\_AT), or hold a plain reset until those bytes are acknowledged. A transport that can do neither still keeps the bytes before `offset`: calling `reset` instead loses a moq-lite-07 group's header.
`poll_acked(waiter, &offset)` reports when those bytes reached the peer; its default, for a transport that cannot see acknowledgments, is ready at once.
A `transport::poll::Session` whose `reset_at` survives to the peer's reader (raw QUIC with RESET\_STREAM\_AT negotiated) returns `true` from `reliable_reset`, which defaults to `false`. A wrapper around another transport forwards both.
`Boxable` also requires `Offset: Send + Sync`.

```rust
type Offset = ();
fn offset(&self) -> Self::Offset {}
fn reset_at(&mut self, _offset: &(), code: u32) { self.reset(code) }
```

#### Egress counts what the peer received ([#8660](https://github.com/moq-dev/moq/pull/8660), [#8845](https://github.com/moq-dev/moq/pull/8845))

A session's egress `bytes` and `frames` stats count payload once the transport reports it acknowledged (or, over qmux's TCP, taken by the link), not when the stream accepted it, so a reset or lost session no longer counts what it discarded. Egress datagrams count once the transport accepts them. In-process readers still count on read.

#### Stats frames drop the legacy counter names ([#8922](https://github.com/moq-dev/moq/pull/8922))

A stats frame no longer writes the duplicate `announced`, `announced_closed`, `broadcasts`, `broadcasts_closed`, `subscriptions`, `subscriptions_closed`, `sessions`, and `sessions_closed` fields, and `stats::Traffic` and `stats::Presence` no longer read them.
A reader of the old names reads `announces_started` / `announces_ended`, `broadcasts_started` / `broadcasts_ended`, `subscriptions_started` / `subscriptions_ended`, and `sessions_started` / `sessions_ended`. Release already writes both, so a new reader reads an old relay.

#### Stats reports take the time, and tiers name no track ([#6428](https://github.com/moq-dev/moq/pull/6428), [#8266](https://github.com/moq-dev/moq/pull/8266))

`stats::Registry::report(&mut report)` is `report(&mut report, now)`, with `now` usually `moq_net::time::Instant::now()`.
`stats::Tier::track_name` is removed: build stats track names with `moq_stats::group_track`.

#### Origin caches use `None` for no ceiling ([#8265](https://github.com/moq-dev/moq/pull/8265))

`origin::Config::cache_duration` and `broadcast::Info::cache_duration` are `Option<Duration>`, `None` (the default) imposing no ceiling. Replace `Duration::MAX` with `None`, and wrap a bound in `Some(..)`.

#### A group has no size cap; a reader behind its shed front gets `Evicted` ([#6993](https://github.com/moq-dev/moq/pull/6993))

A group copy keeps its newest 32 MiB, less under cache pressure, and sheds whole frames from its front to stay there, instead of aborting the group with `GroupTooLarge` once it passes a size limit.
A reader that reaches a shed frame gets `Error::Evicted`, unless the track's `track::Requests` handler serves it a flight; treat it as the loss of that group.
`GroupTooLarge` remains only for a write that shedding cannot make room for, and a frame declaring more than 32 MiB is `Error::Stream(StreamError::FrameTooLarge)`.
`group::MAX_GROUP_FRAMES` and `group::MAX_CACHE_BYTES` are removed; keep your own limit if you used them.

#### `time::Instant` is `kio::clock::Instant` ([#5681](https://github.com/moq-dev/moq/pull/5681), [#7027](https://github.com/moq-dev/moq/pull/7027), [#8220](https://github.com/moq-dev/moq/pull/8220))

`moq_net::time::Instant`, which every poll driver, cache, and stamp takes, is `kio::clock::Instant` instead of `std::time::Instant`.
Read the clock with `Instant::now()`, and convert at a std boundary with `Instant::from_std(at)` and `instant.into_std()`.
It has no `+` or `-` with a `Duration`: use `checked_add` (`None` past the clock's range), `saturating_add`, `checked_sub`, or `saturating_sub`. Subtracting two instants still gives a `Duration`, saturating at zero.

```rust
// Before
let deadline = std::time::Instant::now() + timeout;
// After
let deadline = moq_net::time::Instant::now().saturating_add(timeout);
```

#### `moq_net::bytes` and `moq_net::kio` are no longer re-exported ([#8247](https://github.com/moq-dev/moq/pull/8247))

Depend on `bytes` 1 and on the `kio` release moq-net uses, and import from them: `moq_net::bytes::Bytes` is `bytes::Bytes`, and `moq_net::kio::Waiter` is `kio::Waiter`.

#### No `wasm32` target ([#7475](https://github.com/moq-dev/moq/pull/7475))

moq-net no longer builds for `wasm32-unknown-unknown`. Browser applications use `@moq/net`.

### Auto-trait changes

- None reported: `just api-diff` lists no `Send`/`Sync`/`UnwindSafe` loss for moq-net. The one bound change is `transport::poll::Boxable` gaining `Send + Sync` supertraits (intended, [#7475](https://github.com/moq-dev/moq/pull/7475) removed WASM); the corrected "Sessions box their transport" entry states it.

### Disposition

- Covered by `## Unreleased` (as corrected above): #4152, #4242, #4437, #4661, #4708, #4709, #4741, #4820, #4822, #4942, #5068, #5083, #5548, #5560, #5711, #5725, #5731, #5732, #5770, #5872, #5878, #5924, #5930, #6020, #6111, #6142, #6168, #6176, #6249, #6440, #6441, #6445, #6467, #6496, #6648, #6660, #6744, #6749, #6750, #6751, #6752, #6753, #6754, #6781, #6843, #6927, #6996, #7036, #7037, #7042, #7081, #7172, #7489, #7545, #7597, #7607, #7624, #7625, #7678, #7702, #7729, #7752, #7806, #7847, #7874, #7883, #7944, #8063, #8088, #8292, #8293, #8366, #8369, #8375, #8772, #8741, #9029, #9054, #9265, #9316, #9384, #9409, #9490, #9686, #9719, #9720, #9954, #9965, #10034, 8c62e88b27 (no PR; "watch track demand through demand() alone", in "Demand is read through `demand()`")
- Covered by the Missing notes above: #5681, #6138, #6171, #6428, #6465, #6470, #6482, #6498, #6993, #7027, #7266, #7475, #8003, #8007, #8017, #8220, #8247, #8265, #8266, #8276, #8638, #8660, #8739, #8845, #8922, #8931, #8954, #8955, #8959, #8962, #9053, #9150, #9228, #9251, #9529, #9550, #9565, #9794, #9800, #9848, #9967
- No note needed: #5678 (claim answers never shipped; release's `dynamic` is in the corrected route entry), #5695 (`auth` unreleased), #5983 (`lite` private, lite-07 unpublished), #7090 (`Allocator::set_target` never released; additive), #8298 (moq-net only gains the `stats` types moq-stats moved there, additive), #3939 (release already ships moq-lite-06), #4032 (`announce::Event` reshaped again by 7678), #4156 (kio internals, no moq-net surface), #4180 (additive `Session::setup`, later removed), #4262 (superseded by 4709), #4384 (superseded by 7678), #4816 (additive), #4821 (moq-mux), #4904 (epoch request superseded by identity `request`), #4916 (unreleased `Live` marker), #4917 (superseded by 9409), #4969 (CLI and relay wire behavior), #4982 (superseded by 7752), #5087 (superseded by 7678), #5484 (`Session::setup` never released), #5795 (`broadcast::Finish` added then removed by 6660), #5996 (moq-auth types), #6109 (`auth` unreleased), #6177 (additive `Client::with_token`; lite-07 wire), #6228 (additive draft-17+ wire), #6233 (lite-07), #6253 (behavior of unreleased broadcast linger), #6298 (`Epoch` never released), #6409 (added then removed by 7894), #6452 (relay route tie-break behavior), #6464 (`Publication` never shipped; superseded by 7806), #6519 (anchors never shipped), #6529 (moq-tokio and moq-quic config), #6530 (superseded by `request` owning discovery), #6612 (additive session code; break is moq-tokio's), #6614 (`Hop` gone), #6624 (docs), #6747 (removed items never shipped), #6828 (additive wire), #6834 (`auth` unreleased), #6949 (no Rust API), #6994 (superseded by 7678), #7164 (doc line), #7211 (`auth` unreleased), #7239 (epoch SETUP never shipped), #7310 (`track::Fill` unreleased), #7345 (doc comment), #7349 (superseded by 8961), #7403 (default already zero in release), #7435 (lite-07), #7462 (additive), #7506 (no moq-net API change), #7535 (additive), #7614 (`group::on_track` added then removed), #7670 (superseded by group keys), #7675 (lite-07), #7676 (crate-private), #7708 (internal fix), #7753 (doc wording), #7764 (lite-07), #7769 (tests only), #7836 (`Following` unreleased), #7855 (doc text), #7858 (`server::Admission` unreleased), #7872 (lite-07), #7894 (removed API never shipped), #7951 (additive stats field), #7959 (restores release behavior), #8023 (lite-07 routing), #8030 (additive), #8115 (sockets never shipped), #8204 (`Anchor` never shipped), #8267 (removed API never shipped), #8299 (additive), #8330 (`reconnect` unreleased), #8391 (moq-ffi only), #8392 (docs), #8443 (JS and lite-07), #8444 (`setup::Extensions` never released), #8457 (lite-07), #8458 (`RouteInfo::rtt` never released), #8461 (`ietf` was private), #8478 (`Reconnect` unreleased), #8487 (lite-07), #8516 (`auth` unreleased), #8545 (lite-07; additive variant), #8595 (additive), #8615 (lite-07), #8616 (lite-07), #8618 (`reconnect` unreleased), #8699 (reverted by 8837), #8707 (fuzz feature), #8731 (lite-07), #8732 (lite-07, removed by 8840), #8827 (lite-07), #8835 (lite-07), #8837 (lite-07), #8838 (`rtt` never released), #8840 (lite-07), #8881 (lite-07 and moq-ffi), #8892 (quest plan), #8906 (additive), #8908 (track listing never released), #8910 (superseded by 9130), #8924 (moq-net docs only), #8930 (unreleased `Acked`), #8961 (superseded by 9848, 9228, 8276), #8965 (`Yielded` never shipped), #8984 (docs), #8987 (lite-07; `route_key` dropped), #9038 (`reconnect` unreleased), #9082 (lite-07), #9130 (`next_group` shape as in release), #9151 (no change against release), #9155 (lite-07), #9196 (never-shipped items), #9223 (in the group-keys note), #9328 (additive), #9354 (`auth` unreleased), #9357 (lite-07), #9362 (types it marks `#[non_exhaustive]` are new since release), #9385 (moq-mux), #9386 (additive config field), #9398 (additive), #9444 (lite-07), #9467 (never-released items; Node ID in the Hop note), #9495 (no public change), #9515 (`reconnect` unreleased), #9687 (lite-07), #9770 (additive `time::EPOCH`), #9807 (doc comment), #9847 (docs and tests), #9876 (doc comment), #9931 (private kio renames), #9964 (no kio type in moq-net's API), #9979 (`reconnect` unreleased), #9996 (dependency rename)
- Not moq-net's surface (only rs/moq-quic, rs/moq-congestion, rs/moq-clock, rs/moq-ice, rs/moq-shaper, or rs/moq-net-tests changed; their own groups' guides): #5664, #5688, #5690, #5791, #5817, #5871, #5909, #5910, #5926, #6454, #6528, #6602, #6719, #6809, #6837, #6840, #6950, #7028, #7045, #7258, #7334, #7347, #7391, #7449, #7490, #7494, #7539, #7707, #7736, #7771, #7873, #7925, #7984, #8122, #8302, #8395, #8432, #8848, #8850, #8851, #8853, #8938, #8944, #8957, #9041, #9152, #9586, #9777, #9801, #9874

## rs/moq-pattern (moq-pattern 0.1.4 -> retired)

### Missing notes

#### moq-pattern is retired: use `moq_net::{Prefix, Prefixes}` ([#9251](https://github.com/moq-dev/moq/pull/9251), [#9800](https://github.com/moq-dev/moq/pull/9800))

moq-pattern publishes no further release. Wildcards never crossed the wire, so grants, scopes, and stats exclusions are path prefixes: drop the `moq-pattern` dependency and import `moq_net::{Prefix, Prefixes, InvalidPrefix}` (also `moq_net::path::{Prefix, Prefixes, parts, unescape}`).

| moq-pattern 0.1 | moq-net 0.22 |
| --- | --- |
| `Pattern::subtree("foo")?` | `"foo".parse::<Prefix>()?` |
| `Pattern::all()` | `Prefix::all()`, or `Prefixes::all()` for the set |
| `Patterns::from(pattern)`, `Patterns::new()`, `insert`, `matches`, `covers`, `rooted`, `iter` | the same on `Prefixes` |
| `Pattern::matches(path)`, `rooted(root)` | the same on `Prefix` |
| `Pattern::rebase(root)` (`Patterns`) | `Prefix::rebase(root)` (`Option<Prefix>`) |
| `Pattern::intersect` / `Patterns::intersect` (`Result<Patterns, IntersectionError>`) | `Prefixes::intersect` (`Prefixes`, infallible) |
| `Pattern::literal(path)` | none: a prefix covers a path and everything beneath it; compare paths, or filter `announce.prefix` |
| `Pattern::captures`, `Segment`, `Specificity`, `has_globstar`, `IntersectionError`, `InvalidPattern` | none |

A prefix is spelled like a path, with no leading, trailing, or doubled `/`, at most 32 segments, and a `\` escaping `\` or `/`. Parsing or deserializing one holding a `*` fails with `InvalidPrefix::Wildcard`, so serialized patterns such as `["live/**"]` must be rewritten as `["live"]` (`**` alone is the empty prefix `""`). A shape a prefix cannot express (`*/camera`, `cam-*.hang`) has no replacement. To list or discover, scope to the enclosing prefix and filter paths yourself. To grant, list each authorized prefix: an enclosing prefix grants requests and publishing on its whole subtree, which filtering announcements does not narrow.
moq-auth still reads `foo/**` and `**` in tokens and grants as their prefixes; see its guide.

### Disposition

- Covered by the Missing note above: #9800, #9251
- No note needed: #7266 (faster `matches`, no API change), #8962 (added `parts`, `escape`, and `unescape`, never released from moq-pattern; now `moq_net::path`)

## Decisions

Decided 2026-12-01 (maintainer, /quest-run); the [delta pass](/quest/m3/release/migrate-audit.md) records each.

No open decision came up for these packages.

## Notes for the cut

- Several entries now describe the same subject as a Missing note, and the cut should keep them adjacent: "Subscriptions are ranges", "A backlog is read newest first", and "`set_groups` is removed and `set_frames` is `with_range`"; "Groups are keyed by their start...", "A timed track never rewinds", "A replacement track keeps its group starts moving forward", and "`track::Position` is built with constructors"; "Datagrams are their own track kind" and "A track is timed or untimed".
- Every code block in the corrections and notes was written against HEAD source but not compiled (the brief forbids builds); the cut's compile-check must cover them, especially the fills loop (`spawn` is a placeholder for the caller's executor) and the moq-pattern table.
- Pending m2 work will overturn parts of this: `quest/m2/api-audit/net-and-clock.md` plans `moq_net::time` -> `moq_net::clock` (touches "`time::Instant` is `kio::clock::Instant`", "Stats reports take the time"), `Versions::all()` -> `default()`/`stable()` (touches the drafts entry and the `Version` bullets), collapsing flat duplicate `Error` variants (touches "`Error::SessionClosed` and ...", "Transport failures keep their meaning"), and moving `server::Admission` to moq-tokio. The delta pass should recheck those entries.
- Stale doc comments seen on HEAD (not migration items): `frame::Frame`'s doc says "an optional timestamp"; `track::Producer::append_group`'s doc says "Datagram sequences name no cached content", which #9965 removed; `origin::Consumer::covering()`'s doc cites a `**/*.chat` scope, which #9800 removed.
- Release-side facts other groups may need: moq-net 0.3.24 had no `auth`, `reconnect`, `setup::Extensions`, socket endpoints, or track listing, so PRs touching only those in moq-tokio, moq-ffi, or the bindings carry no moq-net note.
