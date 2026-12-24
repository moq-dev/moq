# [S] Audio capture without runtime system libraries

## Goal

A released moq-audio capture/playback build carries no runtime system
requirement on Linux: Nix provides everything needed at dev time to compile,
and the shipped binary starts and degrades cleanly on hosts without those
libraries.

## Plan

Moved from m5 to m3 2026-11-13 (maintainer, /quest-plan):
[cli-packaging](/quest/parked/cli-packaging.md) in m3 requires it, and no quest
requires one in a later milestone. ✅ m3 (rejected: moving cli-packaging and
nixpkgs-cli to m5, which waits for the cut).

Nix already covers the dev-time side (alsa-lib, alsa-plugins, and pipewire
are in the dev shell). What remains is the runtime linkage: cpal 0.18's
`alsa` dependency is non-optional on Linux, so libasound becomes a load-time
requirement and the binary refuses to start where it is absent.

Decided 2026-12-01 (maintainer, /quest-import of
[moq-dev/kodecs#36](https://github.com/moq-dev/kodecs/pull/36)'s
follow-up; simplified 2026-12-11 in
[moq-dev/moq#11312](https://github.com/moq-dev/moq/issues/11312) to drop
the pure-Rust PulseAudio host): ✅ Linux audio leaves upstream `cpal` for
`kodecs-pipewire` and `kodecs-alsa`, each loaded at runtime
([Linux audio off cpal](/quest/parked/cpal-alsa-runtime.md)), rather than waiting
on a cpal release that loads libasound at runtime (rejected: keeping the
wait on [RustAudio/cpal#1421](https://github.com/RustAudio/cpal/issues/1421)).
Once that lands, this quest proves the shipped binary and flips the default.

Verify by building in the Nix shell, then running the shipped binary on a
host without libasound or libpipewire: it starts, lists devices, and
captures where a backend exists. Inspect the binary to prove no load-time
requirement on either. The PR 3850 capture gate keeps the coverage until the last step.

Last step, folded in from the deleted capture-default quest (decided
2026-10-08): once Linux audio loads at runtime, turn `capture` on by default in
moq-video and moq-audio, keeping the flag so a minimal build can opt out, and
delete the separate capture gate (`just rs capture`, `just rs capture-test`,
and the capture branches in `sh/rs/select.sh`) since default `just check` then
covers it. Keep the platform jobs. Update the Cargo feature comments and
`doc/` wherever capture is described as opt-in. Verify that a
`default-features = false` consumer (for example
`cargo tree -p moq-ffi -e features`) pulls no capture dependency.

## Required

- [Linux audio off cpal](/quest/parked/cpal-alsa-runtime.md) - moves Linux capture and playback onto hosts loaded at runtime

## Related

- [Ship capture and playback](/quest/parked/cli-packaging.md) - the shippable capture milestone this work supports
