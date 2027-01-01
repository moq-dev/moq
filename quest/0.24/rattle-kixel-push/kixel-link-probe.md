# [S] Port kixel-00-wip PROBE (0x4) bandwidth probing to native Rattle

## Goal

Port the already-shipped `kixel-00-wip` `PROBE` (`0x4`) bandwidth probing protocol (`rs/kixel-net/src/link/probe.rs` and `js/kixel-net/src/link.ts`) into `rattle/kixel_link_wire` and `rattle/kixel_link_driver` (`#![never_panics]`, `#![total]`, bounded probe rates and pending state proven in 64-bit Rattle MIR) so [cutover-rs-and-js.md](/quest/0.24/rattle-kixel-push/cutover-rs-and-js.md) deletes the hand-written Rust/TS `kixel-00` link driver without regressing `link.probe()`, `poll_report()`, or `recv_bandwidth`.

Non-goals: cutting `rs/kixel-net` or `js/kixel-net` over here (owned by [cutover-rs-and-js.md](/quest/0.24/rattle-kixel-push/cutover-rs-and-js.md)); changing the `kixel-00-wip` `PROBE` wire format.

## Plan

Added 2027-01-01 (from review of full off-Rust Rattle/snek roadmap): `rs/kixel-net/src/link/probe.rs` and `js/kixel-net/src/link.ts` already ship `PROBE` (`0x4`) and `rs/moq-net` uses it to populate `recv_bandwidth`. Keeping `kixel-link-driver.md` clean while porting `PROBE` in this `[S]` follow-up before `cutover-rs-and-js.md` guarantees zero wire or API regression at cutover.

### Steps

1. Add `PROBE` (`0x4`) framing (`ProbeLevel`, target/report messages) to `rattle/kixel_link_wire` and driver state transitions (`probe()`, `poll_report()`, bounded probe burst/rate limits, clean reset on cancel/close) to `rattle/kixel_link_driver`, replacing the initial `NOT_SUPPORTED` placeholder for `0x4`.
2. Prove non-panicking decode/encode, bounded state, and clean teardown across cancel/close in 64-bit Rattle MIR; upload updated MIR via `snek upload`.
3. Add bidirectional parity tests against `rs/kixel-net/src/link/probe.rs` and verify `snek prove --check`, `snek upload --check`, `just rattle`, `just rattle-rust`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle `kixel-00` `PROBE` protocol port and 64-bit MIR proofs

## Required

- [Implement sans-IO kixel-00-wip link control driver in Rattle](/quest/0.24/rattle-kixel-push/kixel-link-driver.md) - base link control driver extended with `PROBE` (`0x4`)

## Hosts

- linux - `snek prove --check` and MIR upload check run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
