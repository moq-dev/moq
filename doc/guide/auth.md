---
title: Authentication Guide
description: Practical patterns for minting tokens, writing a custom auth webhook, isolating tenants, and rotating credentials live
---

# Authentication Guide

`moq-relay` never stores users, rooms, or business rules. Your backend decides who can publish or subscribe to which path prefixes, and the relay enforces that grant on every session.

For the full contract specification, mTLS, and `moq auth serve` CLI flags, see [Relay Authentication](/bin/relay/auth).

## Choose a pattern

| Pattern | How it works | When to use |
| --- | --- | --- |
| **JWTs + `moq auth serve`** | Your backend signs short-lived JWTs with a private JWK; `moq auth serve` verifies them with the public key. | Default choice for most apps. Stateless, fast, zero relay-to-backend coupling on connect. |
| **Custom `--auth-url` webhook** | `moq-relay` POSTs every `connect`, `attach`, `revalidate`, and `end` event directly to your HTTP/Unix backend. | When you want direct DB/session lookups, custom billing/metering on `end`, or non-JWT credentials. |
| **Static `--auth-public`** | Anonymous allowlist for a prefix (e.g. `public = "anon"`). | Local development or intentionally public demos only. |

Never put a signing key in browser code. Always mint tokens on your backend after authenticating the user with your normal session/API auth.

## Pattern 1: Mint JWTs on your backend

Generate an asymmetric key pair once and give `moq auth serve` only the public key:

```bash
moq auth generate --algorithm ES384 --out private.jwk --public public.jwk
moq auth serve --listen 127.0.0.1:4440 --key public.jwk
```

Point `moq-relay` at it (`[auth] url = "http://127.0.0.1:4440/"`), then mint scoped tokens on your backend with [`@moq/auth`](/lib/js/auth) (or [`moq-auth`](/lib/rs/moq-auth) in Rust):

```ts
import { type Claims, Key } from "@moq/auth";

// Load private.jwk from your secret store (never ship to clients).
const signingKey = Key.parse(process.env.MOQ_PRIVATE_JWK ?? "");

export async function mintRoomToken(roomId: string, userId: string): Promise<string> {
	const now = Math.floor(Date.now() / 1000);
	const claims: Claims = {
		root: `rooms/${roomId}`,
		publish: [userId], // may publish under rooms/<roomId>/<userId>
		subscribe: [""], // may subscribe to anything under rooms/<roomId>/
		issued: now,
		expires: now + 3600,
	};
	return Key.sign(signingKey, claims);
}
```

Pass the token to clients via `tokens: [token]`, or `?jwt=<token>` on the relay URL. `tokens` rides `SETUP`, but clients also copy the first one into `?jwt=` while they offer versions older than `moq-lite-07`. To keep tokens out of URL logs entirely, offer only `versions: ["moq-lite-07"]` (`--connect-version moq-lite-07` on the CLI), which older relays refuse.

## Pattern 2: Custom `--auth-url` webhook

Skip `moq auth serve` and point `[auth] url` straight at your backend. Use `RequestSchema` and `GrantSchema` from [`@moq/auth`](/lib/js/auth) so you never emit an invalid grant:

```ts
import { GrantSchema, RequestSchema } from "@moq/auth";

export async function handleRelayAuth(req: Request): Promise<Response> {
	const event = RequestSchema.parse(await req.json());

	if (event.event === "end") {
		// `auth` names one token added in band; without it, the whole session ended.
		if (event.auth !== undefined) return new Response(null, { status: 204 });
		// Record usage (event.duration, event.bytes.sent, event.bytes.received)
		return new Response(null, { status: 204 });
	}

	// The token arrives base64url-encoded; clients on older versions send only `?jwt=`.
	const credential = event.token
		? Buffer.from(event.token.value, "base64url").toString()
		: new URLSearchParams(event.query).get("jwt");
	const session = credential && (await verifyAppCredential(credential, event.path));
	if (!session) {
		return Response.json({ reason: "forbidden" }, { status: 403 });
	}

	const grant = GrantSchema.parse({
		root: `tenants/${session.tenantId}`,
		publish: session.canPublish ? [session.streamId] : [],
		subscribe: [""],
		expires: Math.floor(Date.now() / 1000) + 3600,
		revalidate: 60, // relay re-checks every 60s and resizes or revokes live
	});
	return Response.json(grant);
}

declare function verifyAppCredential(
	credential: string,
	path: string,
): Promise<{ tenantId: string; streamId: string; canPublish: boolean } | null>;
```

