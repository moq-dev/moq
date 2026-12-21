# [M] An idle session's tasks and state shrink

## Goal

The futures, tasks and shared state `moq-relay` and `moq-net` hold for each
idle moq-lite session over WebTransport drop well below the 41 KiB they held
on 2026-11-27, found by type size and confirmed with the idle heap profile.

## Plan

The 2026-11-27 idle profile ([epic](/quest/0.22.x/idle-conn-memory/README.md))
put about 41 KiB per connection in the session and WebTransport layers. Two
passes so far. Sizes come from `RUSTC_BOOTSTRAP=1 RUSTFLAGS=-Zprint-type-sizes`
(any optimized profile; LTO changes no layout), so a boxed future's size is its
allocation in jemalloc size classes. Per-site figures come from a hand-run idle
profile on Linux: `moq-relay` (`--profile profiling`, frame pointers,
`--features jemalloc`, `lg_prof_sample:12`) holding 2,000 `moq-bench`
connections that publish and subscribe to nothing over WebTransport, with heap
dumps before the load and 40 s after it starts, diffed by stack and resolved
with `addr2line -i`, so inlined frames keep their source line. `jeprof`'s own
symbolization loses those lines.

Measured 2026-12-16 on Linux aarch64, five alternating runs: relay RSS
without profiling fell from 111.9 to 98.7 KiB per connection, and the sampled
heap from 106.1 to 93.7 KiB. Session and WebTransport sites (everything in
`moq-net`, `moq-relay`, `moq-tokio` and `kio` outside the QUIC driver and auth)
fell from 56.5 to 44.8 KiB. About 7 KiB of that is the lite-07 route layer,
which the 2026-11-27 build already held but did not negotiate by default; it
replaces the `AnnouncePrefix` discovery that baseline counted, so the goal is
measured on the current default's whole footprint, not net of it. Profiling
forced lite-06 and lite-07 sessions on one revision, same workload and
attribution, separates the two.

The largest remaining sites, by profile, in KiB per connection (21 of the 44.8):

| Site | KiB | Lead |
|---|---|---|
| `moq_relay::connection::supervise` joined with the driver, boxed | 3.1 | 2,640 bytes, just over the 2.5 KiB class: the select's `Lease::outcome` future is 576 bytes of kio waits (`Lease::gateway_ended`, `Refresh::ended`), and `lease.reported()` holds a 224-byte `kio::Pending` from the start |
| `lite::subscriber::route_stream::Running` (lite-07) | 2.9 | 3,056 bytes: `Routed` 1.4 KiB and `Answer` 1.2 KiB |
| `Box<lite::session::Driver>` | 2.9 | 2,728 bytes, over the 2.5 KiB class: six `kio::Tasks` at 152 bytes inline each, `SendGoaway` 552 |
| `lite::subscriber::SubscriberDriver` uni slab | 2.5 | addressed in this pass by boxing `UniState::Group`, so idle SETUP and route slots no longer reserve `GroupRecv` |
| `lite::publisher` control slab | 2.0 | one 1,736-byte `Control` occupant |
| `moq_tokio::quic::web::session::Web` | 1.7 | 1,688 bytes: `SessionAccept` 0.6 KiB, `Settings` 0.5 KiB |
| `transport::boxed` stream boxes | 2.5 | one per open stream |
| `lite::publisher::Shared` and `lite::subscriber::Shared` | 2.2 | 1,088 and 776 bytes |
| bandwidth `Registry` channels, one per allocator and viewers | 1.2 | |

A first cut for the route layer: `lite::subscriber::SubscriberDriver` holds
both the legacy `announces` set with its `prefixes` and, on lite-07, the
`routes` set, though a session only ever uses one. One enum over the two leaves
lite-07 without an unused task set and its polling; keep the route stream's
teardown order, and measure idle savings and active-stream churn before
changing `kio::Tasks` storage generally.

The first cut landed in `lite::subscriber::SubscriberDriver` with a
`DiscoveryTasks` enum. This pass boxes `UniState::Group`, so idle SETUP and route
streams no longer reserve the full `GroupRecv` state in every `UniServe` slot. The
remaining work is the required 2,000-connection idle heap profile and any further
reductions it identifies in the table above.

Method notes: an `async fn` stores each argument twice (as a capture and a
local), and an `async` block that awaits a captured future stores it twice too,
so a long-lived future is built from combinators or an `async move` block over
captures; a rarely-taken branch's future is boxed so it does not size the
common one; and a field the idle state never uses is boxed or created lazily.
Shrinking `kio::Tasks` slabs on empty would reallocate per group for sets that
cycle between zero and one task, so measure churn before trying it.

Once the epic's `idle` workload lands, run `just bench-profile heap` on a Linux
host and record the per-site table here, so the remaining rows are attributed
by the harness instead of by hand.
