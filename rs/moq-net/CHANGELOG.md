# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-net-v0.22.6...moq-net-v0.22.7) - 2026-12-26

### Added

- *(js/net)* serve multi-group FETCH and learn a track from FETCH_OK ([#14212](https://github.com/moq-dev/moq/pull/14212))
- *(kixel-net,moq-net,moq-relay)* push tracks to one listener over kixel links ([#14095](https://github.com/moq-dev/moq/pull/14095))
- *(cli)* read MKV and FLV exports from the start unless --delay is set ([#13972](https://github.com/moq-dev/moq/pull/13972))
- *(api-diff)* hold private features published siblings enable ([#13882](https://github.com/moq-dev/moq/pull/13882))
- *(net)* expose FillGroups max_delay / maxDelay ([#13956](https://github.com/moq-dev/moq/pull/13956))
- *(net)* retry a first connect closed with TOO_MANY_REQUESTS ([#13910](https://github.com/moq-dev/moq/pull/13910))
- *(net)* count a Kixel link's announcements, withdrawals, and route closes in stats ([#13898](https://github.com/moq-dev/moq/pull/13898))
- *(kixel-net)* carry each end's Implementation in a link's SETUP ([#13897](https://github.com/moq-dev/moq/pull/13897))
- *(hls)* play a recording, or any range of it, as VOD ([#13609](https://github.com/moq-dev/moq/pull/13609))
- *(kuic,net)* give up stream and datagram data that would arrive past its deadline ([#13507](https://github.com/moq-dev/moq/pull/13507))
- *(relay)* carry kixel tunnels over the handoff link ([#13537](https://github.com/moq-dev/moq/pull/13537))
- *(net)* share a created track's payload copy with metadata readers ([#13408](https://github.com/moq-dev/moq/pull/13408))
- *(relay)* keep cluster routes for sessions that stay on a draining relay ([#13393](https://github.com/moq-dev/moq/pull/13393))
- *(kixel-net)* specify and implement the kixel-00-wip link ([#13247](https://github.com/moq-dev/moq/pull/13247))
- *(net)* limit the ranges a client's subscriptions may list ([#13229](https://github.com/moq-dev/moq/pull/13229))
- *(net)* at_or_after moves a clock timestamp past the newest group ([#13097](https://github.com/moq-dev/moq/pull/13097))
- *(moq-lite)* omit frame sizes from lite-08 metadata ([#12414](https://github.com/moq-dev/moq/pull/12414))
- *(auth)* grant 1:1 tunnel dial and accept rights ([#12842](https://github.com/moq-dev/moq/pull/12842))
- *(net,mux)* bound the live tracks one ingested publisher holds ([#12886](https://github.com/moq-dev/moq/pull/12886))
- *(net)* let subscribe take a Range or Start directly ([#13094](https://github.com/moq-dev/moq/pull/13094))
- *(net,tokio)* report failed addresses when a connect times out ([#12997](https://github.com/moq-dev/moq/pull/12997))
- *(net)* filter broadcast demand by track name ([#12903](https://github.com/moq-dev/moq/pull/12903))
- *(publish)* adapt bitrate from viewer echo reports ([#12741](https://github.com/moq-dev/moq/pull/12741))
- *(net)* let on-demand publishers serve frame headers separately ([#12409](https://github.com/moq-dev/moq/pull/12409))
- *(relay)* report the serving stream for active subscriptions ([#12751](https://github.com/moq-dev/moq/pull/12751))
- *(relay)* scope activity snapshots by absolute path prefix ([#12716](https://github.com/moq-dev/moq/pull/12716))
- *(stats)* report the peak number of listed tracks per session ([#12728](https://github.com/moq-dev/moq/pull/12728))
- *(net)* exact-path scope_exact and mount_exact on Origin (takeover of #11329) ([#12410](https://github.com/moq-dev/moq/pull/12410))

### Fixed

- *(net)* finish history reads and forward backfill verdicts across route switches ([#14275](https://github.com/moq-dev/moq/pull/14275))
- *(net)* expire a bounded live join against groups past its Range End ([#14230](https://github.com/moq-dev/moq/pull/14230))
- *(net)* report every group a resumed ordered read passes, checked with klaw ([#13987](https://github.com/moq-dev/moq/pull/13987))
- *(net)* avoid private rustdoc link ([#14278](https://github.com/moq-dev/moq/pull/14278))
- *(moq-net)* report expired holes before the next group on ordered front reads ([#14276](https://github.com/moq-dev/moq/pull/14276))
- *(net,moq-net)* stop audio track changes paying for a rendition's whole history ([#14121](https://github.com/moq-dev/moq/pull/14121))
- *(net)* serve a lite-07 live range from where it was placed ([#14211](https://github.com/moq-dev/moq/pull/14211))
- *(net)* read a withdrawn route's copy until its fallback delivers ([#14209](https://github.com/moq-dev/moq/pull/14209))
- *(net)* cap per-session AUTH, discovery, and PROBE streams ([#14189](https://github.com/moq-dev/moq/pull/14189))
- *(net)* bound an ordered reader's total gap wait across route switches ([#14231](https://github.com/moq-dev/moq/pull/14231))
- *(net)* a subscription continues the one it replaces, so no group crosses a link twice ([#14181](https://github.com/moq-dev/moq/pull/14181))
- *(moq-net)* bound a finished track's unplaced time probes ([#14171](https://github.com/moq-dev/moq/pull/14171))
- *(net)* deliver every group a reader already holds, however late ([#13741](https://github.com/moq-dev/moq/pull/13741))
- bound cap marks, buffered video memory, and remembered WebSocket wins ([#14130](https://github.com/moq-dev/moq/pull/14130))
- *(auth)* bound token and prefix bytes in Rust and JS ([#14185](https://github.com/moq-dev/moq/pull/14185))
- *(net)* report announces_peak for sessions over a Kixel link ([#14042](https://github.com/moq-dev/moq/pull/14042))
- *(net)* a track a better route refuses neither hangs nor loses its standby ([#13950](https://github.com/moq-dev/moq/pull/13950))
- *(net)* tell the wire of late groups a newer one ages out ([#13913](https://github.com/moq-dev/moq/pull/13913))
- *(net)* keep a replaced closest way from outranking a cheaper route ([#13948](https://github.com/moq-dev/moq/pull/13948))
- *(net)* serve held groups and report misses on moq-transport widening fills ([#13931](https://github.com/moq-dev/moq/pull/13931))
- refuse malformed auth codes, version lists, fills, and LOC timing ([#13869](https://github.com/moq-dev/moq/pull/13869))
- *(net)* subscribe again when a moq-transport peer refuses a wider range ([#13909](https://github.com/moq-dev/moq/pull/13909))
- *(net)* keep answering a lite-07 peer that finished its Announce Stream ([#13911](https://github.com/moq-dev/moq/pull/13911))
- *(net)* deliver every finished group to a late moq-transport-18 full-track viewer ([#13890](https://github.com/moq-dev/moq/pull/13890))
- *(net)* keep the skips between groups a received copy caches ([#13879](https://github.com/moq-dev/moq/pull/13879))
- *(net)* build without the async feature again ([#13765](https://github.com/moq-dev/moq/pull/13765))
- *(net)* keep a moq-transport update's start when it moves past the held end ([#13742](https://github.com/moq-dev/moq/pull/13742))
- *(net)* answer every expired group a DVR viewer waits on ([#13726](https://github.com/moq-dev/moq/pull/13726))
- *(hls)* list a recording's whole --window, not its last 30 seconds ([#13661](https://github.com/moq-dev/moq/pull/13661))
- *(net)* drain the HTTP/3 critical streams instead of pausing them ([#13696](https://github.com/moq-dev/moq/pull/13696))
- *(relay)* report the drain's reason for sessions it cuts at the deadline ([#13694](https://github.com/moq-dev/moq/pull/13694))
- *(net)* keep the session when a grant changes after the peer finished announcing ([#13688](https://github.com/moq-dev/moq/pull/13688))
- *(net)* keep transport::web::Recv compatible with published 0.22.5 implementors ([#13676](https://github.com/moq-dev/moq/pull/13676))
- *(mux,watch)* start live joins on a whole group that has time to arrive ([#13477](https://github.com/moq-dev/moq/pull/13477))
- *(net)* start a live join at the history its publisher serves on demand ([#13611](https://github.com/moq-dev/moq/pull/13611))
- *(net)* end a roamed track whose cut group was fetched from the new session ([#13490](https://github.com/moq-dev/moq/pull/13490))
- *(net)* end a finished track without waiting for a silent session ([#13555](https://github.com/moq-dev/moq/pull/13555))
- *(net)* stop two groups trading a subscription's credit slot forever ([#13488](https://github.com/moq-dev/moq/pull/13488))
- *(kuic)* evict only paused streams over unread data, and drain paced streams ([#13479](https://github.com/moq-dev/moq/pull/13479))
- *(net)* ask upstream for a finished copy's final group before a live join ([#13491](https://github.com/moq-dev/moq/pull/13491))
- *(net)* fill a group whose copy expired under the read that asked for it ([#13489](https://github.com/moq-dev/moq/pull/13489))
- *(json)* read a lost newest snapshot group again ([#13524](https://github.com/moq-dev/moq/pull/13524))
- *(net)* answer a held group's bounds without cloning it ([#13495](https://github.com/moq-dev/moq/pull/13495))
- *(net)* accept the one-tick group overlap moq-cli 0.22.0-0.22.4 publishes ([#13492](https://github.com/moq-dev/moq/pull/13492))
- *(net)* fail a reader whose finished track's history could not be recovered ([#13487](https://github.com/moq-dev/moq/pull/13487))
- *(net)* judge a resumed track's live floor by the budget a reader asked for ([#13485](https://github.com/moq-dev/moq/pull/13485))
- *(net)* deliver a moq-transport group whole when a reader rejoins before its head arrives ([#13504](https://github.com/moq-dev/moq/pull/13504))
- *(net)* end a bounded read whose route answers a start past the resume point ([#13486](https://github.com/moq-dev/moq/pull/13486))
- *(stats,relay)* finish a draining relay's stats once its accepted sessions leave ([#13432](https://github.com/moq-dev/moq/pull/13432))
- *(net)* answer NOT_FOUND for an unserved path beneath a broadcast ([#13409](https://github.com/moq-dev/moq/pull/13409))
- *(net)* deliver or report every group an ordered reader was owed when a session dies ([#13184](https://github.com/moq-dev/moq/pull/13184))
- *(kixel-net)* scope a GOAWAY to its session and stop sending DRAIN ([#13424](https://github.com/moq-dev/moq/pull/13424))
- *(kixel-net)* resolve route exports once per change ([#13366](https://github.com/moq-dev/moq/pull/13366))
- revert unreleased 0.22 audit APIs and internalize cluster reset key ([#13279](https://github.com/moq-dev/moq/pull/13279))
- *(net)* keep a filled group's floor when a moq-transport update narrows ([#13403](https://github.com/moq-dev/moq/pull/13403))
- *(net)* deliver cached spans whole on moq-transport-20 and newer ([#13368](https://github.com/moq-dev/moq/pull/13368))
- *(net)* take back from the copies what a front reopens ([#13345](https://github.com/moq-dev/moq/pull/13345))
- *(moq-lite)* recover a group reset before TRACK_INFO ([#13369](https://github.com/moq-dev/moq/pull/13369))
- *(moq-lite)* make repeated publisher messages idempotent ([#13353](https://github.com/moq-dev/moq/pull/13353))
- *(net)* bound what a reader keeps for starts its publisher never named ([#13354](https://github.com/moq-dev/moq/pull/13354))
- *(kixel-net)* end only the route copies a session filed ([#13336](https://github.com/moq-dev/moq/pull/13336))
- *(kuic)* hold a stream slot until all its state is gone ([#13355](https://github.com/moq-dev/moq/pull/13355))
- *(net,tokio,uring)* bound WebTransport stream sorting and end a session the peer closed ([#13203](https://github.com/moq-dev/moq/pull/13203))
- *(net)* withdraw a fill once a drop settles its groups, and assert reader key sets agree ([#13301](https://github.com/moq-dev/moq/pull/13301))
- *(net)* admit a claim by where it is filed ([#13311](https://github.com/moq-dev/moq/pull/13311))
- *(net)* keep a local publisher's catalog last when shedding live edges ([#13323](https://github.com/moq-dev/moq/pull/13323))
- *(net)* merge egress billing records per packet ([#13332](https://github.com/moq-dev/moq/pull/13332))
- *(net)* shed received compressed groups without inflating them ([#13248](https://github.com/moq-dev/moq/pull/13248))
- *(tokio,auth,relay)* bound the fingerprint fetch and pin localhost ([#13315](https://github.com/moq-dev/moq/pull/13315))
- *(net)* join cold-relay moq-transport and moq-lite-01/02 viewers at the live edge ([#13286](https://github.com/moq-dev/moq/pull/13286))
- *(net)* a group read asks its route again once that route recovers ([#13185](https://github.com/moq-dev/moq/pull/13185))
- *(net)* answer a time range a relay places while reading ([#13242](https://github.com/moq-dev/moq/pull/13242))
- *(net)* keep two relays from feeding each other a dead broadcast ([#13230](https://github.com/moq-dev/moq/pull/13230))
- *(net,js)* keep readers when a connection leaves its session ([#12999](https://github.com/moq-dev/moq/pull/12999))
- *(kio)* register a kept waiter once per list ([#13208](https://github.com/moq-dev/moq/pull/13208))
- *(net)* treat a range at the reserved group key as empty ([#13213](https://github.com/moq-dev/moq/pull/13213))
- *(moq-net)* recover a group its publisher keeps resetting once per reader ([#13188](https://github.com/moq-dev/moq/pull/13188))
- *(net)* file routes with their mounts ([#13215](https://github.com/moq-dev/moq/pull/13215))
- *(net)* ask again for a group a narrower reader's OLD named ([#13189](https://github.com/moq-dev/moq/pull/13189))
- *(net)* stop a relay spinning on a backfill it drops in the same poll ([#13181](https://github.com/moq-dev/moq/pull/13181))
- *(net)* ask the same route again when a lite-07 subscription loses its proof ([#13110](https://github.com/moq-dev/moq/pull/13110))
- *(net,cli)* withhold broadcasts outside the publish grant instead of closing the session ([#13071](https://github.com/moq-dev/moq/pull/13071))
- *(kuic)* detect one-way cuts within three probe intervals ([#12832](https://github.com/moq-dev/moq/pull/12832))
- *(net)* judge a recovered group's too-old verdict by the copy it is on ([#13001](https://github.com/moq-dev/moq/pull/13001))
- *(net)* a relay out of cache keeps a legacy viewer's live group ([#12878](https://github.com/moq-dev/moq/pull/12878))
- *(net)* count a dialed session's announcements once ([#13053](https://github.com/moq-dev/moq/pull/13053))
- *(net)* re-judge told lite-07 claims when same-identity routes change ([#12854](https://github.com/moq-dev/moq/pull/12854))
- *(net)* refuse control characters in published broadcast paths ([#12897](https://github.com/moq-dev/moq/pull/12897))
- *(net)* refuse JS Requests writes after a track is released ([#12873](https://github.com/moq-dev/moq/pull/12873))
- *(net)* end a standby's stall on real delivery or a debt-free budget ([#12849](https://github.com/moq-dev/moq/pull/12849))
- *(tla)* require invariant violations for negative controls ([#12762](https://github.com/moq-dev/moq/pull/12762))
- *(net)* pace flight read-ahead to spare cache capacity ([#12735](https://github.com/moq-dev/moq/pull/12735))
- *(net)* rerank in-flight groups when a frame places a live join ([#12700](https://github.com/moq-dev/moq/pull/12700))
- *(net)* resume JS frames across route switches and cache eviction ([#12688](https://github.com/moq-dev/moq/pull/12688))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- Keep what a lite-07 publisher told its subscriber across range moves ([#14273](https://github.com/moq-dev/moq/pull/14273))
- Recover reset groups spanning a reconnect in Rust and JS ([#14277](https://github.com/moq-dev/moq/pull/14277))
- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- Run Moxygen FETCH conformance, relay Cloudflare datagrams, and gate interop on a baseline ([#14187](https://github.com/moq-dev/moq/pull/14187))
- *(net,relay,kuic)* compare warm relays against cold ones over random scripts ([#14144](https://github.com/moq-dev/moq/pull/14144))
- *(net)* record group reads without the group lock ([#14214](https://github.com/moq-dev/moq/pull/14214))
- *(moq-net)* note that request resolves only this origin's routes ([#14237](https://github.com/moq-dev/moq/pull/14237))
- *(net)* trim the js/net ietf, resume, and reload suites ([#14155](https://github.com/moq-dev/moq/pull/14155))
- *(kio)* drop nix by calling clock_gettime directly ([#14143](https://github.com/moq-dev/moq/pull/14143))
- *(net)* restore the expired-window DVR regressions ([#14154](https://github.com/moq-dev/moq/pull/14154))
- Consolidate moq-net integration, ietf, and moq-net-tests without cargo-mutants ([#14009](https://github.com/moq-dev/moq/pull/14009))
- Deliver or report every owed group to JS ordered readers after a reconnect ([#13999](https://github.com/moq-dev/moq/pull/13999))
- *(net)* collapse internal session constructors into config structs with required auth ([#14018](https://github.com/moq-dev/moq/pull/14018))
- *(moq-archive)* download the newest archived group only once it is read ([#13962](https://github.com/moq-dev/moq/pull/13962))
- *(net)* consolidate moq-net unit tests and shrink the cap loops ([#13996](https://github.com/moq-dev/moq/pull/13996))
- check protocol registries against Rust, JS and drafts ([#14012](https://github.com/moq-dev/moq/pull/14012))
- Split rs/moq-net/src/ietf/{publisher,subscriber}.rs into domain submodules ([#13982](https://github.com/moq-dev/moq/pull/13982))
- speed up the stale-copy and handover model searches ([#13935](https://github.com/moq-dev/moq/pull/13935))
- *(kixel)* pin what keeps a link from exchanging routes, and drop the AttachMode spike ([#13899](https://github.com/moq-dev/moq/pull/13899))
- *(net,mux)* replace num_enum derives with plain conversions ([#13969](https://github.com/moq-dev/moq/pull/13969))
- *(net)* split lite publisher and subscriber into submodules ([#13934](https://github.com/moq-dev/moq/pull/13934))
- *(net)* split model/group.rs and model/track/state.rs into domain submodules ([#13937](https://github.com/moq-dev/moq/pull/13937))
- Speed up exhaustive kixel-net and moq-net model searches ([#13918](https://github.com/moq-dev/moq/pull/13918))
- *(net)* split model/origin.rs into domain submodules ([#13923](https://github.com/moq-dev/moq/pull/13923))
- skip nested nix develop when QUEST_DEV_SHELL matches checkout ([#13796](https://github.com/moq-dev/moq/pull/13796))
- *(net,tokio,relay)* gate the unreleased kixel APIs behind _kixel ([#13766](https://github.com/moq-dev/moq/pull/13766))
- *(kuic,net)* hold stream and datagram deadlines for a later cut ([#13759](https://github.com/moq-dev/moq/pull/13759))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- *(net)* wait for the idle predecessor's close before dropping its replacement ([#13722](https://github.com/moq-dev/moq/pull/13722))
- file an issue while Nightly's x86-64 Gate fails, and fix its red suites ([#13642](https://github.com/moq-dev/moq/pull/13642))
- Delete moq-e2ee, js/e2ee, and the E2EE draft ([#13615](https://github.com/moq-dev/moq/pull/13615))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- *(net)* keep one record of a session's close, auth handle, and GOAWAY poll ([#13562](https://github.com/moq-dev/moq/pull/13562))
- *(net)* search stale-copy histories once, on one thread ([#13552](https://github.com/moq-dev/moq/pull/13552))
- *(quest)* drain legacy m3 to m5 into versioned milestones ([#13481](https://github.com/moq-dev/moq/pull/13481))
- *(kixel-net)* keep a lone told claim inline ([#13503](https://github.com/moq-dev/moq/pull/13503))
- Run hop-by-hop MoQ as a kixel-00-wip service on opt-in 0.22.x relays ([#13471](https://github.com/moq-dev/moq/pull/13471))
- Add limit refusal reason across moq-auth, moq-net, moq-relay, and stats ([#13501](https://github.com/moq-dev/moq/pull/13501))
- Count egress stats only for requests that are served ([#13494](https://github.com/moq-dev/moq/pull/13494))
- Add native Service::Stream unicast forwarding to kixel-net and opt-in moq-relay ([#13303](https://github.com/moq-dev/moq/pull/13303))
- Cap the runs one session's proven subscription tails hold together ([#13387](https://github.com/moq-dev/moq/pull/13387))
- *(net)* store each announce claim a lite-07 peer is told once ([#13324](https://github.com/moq-dev/moq/pull/13324))
- revert 0.22 release audit tooling bloat ([#13276](https://github.com/moq-dev/moq/pull/13276))
- grade joining an already-live stream on exact round trips ([#13238](https://github.com/moq-dev/moq/pull/13238))
- Sweep fan-out benchmarks over publishers and viewers and add HLS fan-out ([#12879](https://github.com/moq-dev/moq/pull/12879))
- *(net)* keep what a fetch awaits across unchanged miss probes ([#13212](https://github.com/moq-dev/moq/pull/13212))
- Revert unreleased echo bitrate adaptation and deprecate 0.22 .echo APIs ([#13222](https://github.com/moq-dev/moq/pull/13222))
- *(net)* run 1,024 lite-07 answer model cases by default, not 10,000 ([#13118](https://github.com/moq-dev/moq/pull/13118))
- correct raw track, announce, and route guidance in the SDK guides ([#13040](https://github.com/moq-dev/moq/pull/13040))
- *(net)* store a group's frames inline behind one lock, and deprecate kio::log ([#13068](https://github.com/moq-dev/moq/pull/13068))
- *(moq-net)* skip the idle half of a session's driver until something wakes it ([#13049](https://github.com/moq-dev/moq/pull/13049))
- Keys between separate fill drops answer skipped once the head passes them ([#13081](https://github.com/moq-dev/moq/pull/13081))
- *(net)* keep a track's drop indexes in flat windows ([#12978](https://github.com/moq-dev/moq/pull/12978))
- *(cli)* print relay and client logs when an identities test fails ([#13048](https://github.com/moq-dev/moq/pull/13048))
- *(net)* a viewer joining a track no longer wakes everyone watching it ([#13051](https://github.com/moq-dev/moq/pull/13051))
- *(moq-net)* shrink an idle session's futures and shared state ([#12877](https://github.com/moq-dev/moq/pull/12877))
- *(net)* shrink the stack moves on the group open and read paths ([#12904](https://github.com/moq-dev/moq/pull/12904))
- *(net)* keep one backoff delay in the reconnect model ([#12898](https://github.com/moq-dev/moq/pull/12898))
- streamline documentation and add auth, hosting, media, robotics, and framework guides ([#12752](https://github.com/moq-dev/moq/pull/12752))
- *(net)* carry a long compressed group through a small cache to legacy readers ([#12908](https://github.com/moq-dev/moq/pull/12908))
- fix stale agent instructions ([#12811](https://github.com/moq-dev/moq/pull/12811))
- *(net,tokio)* cut per-group Drops/Ledger/Delivered churn and WebTransport uni-header boxing ([#12802](https://github.com/moq-dev/moq/pull/12802))
- Expose opt-in track inventory loss and resync on Tracks ([#12800](https://github.com/moq-dev/moq/pull/12800))
- Prepare Phase 1 moq crates for wasm32-wasip1 ([#12760](https://github.com/moq-dev/moq/pull/12760))
- *(net)* transfer reader admission and defer gap tracking on caught-up reads ([#12738](https://github.com/moq-dev/moq/pull/12738))
- Route MoQ requests over selected sessions without mesh gossip ([#12742](https://github.com/moq-dev/moq/pull/12742))
- A relay answers a range FETCH by its upstream source ([#12725](https://github.com/moq-dev/moq/pull/12725))
- Add device-independent headless Y4M/WAV I/O and listener bandwidth adaptation to moq CLI ([#12736](https://github.com/moq-dev/moq/pull/12736))
- cover pool reclaimable debt with pinned history ([#12793](https://github.com/moq-dev/moq/pull/12793))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- Prove moq-net cache pool accounting and eviction invariants with Verus and klaw ([#12765](https://github.com/moq-dev/moq/pull/12765))
- Clear the workspace simulation sweep findings ([#12780](https://github.com/moq-dev/moq/pull/12780))
- Prune the rest of rs/moq-net's tests that other checks already prove ([#12769](https://github.com/moq-dev/moq/pull/12769))
- *(net)* seek stamped successors across empty groups in Rust and JS ([#12734](https://github.com/moq-dev/moq/pull/12734))
- An idle session's tasks and state shrink ([#12763](https://github.com/moq-dev/moq/pull/12763))
- *(net)* verify per-track standby failover across congested relay paths ([#12743](https://github.com/moq-dev/moq/pull/12743))
- Reject expired recovered groups when a lite-07 reader widens its max age ([#12588](https://github.com/moq-dev/moq/pull/12588))
- *(rs)* gate explicit panics in six untrusted-input crates ([#12703](https://github.com/moq-dev/moq/pull/12703))
- An idle session's tasks and state shrink ([#12714](https://github.com/moq-dev/moq/pull/12714))
- The lite-07 answer's model test passes at every seed ([#12709](https://github.com/moq-dev/moq/pull/12709))
- Every lite-07 start a group or reset leaves unnamed still gets a verdict (Rust and JS) ([#12530](https://github.com/moq-dev/moq/pull/12530))
- *(net,relay)* cut idle session auth heap by 59% ([#12701](https://github.com/moq-dev/moq/pull/12701))
- A widened resumed ordered reader asks its copies' stale give-ups again ([#12587](https://github.com/moq-dev/moq/pull/12587))
- Preserve wakeups across cross-identity route changes ([#12580](https://github.com/moq-dev/moq/pull/12580))
- Never place an unresolved time start from a reader's own give-up, refusal, or drop ([#12586](https://github.com/moq-dev/moq/pull/12586))
- Prove moq-net cache pool accounting and eviction invariants with Verus and kla ([#12617](https://github.com/moq-dev/moq/pull/12617))
- *(net)* replay bounded histories once with klaw ([#12689](https://github.com/moq-dev/moq/pull/12689))
- Document bounded skip-admission window and history-handler responsibility across SDKs ([#12686](https://github.com/moq-dev/moq/pull/12686))
- Migrate workspace model-checker dependency from kla to klaw 0.6.0 ([#12674](https://github.com/moq-dev/moq/pull/12674))

### Added

- `link::Service` runs MoQ over a [`kixel_net::link`](https://docs.rs/kixel-net) (experimental `kixel-00-wip`) beside whatever else the link carries, and `Session::link` returns that link. Both need the private `_kixel` feature and are exempt from semver: any release may change them. Relays there tell each other the path of each track they serve, so subscription loops of any length end.
- `Session::synced` resolves once the peer has announced all it had at first, and `Session::poll_closed` is public.
- `origin::Producer::empty` returns a handle on the same origin that reaches nothing.
- `server::Handshake::with_allocator` shares an allocator's registry with an accepted session, so reservations made before the session arrived probe and gate on it.
- `auth::Watch::read` reads a grant snapshot and establishes the change baseline.
- `Reconnect::direct` walks non-URL targets and ignores redirect URIs. `Reconnect::with_retry_from_startup` enables retries before the first session is established.
- `server::Handshake::without_publisher` and `without_subscriber` clear an origin the `Server` builder set, for a session admitted for only one direction.
- `stats::Session::tracks` and `stats::Session::track`: the tracks one session serves its peer, stream and datagram alike, each with its egress counts (`stats::TrackEntry`, `stats::TrackTraffic`), kept once `stats::Config::with_tracks(true)` opts in. Off by default, so sessions keep no per-track state, and published stats gain no per-track rows either way.
- `Error::busy` reports a peer that closed the session for lack of capacity (`TOO_MANY_REQUESTS`). `Reconnect` now backs off and retries a first session closed that way instead of failing fast, and `reconnect::Verdict::Busy` does the same for a dial.
- `Reconnect::with_expired` makes the error of a dial that ran out its deadline, so a caller can name what the dial had already tried.
- `track::Subscriber::poll_answered` and `track::Ordered::poll_answered` wait for the publisher to answer the subscription, as `SUBSCRIBE_OK` does, with the track's largest location, or `None` for a live track with no group yet.
- `meta::Ordered::poll_largest` reports the track's largest location, as `track::Ordered::poll_largest` does.

### Changed

- A track whose producer drops, finished or not, stays readable in its open broadcast while its cache holds a group or its `track::Requests` handler lives: that handler keeps serving fills below where the track was cut until it drops or the broadcast closes, and a fetch below the cut or a read bounded below it (or below the declared end) is answered from what was kept, ending cleanly. With no `broadcast::Requests` handler to serve the name anew, any other read reaching a group it holds, or that its `track::Requests` handler still fills, drains what was kept, then ends as the track did (`Error::Dropped` if it never finished); otherwise a live read is asked anew, or finds nothing. Creating a track under its name replaces it. A relay's received copy answers only reads naming groups it holds whole, every frame of them still held.
- An origin re-asking a source after a copy failed splices the answer only if it reaches past every copy of the track that failed (by written group and frame), so a source answering with the same content again, on the same channel or a fresh one, ends the track rather than looping.

### Deprecated

- `Versions::filter` and `Versions::select`. Use `Versions::contains` (or iterate the set) instead.

### Fixed

- On moq-transport, a publisher refusing to widen a subscription no longer fails every reader of the track: the session subscribes again with the combined range, and sends that publisher no more range updates.
- A reader through an origin of a finished track whose publisher can't serve some of its history ends with that error, instead of waiting for another route.

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-net-v0.22.5...moq-net-v0.22.6) - 2026-12-24

### Fixed

- fixup! fix(kuic): evict only paused streams over unread data, and drain paced streams (backport #13479)
- fixup! fix(net): judge a resumed track's live floor by the budget a reader asked for (backport #13485)
- *(kuic)* evict only paused streams over unread data, and drain paced streams (backport #13479)
- fixup! fix(net): accept the one-tick group overlap moq-cli 0.22.0-0.22.4 publishes (backport #13492)
- *(net)* fill a group whose copy expired under the read that asked for it (backport #13489)
- *(net)* accept the one-tick group overlap moq-cli 0.22.0-0.22.4 publishes (backport #13492)
- *(net)* judge a resumed track's live floor by the budget a reader asked for (backport #13485)

### Other

- Merge remote-tracking branch 'origin/release' into t3/backport-release-fixes

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-net-v0.22.4...moq-net-v0.22.5) - 2026-12-24

### Fixed

- *(net)* tell the route node a claim only when it changed (backport #12410)
- *(net,tokio,uring)* bound WebTransport stream sorting and end a session the peer closed (backport #13203)
- *(kio)* register a kept waiter once per list (backport #13208)

### Other

- *(net)* keep one backoff delay in the reconnect model (backport #12898)

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-net-v0.22.3...moq-net-v0.22.4) - 2026-12-20

### Added

- `auth::Watch::read` reads a grant snapshot and establishes the change baseline.
- `Reconnect::direct` walks non-URL targets and ignores redirect URIs. `Reconnect::with_retry_from_startup` enables retries before the first session is established.
- `server::Handshake::without_publisher` and `without_subscriber` clear an origin the `Server` builder set, for a session admitted for only one direction.
- `stats::Session::tracks` and `stats::Session::track`: the tracks one session serves its peer, stream and datagram alike, each with its egress counts (`stats::TrackEntry`, `stats::TrackTraffic`), kept once `stats::Config::with_tracks(true)` opts in. Off by default, so sessions keep no per-track state, and published stats gain no per-track rows either way.

### Changed

- A track whose producer drops, finished or not, stays readable in its open broadcast while its cache holds a group or its `track::Requests` handler lives: that handler keeps serving fills below where the track was cut until it drops or the broadcast closes, and a fetch below the cut or a read bounded below it (or below the declared end) is answered from what was kept, ending cleanly. With no `broadcast::Requests` handler to serve the name anew, any other read reaching a group it holds, or that its `track::Requests` handler still fills, drains what was kept, then ends as the track did (`Error::Dropped` if it never finished); otherwise a live read is asked anew, or finds nothing. Creating a track under its name replaces it. A relay's received copy answers only reads naming groups it holds whole, every frame of them still held.
- An origin re-asking a source after a copy failed splices the answer only if it reaches past every copy of the track that failed (by written group and frame), so a source answering with the same content again, on the same channel or a fresh one, ends the track rather than looping.

### Deprecated

- `Versions::filter` and `Versions::select`. Use `Versions::contains` (or iterate the set) instead.

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-net-v0.22.2...moq-net-v0.22.3) - 2026-12-13

### Fixed

- *(kuic,net)* backport prioritized send admission ([#11411](https://github.com/moq-dev/moq/pull/11411)) and state-bounded route outbox ([#11413](https://github.com/moq-dev/moq/pull/11413))

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-net-v0.22.1...moq-net-v0.22.2) - 2026-12-11

### Added

- *(net)* cap compressed frames like plain ones and inflate as a bounded stream ([#10884](https://github.com/moq-dev/moq/pull/10884))

### Fixed

- *(net)* strand minted lite-07 claims on Unroutable and hold unflushed route switches ([#11244](https://github.com/moq-dev/moq/pull/11244))
- *(net)* count only each claimant's exported way as a lite-06 dominator ([#11233](https://github.com/moq-dev/moq/pull/11233))
- *(net)* gate Node::own to test and fuzz builds on release
- *(net)* suppress dominated lite-06 transit claims and batch own revisions ([#11221](https://github.com/moq-dev/moq/pull/11221))
- *(net)* a route's loss arriving after its news strands no reader ([#11219](https://github.com/moq-dev/moq/pull/11219))
- *(net)* shrink per-session route and announce tables after churn ([#11217](https://github.com/moq-dev/moq/pull/11217))
- *(net)* size an inflating segment's capacity to its length
- *(net)* grow an inflating frame's segment with its output
- *(net)* rank pre-lite-07 relay links below lite-07 paths ([#11193](https://github.com/moq-dev/moq/pull/11193))
- *(net)* lite-06 history names only final verdicts, withdrawable until sent (Rust and JS) ([#10867](https://github.com/moq-dev/moq/pull/10867))
- *(net,tokio)* sample an idle session only while its send estimate is read ([#10122](https://github.com/moq-dev/moq/pull/10122))

### Other

- *(net)* bound a lite-07 peer's per-announcement cost at the announce cap ([#10998](https://github.com/moq-dev/moq/pull/10998))

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-net-v0.22.0...moq-net-v0.22.1) - 2026-12-08

### Fixed

- *(moq-net)* lite-07 honors a local() consumer's horizon ([#10935](https://github.com/moq-dev/moq/pull/10935))

### Other

- correct two shipped 0.22.0 entries against the released API
- head the shipped 0.22.0 changelog entries under their versions
- *(kio)* move the standalone locks to kio 0.7.1

## [0.22.0](https://github.com/moq-dev/moq/compare/moq-net-v0.3.24...moq-net-v0.22.0) - 2026-12-06

### Added

- `broadcast::Producer::reserve_unlisted_track`, a reservation no track listing ever names, read only by a subscriber who knows its name.
- `transport::SETUP_RECEIVE_WINDOW`, the connection credit a server offers before it admits a session: enough for the SETUP and one in-band AUTH.
- `Server::with_allocator`, the accepting mirror of `Client::with_allocator`: every session the server accepts reserves into one `bandwidth::Allocator` and probes for the sum, instead of each starting an empty registry.

## [0.3.24](https://github.com/moq-dev/moq/compare/moq-net-v0.3.23...moq-net-v0.3.24) - 2026-11-23

### Fixed

- *(net)* a stalled subscriber holds one parked group per subscription (backport #6140)
- *(net)* a far-ahead group sequence costs a relay nothing extra (backport #9044)
- *(moq-net)* bounce a route renamed in place, and say a front serves one source
- *(moq-net)* a peer's copy dying mid-serve ends its track
- *(moq-net)* an ended front bounces its path's announce
- *(moq-net)* a request joins a front only through its own route
- *(moq-net)* never stitch two broadcasts on release

### Other

- *(net)* drop the removed offset from the datagram cursor comment
- *(moq-net)* a relay restarting under its old hop id strands nothing
- *(moq-net)* request_broadcast's body says a front serves one source

## [0.3.23](https://github.com/moq-dev/moq/compare/moq-net-v0.3.22...moq-net-v0.3.23) - 2026-11-11

### Fixed

- *(net)* a refused replacement never ends a track a withdrawn copy still feeds

### Other

- *(net)* cover a refused replacement attached over a live serving copy

## [0.3.22](https://github.com/moq-dev/moq/compare/moq-net-v0.3.21...moq-net-v0.3.22) - 2026-11-08

### Fixed

- *(net)* backport reading a 64-bit Hop ID as unknown to release

## [0.3.21](https://github.com/moq-dev/moq/compare/moq-net-v0.3.20...moq-net-v0.3.21) - 2026-11-05

### Fixed

- *(net)* withdraw IETF advertisements without send credit on release
- *(net)* wait for the joined group head before fetching a cache miss
- *(net)* keep cache-miss fetches moving through the PUBLISH_DONE grace

## [0.3.20](https://github.com/moq-dev/moq/compare/moq-net-v0.3.19...moq-net-v0.3.20) - 2026-11-03

### Other

- *(net)* backport session_fanout_threads to release
- Merge remote-tracking branch 'origin/release' into iter/log-secrets-release
- Merge remote-tracking branch 'origin/release' into iter/log-secrets-release

## [0.3.19](https://github.com/moq-dev/moq/compare/moq-net-v0.3.18...moq-net-v0.3.19) - 2026-11-03

### Other

- backport main's benchmark cases to release for the pre-cut pairing

## [0.3.18](https://github.com/moq-dev/moq/compare/moq-net-v0.3.17...moq-net-v0.3.18) - 2026-10-30

### Added

- *(relay)* bound advertised hop paths with a cluster setting (backport #6427)
- *(relay)* expose control byte counters (backport #6235)

### Fixed

- *(net)* count draft 14 SUBSCRIBE_ERROR as subscribe traffic

### Other

- *(net)* keep announce cursors linear under churn (backport #6422)

## [0.3.17](https://github.com/moq-dev/moq/compare/moq-net-v0.3.16...moq-net-v0.3.17) - 2026-10-28

### Fixed

- *(net)* a restarted publisher wins over its lingering session on release

## [0.3.16](https://github.com/moq-dev/moq/compare/moq-net-v0.3.15...moq-net-v0.3.16) - 2026-10-22

### Fixed

- *(bench)* restore release Lite subscription churn cases

### Other

- backport main's benchmarks to release for before/after runs

## [0.3.15](https://github.com/moq-dev/moq/compare/moq-net-v0.3.14...moq-net-v0.3.15) - 2026-10-16

### Fixed

- *(net)* reject invalid Lite SETUP on release

### Other

- Merge pull request #5661 from moq-dev/quest/m1/lite-setup-backport
- *(net)* cover a repeated SETUP parameter on the session path

## [0.3.14](https://github.com/moq-dev/moq/compare/moq-net-v0.3.13...moq-net-v0.3.14) - 2026-10-16

### Fixed

- *(net)* backport FETCH end-location correctness

## [0.3.13](https://github.com/moq-dev/moq/compare/moq-net-v0.3.12...moq-net-v0.3.13) - 2026-10-14

### Fixed

- *(net)* a parked warm cache is not a live feed
- *(net)* keep a quiet track's latest group past rejoin and takeover ([#5430](https://github.com/moq-dev/moq/pull/5430))

### Other

- Merge branch 'release' into quest/m0/release-22/fetch

## [0.3.12](https://github.com/moq-dev/moq/compare/moq-net-v0.3.11...moq-net-v0.3.12) - 2026-10-13

### Fixed

- *(net)* backport anonymous retraction queue deduplication
- *(net)* queue a prefix retracted again at one clock reading once
- *(net)* settle retraction quarantines in clock order
- *(net)* hold back a stale path to a prefix a cursor just retracted

### Other

- Merge pull request #5403 from moq-dev/codex/release-idle-poll-counting
- Merge pull request #5399 from moq-dev/codex/release-quarantine-churn
- Merge remote-tracking branch 'origin/release' into backport/retract-quarantine

## [0.3.11](https://github.com/moq-dev/moq/compare/moq-net-v0.3.10...moq-net-v0.3.11) - 2026-10-11

### Fixed

- *(net)* backport legacy request parameter decoding ([#5224](https://github.com/moq-dev/moq/pull/5224))
- *(net)* backport repeated unknown SETUP option handling ([#5222](https://github.com/moq-dev/moq/pull/5222))
- *(net)* re-pin an empty pre-06 track to the next group
- *(net)* re-pin a pre-06 cursor when an update drops its floor
- *(net)* backport an explicit group 0 floor on pre-06 wires ([#5000](https://github.com/moq-dev/moq/pull/5000))
- *(net)* a duplicate group stream still counts toward the end
- *(net)* count a group stream whose group a fetch cached
- *(net)* a feed fetch waits out a reordered group
- *(net)* hold a fetch for a feed that opens alongside it
- *(net)* drop a feed-held fetch its caller abandoned
- *(hls)* a recorder cursor records a publisher without FETCH (backport #5209)
- *(net)* move open IETF group streams on a priority update
- *(net)* read each IETF uni stream's type in its own task (backport #5086)
- *(net)* an ended track expires a shared group unless it is a live edge
- *(net)* a warm copy's expiry no longer aborts the relay's latest group
- *(net)* accept a clear FIRST_OBJECT that starts at object 0 (backport #5027) ([#5069](https://github.com/moq-dev/moq/pull/5069))

### Other

- Merge remote-tracking branch 'origin/release' into iterate/backport-5300
- Merge pull request #5164 from moq-dev/backport/ietf-fin-review-followups
- *(net)* an unacknowledged FIN follows priority updates
- Merge pull request #5126 from moq-dev/backport/anonymous-dial-hop
- Merge pull request #5133 from moq-dev/backport/ietf-fin-keeps-subscription
- Merge pull request #5127 from moq-dev/backport/end-of-group-status
- Merge pull request #5094 from moq-dev/quest/m0/release-22/location-filter
- *(net)* pin when ended tracks sharing a group release it

## [0.3.10](https://github.com/moq-dev/moq/compare/moq-net-v0.3.9...moq-net-v0.3.10) - 2026-10-05

### Fixed

- *(net)* a track's first appended group skips every key below it, so a reader asking from the oldest group of a time-keyed track no longer waits forever on keys below its first group
- *(net)* widen only frame-bounded starts to the head; pin the peer's own read
- *(net)* a relay resuming mid-group asks upstream for the group's head

### Other

- *(net)* cover a frame-precise resume arriving at the relay itself

## [0.3.9](https://github.com/moq-dev/moq/compare/moq-net-v0.3.8...moq-net-v0.3.9) - 2026-10-03

### Fixed

- *(net)* keep track::Fetching unwind safe
- *(net)* a subscriber hands its cursors off to a park's cache ([#4698](https://github.com/moq-dev/moq/pull/4698))
- *(ietf)* refuse SUBSCRIBE_TRACKS per request with NOT_SUPPORTED ([#4685](https://github.com/moq-dev/moq/pull/4685))
- *(net)* cancel an abandoned lite FETCH upstream, before or after the answer ([#4691](https://github.com/moq-dev/moq/pull/4691))
- *(net)* a truncated spliced group fails instead of ending cleanly ([#4689](https://github.com/moq-dev/moq/pull/4689))
- *(moq-net)* hold IETF uni streams that arrive before SETUP ([#4686](https://github.com/moq-dev/moq/pull/4686))
- *(net)* a group-only reader subscribes to its replacement copy ([#4491](https://github.com/moq-dev/moq/pull/4491))
- *(net)* preserve session close outcomes for tracks and groups ([#4663](https://github.com/moq-dev/moq/pull/4663))
- *(net)* a takeover keeps the open group's head for later readers ([#4655](https://github.com/moq-dev/moq/pull/4655))
- *(net)* end a lite SUBSCRIBE or FETCH once the requester leaves ([#4531](https://github.com/moq-dev/moq/pull/4531))
- *(ietf)* discard padding streams and close on unknown uni types ([#4603](https://github.com/moq-dev/moq/pull/4603))
- *(net)* a spliced group's end is asked from the seam, not frame 0 ([#4651](https://github.com/moq-dev/moq/pull/4651))
- *(ietf)* decode every legal request and refuse per request ([#4610](https://github.com/moq-dev/moq/pull/4610))
- *(moq-net)* back received frame buffers by bytes received ([#4609](https://github.com/moq-dev/moq/pull/4609))
- *(moq-net)* hold route updates so a withdrawal retracts once ([#4642](https://github.com/moq-dev/moq/pull/4642))
- *(net)* prune departed subscribers on every aggregate wake ([#4633](https://github.com/moq-dev/moq/pull/4633))
- *(net)* prune departed subscribers only when the list would grow ([#4627](https://github.com/moq-dev/moq/pull/4627))
- *(net)* prune departed subscribers when registering a new one ([#4604](https://github.com/moq-dev/moq/pull/4604))
- *(moq-net)* a stream reset with an unmapped code no longer ends an IETF session ([#4602](https://github.com/moq-dev/moq/pull/4602))

### Other

- *(net)* share route ranking across announcement cursors ([#4634](https://github.com/moq-dev/moq/pull/4634))
- *(moxygen)* Moxygen compatibility ([#4253](https://github.com/moq-dev/moq/pull/4253))

## [0.3.8](https://github.com/moq-dev/moq/compare/moq-net-v0.3.7...moq-net-v0.3.8) - 2026-09-30

### Added

- *(lite)* moq-lite-07 switches to 64-bit leading-ones varints ([#4455](https://github.com/moq-dev/moq/pull/4455))
- *(net)* BigInt-free varint codec, internal U64, and checked Varint.decode ([#4454](https://github.com/moq-dev/moq/pull/4454))
- *(net)* drain queued stream data before a graceful close ([#4430](https://github.com/moq-dev/moq/pull/4430))
- *(net)* read a subtree through an origin mount ([#4271](https://github.com/moq-dev/moq/pull/4271))

### Fixed

- *(net)* send the AUTHORITY setup option from moqt:// clients ([#4578](https://github.com/moq-dev/moq/pull/4578))
- *(net)* re-resolve a splice successor on every judgment
- *(net)* preserve cached history for late relay subscribers ([#4472](https://github.com/moq-dev/moq/pull/4472))
- *(net)* align IETF object extension limits ([#4475](https://github.com/moq-dev/moq/pull/4475))
- *(net)* cancel an unwanted lite track still waiting on TRACK_INFO ([#4494](https://github.com/moq-dev/moq/pull/4494))
- *(net)* skip announce updates the peer cannot tell apart ([#4423](https://github.com/moq-dev/moq/pull/4423))
- *(net)* an origin::Dynamic keeps its origin alive ([#4417](https://github.com/moq-dev/moq/pull/4417))
- *(net)* resolve a relayed subscription's start from its source ([#4387](https://github.com/moq-dev/moq/pull/4387))
- *(moq-net)* hide routes through a peer that withdrew the prefix ([#4399](https://github.com/moq-dev/moq/pull/4399))
- *(net)* forget spliced tracks unread for the linger, finished ones included ([#4361](https://github.com/moq-dev/moq/pull/4361))
- *(net)* select scoped routes after filtering, not before ([#4363](https://github.com/moq-dev/moq/pull/4363))
- *(net)* refuse chained and wildcard origin mounts in any order ([#4362](https://github.com/moq-dev/moq/pull/4362))
- *(net)* keep an aborted track's finished groups, expire ended tracks ([#4378](https://github.com/moq-dev/moq/pull/4378))
- *(net)* keep a settled track's groups when it is aborted ([#4351](https://github.com/moq-dev/moq/pull/4351))

### Other

- *(moq-net)* watch mesh_withdraw's cursor from its own task ([#4564](https://github.com/moq-dev/moq/pull/4564))
- Merge pull request #4561 from moq-dev/quest/m1/cluster-publisher-in-place
- Merge pull request #4484 from moq-dev/quest/m1/splice-edges
- Merge remote-tracking branch 'origin/main' into quest/m1/splice-edges
- *(quest)* drop suffix-based routing from the plans ([#4382](https://github.com/moq-dev/moq/pull/4382))

## [0.3.7](https://github.com/moq-dev/moq/compare/moq-net-v0.3.6...moq-net-v0.3.7) - 2026-09-27

### Added

- *(mux)* detect delay and jitter on JSON and binary tracks ([#4270](https://github.com/moq-dev/moq/pull/4270))
- *(net)* the SETUP AUTHORIZATION TOKEN option reaches the verifier ([#4278](https://github.com/moq-dev/moq/pull/4278))

### Fixed

- *(net)* settle lite-07 tails on stream counts ([#4224](https://github.com/moq-dev/moq/pull/4224))
- *(net)* announce a covering route to a narrower prefix instead of panicking ([#4302](https://github.com/moq-dev/moq/pull/4302))

### Other

- fix stale agent rules, the moq-net hop range, and the ffi unannounce doc ([#4305](https://github.com/moq-dev/moq/pull/4305))

## [0.3.6](https://github.com/moq-dev/moq/compare/moq-net-v0.3.5...moq-net-v0.3.6) - 2026-09-26

### Added

- end a broadcast with close() in every language ([#4031](https://github.com/moq-dev/moq/pull/4031))

### Fixed

- *(net)* reject undeclared subscription ends ([#4231](https://github.com/moq-dev/moq/pull/4231))
- *(net)* retain retired counters in host snapshots ([#4238](https://github.com/moq-dev/moq/pull/4238))
- *(net)* end a track with its session's error when the session dies ([#4120](https://github.com/moq-dev/moq/pull/4120))

### Other

- rename CLAUDE.md to AGENTS.md ([#4235](https://github.com/moq-dev/moq/pull/4235))
- *(moq-net)* model the dash aggregator's stats load in the session bench ([#4233](https://github.com/moq-dev/moq/pull/4233))
- *(kio)* keep a parked waiter that quiet lists still hold ([#4240](https://github.com/moq-dev/moq/pull/4240))
- *(moq-net)* bench lite-06, smoke-run benches nightly, refresh perf quests ([#4229](https://github.com/moq-dev/moq/pull/4229))

## [0.3.5](https://github.com/moq-dev/moq/compare/moq-net-v0.3.4...moq-net-v0.3.5) - 2026-09-26

### Added

- *(net)* count lite-07 group streams in SUBSCRIBE_END ([#4118](https://github.com/moq-dev/moq/pull/4118))

### Fixed

- *(net)* accept EXPIRES in SUBSCRIBE_OK, PUBLISH_OK, and REQUEST_OK ([#4195](https://github.com/moq-dev/moq/pull/4195))

## [0.3.4](https://github.com/moq-dev/moq/compare/moq-net-v0.3.3...moq-net-v0.3.4) - 2026-09-25

### Fixed

- *(net)* skip a stale warm cache on an IETF rejoin ([#4150](https://github.com/moq-dev/moq/pull/4150))

## [0.3.3](https://github.com/moq-dev/moq/compare/moq-net-v0.3.2...moq-net-v0.3.3) - 2026-09-25

### Fixed

- *(net)* end an IETF subscription from its PUBLISH_DONE ([#4083](https://github.com/moq-dev/moq/pull/4083))
- *(net)* use the registered IETF priority property and TRACK_STATUS/FETCH refusal codes ([#3937](https://github.com/moq-dev/moq/pull/3937))

## [0.3.2](https://github.com/moq-dev/moq/compare/moq-net-v0.3.1...moq-net-v0.3.2) - 2026-09-25

### Added

- *(net)* hide dot-named broadcasts from discovery (moq-lite-07) ([#4060](https://github.com/moq-dev/moq/pull/4060))
- *(relay)* retag a live session's stats when a re-check moves its tier ([#4057](https://github.com/moq-dev/moq/pull/4057))
- *(net)* an announce says whether its route entered here or from a peer ([#3972](https://github.com/moq-dev/moq/pull/3972))

### Fixed

- *(net)* keep a lost spliced group lost ([#4077](https://github.com/moq-dev/moq/pull/4077))
- *(net)* bound the moq-net loom models so the nightly finishes ([#4071](https://github.com/moq-dev/moq/pull/4071))
- *(net)* a broadcast exists only while announced ([#4021](https://github.com/moq-dev/moq/pull/4021))

### Other

- fold unit tests into `just check`, split CI into `just ci check|test` ([#4078](https://github.com/moq-dev/moq/pull/4078))

## [0.3.1](https://github.com/moq-dev/moq/compare/moq-net-v0.3.0...moq-net-v0.3.1) - 2026-09-24

### Fixed

- *(relay)* keep only finished groups warm when a track goes idle ([#3977](https://github.com/moq-dev/moq/pull/3977))
- *(net)* don't end in-flight tracks when their broadcast ends ([#4007](https://github.com/moq-dev/moq/pull/4007))

### Other

- rename in-repo smoke test to interop ([#3963](https://github.com/moq-dev/moq/pull/3963))

## [0.3.0](https://github.com/moq-dev/moq/compare/moq-net-v0.2.22...moq-net-v0.3.0) - 2026-09-23

### Added

- *(moq-net)* reset an unanswered control request with CONTROL_TIMEOUT ([#3913](https://github.com/moq-dev/moq/pull/3913))
- *(net)* origin failover as a state machine ([#3895](https://github.com/moq-dev/moq/pull/3895))
- *(moq-net)* add moq-transport draft-22 (moqt-22) ([#3858](https://github.com/moq-dev/moq/pull/3858))
- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(net)* [**breaking**] scope origins with any pattern union and report announce matches ([#3746](https://github.com/moq-dev/moq/pull/3746))
- *(net)* negotiate the cluster extension with HOP_ID ([#3747](https://github.com/moq-dev/moq/pull/3747))

### Fixed

- *(net)* announce local broadcasts on origin cursors ([#3928](https://github.com/moq-dev/moq/pull/3928))
- tighten release APIs and preserve Lite compatibility ([#3933](https://github.com/moq-dev/moq/pull/3933))
- *(net)* retain spliced warm cache ([#3814](https://github.com/moq-dev/moq/pull/3814))
- *(net)* wake the demand aggregate when its widest subscriber changes ([#3785](https://github.com/moq-dev/moq/pull/3785))

### Other

- allocation-free binary stats ([#3918](https://github.com/moq-dev/moq/pull/3918))
- *(net)* sweep the idle serve poll over a session's routes ([#3924](https://github.com/moq-dev/moq/pull/3924))
- *(net)* routed_broadcast waits on the watch alone ([#3901](https://github.com/moq-dev/moq/pull/3901))
- *(net)* sweep duplicate routes at one prefix ([#3922](https://github.com/moq-dev/moq/pull/3922))
- *(net)* wake a front only when a covering route changes ([#3884](https://github.com/moq-dev/moq/pull/3884))
- *(net)* key the origin route table by prefix ([#3882](https://github.com/moq-dev/moq/pull/3882))
- *(net)* build a route's prefix claim once, not per cursor visit ([#3881](https://github.com/moq-dev/moq/pull/3881))
- *(mux)* [**breaking**] share media rate policy ([#3840](https://github.com/moq-dev/moq/pull/3840))
- *(just)* consolidate full-suite actions ([#3823](https://github.com/moq-dev/moq/pull/3823))
- *(net)* [**breaking**] name path roles without new types ([#3826](https://github.com/moq-dev/moq/pull/3826))
- *(net)* [**breaking**] return the next deadline from driver polls ([#3828](https://github.com/moq-dev/moq/pull/3828))
- *(net)* [**breaking**] drive time and cache cleanup explicitly ([#3825](https://github.com/moq-dev/moq/pull/3825))
- *(net)* expose route cost fields ([#3802](https://github.com/moq-dev/moq/pull/3802))
- *(net)* format the merged track test ([#3791](https://github.com/moq-dev/moq/pull/3791))
- Merge remote-tracking branch 'origin/main' into dev

### Added

- `group::Producer::used` waits until the group has a consumer, matching `unused`.
- `StreamError::ControlTimeout` (moq-lite stream code 0x31): a request stream torn down because the peer never answered, distinct from `DeliveryTimeout`. The moq-transport registry has no value for it, so an IETF peer is sent INTERNAL_ERROR.

### Fixed

- An origin front drops the source track when its last reader leaves, instead of holding the upstream copy for `TRACK_IDLE_LINGER`.

### Changed

- [**breaking**] `stats::Registry::report` refills a caller-owned `&mut Report` instead of returning a new one, so an interval drain reuses its buffers.
- [**breaking**] Dead exports removed: `Hops::replace_first`, `origin::Dynamic::{hop, root}`, `DRAIN_COST` / `MAX_COST` (use `Cost::{DRAIN, MAX}`), `broadcast::Producer::remove_track`, `track::Producer::start_sequence`, `Subscriber::with_groups`, `Ordered::with_groups`, `group::Consumer::with_frames`, `cache::Pool::same_pool`, `Timestamp::new_const`, `Error::to_code`, `Route::with_hop` (build `Hops` and use `with_hops`), and `Cost: From<(u64, u64)>` (use `Cost { warm, cold }`).
- [**breaking**] `track::SubscriberControl` is `track::Control`, `track::GroupRequest` is `group::Request`, `ConnectionStats` is `session::Stats` with `estimated_send_rate` / `estimated_recv_rate` as `Option<bandwidth::Rate>`, and the paused handshake `Request<S, R>` is `server::Handshake`.
- [**breaking**] `create_track`, `reserve_track`, `unique_track`, `finish`, `create_group`, and `append_group` take `&self`. `track::Consumer::info()` is `query()`. `track::Demand` gains `is_used` / `poll_used` / `poll_unused`. `track::Producer::poll_unused` returns `Poll<Result<()>>`. `bandwidth::Producer::closed()` returns the cause.
- [**breaking**] `stats::Presence` and `stats::Traffic` name both edges of each cumulative pair `*_started` / `*_ended` (`sessions_started` / `sessions_ended`, `announces_started` / `announces_ended`, `broadcasts_*`, `subscriptions_*`). Serialize still writes the previous `announced` / `*_closed` names beside the new ones; deserialize accepts either spelling, with the canonical name winning.
- [**breaking**] `origin::Info` is `origin::Config` with public fields and no `with_*` builders. `Producer::info()` is `config()`.
- [**breaking**] `origin::Config::default()` mints a random hop, `Config::id` is `hop`, and origin handles expose `hop()` instead of dereferencing to `Hop`. Random hops stay below 2^53, so legacy `@moq/lite` clients limited to `Number.MAX_SAFE_INTEGER` still decode them; current `@moq/net` clients decode the full 62-bit wire range as `bigint`.
- [**breaking**] `origin::Producer::scope(root, patterns)` and `origin::Consumer::scope(root, patterns)` replace the separate `with_root` / `scope` calls and return `Result` with `Unauthorized` for an empty grant.
- [**breaking**] `origin::Pending` is `origin::Requesting`, the consumer-side wait for a request to resolve.
- `origin::Producer::publish(path, route)` creates and advertises a broadcast together.
- [**breaking**] `track::Producer::write_datagram(Datagram)` is now `insert_datagram(sequence, timestamp, payload)`, matching TypeScript `insertDatagram`. The supplied sequence is preserved; `append_datagram` remains the next-sequence convenience.
- [**breaking**] `Timescale` no longer implements `From<NonZero<u64>>`. Use `Timescale::new` or `TryFrom` so values above the QUIC varint range are refused at construction.
- Register moq-lite stream codes NOT_FOUND 0x33, OLD 0x34, and EVICTED 0x35 so a cache miss round-trips as the named variant instead of an opaque reserved-range placeholder.
- Every received protocol code is `Error::Session` / `Error::Stream`, preserving
  its registry and numeric value, including cancellation and internal-error codes.

## [0.2.22](https://github.com/moq-dev/moq/compare/moq-net-v0.2.21...moq-net-v0.2.22) - 2026-09-17

### Fixed

- *(moq-net)* a remote source never displaces a local publisher ([#3694](https://github.com/moq-dev/moq/pull/3694))

## [0.2.21](https://github.com/moq-dev/moq/compare/moq-net-v0.2.20...moq-net-v0.2.21) - 2026-09-13

### Fixed

- *(kio)* bound waiter registration work ([#3635](https://github.com/moq-dev/moq/pull/3635))
- *(moq-net)* scope-check the dynamic fallback in request_broadcast ([#3624](https://github.com/moq-dev/moq/pull/3624))
- *(net)* never reuse generated track names ([#3594](https://github.com/moq-dev/moq/pull/3594))
- satisfy the nightly license audit ([#3592](https://github.com/moq-dev/moq/pull/3592))
- *(moq-net)* reject incompatible copies during failover ([#3521](https://github.com/moq-dev/moq/pull/3521))

## [0.2.19](https://github.com/moq-dev/moq/compare/moq-net-v0.2.18...moq-net-v0.2.19) - 2026-09-09

### Added

- *(obs)* add connection stats and encoding controls to the MoQ dock ([#3453](https://github.com/moq-dev/moq/pull/3453))
- *(moq-net)* stitch a draft-20 fill into the group it joined ([#3325](https://github.com/moq-dev/moq/pull/3325))

### Fixed

- *(moq-net)* prune origin nodes that nothing is using ([#3537](https://github.com/moq-dev/moq/pull/3537))
- *(moq-net)* a group consumer is one cursor, so an evicted group skips instead of ending the export ([#3515](https://github.com/moq-dev/moq/pull/3515))
- *(moq-net)* keep the draft-14/15 namespace map consistent and let it shrink ([#3481](https://github.com/moq-dev/moq/pull/3481))
- *(relay)* stop the cache headroom governor with its pool ([#3487](https://github.com/moq-dev/moq/pull/3487))
- *(moq-net)* answer for a name the broadcast never served ([#3366](https://github.com/moq-dev/moq/pull/3366))
- *(moq-net)* give control streams a send order above the media ([#3389](https://github.com/moq-dev/moq/pull/3389))

### Other

- fold the moq-net fuzz harness into the workspace ([#3543](https://github.com/moq-dev/moq/pull/3543))
- run orphaned test suites nightly ([#3538](https://github.com/moq-dev/moq/pull/3538))
- make the agent guides minimal and situational ([#3469](https://github.com/moq-dev/moq/pull/3469))
- *(moq-net)* guard the fuzz workspace lockfile ([#3465](https://github.com/moq-dev/moq/pull/3465))
- abandon the track re-announce quest ([#3459](https://github.com/moq-dev/moq/pull/3459))

## [0.2.18](https://github.com/moq-dev/moq/compare/moq-net-v0.2.17...moq-net-v0.2.18) - 2026-09-02

### Added

- *(moq-net)* expose broadcast demand on the read handle ([#3330](https://github.com/moq-dev/moq/pull/3330))

### Fixed

- *(moq-net)* serve the rest of a group whose front evicted ([#3323](https://github.com/moq-dev/moq/pull/3323))
- *(moq-net)* drop an incoming group that starts after object 0 ([#3308](https://github.com/moq-dev/moq/pull/3308))
- *(moq-net)* walk every spliced segment when resolving the live edge ([#3290](https://github.com/moq-dev/moq/pull/3290))
- *(moq-net)* stop stamping objects with an undeclared timescale ([#3310](https://github.com/moq-dev/moq/pull/3310))

## [0.2.17](https://github.com/moq-dev/moq/compare/moq-net-v0.2.16...moq-net-v0.2.17) - 2026-09-01

### Other

- *(rs)* simplify poll propagation ([#3307](https://github.com/moq-dev/moq/pull/3307))

## [0.2.16](https://github.com/moq-dev/moq/compare/moq-net-v0.2.15...moq-net-v0.2.16) - 2026-09-01

### Added

- *(moq-net)* add moq-transport draft-20 (moqt-20) ([#3255](https://github.com/moq-dev/moq/pull/3255))
- *(json)* add a sliding-window mode ([#3168](https://github.com/moq-dev/moq/pull/3168))
- add local regression benchmark suite ([#3093](https://github.com/moq-dev/moq/pull/3093))
- *(net)* batch frame reads and writes through a reusable buffer ([#3090](https://github.com/moq-dev/moq/pull/3090))

### Fixed

- *(net)* send registered PUBLISH_DONE statuses ([#3232](https://github.com/moq-dev/moq/pull/3232))
- *(net)* escape slashes in IETF namespaces ([#3226](https://github.com/moq-dev/moq/pull/3226))
- *(net)* bound lite message sizes ([#3222](https://github.com/moq-dev/moq/pull/3222))

### Other

- *(net)* fuzz the wire codecs ([#3198](https://github.com/moq-dev/moq/pull/3198))
- *(net)* reduce priority queue churn ([#3211](https://github.com/moq-dev/moq/pull/3211))
- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))
- *(net)* seek instead of scan for the next in-range group ([#3088](https://github.com/moq-dev/moq/pull/3088))
- *(net)* assert a stalled write releases the group it was serving ([#3095](https://github.com/moq-dev/moq/pull/3095))

## [0.2.15](https://github.com/moq-dev/moq/compare/moq-net-v0.2.14...moq-net-v0.2.15) - 2026-08-26

### Fixed

- *(net)* track lite announces the peer sent, not the ones we kept ([#3065](https://github.com/moq-dev/moq/pull/3065))
- *(net)* count reads as cache accesses for eviction and expiry ([#3062](https://github.com/moq-dev/moq/pull/3062))
- *(net)* scope what an assigned identity actually suppresses ([#3057](https://github.com/moq-dev/moq/pull/3057))
- *(net)* assign anonymous server peers an origin ([#3042](https://github.com/moq-dev/moq/pull/3042))
- *(net)* restore dynamic routing APIs ([#3038](https://github.com/moq-dev/moq/pull/3038))
- *(net)* deprecate unsupported dynamic routing ([#3029](https://github.com/moq-dev/moq/pull/3029))

## [0.2.14](https://github.com/moq-dev/moq/compare/moq-net-v0.2.13...moq-net-v0.2.14) - 2026-08-24

### Added

- *(moq-gst)* publish opaque application data tracks

### Fixed

- *(moq-net)* let a ready response beat local abandonment ([#3004](https://github.com/moq-dev/moq/pull/3004))
- *(moq-net)* cancel IETF subscriptions instead of only closing the stream ([#2993](https://github.com/moq-dev/moq/pull/2993))

### Other

- *(moq-net)* hand lite group chunks to the transport by reference ([#2975](https://github.com/moq-dev/moq/pull/2975))

## [0.2.13](https://github.com/moq-dev/moq/compare/moq-net-v0.2.12...moq-net-v0.2.13) - 2026-08-20

### Added

- *(moq-net)* add Path::relative, replacing moq_transcode::source_reference ([#2906](https://github.com/moq-dev/moq/pull/2906))

### Fixed

- *(moq-net)* report PROBE partially, and only advertise Probe we can honour ([#2945](https://github.com/moq-dev/moq/pull/2945))
- *(moq-net)* keep an anonymous publisher's source across a NAMESPACE update ([#2908](https://github.com/moq-dev/moq/pull/2908))
- *(net)* encode draft 17 message parameters by type ([#2884](https://github.com/moq-dev/moq/pull/2884))

### Other

- *(kio)* dedup waiter registration so Park can reuse a parked waiter ([#2905](https://github.com/moq-dev/moq/pull/2905))

## [0.2.12](https://github.com/moq-dev/moq/compare/moq-net-v0.2.11...moq-net-v0.2.12) - 2026-08-14

### Fixed

- *(path)* resolve catalog references like URLs ([#2855](https://github.com/moq-dev/moq/pull/2855))
- *(moq-net)* serve an IETF subscribe from the live edge ([#2862](https://github.com/moq-dev/moq/pull/2862))
- *(net)* stop blocking connect on the initial announce set ([#2856](https://github.com/moq-dev/moq/pull/2856))
- *(net)* wake a capped subscriber when its parked group is evicted ([#2844](https://github.com/moq-dev/moq/pull/2844))
- *(net)* decode largest object in subscribe ok ([#2837](https://github.com/moq-dev/moq/pull/2837))

## [0.2.11](https://github.com/moq-dev/moq/compare/moq-net-v0.2.10...moq-net-v0.2.11) - 2026-08-13

### Added

- *(net)* announce namespaces unasked, with a SETUP opt-out ([#2748](https://github.com/moq-dev/moq/pull/2748))

### Fixed

- *(net)* keep a live-edge subscriber at the live edge across a takeover ([#2785](https://github.com/moq-dev/moq/pull/2785))
- *(net)* serve subscriptions in arrival order so reordered groups aren't dropped ([#2771](https://github.com/moq-dev/moq/pull/2771))
- *(net)* only a new publisher re-arms the origin takeover gate ([#2746](https://github.com/moq-dev/moq/pull/2746))
- *(native)* generate protocol version help ([#2719](https://github.com/moq-dev/moq/pull/2719))
- *(net)* re-arm the takeover gate on every route observation ([#2742](https://github.com/moq-dev/moq/pull/2742))
- *(net)* restore displaced broadcast publishers ([#2740](https://github.com/moq-dev/moq/pull/2740))
- *(net)* invert stream priority to match transport send-order semantics ([#2720](https://github.com/moq-dev/moq/pull/2720))
- *(net)* tolerate incoming streams that die before their first byte ([#2721](https://github.com/moq-dev/moq/pull/2721))

### Other

- *(net)* cover multi-track failover and a partial-list standby ([#2713](https://github.com/moq-dev/moq/pull/2713))

## [0.2.10](https://github.com/moq-dev/moq/compare/moq-net-v0.2.9...moq-net-v0.2.10) - 2026-08-07

### Fixed

- *(net)* keep UNKNOWN publishers announced across relay loops ([#2718](https://github.com/moq-dev/moq/pull/2718))

## [0.2.9](https://github.com/moq-dev/moq/compare/moq-net-v0.2.8...moq-net-v0.2.9) - 2026-08-06

### Fixed

- *(moq-net)* stop a reflected announce from evicting the source we publish ([#2684](https://github.com/moq-dev/moq/pull/2684))
- *(moq-wasm)* repair the consume path and gate wasm32 in CI ([#2683](https://github.com/moq-dev/moq/pull/2683))
- *(moq-net)* close the session on a malformed NAMESPACE ([#2667](https://github.com/moq-dev/moq/pull/2667))
- *(moq-net)* move the publisher group order out of message parameters ([#2677](https://github.com/moq-dev/moq/pull/2677))
- *(net)* let the accepting side pick the retention window when the wire carries none ([#2657](https://github.com/moq-dev/moq/pull/2657))
- *(moq-net)* send IETF subscribe/fetch rejections without resetting the stream ([#2673](https://github.com/moq-dev/moq/pull/2673))

### Other

- *(moq-net)* describe what with_cost actually prices ([#2668](https://github.com/moq-dev/moq/pull/2668))
- *(moq-net)* give lite::start a Config, like ietf::start ([#2686](https://github.com/moq-dev/moq/pull/2686))

## [0.2.8](https://github.com/moq-dev/moq/compare/moq-net-v0.2.7...moq-net-v0.2.8) - 2026-08-05

### Added

- *(net)* implement the MoQ Cluster extension over moq-transport ([#2629](https://github.com/moq-dev/moq/pull/2629))
- *(net)* solicited PUBLISH_NAMESPACE and rejected PUBLISH ([#2643](https://github.com/moq-dev/moq/pull/2643))

### Fixed

- *(moq-net)* harden origin resume/route serving ([#2666](https://github.com/moq-dev/moq/pull/2666))
- *(moq-net)* key the v14/v15 namespace lookup by direction ([#2664](https://github.com/moq-dev/moq/pull/2664))
- *(moq-net)* let the last owner out decide the detach ([#2659](https://github.com/moq-dev/moq/pull/2659))
- *(moq-net)* preserve abrupt detach across owners ([#2654](https://github.com/moq-dev/moq/pull/2654))
- *(moq-net)* detach an abnormally-lost namespace stream abruptly ([#2616](https://github.com/moq-dev/moq/pull/2616))
- *(moq-stats)* hold subscriptions for uncreated tier tracks open with zeros ([#2642](https://github.com/moq-dev/moq/pull/2642))
- *(net)* abort a refused track instantly instead of sweeping and retrying ([#2637](https://github.com/moq-dev/moq/pull/2637))
- *(moq-net)* subscribe to the ietf peer's namespace, not our own root ([#2612](https://github.com/moq-dev/moq/pull/2612))

### Other

- *(moq-net)* drive the NAMESPACE response through the real read loop ([#2634](https://github.com/moq-dev/moq/pull/2634))
- render gate, Hop ID 0, cluster rename, and a simplification pass ([#2607](https://github.com/moq-dev/moq/pull/2607))
- Don't warn on Alive::drop if aborted ([#2580](https://github.com/moq-dev/moq/pull/2580))

## [0.2.7](https://github.com/moq-dev/moq/compare/moq-net-v0.2.6...moq-net-v0.2.7) - 2026-08-03

### Added

- *(kio)* add WaiterCell and Queue ([#2560](https://github.com/moq-dev/moq/pull/2560))

### Fixed

- *(loc)* adopt the draft-ietf-moq-loc-04 Timestamp code point, and align relay-hops with lite-06 ([#2581](https://github.com/moq-dev/moq/pull/2581))
- *(native)* send the request path and query in the SETUP on every URI-less transport ([#2572](https://github.com/moq-dev/moq/pull/2572))

### Other

- *(kio)* rename WaiterCell to Park ([#2583](https://github.com/moq-dev/moq/pull/2583))
- add Client::with_peer_hop for peers that declare no identity ([#2577](https://github.com/moq-dev/moq/pull/2577))

## [0.2.6](https://github.com/moq-dev/moq/compare/moq-net-v0.2.5...moq-net-v0.2.6) - 2026-07-31

### Added

- *(relay)* expose internal nodes endpoint ([#2555](https://github.com/moq-dev/moq/pull/2555))

### Fixed

- *(net)* stop a lingering track spinning on its departed route, and still release it when idle ([#2565](https://github.com/moq-dev/moq/pull/2565))

## [0.2.5](https://github.com/moq-dev/moq/compare/moq-net-v0.2.4...moq-net-v0.2.5) - 2026-07-29

### Added

- *(net)* fail over across redundant publishers via per-peer route selection ([#2473](https://github.com/moq-dev/moq/pull/2473))
- *(net)* drop Exclude Hop from ANNOUNCE_REQUEST in lite-06 ([#2550](https://github.com/moq-dev/moq/pull/2550))

### Fixed

- *(net)* prefer the newest route so a reconnect takes over immediately ([#2556](https://github.com/moq-dev/moq/pull/2556))

### Other

- *(kio,net)* model-check the concurrent handoffs with loom ([#2543](https://github.com/moq-dev/moq/pull/2543))

## [0.2.4](https://github.com/moq-dev/moq/compare/moq-net-v0.2.3...moq-net-v0.2.4) - 2026-07-27

### Added

- *(kio)* add a poll-native Deadline and adopt it in moq-net ([#2536](https://github.com/moq-dev/moq/pull/2536))

### Fixed

- *(net)* release cache-pool registrations so publishers stop leaking ([#2525](https://github.com/moq-dev/moq/pull/2525))

### Other

- *(net)* replace the global LRU cache pool with per-track write-time eviction ([#2526](https://github.com/moq-dev/moq/pull/2526))

## [0.2.3](https://github.com/moq-dev/moq/compare/moq-net-v0.2.2...moq-net-v0.2.3) - 2026-07-25

### Added

- *(net)* release idle spliced tracks after a linger ([#2505](https://github.com/moq-dev/moq/pull/2505))
- *(relay)* add --cache-duration ceiling on cached group age ([#2494](https://github.com/moq-dev/moq/pull/2494))

### Fixed

- *(net)* avoid duplicate subscribe streams ([#2513](https://github.com/moq-dev/moq/pull/2513))
- *(moq-net)* keep the clean end of a finished group that ages out ([#2506](https://github.com/moq-dev/moq/pull/2506))
- *(net)* tear down idle upstream subscriptions ([#2500](https://github.com/moq-dev/moq/pull/2500))

## [0.2.2](https://github.com/moq-dev/moq/compare/moq-net-v0.2.1...moq-net-v0.2.2) - 2026-07-24

### Added

- *(moq-net)* linger a broadcast across an ungraceful source loss ([#2469](https://github.com/moq-dev/moq/pull/2469))

## [0.2.1](https://github.com/moq-dev/moq/compare/moq-net-v0.2.0...moq-net-v0.2.1) - 2026-07-23

### Other

- *(rust)* pin the toolchain and correct the MSRV claims ([#2462](https://github.com/moq-dev/moq/pull/2462))

## [0.2.0](https://github.com/moq-dev/moq/compare/moq-net-v0.1.18...moq-net-v0.2.0) - 2026-07-22

### Added

- *(stats)* count datagrams in the model layer ([#2430](https://github.com/moq-dev/moq/pull/2430))
- *(net)* route by cumulative cost on lite-06 announcements ([#2424](https://github.com/moq-dev/moq/pull/2424))
- *(net)* [**breaking**] accept an empty PATH and default it to "" across protocols ([#2414](https://github.com/moq-dev/moq/pull/2414))
- *(net)* [**breaking**] extract stats publishing into moq-stats with compressed tracks ([#2380](https://github.com/moq-dev/moq/pull/2380))
- *(moq-net)* coalesce concurrent group fetches behind a shared Requests queue ([#2328](https://github.com/moq-dev/moq/pull/2328))
- *(moq-net)* [**breaking**] unify the latency budget as latency_max ([#2176](https://github.com/moq-dev/moq/pull/2176))
- *(moq-video)* [**breaking**] adapt the encoder bitrate to the congestion-control estimate ([#2303](https://github.com/moq-dev/moq/pull/2303))

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))
- *(moq-net)* exclude dropped subscribers from the aggregate ([#2351](https://github.com/moq-dev/moq/pull/2351)) ([#2370](https://github.com/moq-dev/moq/pull/2370))
- *(net)* [**breaking**] align js/net and the moq-lite draft on the exclusive SUBSCRIBE_END ([#2333](https://github.com/moq-dev/moq/pull/2333))
- *(bindings)* [**breaking**] honor declared track ends, unify abort error codes, and dedupe libmoq's native link list ([#2306](https://github.com/moq-dev/moq/pull/2306))

### Other

- *(moq-net)* cover the announce loop's demand/linger state machine ([#2429](https://github.com/moq-dev/moq/pull/2429))
- *(stats)* [**breaking**] collect traffic counters in the model layer ([#2427](https://github.com/moq-dev/moq/pull/2427))
- Merge branch 'main' into dev
- *(stats)* [**breaking**] remove internal tier defaults ([#2411](https://github.com/moq-dev/moq/pull/2411))
- *(net)* [**breaking**] route everything through create_broadcast, gate announce on Route.live ([#2396](https://github.com/moq-dev/moq/pull/2396))
- migrate subscriptions transparently across connections ([#2241](https://github.com/moq-dev/moq/pull/2241))
- *(net)* [**breaking**] drop moq-net's direct tokio dependency ([#2377](https://github.com/moq-dev/moq/pull/2377))
- *(moq-net)* [**breaking**] rename Error::CacheFull to Lagged; document the App/Remote asymmetry ([#2367](https://github.com/moq-dev/moq/pull/2367))
- *(moq-net)* [**breaking**] model Timestamp as an instant; drop panicking arithmetic operators ([#2366](https://github.com/moq-dev/moq/pull/2366))
- *(kio)* [**breaking**] rename Future to Pollable, return Closed from the async API ([#2343](https://github.com/moq-dev/moq/pull/2343))
- *(moq-net)* [**breaking**] expose a real stats module and make Role::Both unrepresentable ([#2348](https://github.com/moq-dev/moq/pull/2348))
- *(moq-net)* [**breaking**] clamp the subscription latency budget once, in the aggregate ([#2349](https://github.com/moq-dev/moq/pull/2349))
- *(moq-net)* [**breaking**] remove Subscriber::get_group; make the sync peek a test hook ([#2339](https://github.com/moq-dev/moq/pull/2339))
- *(moq-net)* [**breaking**] fix Request::accept's lying doc + panic path and Session::closed's fake Result ([#2334](https://github.com/moq-dev/moq/pull/2334))
- align media docs and priorities ([#2336](https://github.com/moq-dev/moq/pull/2336))
- *(net)* [**breaking**] caller-driven sessions via a (Session, Driver) pair ([#2302](https://github.com/moq-dev/moq/pull/2302))
- *(moq-net)* [**breaking**] remove Announced::Restart; a replacement is an unannounce/announce pair ([#2307](https://github.com/moq-dev/moq/pull/2307))
- *(kio)* [**breaking**] delete Consumer write access, add role-less Shared for reverse queues ([#2074](https://github.com/moq-dev/moq/pull/2074))
- Merge branch 'main' into dev
- Merge branch 'main' into dev

## [0.1.18](https://github.com/moq-dev/moq/compare/moq-net-v0.1.17...moq-net-v0.1.18) - 2026-07-15

### Fixed

- *(moq-net)* resolve reordered track aliases ([#2262](https://github.com/moq-dev/moq/pull/2262))

## [0.1.17](https://github.com/moq-dev/moq/compare/moq-net-v0.1.16...moq-net-v0.1.17) - 2026-07-12

### Other

- expose a Prometheus /metrics endpoint for node traffic ([#2172](https://github.com/moq-dev/moq/pull/2172))
- Path memory sharing + 32 max parts enforcement ([#2156](https://github.com/moq-dev/moq/pull/2156))

## [0.1.16](https://github.com/moq-dev/moq/compare/moq-net-v0.1.15...moq-net-v0.1.16) - 2026-07-09

### Added

- *(moq-net,js/net)* add moq-transport draft-19 (moqt-19) ([#2106](https://github.com/moq-dev/moq/pull/2106))

## [0.1.15](https://github.com/moq-dev/moq/compare/moq-net-v0.1.14...moq-net-v0.1.15) - 2026-07-05

### Fixed

- moq-net wasm compatibility ([#2085](https://github.com/moq-dev/moq/pull/2085))

### Other

- Route subscribes through dynamic origins ([#2094](https://github.com/moq-dev/moq/pull/2094))
- [codex] backport moq-wasm to main ([#2086](https://github.com/moq-dev/moq/pull/2086))

## [0.1.14](https://github.com/moq-dev/moq/compare/moq-net-v0.1.13...moq-net-v0.1.14) - 2026-07-04

### Added

- *(moq-net)* hook up the rest of moq-lite-05 wire (TRACK_INFO, SUBSCRIBE_END, frame timestamps) ([#1963](https://github.com/moq-dev/moq/pull/1963))
- *(moq-net)* moq-lite-05 SETUP message + PATH parameter ([#1954](https://github.com/moq-dev/moq/pull/1954))

### Other

- Avoid moq-net and hang release breakage ([#2077](https://github.com/moq-dev/moq/pull/2077))
- [codex] Future-proof moq-net metadata structs ([#2046](https://github.com/moq-dev/moq/pull/2046))
- track announcement byte usage in stats ([#1953](https://github.com/moq-dev/moq/pull/1953))

## [0.1.13](https://github.com/moq-dev/moq/compare/moq-net-v0.1.12...moq-net-v0.1.13) - 2026-06-30

### Added

- *(moq-net)* add OriginProducer::dynamic + infallible OriginConsumer::request_broadcast ([#1913](https://github.com/moq-dev/moq/pull/1913))

### Other

- Backport moq-mux to main (adapted to main's moq-net, no wire/API breaks) ([#1918](https://github.com/moq-dev/moq/pull/1918))

## [0.1.12](https://github.com/moq-dev/moq/compare/moq-net-v0.1.11...moq-net-v0.1.12) - 2026-06-23

### Added

- *(moq-net)* raise max frame size to 32 MiB to match the group cache cap ([#1816](https://github.com/moq-dev/moq/pull/1816))

### Fixed

- *(moq-net)* bound frame size in create_frame/append_frame ([#1882](https://github.com/moq-dev/moq/pull/1882))

## [0.1.11](https://github.com/moq-dev/moq/compare/moq-net-v0.1.10...moq-net-v0.1.11) - 2026-06-16

### Fixed

- *(moq-net)* don't tear down session on unauthorized announce-interest ([#1717](https://github.com/moq-dev/moq/pull/1717))
- *(moq-net)* release cached state when a producer is aborted or dropped ([#1715](https://github.com/moq-dev/moq/pull/1715))

### Other

- rework Producer::poll/wait to a read-only predicate that returns a Mut ([#1735](https://github.com/moq-dev/moq/pull/1735))

## [0.1.10](https://github.com/moq-dev/moq/compare/moq-net-v0.1.9...moq-net-v0.1.10) - 2026-06-10

### Added

- *(moq-net)* tag broadcasts with a per-connection origin hop when the wire carries none ([#1635](https://github.com/moq-dev/moq/pull/1635))

### Fixed

- *(moq-net,js/net)* draft-18 SUBSCRIBE_NAMESPACE, subgroup headers, and announce race ([#1668](https://github.com/moq-dev/moq/pull/1668))

## [0.1.9](https://github.com/moq-dev/moq/compare/moq-net-v0.1.8...moq-net-v0.1.9) - 2026-06-03

### Other

- *(deps)* bump the cargo group (with code fixes for rand/rubato/rcgen) ([#1603](https://github.com/moq-dev/moq/pull/1603))

## [0.1.8](https://github.com/moq-dev/moq/compare/moq-net-v0.1.7...moq-net-v0.1.8) - 2026-06-01

### Other

- count connected sessions per auth root for billing ([#1574](https://github.com/moq-dev/moq/pull/1574))
- deterministic route tie-break for equal-length paths ([#1570](https://github.com/moq-dev/moq/pull/1570))
- wire session stats into the IETF protocol path ([#1560](https://github.com/moq-dev/moq/pull/1560))
- count viewers as distinct per-session subscriptions ([#1553](https://github.com/moq-dev/moq/pull/1553))

## [0.1.7](https://github.com/moq-dev/moq/compare/moq-net-v0.1.6...moq-net-v0.1.7) - 2026-05-30

### Other

- release ([#1496](https://github.com/moq-dev/moq/pull/1496))

## [0.1.6](https://github.com/moq-dev/moq/compare/moq-net-v0.1.5...moq-net-v0.1.6) - 2026-05-30

### Other

- retain entries by liveness instead of a tick retention window ([#1548](https://github.com/moq-dev/moq/pull/1548))
- auto-reconnect sessions; conducer-based Reconnect notifications ([#1544](https://github.com/moq-dev/moq/pull/1544))
- rename conducer crate to kio ([#1547](https://github.com/moq-dev/moq/pull/1547))

## [0.1.4](https://github.com/moq-dev/moq/compare/moq-net-v0.1.3...moq-net-v0.1.4) - 2026-05-24

### Other

- *(stats)* allow multi-segment --stats-node values; move cargo-deny to ci ([#1489](https://github.com/moq-dev/moq/pull/1489))

## [0.1.3](https://github.com/moq-dev/moq/compare/moq-net-v0.1.2...moq-net-v0.1.3) - 2026-05-23

### Other

- Add stats via MoQ broadcasts ([#1442](https://github.com/moq-dev/moq/pull/1442))

## [0.1.2](https://github.com/moq-dev/moq/compare/moq-net-v0.1.1...moq-net-v0.1.2) - 2026-05-21

### Other

- Replace mpsc with conducer for coalesced origin consumer updates ([#1433](https://github.com/moq-dev/moq/pull/1433))

## [0.1.1](https://github.com/moq-dev/moq/compare/moq-net-v0.1.0...moq-net-v0.1.1) - 2026-05-20

### Other

- rename moq-lite package to moq-net ([#1428](https://github.com/moq-dev/moq/pull/1428))

## [0.1.0] - 2026-05-18

### Added

- Initial release as `moq-net`, the networking layer that negotiates either
  the `moq-lite` or `moq-transport` wire protocol at session setup.
