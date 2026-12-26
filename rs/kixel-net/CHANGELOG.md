# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.3](https://github.com/moq-dev/moq/compare/kixel-net-v0.1.2...kixel-net-v0.1.3) - 2026-12-26

### Added

- *(kixel-net,moq-net,moq-relay)* push tracks to one listener over kixel links ([#14095](https://github.com/moq-dev/moq/pull/14095))
- *(kixel-net)* forward 1:1 datagram flows across links and relays ([#14069](https://github.com/moq-dev/moq/pull/14069))
- *(kixel-net,moq-auth)* add push and listen prefix grants ([#14067](https://github.com/moq-dev/moq/pull/14067))
- *(net)* count a Kixel link's announcements, withdrawals, and route closes in stats ([#13898](https://github.com/moq-dev/moq/pull/13898))
- *(kixel-net)* carry each end's Implementation in a link's SETUP ([#13897](https://github.com/moq-dev/moq/pull/13897))
- *(kuic,net)* give up stream and datagram data that would arrive past its deadline ([#13507](https://github.com/moq-dev/moq/pull/13507))
- *(kixel-net)* specify and implement the kixel-00-wip link ([#13247](https://github.com/moq-dev/moq/pull/13247))
- *(auth)* grant 1:1 tunnel dial and accept rights ([#12842](https://github.com/moq-dev/moq/pull/12842))
- *(net)* exact-path scope_exact and mount_exact on Origin (takeover of #11329) ([#12410](https://github.com/moq-dev/moq/pull/12410))

### Fixed

- *(auth)* bound token and prefix bytes in Rust and JS ([#14185](https://github.com/moq-dev/moq/pull/14185))
- *(kixel-net)* keep a prefix unsynced until its claims are served ([#14053](https://github.com/moq-dev/moq/pull/14053))
- *(net)* report announces_peak for sessions over a Kixel link ([#14042](https://github.com/moq-dev/moq/pull/14042))
- *(net)* keep a replaced closest way from outranking a cheaper route ([#13948](https://github.com/moq-dev/moq/pull/13948))
- *(net)* keep answering a lite-07 peer that finished its Announce Stream ([#13911](https://github.com/moq-dev/moq/pull/13911))
- *(kuic)* evict only paused streams over unread data, and drain paced streams ([#13479](https://github.com/moq-dev/moq/pull/13479))
- *(kixel-net)* end a grant accurately when its Auth Stream closes ([#13500](https://github.com/moq-dev/moq/pull/13500))
- *(kixel-net)* scope a GOAWAY to its session and stop sending DRAIN ([#13424](https://github.com/moq-dev/moq/pull/13424))
- *(kixel-net)* resolve route exports once per change ([#13366](https://github.com/moq-dev/moq/pull/13366))
- *(kixel-net)* end only the route copies a session filed ([#13336](https://github.com/moq-dev/moq/pull/13336))
- *(kuic)* derive staleness from our own idle timeout ([#13340](https://github.com/moq-dev/moq/pull/13340))
- *(auth)* bound the prefix count in a grant ([#13288](https://github.com/moq-dev/moq/pull/13288))
- *(net,js)* keep readers when a connection leaves its session ([#12999](https://github.com/moq-dev/moq/pull/12999))
- *(kuic)* detect one-way cuts within three probe intervals ([#12832](https://github.com/moq-dev/moq/pull/12832))
- *(net)* refuse control characters in published broadcast paths ([#12897](https://github.com/moq-dev/moq/pull/12897))

### Other

- merge release into main and bump 0.22 patch versions
- Add U2 equal-cost Service::Stream balancing and NO_CAPACITY rerouting ([#14068](https://github.com/moq-dev/moq/pull/14068))
- consolidate the hls, kixel-net, cli, archive and stats tests ([#13951](https://github.com/moq-dev/moq/pull/13951))
- *(kixel)* pin what keeps a link from exchanging routes, and drop the AttachMode spike ([#13899](https://github.com/moq-dev/moq/pull/13899))
- Speed up exhaustive kixel-net and moq-net model searches ([#13918](https://github.com/moq-dev/moq/pull/13918))
- *(net,tokio,relay)* gate the unreleased kixel APIs behind _kixel ([#13766](https://github.com/moq-dev/moq/pull/13766))
- *(kuic,net)* hold stream and datagram deadlines for a later cut ([#13759](https://github.com/moq-dev/moq/pull/13759))
- file an issue while Nightly's x86-64 Gate fails, and fix its red suites ([#13642](https://github.com/moq-dev/moq/pull/13642))
- Deliver arrived tunnel bytes after a peer's clean link close ([#13502](https://github.com/moq-dev/moq/pull/13502))
- *(net)* keep one record of a session's close, auth handle, and GOAWAY poll ([#13562](https://github.com/moq-dev/moq/pull/13562))
- *(kixel-net)* keep a lone told claim inline ([#13503](https://github.com/moq-dev/moq/pull/13503))
- Run hop-by-hop MoQ as a kixel-00-wip service on opt-in 0.22.x relays ([#13471](https://github.com/moq-dev/moq/pull/13471))
- Add native Service::Stream unicast forwarding to kixel-net and opt-in moq-relay ([#13303](https://github.com/moq-dev/moq/pull/13303))
- *(auth)* share a path-parts parity fixture and document strip_prefix ([#13258](https://github.com/moq-dev/moq/pull/13258))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- Migrate workspace model-checker dependency from kla to klaw 0.6.0 ([#12674](https://github.com/moq-dev/moq/pull/12674))

## [0.1.2](https://github.com/moq-dev/moq/compare/kixel-net-v0.1.1...kixel-net-v0.1.2) - 2026-12-24

### Fixed

- *(kuic)* evict only paused streams over unread data, and drain paced streams (backport #13479)

### Other

- Merge remote-tracking branch 'origin/release' into t3/backport-release-fixes

## [0.1.1](https://github.com/moq-dev/moq/compare/kixel-net-v0.1.0...kixel-net-v0.1.1) - 2026-12-24

### Other

- updated the following local packages: kio

## [0.1.0] - 2026-12-20

### Added

- Initial release with network paths, poll-based transport traits and a sans-IO path-vector router.
- The default `unsafe` feature enables fast inline path reads and `kio`'s lock-free log. The optional `async` feature adds runtime helpers and async wrappers.
