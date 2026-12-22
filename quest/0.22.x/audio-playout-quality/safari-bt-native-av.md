# [XS] Confirm audio playout on desktop Safari, a Bluetooth headset, and a finger tap

## Goal

Run the finished audio playout checks on the three things an agent could not reach: desktop Safari
(`mini` had a Safari window open behind a locked screen), a real Bluetooth headset (the checks simulate its
latency from WebKit's source), and a finger's tap on the iPhone (a WebDriver tap carries no user
activation, so the check unlocks audio with a key press). Fix or file whatever fails, then delete this
quest. Non-goals: new checks, and the platform matrix in `hardware-and-soak.md`.

Public API: none. Wire: none.

## Hosts

- macos - Safari, the attached iPhone, and the headset

## Waiting

- Maintainer (PC): On `mini`, unlock the screen, quit Safari, and allow automation once with `sudo safaridriver --enable`. In a checkout of `main`, run `nix develop --command just test playout-macos` and `nix develop --command just test priming-macos`. Both must pass; the first prints `skew` in ms for Safari at +0 and +250 ms. Then drop `chrome` from the playout step in `.github/workflows/nightly.yml`, so Nightly covers Safari too.
- Maintainer (PC): Pair a Bluetooth headset with `mini`, select it as the sound output, and rerun `nix develop --command just test playout-macos`. Then pair it with the iPhone, plug the phone in, unlock it, and run `IOS_UDID=<udid from xcrun devicectl list devices> nix develop --command just test playout-macos ios`. In each `+0 ms` line `outputLatency` should read the headset's latency (100 ms or more) and the row must pass.
- Maintainer (PC): On the iPhone in Safari, open a muted `@moq/watch` player, such as https://moq.dev/watch?project=demo, and tap unmute with a finger, first on the speaker and then on the headset. Sound must start from that one tap, and with the headset the picture must keep moving and match the sound within a few seconds.

## Related

- [Expand audio verification to Firefox QUIC, desktop backends, and soak/failover profiles](/quest/0.22.x/audio-playout-quality/hardware-and-soak.md) - the wider platform matrix
