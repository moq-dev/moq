# [S] Align prefix 4096-byte cap in @moq/net/prefix and add shared JWT byte ceiling in moq-auth and @moq/auth

## Goal

Align `@moq/net/prefix` with Rust's `4096`-byte prefix limit and enforce one shared, claim-derived raw JWT byte ceiling across both Rust `moq-auth` and JS `@moq/auth` so neither language accepts multi-megabyte tokens or single-segment prefixes and Rust and JS stay in strict validation parity.

Non-goals: rejecting valid tokens within the existing claim limits (up to 1,024 prefixes per role) or altering `@moq/auth`, `moq-auth`, or `@moq/net/prefix` public type signatures.

## Plan

Verified state on `main` (`ca356acb19`):
- `js/net/src/prefix.ts:173-185`: `Prefix.parse` bounds segment count (`MAX_SEGMENTS = 32`) but imposes no UTF-8 byte-length cap, unlike Rust's `MAX_BYTES = 4096` (`rs/kixel-net/src/path/` / `rs/moq-net`). Huge single-segment strings run unchecked through regex validation (`isSegment` at `js/net/src/prefix.ts:62`) and cause cross-language drift when JS accepts prefixes that Rust relays refuse.
- Neither `js/auth/src/key.ts:242-248` (`Key.verify` / `KeySet.verify`) nor `rs/moq-auth/src/key.rs` imposes a raw JWT byte-length cap before decoding/hashing. An overly small cap (such as 32 KiB) would reject valid tokens carrying 1,024 normal prefixes (`~35-100` bytes each), whereas `moq auth serve` is already bounded by HTTP request body size (`2 MiB` axum default) and MoQ wire `Auth`/`Setup` messages are bounded by `u16::MAX` (`65,535` bytes, `rs/moq-net/src/lite/message.rs:8`, `rs/moq-net/src/ietf/message.rs:22`).

Implementation:
- **Align prefix byte limit in `js/net/src/prefix.ts`**:
  - Add `MAX_BYTES = 4096` matching Rust's path/prefix byte limit (tested against the shared value with Rust).
  - Check UTF-8 encoded byte length in `Prefix.parse` (fast-pathing `text.length * 3 <= MAX_BYTES` to avoid `TextEncoder` allocation on short prefixes, and checking exact `TextEncoder.encode(text).byteLength > MAX_BYTES` otherwise) and in `Prefix.rooted`, throwing `InvalidPrefix("path", ...)` when exceeded.
- **Shared raw JWT byte ceiling in `rs/moq-auth` and `js/auth`**:
  - Define one shared constant `MAX_TOKEN_BYTES` in both `rs/moq-auth/src/key.rs` and `js/auth/src/key.ts` (verified by a cross-language parity test/fixture rather than a comment) sized from the real claim/HTTP envelope (e.g., `1 MiB` = `1_048_576` bytes, comfortably accommodating 1,024 realistic prefixes across roles while staying within `moq auth serve`'s 2 MiB HTTP envelope and rejecting multi-megabyte junk tokens before base64/HMAC/JSON parsing).
  - Enforce `token.len() <= MAX_TOKEN_BYTES` on entry to `Key::verify` / `KeySet::verify` in Rust and `Key.verify` / `KeySet.verify` in JS (before `jose.decodeProtectedHeader` / `jose.compactVerify`).

Verification:
- Unit tests in `js/net/src/prefix.test.ts`, `js/auth/src/key.test.ts`, and `rs/moq-auth`:
  - `Prefix.parse` and `Prefix.rooted` accept a 4096-byte UTF-8 prefix (ASCII and multibyte) and throw `InvalidPrefix("path")` at 4097 bytes.
  - Both Rust `moq-auth` and JS `@moq/auth` accept a valid token with 1,024 realistic prefixes and reject any token >`MAX_TOKEN_BYTES` before signature verification.
- Run `quest gate cargo test -p moq-auth`, `quest gate just js check`, and `quest gate just js test`.

Public API: none (strictly tighter validation of oversized inputs, identical across Rust and JS). Wire: none.
