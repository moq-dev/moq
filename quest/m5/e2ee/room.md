# [M] Encrypted rooms

## Goal

`@moq/room` runs a room over opaque encrypted broadcast paths: participants
discover each other, publish and watch with a shared room credential, and
the relay sees no participant name, kind, or room metadata in plaintext.

## Plan

Decided 2026-11-26 (maintainer, /quest-plan of moq-dev/hang.live's
follow-ups): an encrypted room mode belongs upstream, as a child of this
epic. Found by [moq-dev/hang.live#66](https://github.com/moq-dev/hang.live/pull/66),
whose private rooms wait on it.

`@moq/room` reads identity and kind from plaintext path segments
(`js/room/src/path.ts`), which opaque paths cannot carry.

- Derive each participant's opaque path from the room credential and its
  semantic name, as [encrypted browser components](/quest/m5/e2ee/browser.md)
  do for one broadcast, and recover identity and kind after decryption
  instead of from the path.
- Carry the room's own tracks (location, chat, user fields) through the same
  protected naming, so no room metadata is relay-visible.
- The room prefix is relay-visible too: `Room` takes a connection whose URL
  and token root already carry it (`js/room/src/room.ts`). Derive an opaque
  prefix from the room credential, so a room's name never reaches the URL,
  and mint each participant's publish grant over its opaque path, so no
  signed claim carries a plaintext identity; the test checks the claims too.
- A joiner cannot compute or decrypt a participant's one-way path without its
  semantic name, so discovery needs a source of names; see Waiting.
- Leave sender authenticity among holders of the same credential out of
  scope, as the epic does.
- Cover discovery, join, leave and a restarted publisher under a new epoch in
  tests, with a check that relay-visible paths and payloads carry no
  plaintext names.

## Waiting

- Maintainer: How does a joiner of an encrypted room learn each participant's semantic name, which it needs to derive or decrypt that participant's opaque broadcast path, when the e2ee epic keeps broadcast paths one-way and rejects a publisher-written name directory?
  - Reversible participant paths (Recommended) - under the room prefix, a participant's path segment uses the same construction as the epic's reversible track names, keyed from the room credential alone rather than the participant's generation (which binds the name being recovered), so a joiner decrypts each announced path to recover identity and kind; reuses existing primitives and leaks only the name's length rounded to 16 bytes, but reverses the epic's "broadcast paths stay one-way" for rooms
  - Names from the application - the application hands every member's name to the room over its own authenticated channel, as it does the credential; keeps paths one-way but every app must run a roster service

## Required

- [Encrypted browser components](/quest/m5/e2ee/browser.md) - encrypted
  publish and watch that rooms are built on
