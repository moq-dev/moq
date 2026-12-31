/**
 * The JSON a relay POSTs to an auth server per session event, and the grant or refusal it answers with.
 *
 * Mirrors `moq_auth::Request`, `moq_auth::Grant`, and `moq_auth::Refusal` in the Rust crate: a server written
 * in TypeScript validates a request and builds a grant with these schemas.
 *
 * @module
 */

import { Prefix, parts } from "@moq/net/prefix";
import * as z from "zod/mini";
import * as Path from "./path.ts";
import type { Shape } from "./shape.ts";
import {
	type Access,
	MAX_SEGMENTS,
	PrefixListSchema,
	paths,
	UnixSecondsSchema,
	WireAccessSchema,
	WirePublishSchema,
	withoutEmpty,
	writtenPublish,
} from "./wire.ts";

function pathSchema(validate: (path: string) => void) {
	return z.string().check(
		z.refine(
			(path) => {
				try {
					validate(path);
					return true;
				} catch {
					return false;
				}
			},
			{ message: "invalid path" },
		),
	);
}

const PathSchema = pathSchema(Prefix.parse);

// Roots and mounts are literal paths, so a star is ordinary segment content.
const GrantPathSchema = pathSchema((path) => {
	Path.signable(path);
	if (parts(path).length > MAX_SEGMENTS) throw new Error("too many path segments");
});

// A refusal's root, attribution only: read normalized, and as absent when no path can spell it, so
// a server copying a legacy token's root never costs the reason, as `moq_auth::Refusal` reads it.
const RefusalRootSchema = z.pipe(
	z.string(),
	z.transform((root): string | undefined => {
		const normalized = Path.normalize(root);
		try {
			Path.validate(normalized);
			return normalized;
		} catch {
			return undefined;
		}
	}),
);

/** An application's name for why it refused: 1 to 32 of `a-z`, `0-9`, `_`, and `-`, so it never carries prose or a credential. */
export const RefusalDetailSchema: z.ZodMiniType<string, string> = z
	.string()
	.check(z.regex(/^[a-z0-9_-]{1,32}$/, "invalid refusal detail"));

// Only ASCII is valid, so length counts bytes. Empty is the default tier.
const TierSchema = z
	.string()
	.check(
		z.maxLength(64, "invalid tier: maximum 64 bytes"),
		z.regex(/^([A-Za-z0-9._-]+(\/[A-Za-z0-9._-]+)*)?$/, "invalid tier"),
	);

// Opaque publisher IDs are bounded by their encoded size because they are copied into stats frames.
const PublisherSchema: z.ZodMiniType<string, string> = z.string().check(
	z.minLength(1),
	z.refine((publisher) => new TextEncoder().encode(publisher).length <= 128, {
		message: "publisher must be at most 128 UTF-8 bytes",
	}),
);

/**
 * How a session reached the relay; `http` is a one-shot request on the relay's web listener.
 *
 * `embedded` is a transport the application embedding the relay accepts sessions on itself.
 */
export const TransportSchema: z.ZodMiniType<Transport, string> = z.pipe(
	z.string(),
	z.catch(
		z.enum([
			"quic",
			"websocket",
			"tcp",
			"tls",
			"unix",
			"http",
			"rtmp",
			"srt",
			"webrtc",
			"webtransport",
			"embedded",
			"unknown",
		]),
		"unknown",
	),
);
/** A value parsed by {@link TransportSchema}. */
export type Transport =
	| "quic"
	| "websocket"
	| "tcp"
	| "tls"
	| "unix"
	| "http"
	| "rtmp"
	| "srt"
	| "webrtc"
	| "webtransport"
	| "embedded"
	| "unknown";

/**
 * What an auth server's grant lets a session publish: prefixes, or an object of a `path` list
 * and, each optional, a bitrate cap `rate` and `exclude_hidden`, prefixes beneath which the
 * session publishes no hidden (`.`-led) path even through a covering `path`. Grant-only: a
 * token's claims stay a plain role, since a relay applies no hidden exclusion there.
 *
 * A relay before 0.22 reads only the list and refuses the object, so send a cap or
 * `exclude_hidden` only to a relay whose request names a `relay` that reads it. Parsing writes
 * the list form unless capped or excluding, as the Rust crate does, though it keeps each list's
 * members as given where Rust reduces them to a sorted set.
 *
 * Mirrors `moq_auth::Publish` in the Rust crate.
 */
