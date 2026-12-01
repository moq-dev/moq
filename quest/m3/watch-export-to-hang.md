# [XS] Watch exports its MSF-to-hang conversion

## Goal

`@moq/watch` exports `toHang` (`js/watch/src/msf.ts`), the conversion the player
runs on an MSF catalog, with TSDoc, so a consumer that lists a broadcast's
renditions reads an MSF catalog by the same rules the player plays it: which
track is video, audio, or text (role-less tracks, `audiodescription`, a text
codec on a track with a role), its container, and which track wins a repeated
name.

## Plan

Additive API, so it joins m3 and ships in a patch. Export it from the package
root beside `Broadcast` (or as an `Msf` namespace if the root grows crowded),
keeping the signature `toHang(msf: Msf.Catalog, base?: Path.Valid): Catalog.Root`.
Cover it in `test-dts` so the declaration emit keeps it public.

A dashboard that lists a broadcast's renditions waits on it: until then it
keeps its own copy of these rules, which drifts from what the player plays.
