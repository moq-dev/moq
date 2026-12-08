# [M] Encrypted rooms

## Goal

`@moq/room` runs a room over opaque encrypted broadcast paths: participants discover each other, publish and watch with a shared room credential, and the relay sees no participant name, kind, or room metadata in plaintext.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of `moq-dev/hang.live`'s follow-ups): an encrypted room mode belongs upstream, as a child of this epic. Found by [moq-dev/hang.live#66](https://github.com/moq-dev/hang.live/pull/66), whose private rooms wait on it.

`@moq/room` reads identity and kind from plaintext path segments (`js/room/src/path.ts`), which opaque paths cannot carry.

- **Reversible room-path primitive (Rust, JS, and draft sync per `AGENTS.md`):** Decided 2026-11-29 (maintainer, `/quest-run`): ✅ reversible participant paths under the room prefix using the same HMAC-SHA-256 + AES-128-GCM 16-byte-padded construction as reversible track names, keyed from the room credential alone rather than the participant's generation (reversing the epic's "broadcast paths stay one-way" for rooms; rejected: application roster service). Neither `rs/moq-e2ee`, `js/e2ee`, nor `drafts/draft-lcurley-moq-e2ee.md` specifies or implements this primitive yet, so land it with full Rust (`rs/moq-e2ee`), JS (`js/e2ee`), shared vector, and `drafts/draft-lcurley-moq-e2ee.md` parity (either in a small prerequisite PR or the same PR before wiring `@moq/room`).
- Derive an opaque room prefix from the room credential so a room's name never reaches the URL, and mint each participant's publish grant over its opaque path so no signed claim carries a plaintext identity; tests check the claims too.
- Carry the room's own tracks (location, chat, user fields) through protected track naming so no room metadata is relay-visible.
- Leave sender authenticity among holders of the same credential out of scope, as the epic does.
- Cover discovery, join, leave, and a restarted publisher under a new `Identity` (instance) in tests, asserting relay-visible paths and payloads carry no plaintext names.

Public API: additive reversible room-path derivation in `moq-e2ee` and `@moq/e2ee`, plus encrypted room mode in `@moq/room`. Wire: adds reversible room-path derivation to `drafts/draft-lcurley-moq-e2ee.md` (and `drafts/moq-e2ee-01.json` vectors).

## Required

- [Encrypted browser components](/quest/m5/e2ee/browser.md) - encrypted publish and watch that rooms are built on
