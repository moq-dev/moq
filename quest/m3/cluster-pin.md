# [M] Carry a consumer pin to the relay that origin-serves the broadcast

## Goal

A pin taken on any relay in a cluster protects the pinned groups on the relay that origin-serves the broadcast, under the same retention bound as a local pin, so a peer can refetch them while the origin holds the pin. A stateless HTTP front (such as `moq-hls` behind GeoDNS) that lists a segment only once the origin accepted its pin never 404s, within that pin's retention bound, when another relay fetches the segment's groups over the cluster from an origin under pressure.

## Plan

Decided 2026-12-04 (maintainer, [review of moq-dev/moq#10391](https://github.com/moq-dev/moq/pull/10391#issuecomment-7405601197)): ✅ split the cross-relay pin out of [relay PSI cache eviction](/quest/m3/relay-psi-cache-eviction.md), which ships pins and floors on the relay that took the pin, into this wire quest, which owns [#10371](https://github.com/moq-dev/moq/issues/10371) (rejected: making that quest depend on this one landing first). This is wire work, so it waits in `m3` for the wire phase (`quest/README.md`).

Open for the implementing session to ask: how the origin learns of a peer's pin. Candidates are a new message on the peer session, or a parameter on the peer's existing subscription naming the groups it holds pinned; prefer whichever reuses a request the peer already has open, since the pin then ends with it.

Steps:
- Specify the pin in `drafts/draft-lcurley-moq-lite.md` (relay clusters run moq-lite) and implement it in `moq-net` (Rust; the JS client runs no cluster) on an unpublished `-wip` version, sent only to a peer that negotiated that version and hidden behind `moq-net`'s API so `moq-relay` never branches on the version.
- The origin-serving relay holds a peer's pin with the local pin handle, under the same retention bound and charged against the relay-wide pin budget; a peer's pins are peer-controlled input, so bound them per peer session and refuse past the bound. A relay never forwards a pin past the relay that origin-serves the broadcast. The pinning relay learns whether the origin accepted or refused the pin, so a consumer can tell when the cross-relay guarantee holds.
- Mixed versions: toward a relay on the previous release, which never negotiates the `-wip` version, no pin is sent and a pin protects only the relay that took it, as before.
- Test across two relays under pressure, one origin-serving the broadcast and one fetching over the cluster: a consumer pins groups on either one, and a subscriber on the other still gets them after both caches evicted everything evictable. Run `just test interop --all`.

Public API: the required quest's pin handle reports whether the origin accepted the pin. Wire: a new cluster pin signal in a moq-lite `-wip` version.

## Waiting

- Maintainer (action): run a dedicated `/quest-plan` session to settle the cluster-pin wire carrier (dedicated peer-session message vs subscription parameter) and open `version.json` `phase = "wire"` before implementation starts (verify: wire design is recorded in Plan, `version.json` `"phase"` is `"wire"`, and this wait is deleted).

## Required

- [Relay PSI cache eviction](/quest/m3/relay-psi-cache-eviction.md) - the local pin handle, pin budget, and floor this pin reuses

## Closes

- [#10371](https://github.com/moq-dev/moq/issues/10371)
