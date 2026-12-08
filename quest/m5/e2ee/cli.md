# [L] Encrypted native CLI

## Goal

The native CLI publishes and plays encrypted audio and video without exposing credentials through process metadata or logs.

Existing plaintext commands remain the default; an explicit application credential selects protected publication or consumption with no fallback.

## Plan

`moq-e2ee` publishes again with its finished format
([#10184](https://github.com/moq-dev/moq/pull/10184)), through the trusted
publisher [its follow-up](/quest/m3/e2ee-format.md) adds, so the published
CLI can depend on it.

- Connect `moq-e2ee`'s broadcast wrappers into the CLI publication and playback paths using the integration shape settled under [e2ee README](/quest/m5/e2ee/README.md)'s `## Waiting` (the speculative `net-wrap` epic was deleted on 2026-12-07). Keep codec, capture, playback, and synchronization logic outside the crypto layer.
- Accept the credential through a dedicated file descriptor, otherwise-unused stdin, or a permission-checked file (`0600` on Unix), never a command argument or environment variable. Redact errors and tracing, zeroize owned secret bytes, and document shell-safe invocation.
- Follow the approved protected naming contract for mux, video, audio, timeline, and catalog construction (`Credential::produce(semantic, None)` per [e2ee README](/quest/m5/e2ee/README.md)). While the library supports caller-supplied stable instances for callers with strictly monotonic clocks (decided 2026-11-24), the CLI itself always mints a fresh `moq_net::Identity` per run and offers no `--identity` or `--epoch` flag (CLI imports restart group timestamps at 0, so reusing an identity across CLI runs would repeat AES-GCM nonces). Playback resolves the invariant opaque path and binds the route's identity (or the caller-supplied instance on a wire without route identities). Derive and decrypt the protected catalog before existing selection, and suppress every plaintext Hang or MSF catalog representation.
- Refuse `--report` and `--echo` together with a credential: they would publish rendition IDs and per-track counters in plaintext beside the protected broadcast. This quest owns the refusal (decided 2026-10-08), since the stats quests have no encrypted mode to refuse until this credential exists.
- Cover native audio/video publication and playback, late subscription, a restarted publisher under a new instance, `--report` or `--echo` with a credential refused, clean authentication errors, and both lite and IETF transports.

Public API: additive credential flags/input options on `moq-cli` (no `--identity`/`--epoch` flag). Wire: none.

## Waiting

- Maintainer (action): run the dedicated `/quest-plan` session tracked on [e2ee README](/quest/m5/e2ee/README.md) to settle how `moq-e2ee` connects to `moq-cli` now that `net-wrap` was deleted (verify: integration shape is recorded here and this wait is deleted).

## Required

- [Rust protected publisher seams](/quest/m5/e2ee/rust-publish.md) - prevents native convenience publishers from leaking semantic names or catalogs
- [Encrypted consumer shape](/quest/m5/e2ee/consumer.md) - playback uses the shared consumer instead of its own decryption
