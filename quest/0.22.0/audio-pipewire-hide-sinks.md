# [S] Hide PipeWire sink monitors from the microphone list

## Goal

On Linux with `pipewire`, hide the default sink monitor and individual sinks
from the PipeWire host's entries in `moq_audio::capture::devices()`.
Picking a monitor as a microphone can cause feedback by capturing the
recorder's own playback. Keep the default input, sources and genuine
duplex interfaces visible. Previously saved monitor IDs still open explicitly.

## Hosts

- linux - the regression test uses a private PipeWire daemon and WirePlumber.

## Plan

`cpal` 0.18.2's `HostTrait::input_devices()` already excludes `Output`.
Its PipeWire backend reports both sink monitors and actual duplex inputs as
`Duplex` (`src/host/pipewire/device.rs`, `sink_default` and `init_devices`).
`DeviceDescription` exposes neither the private role nor `media.class`.
Filtering by direction alone would either change nothing or hide real inputs.

- In `rs/moq-audio/src/capture.rs`'s blocking `list()`, filter before
  `seen.insert` and only for `cpal::HostId::PipeWire` under the existing
  Linux `pipewire` gate. Drop the synthetic `DeviceId::id()` value
  `sink_default` (displayed as `default_sink`). Keep `input_default`, the
  preferred-host default flag and host-qualified IDs unchanged.
- Match physical and virtual nodes by `DeviceId::id()` and registry
  `node.name`. Omit every ID that names an `Audio/Sink` or
  `Audio/Sink/Internal`, even if a source or duplex node shares it.
  `resolve()` could open the sink first. Keep other input-only devices.
  For inputs that also support output, require a confirmed `Audio/Duplex`
  or `Audio/Duplex/Internal` match. Skip vanished or ambiguous candidates.
- Take one snapshot per listing in `capture/pipewire.rs` using the registry
  setup from `owners()` and the existing bounded `roundtrip()`. Connect to
  the same daemon as CPAL. Mirror its `remote_props()` socket selection
  for `pipewire-0` in `PIPEWIRE_RUNTIME_DIR`, `XDG_RUNTIME_DIR` or the
  latter's parent (Snap), in that order. Read Node properties directly,
  without binding clients or querying per device.
  If the query fails, log and skip that host like other enumeration errors
  in `list()`. Leave other hosts, playback, system and app capture alone.
- Keep `resolve()` searching the host's unfiltered `input_devices()`.
  Clarify its comment at `capture.rs:1076` and the listing docs. Output-only
  devices still fail resolution, while explicit monitor IDs remain valid
  capture inputs and can include our playback. `Source::System` includes it
  too until [its 0.23 redesign](/quest/0.23/audio-pipewire-limiter-and-bus-stats.md).

### Verification

Add an ignored test to `capture/pipewire.rs`'s tests and run it via
`just rs audio-devices`. Start with `test/lib/pipewire.py`'s private
`moq-null` sink and no sources. Then add test-scoped null adapters for
`Audio/Source`, `Audio/Duplex` and `Audio/Sink/Internal` with distinct node
names and the same description as the sink. Keep `moq-null` the default
output. Synchronize with the registry before listing.

Check the raw CPAL input IDs first so a missing fixture cannot pass. In
both cases assert that `devices()` retains `input_default` with its correct
default flag and omits `sink_default` and every sink. Check that the added
source and duplex IDs appear once each. Cover a sink and source sharing a
node name in a filter unit test.

Open saved `moq-null` and `sink_default` IDs through `Source::Microphone`
and verify the reported device ID each time. Confirm the output-only
`output_default` still fails to resolve.

## Closes

- [#14511](https://github.com/moq-dev/moq/issues/14511)

## Related

- [Linux audio off CPAL](/quest/0.24/cpal-alsa-runtime.md) - preserve this listing behavior when replacing the Linux hosts.