export const PublishSchema: z.ZodMiniType<Publish> = z.pipe(WirePublishSchema, z.transform(writtenPublish));
/** A value parsed by {@link PublishSchema}. */
export type Publish =
	| string[]
	| {
			/** Prefixes the session may publish, relative to the root, each covering its subtree. */
			path: string[];
			/** The most the session may publish, in bits per second. */
			rate?: number | undefined;
			/** Prefixes, relative to the root, beneath which the session publishes no hidden path, even through a covering `path`. */
			exclude_hidden?: string[] | undefined;
	  };

// Control characters, which nothing in a grant's metadata holds, and lone surrogates, which UTF-8 cannot spell.
const UNPRINTABLE = /[\p{Cc}\p{Surrogate}]/u;

// `z.custom` rather than `z.record`, which drops a `__proto__` key and names the key it refuses.
// The input passes through as given, and a refusal says only the rule.
const MetadataSchema = z.custom<Record<string, string>>((input) => {
	if (typeof input !== "object" || input === null || Array.isArray(input)) return false;
	const entries = Object.entries(input);
	if (entries.length > 64) return false;
	if (!entries.every(([key, value]) => key !== "" && typeof value === "string")) return false;
	// Each on its own: joined, a lone surrogate ending one could pair with the next.
	if (entries.flat().some((text) => UNPRINTABLE.test(text))) return false;
	return new TextEncoder().encode(entries.flat().join("")).length <= 4096;
}, "metadata must be at most 64 text entries and 4096 UTF-8 bytes, with no empty key or control character");

const MountsSchema = z.custom<Record<string, string>>((input) => {
	if (typeof input !== "object" || input === null || Array.isArray(input)) return false;
	const entries = Object.entries(input);
	return (
		entries.length <= 1024 &&
		entries.every(([at, target]) => {
			try {
				GrantPathSchema.parse(at);
				GrantPathSchema.parse(target);
				return true;
			} catch {
				return false;
			}
		})
	);
}, "mounts must contain at most 1024 valid path mappings");

/** How a cluster peer (another relay) links to this one. */
export const LinkSchema: z.ZodMiniType<Link, Link> = z.enum(["peer", "upstream"]);
/** A value parsed by {@link LinkSchema}. */
export type Link = "peer" | "upstream";

/** The single direction a client declared at SETUP. */
export const RoleSchema: z.ZodMiniType<Role, Role> = z.enum(["publisher", "subscriber"]);
/** A value parsed by {@link RoleSchema}. */
export type Role = "publisher" | "subscriber";

/**
 * The verified client certificate a session presented, as facts for the server to
 * decide on. Presenting one admits nothing by itself.
 */
export const PeerSchema: z.ZodMiniType<Peer, Peer> = z.object({
	name: z.string(),
	fingerprint: z.string(),
	chain: z.optional(z.array(z.string())),
	expires: z.optional(UnixSecondsSchema),
	issuer: z.string(),
	serial: z.optional(z.string()),
} satisfies Shape<Peer>);
/** A value parsed by {@link PeerSchema}. */
export type Peer = {
	/** The first SAN DNS name, else the CN, else the fingerprint, so it is never empty.
	 * Those three sources fold into one string a server cannot tell apart; match on
	 * `fingerprint` when identity must be exact. */
	name: string;
	/** SHA-256 of the leaf certificate, hex. */
	fingerprint: string;
	/** SHA-256 of the leaf, then of each certificate the leaf provably descends from,
	 * nearest first, hex, ending at the root the relay's listener verified it against.
	 * Absent from a relay that predates it: read that as the leaf alone. */
	chain?: string[] | undefined;
	/** When the `chain` ends, as unix seconds: the earliest notAfter on it, except its root's,
	 * which the relay trusts whatever its dates. The leaf's own notAfter when the relay's
	 * listener has no roots. The relay admits nothing on the certificate from then on. A relay
	 * that predates this reports the leaf's notAfter. */
	expires?: number | undefined;
	/** The issuer's distinguished name. */
	issuer: string;
	/** Leaf certificate serial in lowercase hex without leading zeros, or "0" for zero. */
	serial?: string | undefined;
};

