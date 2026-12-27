# [S] Redesign URL redaction and cross-language JWT renewal in 0.23

## Goal

In `0.23`, deliver clean, bug-free credential-safe URL redaction and JWT renewal (replacing reverted `#14496`) without leaking deprecated URL `?jwt=` helpers at crate roots or introducing 1 Hz polling loops:

1. **Zero-alloc URL redaction**: consolidate internal URL redaction cleanly across Rust (`moq-net`, `moq-tokio`, `moq-auth`, `moq-hls`, `moq-rtsp`) and JS (`@moq/net`, `@moq/qmux`), keeping `RedactedUrl::Display` zero-allocation and fixing multi-delimiter / comma-in-query RTSP URL redaction without exporting top-level `extract_jwt` across eight languages while `/quest/0.23/refuse-url-jwt-with-tokens.md` moves away from URL `?jwt=`.
2. **Cross-language JWT renewal (`moq-auth` + `@moq/auth`)**: design renewal symmetrically in Rust and TypeScript with (a) strict duplicate-claim validation using the parsed strict JSON object (never discarding `Json.parse` output), (b) renewal deadlines always bounded by remaining validity (never waiting past `exp`), (c) explicit error reporting/hook instead of silently swallowing all signer failures forever, and (d) no unconditional 1 Hz `sleep` polling loop (use wall-clock/visibility/timer scheduling aligned with `AGENTS.md`).

Non-goals: keeping top-level `extract_jwt` across FFI bindings unless a real `0.23` consumer still needs it, or changing wire formats.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ full revert of `#14496` in `0/` (`/quest/0/revert-url-redact-and-renew.md`) and punt redesigned URL redaction + renewal to `0.23`.

Design constraints learned from `#14496`:

- **RTSP redaction (`rs/moq-rtsp/src/error.rs`)**: split only before the first `?`/`#` boundary and scan for every `://` occurrence across `,`, `;`, quotes, and whitespace so neither `rtsp://cam/live?token=a,https://secret/k` nor `rtsp://cam/a,foo,rtsp://user:pass@cam/b` can leak credentials.
- **`RedactedUrl::Display` (`rs/moq-net/src/url.rs`)**: format directly into `fmt::Formatter` without cloning the secret-bearing `Url` onto the heap.
- **Renewal (`moq-auth` + `@moq/auth`)**: read `exp`/`iat` from the strict `Json.parse` object (rejecting `REPEATED` sentinels), bound renewal delay by `remaining` validity so a token with `< 25%` lifetime left still renews before `exp`, keep jitter within `[initial, max]`, surface signer errors via a callback/event or fail-fast on non-retryable errors, and avoid 1 Hz background polling loops.

Validation:

- Run `just rs fast moq-net`, `just rs fast moq-rtsp`, `just rs fast moq-auth`, `just js fast auth`, `just js fast net`, `just test interop --all`, and `quest gate just ci`.

Public API: `0.23` Rust (`moq-auth`/`moq-net`) and JS (`@moq/auth`/`@moq/net`) URL redaction and renewal APIs. Wire: none.

## Related

- [Revert #14496 (URL redaction, extract_jwt, @moq/auth renew) and fix qmux redaction](/quest/0/revert-url-redact-and-renew.md) - reverts `#14496` before `0.22` release
- [Refuse combining URL ?jwt= with configured tokens](/quest/0.23/refuse-url-jwt-with-tokens.md) - `0.23` URL `?jwt=` policy
