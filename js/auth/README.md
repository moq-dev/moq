# @moq/auth

The authorization contract for Media over QUIC, in TypeScript: the request a
relay sends per session and the grant an auth server answers with, plus the JWT
a client presents in its query and the keys that sign and verify it. For the
contract, the relay flags, and worked examples, see the
[Authentication Documentation](https://doc.moq.dev/bin/relay/auth).

Grants and claims name paths with prefixes from `@moq/net/prefix`: `foo` is `foo`
and everything beneath it, and the empty prefix `""` is everything. Signing takes
no wildcard, so `foo/**`, `**`, and `cam-*` are refused. Tokens, a parsed key's
scope, `Jwk.public`, and `GrantSchema`'s output use bare prefixes.
For compatibility with 0.22, `publish` and `subscribe` also read `foo/**` as
`foo` and `**` as `""`. A role is an `Access`:
its prefixes, or `{"path": [...], "rate": bps}` with a bitrate cap, read and
written as it is. A grant's `publish` is a `Publish`, whose object form may also name
`exclude_hidden` prefixes beneath which the session publishes no hidden path. A grant may
also name where the session may `dial` and `accept` 1:1 tunnels, and grants, tokens,
and key scopes where it may `push` tracks and `listen` for them. All four stay bare (`svc`).

## Installation

```bash
npm add @moq/auth
```

The package has no CLI: to generate keys and sign or verify tokens from a shell, use the
`moq` binary's `moq auth generate`, `sign`, and `verify` ([CLI docs](https://doc.moq.dev/bin/cli/auth)).

## Usage

#### Generation

You would first generate a key as so:

```typescript
import { SigningKey } from "@moq/auth";
// Use this for signing; pass a second argument to set its `kid`
const key = await SigningKey.generate("HS256");
const keyString = key.toBase64(); // Keep this shared secret private.
```

Prefer `ES384` for asymmetric keys, since `ES256` and `EdDSA` rely on 256-bit curves.

### Signing

You can sign a token as shown below:

```typescript
import { type Claims, Jwk } from "@moq/auth";

const key = await Jwk.intoSigning(Jwk.parse(keyString)); // See generate example above
// Create claims
const claims: Claims = {
  root: "demo",
  publish: ["bbb"], // `demo/bbb` and everything beneath it
  subscribe: [""], // Any broadcast under `demo/`
  expires: Math.floor(Date.now() / 1000) + 3600, // 1 hour from now (in seconds), written as `exp`
  issued: Math.floor(Date.now() / 1000), // Issued at (in seconds), written as `iat`
};

// Sign a token
const token = await key.sign(claims);
```

### Verifying

You can also verify a token, then scope it to a connection path the way `moq auth serve` does:

```typescript
import { Claims, Jwk } from "@moq/auth";

const verifier = await Jwk.intoVerifying(Jwk.parse(keyString));
const claims = await verifier.verify(token); // signature, kid, strict claims, and expiry
const permissions = Claims.authorize(claims, "demo/bbb"); // prefixes relative to the path
```

### Answering a relay

A server implementing the contract validates what the relay sends and answers a grant.
A `Grant` is typed as the relay reads it, and the relay refuses a field it does not
know, so check `request.relay` before sending one newer than that relay:

```typescript
import { type Grant, RequestSchema } from "@moq/auth";

async function authorize(body: Request) {
  const request = RequestSchema.parse(await body.json());
  const grant: Grant = { subscribe: { path: [""], rate: 8_000_000 }, expires: 4102444800, revalidate: 60 };
  return Response.json(grant);
}
```

### Working example

See **[examples/sign-and-verify.ts](https://github.com/moq-dev/moq/blob/main/js/auth/examples/sign-and-verify.ts)** for a complete working example.

## License

MIT OR Apache-2.0
