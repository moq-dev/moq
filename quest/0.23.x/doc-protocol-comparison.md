# [S] Add concise moq-lite vs kixel-net vs moq-transport comparison page on doc.moq.dev

## Goal

Add a concise, plain-Markdown `doc/concept/protocols.md` page on `doc.moq.dev` comparing `moq-lite` (`07` shipped / `08` draft), `kixel-net` (`kixel-00`), and IETF `moq-transport` (drafts 18-23) at the capability level, linking directly to `/draft/moq-lite`, `/draft/kixel`, `/concept/standard`, and `rs/moq-net/INTEROP.md` for wire-level details, so developers, coding agents (`/llms.txt`), and `moq.dev` have one canonical, build-verified comparison URL without a high-churn wire-opcode dataset.

Non-goals: landing this page in `0.23` while `moq-lite-08` and `kixel-00` wire specs are still settling; porting the 749-line 48-row wire-opcode dataset or custom filterable UI (`src/lib/compare.ts` / `src/pages/compare.astro` from reverted `moq-dev/moq.dev@aaaae38`); duplicating volatile wire hex opcodes, varint encodings, byte caps, or draft-by-draft byte deltas already owned by `drafts/` and `rs/moq-net/INTEROP.md`; adding a custom Vue filter widget; changing `doc/concept/use-case/compare.md`'s focus (MoQ vs WebRTC vs LL-HLS); or editing `moq-dev/moq.dev` (cross-repo link follow-up only after `doc.moq.dev/concept/protocols` deploys).

## Plan

Decided 2026-12-30 (maintainer, `/quest-import` triage of `#15022`): ✅ plan `[S]` in `quest/0.23.x/doc-protocol-comparison.md` as concise capability-level plain Markdown (`doc/concept/protocols.md`, ~20–30 rows) written after `0.23` wire specs settle, omitting volatile wire hex opcodes and custom Vue filter UI (rejected: landing in `0.23`; porting the full 749-LoC 48-row filterable wire-opcode matrix from reverted `moq-dev/moq.dev@aaaae38`, which already drifted within hours after `#14996` removed `FETCH`/`SUBSCRIBE_SKIP`).

### Verified state on `main` (`19fc2e9e57`)

- **Wire-level single sources of truth**:
  - `drafts/draft-lcurley-moq-lite.md` (`moq-lite-08` draft, with `moq-lite-07` pinned link and Changelog/Appendix B comparison against IETF `moq-transport`).
  - `drafts/draft-lcurley-kixel.md` (`kixel-00` draft), already rendered to `/draft/kixel` by `doc/.vitepress/drafts.ts:78-129`.
  - `rs/moq-net/INTEROP.md`, documenting exact IETF `moq-transport` (drafts 18, 20, 22 default; 23 opt-in) support and deliberate deviations.
- **Docs build & link gates (`doc/.vitepress/config.ts:240-277,495-521`, `doc/.vitepress/llms.ts:62-120`)**:
  - `/concept/` sidebar lives at `doc/.vitepress/config.ts:240-277` (with `Standards` under `Deep dives` at line 272).
  - `buildEnd` (`config.ts:505-515`) enforces `deadSidebarLinks(site)`, writes raw Markdown twins and `/llms.txt` / `/llms-full.txt` via `writeLlms(site)`, and checks internal anchors via `brokenFragments(outDir)` on top of VitePress's dead-link check.

### Implementation guidance

