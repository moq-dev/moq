# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.7](https://github.com/moq-dev/moq/compare/kuic-v0.1.6...kuic-v0.1.7) - 2026-12-26

### Added

- *(kuic,net)* give up stream and datagram data that would arrive past its deadline ([#13507](https://github.com/moq-dev/moq/pull/13507))
- *(tokio)* key the cluster listener's stateless resets by role ([#13243](https://github.com/moq-dev/moq/pull/13243))

### Fixed

- *(kongest)* do not read a stalled host as a capacity drop ([#14129](https://github.com/moq-dev/moq/pull/14129))
- *(kuic)* resend a lost ServerHello past a full window and keep live zero-length CID routes ([#14039](https://github.com/moq-dev/moq/pull/14039))
- *(kuic)* reset a client whose handshake a restarted server never confirmed ([#13981](https://github.com/moq-dev/moq/pull/13981))
- *(kuic)* fall back to an address whose full-size check is still open ([#13906](https://github.com/moq-dev/moq/pull/13906))
- *(qmux)* align Rust and JS stream checks, datagram limits, and idle timing ([#13855](https://github.com/moq-dev/moq/pull/13855))
- *(kuic)* leave discarded handshake packets, malformed version lists, and owed closes alone ([#13818](https://github.com/moq-dev/moq/pull/13818))
- *(kuic)* let an unprotected packet change only what RFC 9000 allows ([#13787](https://github.com/moq-dev/moq/pull/13787))
- *(kuic)* draw no ACK from a packet that asks for none, marked CE or not ([#13778](https://github.com/moq-dev/moq/pull/13778))
- *(kuic)* let a repeated PATH_CHALLENGE give way to a DATAGRAM ([#13777](https://github.com/moq-dev/moq/pull/13777))
- *(kuic)* take no RTT sample from packets sent to a peer's old address ([#13724](https://github.com/moq-dev/moq/pull/13724))
- *(kuic)* hold key updates for confirmation and seal within the AEAD limit ([#13697](https://github.com/moq-dev/moq/pull/13697))
- *(kuic)* evict only paused streams over unread data, and drain paced streams ([#13479](https://github.com/moq-dev/moq/pull/13479))
- *(kuic)* copy in-order stream frames out of their packet ([#13401](https://github.com/moq-dev/moq/pull/13401))
- *(kuic)* charge the send window for the memory it holds ([#13330](https://github.com/moq-dev/moq/pull/13330))
- *(kuic)* hold a stream slot until all its state is gone ([#13355](https://github.com/moq-dev/moq/pull/13355))
- *(kuic)* derive staleness from our own idle timeout ([#13340](https://github.com/moq-dev/moq/pull/13340))
- *(kuic)* reassemble streams in pages bounded by credit ([#13319](https://github.com/moq-dev/moq/pull/13319))
- *(kongest)* recover KBR's bandwidth after a collapsed link heals ([#13316](https://github.com/moq-dev/moq/pull/13316))
- *(kuic)* drop queued stream control frames once obsolete ([#13331](https://github.com/moq-dev/moq/pull/13331))
- *(kuic)* free a closed connection's buffers and bound its closing period ([#13299](https://github.com/moq-dev/moq/pull/13299))
- *(kuic)* keep sent and lost packet records within the congestion window ([#13233](https://github.com/moq-dev/moq/pull/13233))
- *(kuic)* bound reassembly, ACK and CID work by what a packet carries ([#13204](https://github.com/moq-dev/moq/pull/13204))
- *(kuic)* release a lease buffer once most of it is read ([#13232](https://github.com/moq-dev/moq/pull/13232))
- *(kuic)* make connection phases move only forward ([#13206](https://github.com/moq-dev/moq/pull/13206))
- *(kuic)* give the mux idle timer one deadline ([#13209](https://github.com/moq-dev/moq/pull/13209))
- *(kuic)* detect one-way cuts within three probe intervals ([#12832](https://github.com/moq-dev/moq/pull/12832))
- *(kuic)* wait for the peer CID before timing validation on a rebound path ([#12856](https://github.com/moq-dev/moq/pull/12856))
- *(kongest)* drop a Chrome viewer's bandwidth estimate promptly when its link slows ([#12826](https://github.com/moq-dev/moq/pull/12826))
- *(kuic)* pace split Initial flights through handshake retries ([#12715](https://github.com/moq-dev/moq/pull/12715))
- *(kuic)* buffer reordered server packets until their keys arrive ([#12712](https://github.com/moq-dev/moq/pull/12712))

### Other

- reconcile release metadata and remove obsolete Cargo plan
- merge release into main and bump 0.22 patch versions
- *(net,relay,kuic)* compare warm relays against cold ones over random scripts ([#14144](https://github.com/moq-dev/moq/pull/14144))
- *(cli,bench)* split the CLI guide per verb and the bench README per suite ([#14163](https://github.com/moq-dev/moq/pull/14163))
- *(kuic,relay,hls)* split the connection, cluster, and export monoliths ([#14164](https://github.com/moq-dev/moq/pull/14164))
- prune counted weekly benches, drill-sensitivity, and lite-06 steady ([#14119](https://github.com/moq-dev/moq/pull/14119))
- check protocol registries against Rust, JS and drafts ([#14012](https://github.com/moq-dev/moq/pull/14012))
- Consolidate rs/kuic white-box and scenario tests onto sim, path_schedules, klaw, and Kani ([#13925](https://github.com/moq-dev/moq/pull/13925))
- skip nested nix develop when QUEST_DEV_SHELL matches checkout ([#13796](https://github.com/moq-dev/moq/pull/13796))
- *(kuic,net)* hold stream and datagram deadlines for a later cut ([#13759](https://github.com/moq-dev/moq/pull/13759))
- Add native Service::Stream unicast forwarding to kixel-net and opt-in moq-relay ([#13303](https://github.com/moq-dev/moq/pull/13303))
- *(quest)* re-split legacy m4 into versioned milestones ([#13338](https://github.com/moq-dev/moq/pull/13338))
- Follow swole's SwoleSim cutover and drop the Valgrind workarounds ([#12861](https://github.com/moq-dev/moq/pull/12861))
- *(kuic)* land every simulated datagram from one task ([#13028](https://github.com/moq-dev/moq/pull/13028))
- fix stale agent instructions ([#12811](https://github.com/moq-dev/moq/pull/12811))
- Prepare Phase 1 moq crates for wasm32-wasip1 ([#12760](https://github.com/moq-dev/moq/pull/12760))
- Step KBR down within a round of a lossless capacity drop ([#12726](https://github.com/moq-dev/moq/pull/12726))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- Clear the workspace simulation sweep findings ([#12780](https://github.com/moq-dev/moq/pull/12780))
- *(rs)* gate explicit panics in six untrusted-input crates ([#12703](https://github.com/moq-dev/moq/pull/12703))
- Migrate workspace model-checker dependency from kla to klaw 0.6.0 ([#12674](https://github.com/moq-dev/moq/pull/12674))

## [0.1.6](https://github.com/moq-dev/moq/compare/kuic-v0.1.5...kuic-v0.1.6) - 2026-12-24

### Fixed

- *(kuic)* evict only paused streams over unread data, and drain paced streams (backport #13479)

### Other

- Merge remote-tracking branch 'origin/release' into t3/backport-release-fixes
- *(kuic)* never resolve kuic beside a moq-net that doesn't pause unread streams

## [0.1.5](https://github.com/moq-dev/moq/compare/kuic-v0.1.4...kuic-v0.1.5) - 2026-12-24

### Fixed

- *(kuic)* bound reassembly, ACK and CID work by what a packet carries (backport #13204)
- *(kuic)* make connection phases move only forward (backport #13206)
- *(kuic)* give the mux idle timer one deadline (backport #13209)

## [0.1.4](https://github.com/moq-dev/moq/compare/kuic-v0.1.3...kuic-v0.1.4) - 2026-12-20

### Added

- Connections can open, validate and abandon additional paths when both peers negotiate multipath.
- Applications can set the maximum ACK delay and select congestion control per connection.

### Changed

- KBR is the default congestion controller. ACK frequency adapts to the congestion window.

### Fixed

- Move traffic off silent paths and keep outages out of the RTT estimate.
- Keep pending ACKs from displacing full datagrams.

## [0.1.3](https://github.com/moq-dev/moq/compare/kuic-v0.1.2...kuic-v0.1.3) - 2026-12-13

### Fixed

- *(kuic,net)* backport prioritized send admission ([#11411](https://github.com/moq-dev/moq/pull/11411)) and state-bounded route outbox ([#11413](https://github.com/moq-dev/moq/pull/11413))

## [0.1.2](https://github.com/moq-dev/moq/compare/kuic-v0.1.1...kuic-v0.1.2) - 2026-12-11

### Fixed

- *(kuic)* read CRYPTO data through rustls' read_hs_in_space ([#11260](https://github.com/moq-dev/moq/pull/11260))
- *(kongest)* clamp negative lost_prefix in Bbr3::inflight_at_loss ([#11064](https://github.com/moq-dev/moq/pull/11064))

## [0.1.1](https://github.com/moq-dev/moq/compare/kuic-v0.1.0...kuic-v0.1.1) - 2026-12-08

### Other

- updated the following local packages: kio, kongest
