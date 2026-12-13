# [S] A TS track taking over a retired stream's PID decodes after its last DTS

## Goal

When `moq export ts` lists a new track on a PID that a stream the catalog dropped still holds, the new track's first DTS on that PID never falls at or below the retired stream's last DTS. Today the new track starts with no last DTS, so its declared clock floors its first group's leading frames only at zero, and they can decode before what the PID already carried.

## Plan

Found in review of [moq-dev/moq#11476](https://github.com/moq-dev/moq/pull/11476), whose frame-period leading spacing reaches further below the first keyframe than the old one-tick spacing did. `Track::last_dts` (`rs/moq-mux/src/container/ts/export.rs`) floors leading frames per track. The newcomer's DTS are fixed when its declared clock releases them into the jitter buffer, while the holder is still read. `Export::list` ends the holder only once the newcomer's first frame leaves the jitter buffer, and its frames then park until the holder's last packet goes out (`Export::settle`). So the holder's final DTS isn't known when the newcomer's leading DTS are set.

First write the regression test through the export: a declared B-pyramid rendition the catalog repoints to a new track name on the same PID, whose first keyframe presents within `depth` frame periods of the old track's last frame. Assert DTS never steps back on that PID.

Public API: none. Wire: none.

## Waiting

- Maintainer: How should a track taking over a retired stream's PID keep its first DTS above that stream's last? The holder's final DTS is only known once it ends, after the newcomer's leading DTS are already fixed.
  - Hold the first group (Recommended) - keep the newcomer's first declared group in its clock while its PID is held, and float its floor at the holder's last DTS as the holder ends. No frame is lost, but its output starts once the holder drains, which it already waits for while parked.
  - Drop the frames below - when parked frames go out, drop the newcomer's frames decoding at or below the holder's last DTS until its next keyframe. This is simpler, but loses up to a group at every takeover that overlaps.
