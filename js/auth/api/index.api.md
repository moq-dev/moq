# `@moq/auth`

```ts
import { Prefixes } from "@moq/net/prefix";
import { ZodMiniType } from "zod/mini";

export type Access = string[] | {
	path: string[];
	rate: number;
};

export const AccessSchema: ZodMiniType<Access, Access>;

export type Algorithm = "ES256" | "ES384" | "EdDSA" | "HS256" | "HS384" | "HS512" | "PS256" | "PS384" | "PS512" | "RS256" | "RS384" | "RS512";

export const AlgorithmSchema: ZodMiniType<Algorithm, Algorithm>;

export type Bytes = {
	received: number;
	sent: number;
};

export const BytesSchema: ZodMiniType<Bytes, Bytes>;

export const Claims: {
	authorize: (claims: Claims, path: string) => Permissions;
};

export type Claims = {
	expires?: number | undefined;
	id?: string | undefined;
	issued?: number | undefined;
	listen?: string[] | undefined;
	notBefore?: number | undefined;
	publish?: Access | undefined;
	push?: string[] | undefined;
	root: string;
	subscribe?: Access | undefined;
};

export type ClaimsInput = Omit<Claims, "root"> & {
	root?: string;
};

export const ClaimsSchema: ZodMiniType<Claims>;

export type Grant = {
	accept?: string[] | undefined;
	dial?: string[] | undefined;
	expires?: number | undefined;
	label?: string | undefined;
	link?: Link | undefined;
	listen?: string[] | undefined;
	metadata?: Record<string, string> | undefined;
	mounts?: Record<string, string> | undefined;
	publish?: Publish | undefined;
	publisher?: string | undefined;
	push?: string[] | undefined;
	revalidate?: number | undefined;
	root?: string | undefined;
	subscribe?: Access | undefined;
	tier?: string | undefined;
};

export const GrantSchema: ZodMiniType<Grant>;

export { InvalidPrefix } from "@moq/net/prefix";

export const Jwk: {
	intoSigning: (jwk: Jwk) => Promise<SigningKey>;
	intoVerifying: (jwk: Jwk) => Promise<VerifyingKey>;
	parse: (jwk: string) => Jwk;
	public: (key: Jwk) => Jwk;
};

export type Jwk = {
	alg: Algorithm;
	key_ops: Operation[];
	kid?: string | undefined;
	scope?: Scope | undefined;
} & ({
	crv: "P-256" | "P-384";
	d?: string | undefined;
	kty: "EC";
	x: string;
	y: string;
} | {
	crv: "Ed25519";
	d?: string | undefined;
	kty: "OKP";
	x: string;
} | {
	d?: string | undefined;
	dp?: string | undefined;
	dq?: string | undefined;
	e: string;
	kty: "RSA";
	n: string;
	oth?: undefined;
	p?: string | undefined;
	q?: string | undefined;
	qi?: string | undefined;
} | {
	k: string;
	kty: "oct";
});

export const JwkSchema: ZodMiniType<Jwk>;

export type KeyId = string;

export const KeyIdSchema: ZodMiniType<KeyId, KeyId>;

export type Link = "peer" | "upstream";

export const LinkSchema: ZodMiniType<Link, Link>;

export type Operation = "sign" | "verify";

export const OperationSchema: ZodMiniType<Operation, Operation>;

export type Peer = {
	chain?: string[] | undefined;
	expires?: number | undefined;
	fingerprint: string;
	issuer: string;
	name: string;
	serial?: string | undefined;
};

export const PeerSchema: ZodMiniType<Peer, Peer>;

export interface Permissions {
	listen?: Prefixes;
	publish: Prefixes;
	push?: Prefixes;
	subscribe: Prefixes;
}

export { Prefix } from "@moq/net/prefix";

export const PrefixListSchema: ZodMiniType<string[], string[]>;

export { Prefixes } from "@moq/net/prefix";

export type Publish = string[] | {
	exclude_hidden?: string[] | undefined;
	path: string[];
	rate?: number | undefined;
};

export const PublishSchema: ZodMiniType<Publish>;

export type Refusal = {
	detail?: string | undefined;
	reason: "expired" | "forbidden" | "limit" | "malformed" | "refused";
	root?: string | undefined;
	tier?: string | undefined;
};

export const RefusalDetailSchema: ZodMiniType<string, string>;

export const RefusalSchema: ZodMiniType<Refusal>;

export type Request = {
	alpn?: string | undefined;
	host?: string | undefined;
	id: string;
	identity?: string | undefined;
	implementation?: string | undefined;
	local?: string | undefined;
	node: string;
	path: string;
	publishing?: boolean | undefined;
	query?: string | undefined;
	relay?: string | undefined;
	remote?: string | undefined;
	role?: Role | undefined;
	server_name?: string | undefined;
	tls?: Peer | undefined;
	token?: Token | undefined;
	transport: Transport;
} & ({
	auth: string;
	event: "attach";
} | {
	event: "connect";
} | {
	auth?: string | undefined;
	bytes: Bytes;
	detail?: string | undefined;
	duration: number;
	event: "end";
	reason: string;
} | {
	auth?: string | undefined;
	event: "revalidate";
});

export const RequestSchema: ZodMiniType<Request>;

export type Role = "publisher" | "subscriber";

export const RoleSchema: ZodMiniType<Role, Role>;

export const Scope: {
	allows: (scope: Scope, claims: Claims) => boolean;
};

export type Scope = {
	listen?: string[] | undefined;
	publish?: string[] | undefined;
	push?: string[] | undefined;
	root: string;
	subscribe?: string[] | undefined;
};

export const ScopeSchema: ZodMiniType<Scope>;

export class SigningKey {
	static fromJwk(jwk: Jwk): Promise<SigningKey>;
	static generate(algorithm: Algorithm, kid?: string): Promise<SigningKey>;
	get kid(): KeyId | undefined;
	get scope(): Jwk["scope"];
	sign(claims: ClaimsInput): Promise<string>;
	toBase64(): string;
	toJwk(): Jwk;
	verifying(): Promise<VerifyingKey>;
	withScope(scope: Jwk["scope"]): SigningKey;
}

export type Token = {
	kind: number;
	value: string;
};

export type TokenId = string;

export const TokenIdSchema: ZodMiniType<string, string>;

export const TokenSchema: ZodMiniType<Token, Token>;

export type Transport = "embedded" | "http" | "quic" | "rtmp" | "srt" | "tcp" | "tls" | "unix" | "unknown" | "webrtc" | "websocket" | "webtransport";

export const TransportSchema: ZodMiniType<Transport, string>;

export class VerifyingKey {
	static fromJwk(jwk: Jwk): Promise<VerifyingKey>;
	get kid(): KeyId | undefined;
	get scope(): Jwk["scope"];
	toJwk(): Jwk;
	verify(token: string): Promise<Claims>;
}

export class VerifyingSet {
	constructor(keys: readonly VerifyingKey[]);
	find(kid: string): VerifyingKey | undefined;
	readonly keys: readonly VerifyingKey[];
	static new(keys: readonly VerifyingKey[]): VerifyingSet;
	static parse(jwks: string): Promise<VerifyingSet>;
	public(): {
		keys: Jwk[];
	};
	verify(token: string): Promise<Claims>;
}
```