/** A credential from a moq-transport SETUP's `AUTHORIZATION TOKEN` option, unparsed. */
export const TokenSchema: z.ZodMiniType<Token, Token> = z.object({
	kind: z.int().check(z.nonnegative()),
	value: z
		.string()
		.check(z.regex(/^(?:[A-Za-z0-9_-]{4})*(?:[A-Za-z0-9_-][AQgw]|[A-Za-z0-9_-]{2}[AEIMQUYcgkosw048])?$/)),
} satisfies Shape<Token>);
/** A value parsed by {@link TokenSchema}. */
export type Token = {
	/** The moq-transport Token Type: 0 is negotiated out of band (a JWT to `moq auth serve`), 1 is a Common Access Token. */
	kind: number;
	/** The token bytes, base64url without padding. The final character must leave no stray bits, as Rust decodes it. */
	value: string;
};

/** Byte totals for a session, both directions from the relay's point of view. */
export const BytesSchema: z.ZodMiniType<Bytes, Bytes> = z.object({
	sent: z.int().check(z.nonnegative()),
	received: z.int().check(z.nonnegative()),
} satisfies Shape<Bytes>);
/** A value parsed by {@link BytesSchema}. */
export type Bytes = {
	/** Bytes the relay sent to the peer. */
	sent: number;
	/** Bytes the relay received from the peer. */
	received: number;
};

const BaseRequestSchema = z.object({
	id: z.string(),
	node: z.string(),
	relay: z.optional(z.string()),
	transport: TransportSchema,
	remote: z.optional(z.string()),
	local: z.optional(z.string()),
	server_name: z.optional(z.string()),
	host: z.optional(z.string()),
	alpn: z.optional(z.string()),
	path: z.string(),
	query: z.optional(z.string()),
	token: z.optional(TokenSchema),
	role: z.optional(RoleSchema),
	implementation: z.optional(z.string()),
	tls: z.optional(PeerSchema),
	identity: z.optional(z.string()),
	publishing: z.optional(z.boolean()),
} satisfies Shape<Omit<Request, "event">>);

/**
 * Everything a relay knows about a session, sent to the auth server on every event.
 *
 * Nothing is parsed on the relay's behalf: the server keys policy on the raw `path`,
 * `query`, and `token`, so no query parameter is special. The same shape carries every event;
 * an `end` adds what the session did.
 *
 * A credential attached to a connection has its own lifecycle, named by `auth`: required on its
 * `attach` and carried by its `revalidate` and `end`. An event without `auth` concerns the
 * connection itself, whose `end` ends every attachment.
 *
 * An `event` this schema does not know is refused, unlike an unknown `transport`: the grant
 * answers the question the event asks, and a server that guesses answers a question nobody asked.
 */
