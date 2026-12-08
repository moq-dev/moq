# [L] Encrypted browser components

## Goal

Browser publish and watch components expose encrypted audio and video without leaking credentials into browser-owned surfaces. Existing plaintext operation remains the default; an explicit application credential selects protected publication or consumption with no fallback.

## Plan

- Connect `@moq/publish` and `@moq/watch` to `@moq/e2ee` using the integration shape settled by [e2ee README](/quest/m5/e2ee/README.md)'s `## Waiting` `/quest-plan` (accounting for WebCrypto making `@moq/e2ee` async while `@moq/net` is synchronous), keeping codec selection, synchronization, and rendering in the post-decryption pipelines.
- Accept keys through a programmatic property/API only, never an HTML attribute, URL, persistent browser storage, analytics event, or log. Clear owned secret bytes when the component is replaced or disconnected; do not make extractability a hidden requirement.
- Derive the invariant opaque broadcast path from the semantic name and resolve that path, taking the selected `Identity` (instance) from its route. On a wire without route identities, the application supplies the instance. Derive the encrypted catalog name from that generation, decrypt it before existing Hang selection, then subscribe to its opaque media and timeline tracks. Publish every catalog representation and semantic track name through the same protected naming contract.
- Refuse the stats track and the `echo` attribute while a credential is set (decided 2026-10-08): they would publish rendition IDs and per-track counters in plaintext beside the protected broadcast.
- Cover camera/microphone publication, the stats and `echo` refusal, audio/video playback, late subscription, WebCrypto backpressure through awaited writes, a restarted publisher under a new `Identity` (instance), bad-group termination, and bad-datagram events in browser tests.

Public API: additive E2EE credential option on `@moq/publish` and `@moq/watch` (exact wiring TBD in [e2ee README](/quest/m5/e2ee/README.md)). Wire: none.

## Required

- [Encrypted consumer shape](/quest/m5/e2ee/consumer.md) - watch uses the shared consumer instead of its own decryption
