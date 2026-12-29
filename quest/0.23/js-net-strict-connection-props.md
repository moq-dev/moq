# [S] Make @moq/net ConnectProps and ConnectionProps mutually exclusive

## Goal

Turn every mutually exclusive and silently ignored option combination on `@moq/net`'s `Connection.connect` (`ConnectProps`) and `new Connection` (`ConnectionProps`) into compile-time TypeScript errors and fail-closed runtime `TypeError`s. Specifically:

1. Disallow combining a pre-established `transport` with any dial-only option (`versions`, `urlAuth`, `webtransport`, `websocket`) at both typecheck time and runtime (upgrading the deprecated `console.warn` on `transport` + `webtransport`/`websocket` to a thrown `TypeError`).
2. Disallow combining `setupToken` with `tokens` or `urlAuth` at both typecheck time and runtime (fixing the current gap where `setupToken` + `urlAuth: true` is accepted and silently sets `carried: true`).
3. Replace `{ enabled?: boolean, ... }` on `WebSocketProps` and `WebTransportProps` with `false | Options` so disabled transports cannot carry silently ignored sibling options (`delay`, `url`, `serverCertificateHashes`, etc.), forbid disabling both `webtransport: false` and `websocket: false` statically and eagerly at runtime, and remove the deprecated ignored `CertificateHash.algorithm` field.
4. Split `ConnectionProps` into mutually exclusive shared (`share: true`, forbidding all 10 private-only options via `never`) and private/auto (`share?: false`) branches, matching `@moq/watch` and `@moq/publish`.

Non-goals: rewriting `@moq/net`'s wire/cache engine (owned by [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md)), or changing URL `?jwt=` conflict behavior already enforced in `#14780`.

## Plan

Decided 2026-12-28 (afk, /quest-afk):

- ✅ Represent disabled transports as `websocket?: false | WebSocketOptions` and `webtransport?: false | WebTransportOptions` (removing `enabled?: boolean` from both option objects) with a runtime `TypeError` if untyped JS callers pass `"enabled" in ...` (mirroring the existing `"protocols" in ...` guard in `normalizeVersions`), and forbid `{ webtransport: false, websocket: false }` in both TypeScript types and `normalizeVersions` (rejected: keeping `{ enabled?: boolean }` and only throwing at runtime when `enabled === false` has sibling keys, which still allows bad shapes to typecheck).
- ✅ Keep `share?: undefined` (the default auto-pooling mode) able to accept private options that implicitly open a private loop, while making explicit `share: true` forbid all 10 private-only options (`publish`, `consume`, `webtransport`, `websocket`, `urlAuth`, `backoff`, `tokens`, `timeout`, `goaway`, `cost`) via `never` at typecheck time alongside the existing runtime `privateOption()` guard (rejected: requiring explicit `share: false` whenever passing `publish` or `tokens`, which would create boilerplate for the common single-connection case).
- ✅ Remove `@deprecated` `CertificateHash.algorithm` in the same `0.23` pass rather than leaving an ignored field on `WebTransportOptions` (rejected: keeping it deprecated another release).

Steps:

1. **Strict `ConnectProps`, `WebTransportOptions`, and `WebSocketOptions` (`js/net/src/connection/connect.ts`, `js/net/src/connection/browser.ts`, `js/net/src/connection/reload.ts`)**:
   - Remove `enabled?: boolean` from `WebSocketProps` and `WebTransportProps` (keeping exported type names or aliasing clearly, and updating `js/net/src/connection/index.ts` exports); allow `websocket?: false | WebSocketProps` and `webtransport?: false | WebTransportProps`, with a union branch preventing `{ webtransport: false; websocket: false }`.
   - Split `ConnectProps` into:
     - Supplied-transport branch (`transport: WebTransportLike`, with `versions?: never`, `webtransport?: never`, `websocket?: never`, `urlAuth?: never`).
     - Dialing branch (`transport?: never`, with `versions?`, `webtransport?`, `websocket?`), itself split on credentials: `tokens` + optional `urlAuth` (`setupToken?: never`) vs `setupToken` (`tokens?: never`, `urlAuth?: never`).
   - Remove `@deprecated algorithm?: "sha-256"` from `CertificateHash`.
   - Upgrade runtime validation in `establish()` and `normalizeVersions()` for untyped JS callers:
     - Throw `TypeError` (replacing `console.warn`) when `props.transport` is combined with `props.webtransport !== undefined` or `props.websocket !== undefined`.
     - Throw `TypeError` when `props.setupToken !== undefined && props.urlAuth`.
     - Throw `TypeError` when `props.webtransport === false && props.websocket === false`.
     - Throw `TypeError` when `"enabled" in props.websocket` or `"enabled" in props.webtransport` with a clear migration message (`"pass false to disable ..."`).
2. **Strict `ConnectionProps` (`js/net/src/connection/pool.ts`)**:
   - Factor common fields (`url`, `enabled`, `versions`, `signal?: never`, `transport?: never`) and split `ConnectionProps` into:
     - `{ share: true }` with `publish?: never`, `consume?: never`, `webtransport?: never`, `websocket?: never`, `urlAuth?: never`, `backoff?: never`, `tokens?: never`, `timeout?: never`, `goaway?: never`, `cost?: never`.
     - `{ share?: false }` with the private options (also preventing `{ webtransport: false, websocket: false }`).
   - Keep `privateOption()` runtime checks intact for untyped JS callers.
3. **Workspace callers, tests, API report, and docs**:
   - Update all in-repo callers and tests (`js/net/src/connection/*.test.ts`, `js/watch`, `js/publish`, `js/room`, `demo/`, `js/interop`, etc.) from `{ enabled: false }` to `false`.
   - Add compile-time `@ts-expect-error` type tests and runtime rejection tests covering every forbidden combination (`transport` + `webtransport`/`websocket`, `setupToken` + `urlAuth`, `webtransport: false` + `websocket: false`, `{ enabled: false }`, `share: true` + private options).
   - Regenerate `js/net/api/index.api.md` and update `js/net/MIGRATE.md` and `doc/lib/js/net.md`.
4. **Verification**:
   - Mark PR title `!` and document migration in PR `## Impact`.
   - Run `just js check`, `just js test`, `just test interop --all`, and `just ci`.

Public API: breaking in `@moq/net` (`ConnectProps`, `ConnectionProps`, `WebSocketProps`, `WebTransportProps`, `CertificateHash`, and runtime `TypeError` for previously warned/ignored combinations). Wire: none.

## Related

- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - touches the core wire/cache engine underneath `js/net/src/connection/`
- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - sibling `0.23` deprecation sweep