export const RequestSchema: z.ZodMiniType<Request> = z.discriminatedUnion("event", [
	z.extend(BaseRequestSchema, {
		event: z.literal("connect"),
	}),
	z.extend(BaseRequestSchema, {
		event: z.literal("attach"),
		auth: z.string(),
	}),
	z.extend(BaseRequestSchema, {
		event: z.literal("revalidate"),
		auth: z.optional(z.string()),
	}),
	z.extend(BaseRequestSchema, {
		event: z.literal("end"),
		auth: z.optional(z.string()),
		reason: z.string(),
		duration: z.number().check(z.nonnegative()),
		bytes: BytesSchema,
		detail: z.optional(RefusalDetailSchema),
	}),
]);
/** A value parsed by {@link RequestSchema}. */
export type Request = {
	/** Random 128-bit hex, unique per session; the key every event for it shares. */
	id: string;
	/** The operator's name for the relay asking. */
	node: string;
	/**
	 * The relay software asking, as `name/version` product tokens (`moq-relay/0.22.0`), so a
	 * server can tell which grant fields it reads before answering. Absent from a relay older
	 * than 0.22, which also ignores a grant field it does not know.
	 */
	relay?: string | undefined;
	/** How the session reached the relay. */
	transport: Transport;
	/** The peer's socket address, absent on a transport without one (a unix socket). */
	remote?: string | undefined;
	/** The relay's socket address the session arrived on, absent likewise. */
	local?: string | undefined;
	/**
	 * The SNI that selected the relay's certificate, absent without TLS or SNI.
	 * The client picks it among the names the relay serves, so a hostname-scoped
	 * server binds the tenant to the credential, not to this alone.
	 */
	server_name?: string | undefined;
	/**
	 * The host the client dialed, without its port: the `Host` header or URL authority on
	 * HTTP, WebSocket, and WebTransport, the SNI on raw QUIC and `tls://`. Client-chosen
	 * even over plaintext, so bind the tenant to the credential, not to this alone.
	 */
	host?: string | undefined;
	/** The negotiated application protocol, including the moq version. */
	alpn?: string | undefined;
	/** The path exactly as dialed. */
	path: string;
	/** The raw query string, without the leading `?`. */
	query?: string | undefined;
	/**
	 * The credential the client presented: the Token of its SETUP, or on an `attach` (and that
	 * credential's `revalidate` and `end`) the one it attached in band, with `query` left as dialed.
	 */
	token?: Token | undefined;
	/** The direction the client declared at SETUP; absent means both. */
	role?: Role | undefined;
	/** What the client advertised in its SETUP, such as `moq-net-js/0.4.2`; peer-controlled, so never authorize on it. */
	implementation?: string | undefined;
	/** The verified client certificate, when one was presented. */
	tls?: Peer | undefined;
	/**
	 * The peer's identity as a transport outside X.509 verified it, such as a public key its
	 * handshake proved. Verified by the transport, never client-chosen: an embedder accepting
	 * sessions on a transport of its own sets it, and none of the relay's own listeners do. Like
	 * `tls`, it admits nothing by itself. Absent from a relay that predates it.
	 */
	identity?: string | undefined;
	/**
	 * Whether the session holds any broadcast announced to the relay, as of this event.
	 *
	 * Absent until the session first publishes, `true` while it does, and `false` once its last
	 * broadcast ends. Each change sends a `revalidate` under a grant that carries `revalidate`, so
	 * a server can cap a tenant's concurrent publishers: refuse or narrow a session that starts
	 * publishing past the cap, and free its place on `false` or its `end`. Also absent for a
	 * cluster link, and from a relay that predates it.
	 */
	publishing?: boolean | undefined;
} & (
	| {
			/** A session was accepted and asks to be admitted. */
			event: "connect";
	  }
	| {
			/** Another credential asks to join the connection. */
			event: "attach";
			/** The attached credential's own identity, random 128-bit hex, which its `revalidate` and `end` carry. */
			auth: string;
	  }
	| {
			/** The grant asked to be re-checked on its cadence. */
			event: "revalidate";
			/** The attached credential re-checked; absent for the connection itself. */
			auth?: string | undefined;
	  }
	| {
			/** The session, or a credential attached to it, closed. */
			event: "end";
			/** The attached credential that ended; absent when the connection did. */
			auth?: string | undefined;
			/** Why it closed: `dropped`, `expired`, `refused`, `forbidden` (a re-check found the credential no longer reaching this path), `invalid`, `narrowed`, `shutdown`, `reconnect`, or the session's own classification. */
			reason: string;
			/** How long it was admitted, in seconds. */
			duration: number;
			/** What it moved. */
			bytes: Bytes;
			/** On a `forbidden` end, the detail of the refusal that ended it. Absent otherwise, and from a relay that predates it. */
			detail?: string | undefined;
	  }
);

/**
 * The fields of a {@link Grant} as the wire spells them, before {@link GrantSchema} checks them.
 * `corpus.test.ts` checks its keys, read through {@link GrantSchema}'s input, against the corpus
 * `fields` list Rust checks too. Not exported: `index.ts` re-exports this module with `*`.
 */
