# [XS] Confirm audio playout on desktop Safari, a Bluetooth headset, and a finger tap

## Goal

Confirm audio playout on the three things an agent could not reach: desktop Safari
(`mini` had a Safari window open behind a locked screen), a real Bluetooth headset (unit tests
simulate its latency from WebKit's source), and a finger's tap on the iPhone (a WebDriver tap
carries no user activation, so automated checks unlock audio with a key press). Fix or file
whatever fails, then delete this quest. Non-goals: new checks, and the platform matrix in
`hardware-and-soak.md`.

Public API: none. Wire: none.

## Hosts

- macos - Safari, the attached iPhone, and the headset

## Waiting

- Maintainer (PC): On `mini`, unlock the screen, quit Safari, and allow automation once with `sudo safaridriver --enable`. In a checkout of `main`, run `nix develop --command just test priming-macos` and confirm it passes.
- Maintainer (PC): Pair a Bluetooth headset with `mini`, select it as the sound output, and play a live `@moq/watch` stream (such as https://moq.dev/watch?project=demo) in desktop Safari. Confirm audio and video stay in sync with the headset's latency.
- Maintainer (PC): On the iPhone in Safari, open a muted `@moq/watch` player, such as https://moq.dev/watch?project=demo, and tap unmute with a finger, first on the speaker and then on the paired Bluetooth headset. Sound must start from that one tap, and with the headset the picture must keep moving and match the sound within a few seconds.

## Related

- [Expand audio verification to Firefox QUIC, desktop backends, and soak/failover profiles](/quest/0.22.x/audio-playout-quality/hardware-and-soak.md) - the wider platform matrix
