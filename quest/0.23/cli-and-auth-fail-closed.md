# [S] Fail closed on silent-ignore auth, relay, and tokio config traps

## Goal

Eliminate five verified silent-ignore and contradictory-configuration traps across `moq-cli`, `moq-auth`, `moq-relay`, and `moq-tokio` by making contradictory states unrepresentable in Rust types where possible and failing closed at CLI/config validation time everywhere else:

1. **`moq auth generate --root` privilege escalation footgun (`rs/moq-cli/src/auth.rs`)**: passing `--root tenant-a` without `--publish`/`--subscribe`/`--push`/`--listen` currently ignores `--root` and emits an **unscoped** signing key (`scope: None`) that can mint tokens for every tenant. Fail closed when `--root` is set without any role prefix.
2. **Contradictory certificate revocation rules (`rs/moq-auth/src/serve.rs`)**: `serve::Rule` is a flat struct with `revoked: bool` beside `publish`, `subscribe`, `push`, `listen`, `link`, and `tier`, silently ignoring grants when `revoked = true` in both Rust and TOML. Replace `serve::Rule` with a typed enum (`Rule::Grant(CertRule)` | `Rule::Revoked`) and fail closed when TOML combines `revoked` with grant fields or sets `revoked = false`.
3. **Ignored `--auth-root` / `--cluster-api-root` (`rs/moq-relay/src/auth.rs`, `rs/moq-relay/src/cluster/config.rs`)**: `--auth-root` is silently ignored under `--auth-public` or non-`https://` `--auth-url` (`http://`, `unix://`), and `--cluster-api-root` is silently ignored for non-`https://` `--cluster-api-url` (`http://` or local file path). Refuse both unless their paired URL is `https://`.
4. **Ignored `--web-ws` (`rs/moq-relay/src/web.rs`)**: setting `--web-ws` / `web.ws` when neither `web.http.listen` nor `web.https.listen` is configured is silently ignored, unlike `--web-https-*`. Refuse explicit `web.ws` without a web listener.
5. **Ignored `--connect-websocket-delay` when disabled (`rs/moq-tokio/src/websocket.rs`)**: setting `websocket.enabled = Some(false)` alongside `websocket.delay = Some(...)` silently ignores `delay`. Refuse the combination during config validation.

Non-goals: refactoring `moq_tokio::Client::with_reconnect(bool)` / `with_restart(Restart)` (kept out to avoid cross-workspace churn where `moq-relay` mutates `restart` while preserving CLI `backoff`/`goaway`), changing `moq-auth` wire token verification (tracked in [moq-auth-rattle](/quest/0.24/moq-auth-rattle/README.md)), or changing `moq-relay`'s embedder builder hooks.

## Plan

Decided 2026-12-28 (afk, /quest-afk):

- ✅ Make `moq_auth::serve::Rule` an enum (`Grant(CertRule)` | `Revoked`) with a custom `Serialize`/`Deserialize` bridge over `[mtls.certificates.<sha256>]` so existing valid TOML (`revoked = true` alone, or grant tables without `revoked`) continues to work unchanged while combining `revoked = true` with any grant field or writing `revoked = false` fails closed at parse time (rejected: keeping `Rule` as a flat struct and only checking in `Server::validate`, which still leaves invalid Rust values representable; changing the TOML schema to require an explicit `kind = "revoked"` tag, which breaks existing valid TOML files unnecessarily).
- ✅ Require `https://` for both `--auth-root` (paired with `--auth-url`) and `--cluster-api-root` (paired with `--cluster-api-url`), matching the existing `--cluster-api-root requires --cluster-api-url` guard in `rs/moq-relay/src/cluster/config.rs:197-200` and failing closed when an operator pins a CA root for an `http://`, `unix://`, or local-file endpoint that never runs TLS (rejected: allowing CA roots on non-HTTPS URLs as a no-op).
- ✅ Group all five fail-closed traps into one cohesive `[S]` breaking quest in `0.23` rather than five tiny PRs, because each change is 10-40 LOC + targeted regression tests and all five share the exact fail-closed config/CLI contract; keep `libmoq` and `moq-ffi` `moq_client_defaults()` callers working by not forwarding the default WebSocket delay when WebSocket is disabled (rejected: splitting into five `[XS]` quests; shipping silently-rejected CLI/config breaks in `0.22.x`; coupling `cli-and-auth-fail-closed` as a hard dependency on `ffi-typed-tls-and-websocket-config`).

Steps:

1. **`rs/moq-cli/src/auth.rs`**:
   - Change `Command::Generate.root` from `#[usage(long, default = "")] root: String` to `#[usage(long)] root: Option<String>`.
   - When `root.is_some()` and all of `publish`, `subscribe`, `push`, `listen` are empty, return `anyhow::bail!("--root requires at least one of --publish, --subscribe, --push, or --listen; omit --root to generate an unscoped key")`. Otherwise unwrap `root.unwrap_or_default()` when building `moq_auth::Scope::new(...)`.
   - Add unit tests verifying `moq auth generate --root tenant-a` errors and `moq auth generate` (without `--root`) still produces an unscoped key.