`GrantSchema.parse` throws on an `expires` that has passed. If you copy a stored expiry into the grant, check it first and return `Response.json({ reason: "expired" }, { status: 403 })`: an uncaught throw becomes a 5xx, which the relay treats as an outage and retries, keeping a live session until its previous expiry.

When exposing `--auth-url` off loopback, use `https://` and protect the endpoint with a shared secret (`https://relay:<secret>@api.example.com/moq-auth`).

## Multi-tenant path patterns

Grants are delimiter-aware path prefixes relative to `root` (`""` means everything under `root`; wildcards like `*` are rejected). Common layouts:

| App shape | Dialed URL path | `root` | `publish` | `subscribe` |
| --- | --- | --- | --- | --- |
| **Live stream publisher** | `/live/acme` | `live/acme` | `["show-1"]` | `[]` |
| **Live stream viewer** | `/live/acme` | `live/acme` | `[]` | `["show-1"]` |
| **Conferencing participant** | `/rooms/42` | `rooms/42` | `["alice"]` | `[""]` |
| **Viewer with playback feedback** | `/live/acme` | `live/acme` | `["viewers/alice.echo"]` | `["show-1"]` |
| **Isolated robot / IoT device** | `/fleet/bot-7` | `fleet/bot-7` | `["cam", "telemetry"]` | `["cmd"]` |

The `.echo` feedback grant is deprecated: 0.23.0 replaces `.echo` broadcasts with `feedback` over `LISTEN`/`PUBLISH`.

With `root: "rooms/42"`, a client dialing `/rooms/42` publishes `alice/camera.hang` and cannot see or subscribe to `/rooms/99`. Use [`@moq/room`](/lib/js/room)'s `claims(room, identity)` helper to generate conferencing claims automatically.

## Live token rotation (zero disconnects)

Keep tokens short-lived (for example 15 to 60 minutes) and refresh them over the existing `moq-lite-07` session before expiry instead of reconnecting. Pass a `Signal<readonly string[]>` to `new Moq.Connection(...)` and share that connection across `<moq-watch>` and `<moq-publish>`:

```ts
import * as Moq from "@moq/net";
import { Signal } from "@moq/signals";

// Your backend: a signed JWT and its `exp`, in unix seconds.
declare function fetchFreshToken(): Promise<{ jwt: string; expires: number }>;

let current = await fetchFreshToken();
const tokens = new Signal<readonly string[]>([current.jwt]);
const connection = new Moq.Connection({
	url: new URL("https://relay.example.com/rooms/42"),
	tokens,
});

// Assign `el.connection = connection` on <moq-watch> or <moq-publish>.
// Attach a new token in band once half the lifetime is left, retrying until one arrives.
async function renew() {
	try {
		current = await fetchFreshToken();
		tokens.set([current.jwt]);
	} catch (error) {
		console.warn("token refresh failed", error);
	}
	schedule();
}
function schedule() {
	const left = current.expires * 1000 - Date.now();
	setTimeout(renew, Math.max(5_000, left / 2));
}
schedule();
```

In Rust and FFI bindings, update `Connection::tokens()` the same way.

## Instant kicks and revocation

Short TTLs bound stale access, and `revalidate` re-checks grants on a cadence. To kick a user or downgrade permissions immediately, first make your auth server refuse or narrow that credential, then push a revalidation to the relay's `[internal]` listener:

```bash
moq auth revalidate --internal-url http://127.0.0.1:9101 --prefix rooms/42
```

Revalidating alone revokes nothing: `moq auth serve` grants an unexpired JWT again, and can only stop honoring one by dropping its signing key (with `--key-dir` or `--key-set`), which affects every token that key signed. If you need per-user revocation, use Pattern 2 and check your own database.

See [Push revalidation](/bin/relay/auth#push) and [`/sessions`](/bin/relay/http#get-sessions).
