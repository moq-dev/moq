# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.8.0](https://github.com/moq-dev/moq/compare/kio-v0.7.0...kio-v0.8.0) - 2026-12-06

### Added

- *(rtmp)* depend on kodecs-rtmp from moq-dev/kodecs instead of the vendored rml module ([#10053](https://github.com/moq-dev/moq/pull/10053))
- *(kio)* [**breaking**] rename UncountedProducer/UncountedConsumer to ProducerPassive/ConsumerPassive ([#9964](https://github.com/moq-dev/moq/pull/9964))
- *(net)* a held request knows when nobody waits ([#9383](https://github.com/moq-dev/moq/pull/9383))
- *(mux)* broadcast wall times track UTC for any session length ([#9169](https://github.com/moq-dev/moq/pull/9169))
- [**breaking**] socket endpoints leave every package for Kixel ([#9029](https://github.com/moq-dev/moq/pull/9029))
- *(net)* [**breaking**] Rust byte streams over a socket session, with TCP forwarding in moq ([#8741](https://github.com/moq-dev/moq/pull/8741))
- *(net)* [**breaking**] routes scoped to interested streams, presented incrementally; hop chains private ([#8293](https://github.com/moq-dev/moq/pull/8293))
- *(kio)* Rust tests fail when a timer waits on the host clock ([#8081](https://github.com/moq-dev/moq/pull/8081))
- *(net)* flights: a reader at a shed frame replays through a separate paced copy ([#7944](https://github.com/moq-dev/moq/pull/7944))
- [**breaking**] generate async wrappers behind default-off async features ([#7607](https://github.com/moq-dev/moq/pull/7607))
- *(kio)* [**breaking**] generate async wrappers behind an async feature ([#7506](https://github.com/moq-dev/moq/pull/7506))
- *(clock)* seed every sim jitter from one replayable generator ([#7348](https://github.com/moq-dev/moq/pull/7348))
- *(quic)* [**breaking**] receive timestamps, and the spike's verdict on forward delay ([#7334](https://github.com/moq-dev/moq/pull/7334))
- [**breaking**] demand reads as wanted everywhere ([#7036](https://github.com/moq-dev/moq/pull/7036))
- *(net)* [**breaking**] shed group fronts past a 32 MB tail or under pool debt ([#6993](https://github.com/moq-dev/moq/pull/6993))
- *(kio)* #[kio::machine] writes straight-line poll bodies ([#7148](https://github.com/moq-dev/moq/pull/7148))
- *(net)* bare track handles are lazy ([#5820](https://github.com/moq-dev/moq/pull/5820))
- *(net)* bound the publish serve loops with a per-loop budget ([#5088](https://github.com/moq-dev/moq/pull/5088))
- *(cli)* [**breaking**] inspect a relay with moq ls and moq fetch ([#4032](https://github.com/moq-dev/moq/pull/4032))

### Fixed

- *(net)* a session past its live-edge budget sheds by priority, taken frames first ([#9439](https://github.com/moq-dev/moq/pull/9439))
- *(net)* [**breaking**] a finished relay copy reads back the history it evicted ([#9495](https://github.com/moq-dev/moq/pull/9495))
- *(kio)* Miri skips the host suspend clock test ([#9212](https://github.com/moq-dev/moq/pull/9212))
- *(moq-net)* a finished track a read holds outlives its linger, and the failover and resume models mirror the code ([#9048](https://github.com/moq-dev/moq/pull/9048))
- *(moq-net)* a relay's finished copy keeps serving fetches ([#8814](https://github.com/moq-dev/moq/pull/8814))
- *(ci)* make cargo shear warnings fail lint ([#8624](https://github.com/moq-dev/moq/pull/8624))
- *(moq-net)* a group waiting for stream credit gives way to one that outranks it ([#8607](https://github.com/moq-dev/moq/pull/8607))
- *(kio)* [**breaking**] Instant has no panicking Duration arithmetic ([#8220](https://github.com/moq-dev/moq/pull/8220))
- *(kio)* resetting a sleep to its deadline does not wake it ([#8223](https://github.com/moq-dev/moq/pull/8223))
- *(net)* preserve errored history across metadata polling order ([#7789](https://github.com/moq-dev/moq/pull/7789))
- *(kio)* identify a batch's waker by data pointer; keep Miri tests under SLOW ([#7895](https://github.com/moq-dev/moq/pull/7895))
- *(mux)* [**breaking**] a broadcast stamps everything from one clock ([#7218](https://github.com/moq-dev/moq/pull/7218))
- *(kio)* order a log read before the thread's next epoch pin ([#7134](https://github.com/moq-dev/moq/pull/7134))
- catch spinning sim tasks and yield cached FETCH writes ([#5990](https://github.com/moq-dev/moq/pull/5990))
- *(net)* prove native futures Send at the default recursion limit ([#5682](https://github.com/moq-dev/moq/pull/5682))
- *(net)* a fired deadline costs its driver one poll, not two ([#5393](https://github.com/moq-dev/moq/pull/5393))
- *(net)* a group held across a route switch wakes when it goes stale ([#5143](https://github.com/moq-dev/moq/pull/5143))

### Other

- bump moq-archive, moq-e2ee, and Dart past their published versions; review fixes
- Merge remote-tracking branch 'origin/main' into wip/cut-0.22.0
- write the 0.22.0 MIGRATE.md transition sections ([#10757](https://github.com/moq-dev/moq/pull/10757))
- Merge release into main before the 0.22.0 cut
- [**breaking**] trim moq-tokio, moq-quic, qmux, and kio API leaks and renames ([#9931](https://github.com/moq-dev/moq/pull/9931))
- *(kio)* [**breaking**] move kio back into rs/kio, and pace a group no subscriber picked up yet ([#9770](https://github.com/moq-dev/moq/pull/9770))
- *(kio)* move rs/kio to kixel-ai/kio ([#9675](https://github.com/moq-dev/moq/pull/9675))
- *(kio)* prove the task wake handoff needs no SeqCst ([#9345](https://github.com/moq-dev/moq/pull/9345))
- a noop poll and an unrouted label cost what they did before 11-19 ([#9237](https://github.com/moq-dev/moq/pull/9237))
- *(net)* seeded lite-07 meshes hold the route rules and an announce budget ([#8477](https://github.com/moq-dev/moq/pull/8477))
- *(mux,hang,json,stats)* [**breaking**] media crates' small surface fixes ([#8298](https://github.com/moq-dev/moq/pull/8298))
- *(kio)* size Channel's bound by the platform's Mutex ([#7914](https://github.com/moq-dev/moq/pull/7914))
- synchronize load-sensitive checks on events and local state ([#7717](https://github.com/moq-dev/moq/pull/7717))
- an idle export poll parks resumed and frame reads without walking them ([#7504](https://github.com/moq-dev/moq/pull/7504))
- *(moq-uring)* run a turn's tasks to quiescence before submitting ([#7530](https://github.com/moq-dev/moq/pull/7530))
- unify dependency features with a cargo-hakari workspace-hack ([#6985](https://github.com/moq-dev/moq/pull/6985))
- *(kio)* index task wakes so a poll skips capacity a burst left behind ([#7513](https://github.com/moq-dev/moq/pull/7513))
- *(rs)* run kio and moq-net's in-memory unsafe under Miri nightly ([#7315](https://github.com/moq-dev/moq/pull/7315))
- *(kio)* split channel waiters off the value lock and add Watch ([#7532](https://github.com/moq-dev/moq/pull/7532))
- *(clock)* isolate paused-runtime anchor process state ([#7243](https://github.com/moq-dev/moq/pull/7243))
- *(kio)* [**breaking**] move moq-clock into kio::clock ([#7027](https://github.com/moq-dev/moq/pull/7027))
- *(net)* straight-line IETF async bodies become kio machines ([#7284](https://github.com/moq-dev/moq/pull/7284))
- finish controlled-time test coverage and lint clock reads workspace-wide ([#7329](https://github.com/moq-dev/moq/pull/7329))
- remove loom ([#7474](https://github.com/moq-dev/moq/pull/7474))
- [**breaking**] remove WASM support ([#7475](https://github.com/moq-dev/moq/pull/7475))
- *(net)* poll only the woken announce prefixes in the lite subscriber ([#7340](https://github.com/moq-dev/moq/pull/7340))
- *(kio)* isolate log reclamation tests sharing the epoch collector ([#7244](https://github.com/moq-dev/moq/pull/7244))
- add CodSpeed CPU simulation for the deterministic Criterion benches ([#7130](https://github.com/moq-dev/moq/pull/7130))
- *(net)* [**breaking**] transport polls take kio waiters through &self ([#7042](https://github.com/moq-dev/moq/pull/7042))
- *(kio,net)* lock-free append-only log for group frames ([#6782](https://github.com/moq-dev/moq/pull/6782))
- [**breaking**] consolidate transport configuration and session ownership ([#6529](https://github.com/moq-dev/moq/pull/6529))
- finish the release re-check with three hot-path fixes ([#6294](https://github.com/moq-dev/moq/pull/6294))
- *(lint)* require a reason on every suppression and expect where unconditional ([#6159](https://github.com/moq-dev/moq/pull/6159))
- delete low-value and trivial Rust tests ([#6193](https://github.com/moq-dev/moq/pull/6193))
- finish the m0 documentation audit ([#6055](https://github.com/moq-dev/moq/pull/6055))
- per-package MIGRATE.md as the single source for breaking changes ([#5801](https://github.com/moq-dev/moq/pull/5801))
- *(kio)* add a contended channel bench and record the lock-wait baseline ([#5528](https://github.com/moq-dev/moq/pull/5528))
- Contain a panic to the session it happens in ([#5447](https://github.com/moq-dev/moq/pull/5447))
- merge main into dev
- Merge remote-tracking branch 'origin/main' into sync-main-into-dev
- Merge origin/main into dev
- *(kio)* [**breaking**] trim the surface and merge Pollable into Task ([#4156](https://github.com/moq-dev/moq/pull/4156))
- Merge origin/main into dev

## [0.7.0](https://github.com/moq-dev/moq/compare/kio-v0.6.4...kio-v0.7.0) - 2026-11-30

A breaking release: [MIGRATE.md](MIGRATE.md) lists every change that breaks 0.6.4 code, including the `async` feature gate, the wanted rename, and the thread-scoped `Hold`.

### Added

- The ambient clock (`kio::clock`), the deterministic `sim` executor with `#[kio::test]`, `kio::log`, `Bridge`, and `coop`.
- `kio::model`, behind the off-by-default `model` feature: an exhaustive breadth-first model checker for pure state machines (`Machine`, `Explore`, `check`, `find`) that returns the shortest trace to a broken rule.

### Changed

- kio-macros parses with syn 3, the version serde and futures already build, and the `sim` feature builds futures without its executor and macros.
- **Breaking:** `ProducerWeak`/`ConsumerWeak` are `ProducerPassive`/`ConsumerPassive` (`weak()` is `passive()`, `produce()` is `upgrade()`), `same_channel` is `is_clone`, and `Producer::close` returns `Result<(), Closed>`.

## [0.6.4](https://github.com/moq-dev/moq/compare/kio-v0.6.3...kio-v0.6.4) - 2026-11-03

### Other

- backport main's benchmark cases to release for the pre-cut pairing

## [0.6.3](https://github.com/moq-dev/moq/compare/kio-v0.6.2...kio-v0.6.3) - 2026-10-22

### Fixed

- *(bench)* keep kio's contended bench beside its other bench targets

### Other

- backport main's benchmarks to release for before/after runs

## [0.6.2](https://github.com/moq-dev/moq/compare/kio-v0.6.1...kio-v0.6.2) - 2026-09-30

### Fixed

- *(kio)* keep a lost waiter's recorded lists idempotent ([#4422](https://github.com/moq-dev/moq/pull/4422))
- *(net)* keep an aborted track's finished groups, expire ended tracks ([#4378](https://github.com/moq-dev/moq/pull/4378))

## [0.6.1](https://github.com/moq-dev/moq/compare/kio-v0.6.0...kio-v0.6.1) - 2026-09-26

### Fixed

- *(moq-net)* serve only the lite routes a request woke, and bound kio waiter lists ([#4216](https://github.com/moq-dev/moq/pull/4216))

### Other

- *(kio)* keep a parked waiter that quiet lists still hold ([#4240](https://github.com/moq-dev/moq/pull/4240))

## [0.6.0](https://github.com/moq-dev/moq/compare/kio-v0.5.9...kio-v0.6.0) - 2026-09-23

### Added

- [**breaking**] refuse released spellings and drop unused deprecated APIs ([#3719](https://github.com/moq-dev/moq/pull/3719))

### Other

- pin rust 1.98.1 so macOS 27 loads our stripped dylibs ([#3904](https://github.com/moq-dev/moq/pull/3904))
- *(net)* [**breaking**] return the next deadline from driver polls ([#3828](https://github.com/moq-dev/moq/pull/3828))
- Merge remote-tracking branch 'origin/main' into merge-main-into-dev-20260914

## [0.5.9](https://github.com/moq-dev/moq/compare/kio-v0.5.8...kio-v0.5.9) - 2026-09-13

### Fixed

- *(kio)* bound waiter registration work ([#3635](https://github.com/moq-dev/moq/pull/3635))

## [0.5.8](https://github.com/moq-dev/moq/compare/kio-v0.5.7...kio-v0.5.8) - 2026-09-09

### Other

- *(kio)* pin the waiter-list footprint, and retire the waiter-slots quest ([#3376](https://github.com/moq-dev/moq/pull/3376))

## [0.5.7](https://github.com/moq-dev/moq/compare/kio-v0.5.6...kio-v0.5.7) - 2026-09-01

### Added

- add local regression benchmark suite ([#3093](https://github.com/moq-dev/moq/pull/3093))

### Other

- *(kio)* lazily allocate waiter list IDs ([#3194](https://github.com/moq-dev/moq/pull/3194))

## [0.5.6](https://github.com/moq-dev/moq/compare/kio-v0.5.5...kio-v0.5.6) - 2026-08-24

### Fixed

- *(rs)* select crates by package id so a published workspace crate is not ambiguous ([#2989](https://github.com/moq-dev/moq/pull/2989))

## [0.5.5](https://github.com/moq-dev/moq/compare/kio-v0.5.4...kio-v0.5.5) - 2026-08-20

### Fixed

- *(moq-mux)* compile on wasm32, and gate it so it stays that way

### Other

- *(kio)* dedup waiter registration so Park can reuse a parked waiter ([#2905](https://github.com/moq-dev/moq/pull/2905))

## [0.5.4](https://github.com/moq-dev/moq/compare/kio-v0.5.3...kio-v0.5.4) - 2026-08-05

### Added

- *(kio)* add Fan, a waker for a whole WaiterList ([#2604](https://github.com/moq-dev/moq/pull/2604))

## [0.5.3](https://github.com/moq-dev/moq/compare/kio-v0.5.2...kio-v0.5.3) - 2026-08-03

### Added

- *(kio)* add WaiterCell and Queue ([#2560](https://github.com/moq-dev/moq/pull/2560))

### Other

- *(kio)* rename WaiterCell to Park ([#2583](https://github.com/moq-dev/moq/pull/2583))

## [0.5.2](https://github.com/moq-dev/moq/compare/kio-v0.5.1...kio-v0.5.2) - 2026-07-29

### Other

- *(kio,net)* model-check the concurrent handoffs with loom ([#2543](https://github.com/moq-dev/moq/pull/2543))

## [0.5.1](https://github.com/moq-dev/moq/compare/kio-v0.5.0...kio-v0.5.1) - 2026-07-27

### Added

- *(kio)* add a poll-native Deadline and adopt it in moq-net ([#2536](https://github.com/moq-dev/moq/pull/2536))

### Other

- *(net)* replace the global LRU cache pool with per-track write-time eviction ([#2526](https://github.com/moq-dev/moq/pull/2526))

## [0.5.0](https://github.com/moq-dev/moq/compare/kio-v0.4.4...kio-v0.5.0) - 2026-07-22

### Added

- *(net)* route by cumulative cost on lite-06 announcements ([#2424](https://github.com/moq-dev/moq/pull/2424))

### Other

- Merge branch 'main' into dev
- *(kio)* [**breaking**] rename Future to Pollable, return Closed from the async API ([#2343](https://github.com/moq-dev/moq/pull/2343))
- *(net)* [**breaking**] caller-driven sessions via a (Session, Driver) pair ([#2302](https://github.com/moq-dev/moq/pull/2302))
- *(kio)* [**breaking**] delete Consumer write access, add role-less Shared for reverse queues ([#2074](https://github.com/moq-dev/moq/pull/2074))
- Merge branch 'main' into dev
- Merge branch 'main' into dev

## [0.4.4](https://github.com/moq-dev/moq/compare/kio-v0.4.3...kio-v0.4.4) - 2026-07-15

### Fixed

- *(moq-gst)* reconnect the moqsink publisher instead of dying on transport death ([#2240](https://github.com/moq-dev/moq/pull/2240))

## [0.4.3](https://github.com/moq-dev/moq/compare/kio-v0.4.2...kio-v0.4.3) - 2026-07-05

### Other

- [codex] backport moq-wasm to main ([#2086](https://github.com/moq-dev/moq/pull/2086))

## [0.4.2](https://github.com/moq-dev/moq/compare/kio-v0.4.1...kio-v0.4.2) - 2026-07-04

### Other

- [codex] Backport kio tokio sleep wrapper ([#2055](https://github.com/moq-dev/moq/pull/2055))

## [0.4.1](https://github.com/moq-dev/moq/compare/kio-v0.4.0...kio-v0.4.1) - 2026-06-30

### Added

- *(moq-net)* add OriginProducer::dynamic + infallible OriginConsumer::request_broadcast ([#1913](https://github.com/moq-dev/moq/pull/1913))

## [0.4.0](https://github.com/moq-dev/moq/compare/kio-v0.3.0...kio-v0.4.0) - 2026-06-16

### Fixed

- *(kio)* split waiters by condition so writes don't churn closed/consumer waiters ([#1739](https://github.com/moq-dev/moq/pull/1739))
- *(moq-net)* release cached state when a producer is aborted or dropped ([#1715](https://github.com/moq-dev/moq/pull/1715))

### Other

- rework Producer::poll/wait to a read-only predicate that returns a Mut ([#1735](https://github.com/moq-dev/moq/pull/1735))

### Fixed

- Split the internal waiter list into separate value / closed / consumer lists,
  so an event only wakes the waiters that care about it. Previously every value
  modification (the hot path) also woke parked `closed()` and `used`/`unused`
  waiters, which re-registered and ping-ponged. No public API change.

### Changed

- Reworked `Producer::poll` / `Producer::wait`. They previously handed the
  closure a `Mut` and auto-notified consumers whenever it touched the value via
  `DerefMut`. Since a no-op like `Vec::pop` on an empty queue still trips
  `DerefMut`, a pending poll would wake the polling task's own waiter and spin
  into an infinite loop. They now take a read-only predicate over a `Ref` and,
  on `Poll::Ready`, hand back a `Mut` with the lock still held so the caller
  mutates atomically without the footgun. `Weak::poll_write` / `Weak::wait` had
  no users and are removed.

## [0.3.0] - 2026-05-29

### Other

- Renamed from `conducer` to `kio`. The API is unchanged; only the crate name differs.