2. **`rs/moq-auth/src/serve.rs` (and `rs/moq-cli/src/auth.rs` callers/tests)**:
   - Extract the grant fields (`publish`, `subscribe`, `push`, `listen`, `link`, `tier`) into `#[non_exhaustive] pub struct CertRule` (deriving `Default`, `Clone`, `Debug`, `PartialEq`, `Eq`), and replace `pub struct Rule` with `#[non_exhaustive] pub enum Rule { Grant(CertRule), Revoked }` (providing `Rule::revoked()` or `Rule::Revoked` and `Default` -> `Rule::Grant(CertRule::default())` as cleanest).
   - Implement `Serialize` / `Deserialize` via an internal `#[serde(deny_unknown_fields)]` helper rejecting `revoked = true` paired with any grant field and rejecting explicit `revoked = false`.
   - Update `Server::validate` and `Server::decide` to match on `Rule::Revoked` vs `Rule::Grant(grant)`, update `rs/moq-auth/src/serve/test.rs` and `rs/moq-cli/src/auth.rs` tests, and add regression tests for conflicting TOML (`revoked = true` + `publish = [...]`) and `revoked = false`.
3. **`rs/moq-relay/src/auth.rs`, `rs/moq-relay/src/cluster/config.rs`, `rs/moq-relay/src/web.rs`**:
   - `auth::Config::validate`: refuse `!self.root.is_empty()` unless `self.url.as_ref().is_some_and(|url| url.scheme() == "https")`.
   - `cluster::Config::check_dials`: extend the `self.api.root` check to require `self.api.url.as_deref().is_some_and(|url| url::Url::parse(url).is_ok_and(|u| u.scheme() == "https"))`.
   - `web::Web::bind` (and `relay::Config::resolve` if validated before bind): remove `default = "true"` from `web.ws` in `rs/moq-relay/src/web.rs` (since `resolved_ws()` already defaults `None` to `true`, matching `--quic-gso` and `--connect-websocket-enabled`, whereas `default = "true"` causes `usage-derive` to populate `Some(true)` on every empty CLI invocation), then refuse `self.config.ws.is_some()` when `self.config.http.listen.is_none() && self.config.https.listen.is_none()`.
   - Add targeted unit tests in `rs/moq-relay/src/{auth,cluster/config,web}.rs` and `rs/moq-relay/src/config/tests.rs` (including parsing an empty CLI with no web listener and confirming `config.web.ws == None` starts cleanly while `--web-ws` or `--web-ws=false` without a web listener fails closed), and update any existing test fixture that sets `web.ws = Some(...)` without a web listener.
4. **`rs/moq-tokio/src/websocket.rs`, `rs/moq-tokio/src/client.rs`, `rs/libmoq/src/client.rs`, and `rs/moq-ffi/src/session.rs`**:
   - Add `websocket::Config::validate(&self) -> crate::Result<()>` (returning a dedicated error or `Error::NoBackend` / `Error::WebSocket` refusing `self.enabled == Some(false) && self.delay.is_some()`), call it from `client::Config::init` (and `connect::Config::validate` if exposed), and add unit tests covering `--connect-websocket-enabled=false --connect-websocket-delay 50ms`.
   - Update `rs/libmoq/src/client.rs` (`client_config`) to skip setting `out.connect.websocket.delay` when `config.has_websocket_enabled && !config.websocket_enabled`, since `libmoq`'s frozen C struct always populates `has_websocket_delay = true` in `moq_client_defaults()`.
   - Update `rs/moq-ffi/src/session.rs` (`Client::new`) to skip forwarding `config.websocket.delay` when `config.websocket.enabled == Some(false)` so callers starting from `moq_client_defaults()` and setting `websocket.enabled = false` (such as `test/interop/clients/cpp/main.cpp`) keep working if this quest lands before [ffi-typed-tls-and-websocket-config.md](/quest/0.23/ffi-typed-tls-and-websocket-config.md).
5. **Verification**:
   - Mark PR title `!` and document breaking CLI/config/API changes in PR `## Impact` (for `MIGRATE.md` in `moq-auth`, `moq-relay`, `moq-tokio`, and `moq-cli`).
   - Run `just check`, `just test rs moq-auth`, `just test rs moq-cli`, `just test rs moq-tokio`, `just test rs moq-relay`, `just test rs libmoq`, `just test rs moq-ffi`, `just test interop --all`, and `just ci`.

Public API: breaking in `moq-auth` (`serve::Rule` enum replacing flat struct), `moq-cli` (`moq auth generate --root` without roles now errors), `moq-relay` (`auth.root`, `cluster.api.root`, `web.ws` validation), and `moq-tokio` (`websocket.enabled = false` with `websocket.delay` now errors). Wire: none.

## Related

- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - sibling `0.23` cleanup across Rust crates
- [Narrow public crate roots in moq-relay, moq-tokio, moq-net, and moq-auth](/quest/0.23/narrow-rust-crate-roots.md) - sibling `moq-auth` / `moq-relay` / `moq-tokio` `0.23` API polish
- [Replace flat TLS and WebSocket config records with typed enums in moq-ffi](/quest/0.23/ffi-typed-tls-and-websocket-config.md) - replaces `MoqWebSocketConfig` with an enum so disabled-with-delay becomes unrepresentable in `moq-ffi`
