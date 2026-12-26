# [S] Make moq-tokio and moq-crypto TLS and dial errors actionable for Rust library consumers

## Goal

Improve `Display` error messages in `moq-crypto` and `moq-tokio` so external Rust library consumers hitting self-signed dev relays, missing `/certificate.sha256` endpoints on standalone `moq_tokio::Server` instances, or TLS configuration conflicts see both the programmatic Rust fields and actionable next steps rather than CLI-flag-only or raw rustls diagnostics.

Non-goals: changing error enum variants, error types, or public API signatures; adding `#[must_use]` on `moq_net::Session` or writing `doc/lib/rs/moq-tokio.md` (owned by [docs-and-api-examples](/quest/0.22.x/cold-start-docs/docs-and-api-examples.md)); or changing `moq-tokio`'s `reqwest` / `http://` bootstrap feature gating (owned by [tokio-mdns-and-http-cert-features](/quest/0.23/tokio-mdns-and-http-cert-features.md)).

## Plan

Verified state on `main` (`0a97e9936f`):

1. **CLI-flag-only error messages on programmatic Rust APIs**:
   - `rs/moq-crypto/src/tls/mod.rs:85-134`: `tls::Error::{NoRoots, FingerprintWithRoots, ConflictingClientAuth, DisableVerifyWithTrust, IncompleteClientAuth}` only mention CLI flags (`--connect-tls-root`, `--connect-tls-system-roots`, `--connect-tls-fingerprint`, `--connect-tls-insecure`, `--connect-tls-cert`, `--connect-tls-key`) without naming the corresponding `tls::Connect` struct fields (`root`, `system_roots`, `fingerprint`, `insecure`, `cert`/`key`).
   - `rs/moq-tokio/src/error.rs:226`: `Error::MtlsUnsupported` similarly names only `--listen` and `--listen-tcp-tls`.
2. **Cryptic `http://` bootstrap errors and undocumented self-signed `https://` dev-relay workflow**:
   - When a Rust developer dials `http://127.0.0.1:<port>` against a standalone `moq_tokio::Server` (which speaks QUIC only and serves no HTTP `/certificate.sha256` endpoint), `fetch_fingerprint` (`rs/moq-tokio/src/quic/backend.rs:157-166`) reports only `failed to fetch fingerprint: error sending request for url (http://.../certificate.sha256): ...` without noting that `http://` bootstrap requires an HTTP `/certificate.sha256` endpoint (such as `moq-relay`) and standalone `moq_tokio::Server` peers pin `server.certificates()` fingerprints over `https://` or `moql://`.
   - When an external Rust developer dials `https://localhost:4443/anon` against a local self-signed dev relay or runs in a minimal Linux container without `ca-certificates`, `moq_tokio` cannot inspect rustls errors (per `AGENTS.md`: "Never match on errors"), so clear troubleshooting guidance in `doc/setup/troubleshooting.md` (and `doc/lib/rs/moq-tokio.md` once added) is needed alongside clear error wording on the config and bootstrap errors.

Implementation steps:

1. **Name both Rust config fields and CLI flags in TLS config errors**:
   - Update the `#[error(...)]` messages in `rs/moq-crypto/src/tls/mod.rs:85-134` and `rs/moq-tokio/src/error.rs:226` to include concise `tls.*` / `listen.*` field names alongside the existing CLI flags (keeping messages single-line, readable in both CLIs and library logs).
2. **Clarify `http://` bootstrap errors in `moq-tokio` without matching on errors**:
   - In `rs/moq-tokio/src/quic/backend.rs:157-166` (`Error::FetchFingerprint` / `Error::FingerprintStatus`), clarify in the `Display` message that `http://` fetches `/certificate.sha256` for local dev pinning (served by `moq-relay`; standalone QUIC servers use `https://` or `moql://` with `tls.fingerprint` or `tls.root`).
   - Do not match on or inspect rustls/QUIC/WebSocket handshake error messages or variants (`AGENTS.md` forbids matching on errors). Instead, add a concise Rust client TLS section to `doc/setup/troubleshooting.md` covering self-signed local relays (`http://` bootstrap for `moq-relay`, `connect.tls.fingerprint` from `server.certificates()` for standalone `moq_tokio::Server`, and `connect.tls.root` / `ca-certificates` for minimal Linux containers).
3. **Verify**:
   - Add unit tests in `rs/moq-crypto` and `rs/moq-tokio` asserting the formatted `Display` strings for config conflict errors and failed `http://` fingerprint fetch.
   - Check that no existing tests asserting exact error strings break, and run `just check` and `bun run --cwd doc check`.

Public API: none (display strings only). Wire: none.

## Related

- [Forward async feature across 0.22.x crates, empty moq-watch defaults, and improve Rust consumer ergonomics](/quest/0.22.x/rs-consumer-async-forwarding-and-ergonomics.md) - companion Rust consumer-DX quest
- [Fix doc contradictions, add moq-tokio guide and crate READMEs, add entrypoint doc examples, and mark Session must_use](/quest/0.22.x/cold-start-docs/docs-and-api-examples.md) - adds `doc/lib/rs/moq-tokio.md`
- [Feature-gate mdns-sd and reqwest in moq-tokio](/quest/0.23/tokio-mdns-and-http-cert-features.md) - gates `http-cert` in `0.23`
