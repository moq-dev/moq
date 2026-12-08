# [S] moq-mux's CMAF import regains its 12-04 speed

## Goal

`cmaf-import-bytes/4tracks-16frames/4096` in `rs/moq-mux/benches/containers.rs`
returns to its 12-04 speed, or the PR accepts the slowdown with a measured
reason, so the next `Nightly (Rust shared bench targets)` reports no
regression here.

## Plan

Found in Nightly [47539293240](https://github.com/moq-dev/moq/actions/runs/47539293240)
(`8cdf41b658`): +13.6%, paired against `01c79c6a8a`, but its rounds were
+1.0%, +13.6%, and +17.8%. Confirm it with instruction counts before bisecting
(`just rs instructions compare 01c79c6a8a`; see
[the bench README](/bench/README.md)). If it does not reproduce, delete this
quest in the PR that shows it.

moq-mux commits in the window touching import, most likely first:
[moq-dev/moq#10686](https://github.com/moq-dev/moq/pull/10686) (`d18fc87ff8`,
moq-mux public API cleanup),
[moq-dev/moq#10690](https://github.com/moq-dev/moq/pull/10690) (`22c8a368d6`,
passthrough fMP4 group ends), and
[moq-dev/moq#10574](https://github.com/moq-dev/moq/pull/10574) (`282329a96a`,
fMP4 text import accepts live TTML). Then fix or accept with numbers.

Public API: none expected. Wire: none.