const GrantWireSchema = z.strictObject({
	publish: z.optional(PublishSchema),
	subscribe: z.optional(WireAccessSchema),
	dial: z.optional(PrefixListSchema),
	accept: z.optional(PrefixListSchema),
	push: z.optional(PrefixListSchema),
	listen: z.optional(PrefixListSchema),
	root: z.optional(GrantPathSchema),
	mounts: z.optional(MountsSchema),
	expires: z.optional(UnixSecondsSchema),
	revalidate: z.optional(z.int().check(z.positive())),
	tier: z.optional(TierSchema),
	label: z.optional(PathSchema),
	publisher: z.optional(PublisherSchema),
	metadata: z.optional(MetadataSchema),
	link: z.optional(LinkSchema),
	/**
	 * TEMPORARY(0.23): read from a 0.22 auth server, which writes `true` beside any `link`, and
	 * dropped by parsing. Alone, `true` reads as `link: "peer"`. A grant that names a `link` while
	 * this is `false` is refused. Set `link` instead; this is removed in 0.24.
	 */
	peer: z.optional(z.boolean()),
} satisfies Shape<Grant & { peer?: boolean | undefined }>);

/**
 * What a session may do, as the auth server answered.
 *
 * A 2xx carrying one of these admits; anything else refuses. A grant that names
 * nothing is a refusal too, and one that asks to be revalidated must say when it
 * expires, so an outage always has a bound the server chose.
 *
 * The type is the wire shape, so a parsed grant is the JSON to answer with. A field this
 * schema does not know is refused, as the relay refuses it: a field added later may narrow
 * the grant, and a reader that skipped it would widen the session. Read the request's
 * `relay` before sending a field newer than the relay that asks.
 *
 * All roles write bare prefixes. For compatibility with 0.22, `publish` and `subscribe`
 * also read `foo/**` as `foo` and `**` as `""`. Other wildcards are refused.
 *
 * TEMPORARY(0.23): parsing reads a legacy `peer: true` alone as `link: "peer"`, and never writes
 * `peer`, as the Rust crate does.
 */
export const GrantSchema: z.ZodMiniType<Grant> = z.pipe(
	GrantWireSchema.check(
		z.refine(
			(grant) =>
				[grant.publish, grant.subscribe, grant.dial, grant.accept, grant.push, grant.listen].some(
					(role) => paths(role).length > 0,
				),
			{
				message: "a grant must name something",
			},
		),
		z.refine((grant) => grant.revalidate === undefined || grant.expires !== undefined, {
			message: "a grant that asks to be revalidated must expire",
		}),
		z.refine((grant) => grant.link === undefined || grant.peer !== false, {
			message: "a grant that names a link must not say it is not a peer",
		}),
	),
	z.transform(spelled),
);
/** A value parsed by {@link GrantSchema}. */
export type Grant = {
	/** What the session may publish, relative to the root; see {@link PublishSchema}. */
	publish?: Publish | undefined;
	/** What the session may subscribe to, relative to the root: prefixes, or `{path, rate}` with a bitrate cap. */
	subscribe?: Access | undefined;
	/**
	 * Where the session may dial 1:1 tunnels, as prefixes relative to the root. Never implied by
	 * `publish` or `subscribe`, and written as bare prefixes (`svc`, never `svc/**`).
	 *
	 * A relay holds `dial` and `accept` for a transport that carries tunnels; a MoQ session has none.
	 * A 0.22 relay that predates them, as every release up to 0.22.4 does, refuses a grant that names
	 * one, and a relay before 0.22 ignores them, so send them only when the request's `relay` names a
	 * release that carries them.
	 */
	dial?: string[] | undefined;
	/** Where the session may accept 1:1 tunnels, as prefixes relative to the root. Never implied by `publish` or `subscribe`. */
	accept?: string[] | undefined;
	/**
	 * Where the session may push tracks to a listener, as bare prefixes relative to the root. Never
	 * implied by another verb, nor implies one: a pusher claims no path.
	 *
	 * A relay holds `push` and `listen` for a transport that carries pushes; a MoQ session has none.
	 * A 0.22 relay that predates them, as every release up to 0.22.6 does, refuses any grant that
	 * names one, and a relay before 0.22 ignores them, so send them only when the request's `relay`
	 * names a release that reads them.
	 */
	push?: string[] | undefined;
	/** Where the session may listen for pushed tracks, as bare prefixes relative to the root. Never implied by another verb. */
	listen?: string[] | undefined;
	/** The path the prefixes are relative to, replacing the dialed one. Absent means the dialed path. */
	root?: string | undefined;
	/** Subtrees read from elsewhere: each path, relative to the root, resolves at the absolute path it maps to. Read-only. */
	mounts?: Record<string, string> | undefined;
	/** When the session closes, as whole unix seconds. */
	expires?: number | undefined;
	/** How long until the relay asks again, in whole seconds. Zero would be a tight loop. */
	revalidate?: number | undefined;
	/** Stats tier of up to 64 bytes in `/`-joined segments of ASCII letters, digits, `.`, `_`, and `-`. */
	tier?: string | undefined;
	/** The literal path this session's stats record under, independent of its root. Absent records under the empty label. */
	label?: string | undefined;
	/**
	 * An opaque publisher identity reported on live ingress stats paths, at most 128 UTF-8 bytes.
	 * Relays before 0.23 refuse a grant that names this field, so send it only after upgrading
	 * every relay or when the request's `relay` names a release that reads it.
	 */
	publisher?: string | undefined;
	/**
	 * What the auth server says about the connection, as named text entries of its own choosing:
	 * a user, a device, or an ID to look up.
	 *
	 * A tunnel the session dials carries the entries to whoever accepts it, and a track it pushes
	 * to whoever listens. The relay writes a tunnel's to debug logs; it interprets none and adds
	 * none of its own. An empty set says nothing about the connection, so never read it as
	 * internal or trusted. Never put a credential in one, since whoever reads it could use it:
	 * send the token's ID, or the facts it proved. A server may copy in the request's `id`, to
	 * match a tunnel's logs on every relay to the connection that opened it.
	 *
	 * At most 64 entries and 4,096 bytes of keys and values, counted as UTF-8. Keys are not
	 * empty, and neither keys nor values hold control characters. More refuses the whole grant,
	 * and on a re-check ends the credential, so trim it before answering.
	 *
	 * Every relay up to 0.22.4 lacks it, and a 0.22 one refuses the grant: send it only when the
	 * request's `relay` names a release that carries it.
	 */
	metadata?: Record<string, string> | undefined;
	/**
	 * How the session, another relay, links into the cluster. Never set it for a client, or for a
	 * device that is not a relay; a client certificate alone is not a link. A `peer`'s
	 * announcements entered the cluster elsewhere; an `upstream` is a peer that is never offered a
	 * route learned from another upstream.
	 *
	 * It lifts the session to the relay's limits for peers, shows it hidden routes, and drains it
	 * after the clients at shutdown. With `dial`, its word is also taken on who opened each tunnel
	 * it carries for others, and with `push` on who sent each push.
	 */
	link?: Link | undefined;
};

