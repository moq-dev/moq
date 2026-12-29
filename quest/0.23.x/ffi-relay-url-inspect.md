# [M] Expose canonical relay URL validation and origin inspection in moq-tokio and moq-ffi

## Goal

Expose canonical `moq-tokio` relay URL validation, origin normalization, and non-secret credential/encryption metadata in `moq-tokio` and across `moq-ffi` (`py/`, `cpp/`, `c/`) so native hosts such as `obs-moq` and `moq-ingest` share the dialer's exact authority parser without hand-rolling RFC 3986/IPv6/query parsing or echoing secrets.

Non-goals: exporting `extract_jwt` or `peel_jwt` across FFI (honoring [moq-dev/moq#14585](https://github.com/moq-dev/moq/pull/14585) and [url-redaction-and-auth-renew.md](/quest/0.23.x/url-redaction-and-auth-renew.md)), rejecting cleartext credentials inside `moq-tokio` (which explicitly supports `http://` fingerprint bootstrap and `tcp://` with tokens), making `MoqClientTrust::Insecure` origin-scoped in `0.23`, or making `moq-dev/obs` plugin edits in this repository (cross-repo work belongs on `moq-dev/obs`).

## Plan

Decided 2026-12-29 (maintainer, `/quest-import` `#14950`): ✅ plan `[M]` in `0.23.x`: canonical relay URL/origin parser in `moq-tokio` plus one compact non-secret inspection helper in `moq-ffi` mirrored across active wrappers (`py/`, `cpp/`, `c/`, plus compile-compat `go/`, `swift/`, `kt/`), explicitly omitting `extract_jwt`/`peel_jwt` (honoring `#14585`) and keeping OBS-specific cleartext-credential policy in ~10 LOC of C++ while enabling deletion of ~350+ LOC of hand-rolled URL parsing in `moq-dev/obs` (rejected: also changing `MoqClientTrust::Insecure` to origin-scoped in `0.23` breaking; `moq-tokio`-only without `moq-ffi` export; closing `#14950` and keeping URL parsing in `moq-dev/obs`).

### Traced baseline

- **Non-special schemes keep hosts opaque in `url::Url` (`rs/moq-net/src/reconnect/redirect.rs:95-141`)**: Rust's WHATWG `url::Url` normalizes hosts and strips default ports only for special schemes (`http`, `https`, `ws`, `wss`), leaving `moqt`, `moql`, `tls`, `tcp`, and `unix` hosts opaque and un-normalized (`redirect.rs:115-135` re-parses opaque hosts through `https://` to normalize IPv4/IPv6/domain spellings). `scheme_tier` (`redirect.rs:95-103`) classifies encrypted (`https`, `moqt`, `moql`, `wss`, `tls`), cleartext (`tcp`, `ws`, `http`), and local IPC (`unix`) schemes.
- **Transport authority and dialability rules**: QUIC defaults port to `443` and strips IPv6 brackets for SNI (`rs/moq-tokio/src/quic/backend.rs:825-835`); WebSocket fallback maps `https`/`wss`/`moql`/`moqt` to `443` and `http`/`ws` to `80` (`rs/moq-tokio/src/websocket.rs:334-342`); `tcp://` and `tls://` require an explicit host and port with no default (`rs/moq-tokio/src/tcp.rs:178-211`); `unix://` uses a non-empty `url.path()` as the socket path (`rs/moq-tokio/src/unix.rs:240-262`) and carries the request target's query inside `?path=` (`rs/moq-net/src/auth/tokens.rs:765-822`); transport and mTLS client-certificate dialability live in `Transports::dialable`, `Config::dialable`, and `Client::dialable` (`rs/moq-tokio/src/client.rs:148-190, 221-248, 667-691`).
- **Query credential validation, redaction, and FFI errors**: Server-side `query_jwt` rejects duplicate `?jwt=` keys including empty second values and percent-encoded variants like `j%77t` (`rs/moq-auth/src/serve.rs:681-692`, `rs/moq-auth/src/serve/test.rs:479-512`), whereas client-side `has_jwt` (`rs/moq-net/src/auth/tokens.rs:776-782`) only tests presence and does not reject duplicates or NUL bytes pre-dial. `moq-tokio` already provides zero-alloc `RedactedUrl` (`rs/moq-tokio/src/log.rs:568-600`, which strips userinfo, query, and fragment while keeping the URL path) and `Endpoint` (`rs/moq-tokio/src/connect.rs:322-351`, which also drops the path because a path segment can carry a credential such as a LAN mesh membership proof). `moq-ffi` maps `url::ParseError` to `MoqError::Url` (`rs/moq-ffi/src/error.rs:236-240, 696-702`) and `moq_tokio::Error` config/dial failures to `MoqError::Config` / `MoqError::Refused` (`rs/moq-ffi/src/session.rs:676-704`, `MoqClient` at `960-1007`).

### Approach

1. **Canonical relay URL and origin parsing in `moq-tokio`** (shared by `moq-tokio`, `moq-cli`, `moq-ingest`, and `moq-ffi`):
   - Add one canonical relay URL validation and origin-inspection API in `moq-tokio` (re-exported explicitly in `rs/moq-tokio/src/lib.rs:138-146` with no glob re-exports) and route `moq-tokio`'s dial path through the same rules so inspection and dialing cannot drift apart.
   - Apply `moq-tokio`'s exact transport authority rules to both special (`http`, `https`, `ws`, `wss`) and non-special (`moqt`, `moql`, `tls`, `tcp`, `unix`) schemes:
     - Reject unsupported schemes and invalid/missing authorities (non-empty host on network schemes; required explicit port on `tcp://`/`tls://` per `rs/moq-tokio/src/tcp.rs:178-211`; non-empty socket path on `unix://` per `rs/moq-tokio/src/unix.rs:240-262`).
     - Normalize non-special network hosts identically to special schemes (`rs/moq-net/src/reconnect/redirect.rs:113-141`): ASCII-lowercase domain names, canonicalize IPv4 spellings and bracketed compressed IPv6 literals, and strip default ports (`443` for `https`, `wss`, `moqt`, `moql`; `80` for `http`, `ws`) while preserving non-default ports and explicit `tcp://`/`tls://` ports. Format canonical origin as `scheme://host[:port]` for network schemes and `unix://<socket-path>` for Unix sockets (matching `Endpoint` in `rs/moq-tokio/src/connect.rs:331-351`).
     - Report `encrypted: bool` (`true` for `https`, `wss`, `moqt`, `moql`, `tls`; `false` for `http`, `ws`, `tcp`, `unix`, matching `scheme_tier` in `rs/moq-net/src/reconnect/redirect.rs:95-103`) without rejecting cleartext credentials inside `moq-tokio` (`http://` fingerprint bootstrap and `tcp://` with tokens remain valid).
     - Keep transport and mTLS-cert dialability checks aligned with `Transports::dialable`, `Config::dialable`, and `Client::dialable` (`rs/moq-tokio/src/client.rs:148-190, 221-248, 667-691`).
   - Enforce client-side duplicate `?jwt=` rejection (including empty second values and percent-encoded key variants like `j%77t`, matching `rs/moq-auth/src/serve.rs:681-692` and `rs/moq-auth/src/serve/test.rs:479-512`) and NUL-byte (`\0` / `%00`) rejection before dialing across both outer queries and `unix:` `?path=` queries by placing the shared query check beside `target_query` and `has_jwt` in `moq-net` (`rs/moq-net/src/auth/tokens.rs:765-822`) and calling it from `moq-tokio` (avoiding a second copy of `unix:` `?path=` query parsing).
   - Coordinate zero-alloc redaction (`rs/moq-tokio/src/log.rs:568-600`) with [url-redaction-and-auth-renew.md](/quest/0.23.x/url-redaction-and-auth-renew.md) so redaction is shared rather than duplicated; never echo raw query secrets, fragments, or userinfo in returned fields or formatted errors, and document that `redacted` preserves the URL path while `origin` drops it (`rs/moq-tokio/src/connect.rs:322-351`).
2. **Compact structured non-secret inspection API in `moq-ffi` and active wrappers**:
   - Expose one synchronous, policy-neutral, non-secret inspection entry point in `moq-ffi` (plus an optional dialability check on `MoqClient` / transport config matching `Client::dialable`) returning a structured UniFFI record:
     - `scheme: String`,
     - `origin: String` (canonical `scheme://host[:port]` or `unix://<socket-path>`, with path, userinfo, query, and fragment omitted),
     - `redacted: String` (URL with userinfo, query, and fragment stripped via `RedactedUrl`; document that the path is preserved, so hosts should log `origin` when path segments may be sensitive),
     - `encrypted: bool` (TLS/QUIC/WSS vs cleartext HTTP/WS/TCP/Unix),
     - `has_userinfo: bool`,
     - `has_jwt: bool` (presence of a `jwt` query parameter in the outer query or `unix:` `?path=` query).
   - Return structured, non-secret `MoqError` failures (`rs/moq-ffi/src/error.rs:236-240, 696-702`, `rs/moq-ffi/src/session.rs:676-704`) guaranteeing that error reasons never echo raw URL queries, JWTs, or userinfo.
   - Finalize the UniFFI record/enum fields up front before its first release: per `rs/moq-ffi/AGENTS.md`, `sh/api-diff` rejects adding fields to an existing UniFFI record or variants to an existing enum once published in `additive` phase, while introducing this new type and function in `0.23.x` is strictly additive.
   - Mirror the API across every active wrapper (`py/moq-ffi/`, `py/moq-rs/moq/`, `cpp/moq/include/moq/moq.hpp`, and `c/moq/`), keeping `go/`, `swift/`, and `kt/` compile-compatible per `AGENTS.md`.
   - Explicitly omit `extract_jwt` and `peel_jwt` (honoring `#14585`). Keep OBS-specific policies (rejecting cleartext tokens/userinfo, conflicting `?jwt=` + explicit `bearer_token`, exact-origin `insecure_tls_origin` matching, and dock origin-change resets) as ~10 LOC of C++ over the returned flags and canonical `origin`. Downstream `moq-dev/obs` migration (running a temporary differential test against `plugin/src/moq-url.h` before deleting ~350+ LOC of hand-rolled C++ URL parsing) belongs on `moq-dev/obs`, not in this repository.
3. **Verify**:
   - Add an edge-case test corpus in Rust (`moq-tokio`, `moq-ffi`) plus thin wrapper adapter tests across active wrappers (`py/`, `cpp/`, `c/`) covering: special and non-special schemes (`http`, `https`, `ws`, `wss`, `moqt`, `moql`, `tls`, `tcp`, `unix`, plus unsupported schemes), mixed-case hosts, IPv4 short forms and IPv6 brackets/compression, default port stripping (`:443`, `:80`) vs explicit ports and missing ports on `tcp://`/`tls://`, `\t`/`\r`/`\n` and surrounding whitespace stripping, `https:///user:pass@host/live` and userinfo flags, `unix://` socket paths and inner `?path=` queries, duplicate/empty/percent-encoded (`j%77t`) and NUL-byte (`\0`, `%00`) `jwt` rejection in both outer and `unix:` `?path=` queries, transport and mTLS-cert dialability checks, and secret non-echo assertions on every returned field and error message.
   - Run `just check`, `just ci`, and `just test interop --all`.

Public API: strictly additive in `0.23.x` (`moq-net` duplicate-`jwt`/NUL query helper exported beside `has_jwt` at `rs/moq-net/src/auth.rs:67`, `moq-tokio` canonical relay URL/origin inspection, and `moq-ffi` compact non-secret inspection helper plus optional `MoqClient` dialability check mirrored across `py/`, `cpp/`, `c/`; `just api-diff --deny` passes). Wire: none.

## Closes

- [#14950](https://github.com/moq-dev/moq/issues/14950)

## Related

- [Redesign URL redaction and cross-language JWT renewal in 0.23](/quest/0.23.x/url-redaction-and-auth-renew.md) - shares zero-alloc URL redaction and honors `#14585` omission of `extract_jwt`
- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - explicit curated crate root exports in `moq-tokio` and `moq-net`
