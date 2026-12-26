# [M] List the broadcasts behind a mapping

## Goal

Browsing a mapped prefix shows what is behind it. With `staging` mapped onto `cams`, a reader of `staging/` sees `staging/front` and `staging/rear` appear and leave as `cams/front` and `cams/rear` do. It cannot tell them from broadcasts published there: they carry the source's own identity, so a player restarts when the source does, and nothing names the source's path or the mapping.

A mapping with nothing behind it shows nothing. A real broadcast at the same name is shown in place of the mapped one.

Non-goals: listing tunnels or listeners through a mapping, and telling a reader that a name is mapped.

## Plan

Decided 2026-12-26 (maintainer): ✅ readers cannot tell a mapping from a real broadcast, when they browse as when they read.

Recommended shape, which the implementer may change, including doing this in the same PR as [the mapping](/quest/0.22.x/kixel-mappings.md) if that is simpler:

- **Expand at the reader's relay.** Between relays only the mapping and the source's own claims travel, so a mapping over a thousand broadcasts costs the network one claim. The relay a reader is linked to tells it what lies behind the mapping instead of the mapping.
- **Reuse what mounts do.** `Rooted` (`rs/kixel-net/src/link/rooted.rs`) and the origin's announcement cursors (`rs/moq-net/src/model/origin/consumer.rs`) already read a mount's target and present each claim under the mount. Feed them the live mappings, which come and go while a session's mounts are fixed when it attaches.
- **Resolve what was listed.** A request at the new name that pins the source's Identity goes through the mapping with that Identity kept.
- **Rights.** A listing shows what the reader's grant on the new name covers, and only what its grant on the source covers too if [the mapping quest](/quest/0.22.x/kixel-mappings.md) settles on asking for both. A hidden path beneath the source stays hidden beneath the new name.
- **`Synced`** waits for the source's claims too, so a listing never reads as complete while they are on their way.
- A session on `moq-lite` or `moq-transport` gets the same listing, since the relay translates before any wire.

Tests: broadcasts starting, stopping, and restarting behind a mapping, seen by readers on `kixel-00-wip`, `moq-lite-07`, and `moq-transport`; a real broadcast taking over one mapped name and giving it back; two mappings of one source; a mapping withdrawn while it is listed; a source that is itself a mapping, which lists nothing; and a listing reader that opens each path it was told. Benchmark announcement cost over readers and over broadcasts behind one mapping.

Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: none. Wire: none beyond the mapping's own.

## Required

- [Map one path onto another in the relays](/quest/0.22.x/kixel-mappings.md) - the mappings this lists through
