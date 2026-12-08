# End-to-end encrypted MoQ

## Goal

TypeScript and Rust publishers and subscribers interoperate over encrypted MoQ broadcasts while every relay, cache, and control plane remains unable to recover content.

Every application payload and semantic track name is confidential and authenticated. MoQ still exposes the outer broadcast path (an opaque name), the route's identity, opaque physical track names, group and frame structure, timestamps, sizes, and traffic patterns; padding and metadata-flow confidentiality are out of scope.

## Plan

Decided 2026-11-16 (maintainer, `/quest-plan` of the pre-cut audit): E2EE is "not ready yet". It lives in its own unpublished `moq-e2ee` crate again ([the crate move](https://github.com/moq-dev/moq/pull/8947)), and the finished format shipped as profile `moq-e2ee-01` ([moq-dev/moq#10184](https://github.com/moq-dev/moq/pull/10184)) before any quest in this epic builds on it: keys bind the semantic broadcast name, each group has its own key (no per-key limits), the per-track wrap is public, a publisher is the `moq_net::Identity` on its route, and the profile carries no compression. Encryption stays in the payload, invisible to relays, with nothing on the `moq-net` layer.

The contract is [draft-lcurley-moq-e2ee](/drafts/draft-lcurley-moq-e2ee.md), profile `moq-e2ee-01`, with `drafts/moq-e2ee-01.json` as the shared primitive vectors.

### Security boundary

- The CDN, relay, cache, recorder, and any platform control plane are actively untrusted for content. Authorized publisher and subscriber endpoints are trusted; sender authenticity against another endpoint holding the broadcast secret is not a goal.
- Applications distribute `(profile, context, kid, secret)` credentials over their own authenticated channel. MoQ announcements, catalogs, paths, relay authorization, and platform APIs never distribute or authenticate content keys.
- E2EE is an explicit per-broadcast mode with no plaintext fallback. A frame that fails to open ends a grouped track with its typed error; a bad datagram is dropped and counted.
- Datagram receivers keep a bounded sliding window as operational duplicate suppression. Grouped frames need none: the transport delivers each frame of a group once at its index. The AEAD identity and instance rules are the security boundary; relays may still delay, reorder, suppress, or replay ciphertext outside that window.

### Instance and identity

- Every publisher is the `moq-net` [identity](/doc/concept/moq-lite.md#publisher-identities) it announces on its route, minted at random per run or the application's own stable one (decided 2026-11-24), and publishes at `<opaque>`, which derives from the credential and the semantic broadcast name without the instance. The instance and semantic broadcast name are inputs to every HKDF derivation, and an instance promises its group starts and datagram timestamps never go back, so a restart or takeover cannot repeat a nonce under a key and nothing is persisted. Subscribers resolve `<opaque>` and bind its route's identity; on a wire that carries none the application supplies the instance.
- Superseded 2026-11-24 by the caller's stable instance: an encrypting publisher previously refused a shared or explicit epoch (maintainer, 2026-10-08), producing only under one it minted. A producer now takes the caller's instance, whose never-go-back promise keeps nonces unique, or mints one.
- The instance is untrusted and unauthenticated. A wrong instance, including another broadcast's real one under the same credential, fails authentication because the subscriber binds the semantic broadcast name it asked for; a withheld one denies service; neither can make a nonce repeat because only the publisher chooses what it encrypts under.
- One 32-byte secret authorizes the whole broadcast; HKDF-SHA-256 derives separate AES-128-GCM keys per physical track, domain, and group (`moq-e2ee-01`), with the semantic broadcast name bound into every derivation. A grouped frame uses a 96-bit nonce of a 64-bit group start and `uint32_be(frame)`. A datagram uses its timestamp with frame zero under the datagram domain, sharing a key per `2^16` timestamps. Empty AAD. Datagram plaintext is capped at `1200 - 28 - 16` bytes.

### Library shape

The Rust and TypeScript cores expose the same surface (`Credential`, `generation::Producer`/`Consumer`, `broadcast::Producer`/`Consumer`, public track-level entries):
- `Credential { profile, context, kid, secret }` accepts the application-owned secret, is cheap to clone, never serializes the secret, and redacts it from `Debug`.
- `moq_e2ee::broadcast::Producer` and `broadcast::Consumer` wrap `moq-net` at the broadcast, track, group, and frame levels (the speculative `net-wrap` generic-trait epic was deleted on 2026-12-07).
- **Post-`net-wrap` integration constraint (2026-12-07 `/quest-plan`):** `moq-mux`, `moq-video`, and `moq-audio` take concrete `moq-net` types, and in JS `js/e2ee/src/broadcast.ts` methods (`createTrack`, `track`, `writeFrame`) are **async** (WebCrypto is async) whereas `@moq/net` is **synchronous**. Weighing a narrow in-process plaintext<->ciphertext pump/bridge against invasive async concrete entry points across `@moq/publish`/`@moq/watch` and Rust publishers is explicitly part of the `## Waiting` `/quest-plan` design below.
- Errors are the draft's typed codes plus the transport's. Nothing catalog-, hang-, or MSF-shaped lives in `moq-e2ee`. The profile carries no compression.
- Stateless `seal`/`open` primitives with caller-chosen identities, HKDF labels and info builders, raw key bytes, and process-global claims stay non-public.

### Application, platform, and dynamic names

- Deterministic secret-derived physical names hide catalog, codec, role, quality, timeline, and custom-track semantics. The decrypted catalog keeps every semantic track name unchanged. Every catalog representation is encrypted; Rust publishers must not emit a plaintext MSF catalog.
- A platform that forwards and meters protected bytes must never preview, record, archive, transmux, transcode, transcribe, compose, or inspect them, rejecting those paths before opening a processing session or writing product state. Applications needing those operations terminate E2EE outside the platform. A platform classifies protected broadcasts by its own credential or product state, never by name.
- Physical track names are reversible (HMAC-SHA-256 + AES-128-GCM over 16-byte-padded semantic names, decided 2026-10-24 in [moq-dev/moq#6623](https://github.com/moq-dev/moq/pull/6623)), so `requests()` answers undeclared names directly. Broadcast paths stay one-way except for room participant paths ([encrypted rooms](/quest/m5/e2ee/room.md)).
- Before `@moq/e2ee` is first published, add its entrypoints to the API Extractor declaration checks ([moq-dev/moq#6794](https://github.com/moq-dev/moq/pull/6794)).

## Waiting

- Maintainer (action): run a dedicated `/quest-plan` session to settle how `moq-e2ee` / `@moq/e2ee` connects to `moq-mux`, `moq-video`, `moq-audio`, `moq-cli`, `@moq/publish`, and `@moq/watch` now that `net-wrap` was deleted (explicitly weighing async WebCrypto in `js/e2ee` vs synchronous `@moq/net`: narrow in-process pump/bridge vs targeted concrete entry points and resulting `Public API:` impact) before implementing child quests (verify: integration shape and `Public API:` notes are recorded across `quest/m5/e2ee/` and this wait is deleted).

## Closes

- [#3023](https://github.com/moq-dev/moq/issues/3023) - close this issue when the quest finishes