/**
 * `grant` as the Rust crate writes it: without an empty `dial`, `accept`, `push`, `listen`, or `metadata`, which a
 * relay that predates them refuses, and TEMPORARY(0.23) with a legacy `peer: true` read as its link.
 */
function spelled<
	T extends {
		dial?: string[];
		accept?: string[];
		push?: string[];
		listen?: string[];
		metadata?: Record<string, string>;
		link?: Link;
		peer?: boolean;
	},
>(grant: T): Omit<T, "peer"> {
	const { link, peer, ...rest } = withoutEmpty(grant, ["dial", "accept", "push", "listen", "metadata"]);
	const read = link ?? (peer ? "peer" : undefined);
	return (read === undefined ? rest : { ...rest, link: read }) as Omit<T, "peer">;
}

/** The reason and verified attribution an auth server returns with HTTP 403. */
export const RefusalSchema: z.ZodMiniType<Refusal> = z.object({
	reason: z.pipe(z.string(), z.catch(z.enum(["refused", "forbidden", "expired", "malformed", "limit"]), "refused")),
	root: z.optional(RefusalRootSchema),
	tier: z.optional(TierSchema),
	detail: z.optional(z.catch(z.optional(RefusalDetailSchema), undefined)),
} satisfies Shape<Refusal>);
/** A typed refusal returned by an admission decider. */
export type Refusal = {
	/** `limit` is a credential or address at its limit of live sessions. Unknown reason strings read as `refused`. */
	reason: "refused" | "forbidden" | "expired" | "malformed" | "limit";
	/** A root named by a verified credential, never an unverified request path; read normalized, absent when no path can spell it. */
	root?: string | undefined;
	/** The tier resolved by the decider, as in a grant; absent uses the default tier. */
	tier?: string | undefined;
	/**
	 * The application's name for the refusal. An invalid detail is ignored,
	 * preserving the reason.
	 */
	detail?: string | undefined;
};
