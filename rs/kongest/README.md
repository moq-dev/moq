# kongest

KBR, BBR3, Cubic, and Unlimited congestion controllers, consumed by kuic and the native transport drivers. Applications pick one through `moq_tokio::quic::CongestionControl`, by algorithm name: `kbr` (the default: BBR3 plus an RTT-based step-down after a lossless capacity drop), `bbr` (BBR3), `cubic`, or `unlimited`. An application may instead implement `Factory` (and `Controller`) itself and install it as `CongestionControl::Custom`, whose `build` the transport calls whenever it needs a fresh controller; `kongest::Instant` re-exports the clock the trait names.

Candidates still under test compile only with the `lab` test-support feature, which kuic's comparisons enable as a dev-dependency: the `gcc` and `scream` modules, and BBR3's delay bound (`bbr3::Config::delay_bound`), which brakes when the peer's receive timestamps show the bottleneck queue growing. A winner joins `CongestionControl` as a new variant, or BBR3 as an option, and leaves the feature.

The controllers take explicit `kio::clock::Instant` values and never drive a runtime. The `Controller` trait names no transport types. Beside each controller the transport keeps a `Delivery`, the path's delivery counters, which stamp every sent packet with a `Packet` the transport stores and hands back with its acknowledgement or loss. Counters and stamps are public, so a controller outside this crate, such as a delivery-rate one, gets the same inputs as BBR3. The controller paces its own sends.

Construct controllers with `Factory::build` on an `Arc<bbr3::Config>` (`bbr3::Config::kbr()` for KBR, `bbr3::Config::default()` for BBR3), `Arc<cubic::Config>`, or `Arc<Unlimited>`, and with `lab`, `Arc<gcc::Config>` or `Arc<scream::Config>`. `Unlimited` and `Metrics` live at the crate root, and `gcc::Gcc` and `scream::Scream` in their modules.

The code was extracted from [kuic](https://github.com/moq-dev/moq/tree/main/rs/kuic), under the same MIT or Apache-2.0 license. Cubic originated in quinn; BBR3 was ported from moq-dev/noq and carries the fixes listed in [kuic's fork history](https://github.com/moq-dev/moq/blob/main/rs/kuic/README.md). SCReAMv2's delay-based path was ported from draft-ietf-ccwg-rfc8298bis-screamv2 and checked against Ericsson's [reference implementation](https://github.com/EricssonResearch/scream).

GCC is libwebrtc's Google Congestion Control, a delay-based controller that reads the peer's receive timestamps (draft-ietf-quic-receive-ts). `src/gcc` vendors a Rust port of WebRTC's `goog_cc` under WebRTC's BSD license, kept in [`src/gcc/LICENSE`](https://github.com/moq-dev/moq/blob/main/rs/kongest/src/gcc/LICENSE) with its `PATENTS` grant; its module docs record the WebRTC revision it tracks and what it trims.

Controller tests run with `just rs test -p kongest`, and the candidates' with `--features lab`. The per-packet benchmark runs nightly, or locally with:

```sh
just rs test --release -p kongest --features lab -E 'test(benchmark_per_packet)' --run-ignored only --success-output immediate
```

Connection characterization and simulated transport tests remain in kuic.

## Arithmetic checks

`just rs verify` in the Verus shell proves conservation of tokens and debt in [the pacer](https://github.com/moq-dev/moq/blob/main/rs/kongest/src/pacer/bucket.rs). It checks the signed balance after each send and refill, including a datagram larger than a burst. The proof crate in `verify/` uses the production source as its crate root.

`just rs kani` checks the shared pacer and delivery counters, plain BBR3 window bounds, and the response to loss and ECN marks of KBR (the default in kuic, moq-tokio, and moq-uring). Ordinary controller tests include regressions at the maximum window and counter values.