1. **Create `doc/concept/protocols.md` (~150–250 lines of plain GFM Markdown, ~20–30 capability rows)**:
   - Audit every cell directly against the live `drafts/draft-lcurley-moq-lite.md`, `drafts/draft-lcurley-kixel.md`, and `rs/moq-net/INTEROP.md` on `main` at implementation time (after `0.23` settles `moq-lite-08` and `kixel-00`), naming the exact version/draft scope for every column and row so `moq-lite`, `kixel-net`, and IETF `moq-transport` are clearly distinguished by layer rather than implied to be drop-in equivalents.
   - Open with a short role summary explaining how the three fit together: `moq-lite` (1:N live pub/sub content protocol), `kixel-net` (symmetric link and mesh-routing layer multiplexing MoQ pull, N:1 MoQ Push, 1:1 byte-stream Tunnels, and 1:1 Datagram Flows), and IETF `moq-transport` (IETF MoQ WG pub/sub spec supported as a thin edge adapter under `moq-lite`'s product model).
   - Structure ~20–30 capability rows across concise plain-Markdown tables (zero Vue widgets, zero volatile hex opcodes, byte caps, or varint layouts):
     - **Scope, negotiation & transports**: protocol role/layer, negotiated versions (`moq-lite-07` vs `08` vs `kixel-00` vs IETF drafts 18–23), QUIC / WebTransport / QMux-WebSocket bindings, non-blocking first-flight setup.
     - **Services & delivery patterns**: 1:N pull pub/sub, N:1 push (`kixel` MoQ Push vs IETF unsolicited `PUBLISH`), 1:1 unicast Tunnels & Datagram Flows, unreliable datagram tracks, metadata/info-only reads.
     - **Data model & framing**: Broadcast/Namespace & Track model, Group addressing (timestamp keys + `Prev` predecessor links vs sequential Group IDs + subgroups), extensions (`Ext` vs per-object properties/gaps), per-track compression (`Deflate` / Flate).
     - **Subscriptions, history & congestion**: unified streaming `SUBSCRIBE` (live, cached, historical, info) vs separate `FETCH`, per-group independent streams without HoL blocking, priority & group ordering, expiration (`Max Delay` / `Publisher Max Age`), on-demand refresh (`Refresh` / `NEW_GROUP_REQUEST`), bandwidth probing (`PROBE`).
     - **Discovery, auth & mesh routing**: prefix discovery & `SYNCED` (including `.`-prefixed hidden paths), in-band credential renewal & prefix grants (`AUTH` stream vs `SETUP`/request tokens), publisher identity & cross-route failover, relay path-vector routing / draining / loop detection (`moq-lite-07` vs `kixel-00` vs IETF extensions).
   - Close with direct links to `/draft/moq-lite`, `/draft/kixel`, `/concept/standard`, `/concept/moq-lite`, `/concept/routing`, and `https://github.com/moq-dev/moq/blob/main/rs/moq-net/INTEROP.md` for wire encodings, message types, and third-party interop details.

2. **Wire sidebar & cross-links**:
   - Add `{ text: "Protocol comparison", link: "/concept/protocols" }` in `doc/.vitepress/config.ts` inside `/concept/` → `Deep dives` beside `{ text: "Standards", link: "/concept/standard" }` (`config.ts:272`).
   - Add brief cross-links to `/concept/protocols` from `doc/concept/index.md`, `doc/concept/moq-lite.md`, `doc/concept/standard.md`, and `doc/concept/routing.md`. Keep `doc/concept/use-case/compare.md` focused on MoQ vs WebRTC vs LL-HLS.

3. **Verify**:
   - Run `bun --cwd doc run test`, `bun --cwd doc run build` (confirming VitePress dead-link checks, `deadSidebarLinks`, `brokenFragments`, and generated `doc/.vitepress/dist/llms.txt` + `doc/.vitepress/dist/concept/protocols.md` include the new page and valid `/draft/moq-lite` and `/draft/kixel` links), `just check`, and `just ci`.
   - Downstream follow-up (separate repo, after `doc.moq.dev/concept/protocols` is live): `moq-dev/moq.dev` can link to `https://doc.moq.dev/concept/protocols` from `/huh` and its `llms.txt` without duplicating protocol tables locally.

Public API: none. Wire: none.

## Closes

- [#15022](https://github.com/moq-dev/moq/issues/15022)

## Related

- [Redesign moq-net and moq-lite-08 in native Rattle for 0.23](/quest/0.23/moq-net-redesign/README.md) - settles `moq-lite-08` before this comparison is authored
- [Split mesh routing into kixel-net with MoQ as its multicast service](/quest/0.23/kixel-net/README.md) - settles `kixel-00` before this comparison is authored
- [Add N:1 anycast MoQ PUBLISH to moq-lite-08-wip and unified Rust/JS session APIs](/quest/0.23/moq-publish.md) - `kixel-net` N:1 push semantics summarized in the comparison
- [Bridge standard IETF moq-transport PUBLISH and SUBSCRIBE_TRACKS(FORWARD = 1) onto N:1 push](/quest/0.23/moq-publish-ietf.md) - IETF `moq-transport` push interop boundaries
- [Add sh/docs-links.py, fix stale crate/site docs, replace kuic carried-changes ledger with UPSTREAM.md, and retire stale .github/ audits](/quest/0.24/docs-links-and-cleanup.md) - automated `sh/docs-links.py` link verification
