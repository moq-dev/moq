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
import {
	MAX_SEGMENTS,
	PrefixListSchema,
	paths,
	UnixSecondsSchema,
	WireAccessSchema,
	WirePublishSchema,
	withoutEmpty,
	writtenAccess,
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
export const RefusalDetailSchema = z.string().check(z.regex(/^[a-z0-9_-]{1,32}$/, "invalid refusal detail"));

// Only ASCII is valid, so length counts bytes. Empty is the default tier.
const TierSchema = z
	.string()
	.check(
		z.maxLength(64, "invalid tier: maximum 64 bytes"),
		z.regex(/^([A-Za-z0-9._-]+(\/[A-Za-z0-9._-]+)*)?$/, "invalid tier"),
	);

/**
 * How a session reached the relay; `http` is a one-shot request on the relay's web listener.
 *
 * Rust's `moq_auth::Transport` also has `embedded`, a transport the application embedding the
 * relay accepts sessions on itself. This union lacks it until the next API-breaking release, so
 * such a session parses as `unknown` here; its `identity`, when set, still tells it apart.
 */
export const TransportSchema = z.pipe(
	z.string(),
	z.catch(
		z.enum(["quic", "websocket", "tcp", "tls", "unix", "http", "rtmp", "srt", "webrtc", "webtransport", "unknown"]),
		"unknown",
	),
);
/** A value parsed by {@link TransportSchema}. */
export type Transport = z.infer<typeof TransportSchema>;

// TEMPORARY MIGRATION: a grant's role, read through the alias and spelled as a release before 0.22 reads it.
const WrittenAccessSchema = z.pipe(WireAccessSchema, z.transform(writtenAccess));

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
export const PublishSchema = z.pipe(WirePublishSchema, z.transform(writtenPublish));
/** A value parsed by {@link PublishSchema}. */
export type Publish = z.infer<typeof PublishSchema>;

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

/** How a cluster peer (another relay) links to this one. */
export const LinkSchema = z.enum(["peer", "upstream"]);
/** A value parsed by {@link LinkSchema}. */
export type Link = z.infer<typeof LinkSchema>;

/** The single direction a client declared at SETUP. */
export const RoleSchema = z.enum(["publisher", "subscriber"]);
/** A value parsed by {@link RoleSchema}. */
export type Role = z.infer<typeof RoleSchema>;

/**
 * The verified client certificate a session presented, as facts for the server to
 * decide on. Presenting one admits nothing by itself.
 */
export const PeerSchema = z.object({
	/** The first SAN DNS name, else the CN, else the fingerprint, so it is never empty.
	 * Those three sources fold into one string a server cannot tell apart; match on
	 * `fingerprint` when identity must be exact. */
	name: z.string(),
	/** SHA-256 of the leaf certificate, hex. */
	fingerprint: z.string(),
	/** SHA-256 of the leaf, then of each certificate the leaf provably descends from,
	 * nearest first, hex, ending at the root the relay's listener verified it against.
	 * Absent from a relay that predates it: read that as the leaf alone. */
	chain: z.optional(z.array(z.string())),
	/** When the `chain` ends, as unix seconds: the earliest notAfter on it, except its root's,
	 * which the relay trusts whatever its dates. The leaf's own notAfter when the relay's
	 * listener has no roots. The relay admits nothing on the certificate from then on. A relay
	 * that predates this reports the leaf's notAfter. */
	expires: z.optional(UnixSecondsSchema),
	/** The issuer's distinguished name. */
	issuer: z.string(),
	/** Leaf certificate serial in lowercase hex without leading zeros, or "0" for zero. */
	serial: z.optional(z.string()),
});
/** A value parsed by {@link PeerSchema}. */
export type Peer = z.infer<typeof PeerSchema>;

/** A credential from a moq-transport SETUP's `AUTHORIZATION TOKEN` option, unparsed. */
export const TokenSchema = z.object({
	/** The moq-transport Token Type: 0 is negotiated out of band (a JWT to `moq auth serve`), 1 is a Common Access Token. */
	kind: z.int().check(z.nonnegative()),
	/** The token bytes, base64url without padding. The final character must leave no stray bits, as Rust decodes it. */
	value: z
		.string()
		.check(z.regex(/^(?:[A-Za-z0-9_-]{4})*(?:[A-Za-z0-9_-][AQgw]|[A-Za-z0-9_-]{2}[AEIMQUYcgkosw048])?$/)),
});
/** A value parsed by {@link TokenSchema}. */
export type Token = z.infer<typeof TokenSchema>;

/** Byte totals for a session, both directions from the relay's point of view. */
export const BytesSchema = z.object({
	/** Bytes the relay sent to the peer. */
	sent: z.int().check(z.nonnegative()),
	/** Bytes the relay received from the peer. */
	received: z.int().check(z.nonnegative()),
});
/** A value parsed by {@link BytesSchema}. */
export type Bytes = z.infer<typeof BytesSchema>;

const BaseRequestSchema = z.object({
	/** Random 128-bit hex, unique per session; the key every event for it shares. */
	id: z.string(),
	/** The operator's name for the relay asking. */
	node: z.string(),
	/**
	 * The relay software asking, as `name/version` product tokens (`moq-relay/0.22.0`), so a
	 * server can tell which grant fields it reads before answering. Absent from a relay older
	 * than 0.22, which also ignores a grant field it does not know.
	 */
	relay: z.optional(z.string()),
	/** How the session reached the relay. */
	transport: TransportSchema,
	/** The peer's socket address, absent on a transport without one (a unix socket). */
	remote: z.optional(z.string()),
	/** The relay's socket address the session arrived on, absent likewise. */
	local: z.optional(z.string()),
	/**
	 * The SNI that selected the relay's certificate, absent without TLS or SNI.
	 * The client picks it among the names the relay serves, so a hostname-scoped
	 * server binds the tenant to the credential, not to this alone.
	 */
	server_name: z.optional(z.string()),
	/**
	 * The host the client dialed, without its port: the `Host` header or URL authority on
	 * HTTP, WebSocket, and WebTransport, the SNI on raw QUIC and `tls://`. Client-chosen
	 * even over plaintext, so bind the tenant to the credential, not to this alone.
	 */
	host: z.optional(z.string()),
	/** The negotiated application protocol, including the moq version. */
	alpn: z.optional(z.string()),
	/** The path exactly as dialed. */
	path: z.string(),
	/** The raw query string, without the leading `?`. */
	query: z.optional(z.string()),
	/**
	 * The credential the client presented: the Token of its SETUP, or on an `attach` (and that
	 * credential's `revalidate` and `end`) the one it attached in band, with `query` left as dialed.
	 */
	token: z.optional(TokenSchema),
	/** The direction the client declared at SETUP; absent means both. */
	role: z.optional(RoleSchema),
	/** What the client advertised in its SETUP, such as `moq-net-js/0.4.2`; peer-controlled, so never authorize on it. */
	implementation: z.optional(z.string()),
	/** The verified client certificate, when one was presented. */
	tls: z.optional(PeerSchema),
	/**
	 * The peer's identity as a transport outside X.509 verified it, such as a public key its
	 * handshake proved. Verified by the transport, never client-chosen: an embedder accepting
	 * sessions on a transport of its own sets it, and none of the relay's own listeners do. Like
	 * `tls`, it admits nothing by itself. Absent from a relay that predates it.
	 */
	identity: z.optional(z.string()),
	/**
	 * Whether the session holds any broadcast announced to the relay, as of this event.
	 *
	 * Absent until the session first publishes, `true` while it does, and `false` once its last
	 * broadcast ends. Each change sends a `revalidate` under a grant that carries `revalidate`, so
	 * a server can cap a tenant's concurrent publishers: refuse or narrow a session that starts
	 * publishing past the cap, and free its place on `false` or its `end`. Also absent for a
	 * cluster link, and from a relay that predates it.
	 */
	publishing: z.optional(z.boolean()),
});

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
export const RequestSchema = z.discriminatedUnion("event", [
	z.extend(BaseRequestSchema, {
		/** A session was accepted and asks to be admitted. */
		event: z.literal("connect"),
	}),
	z.extend(BaseRequestSchema, {
		/** Another credential asks to join the connection. */
		event: z.literal("attach"),
		/** The attached credential's own identity, random 128-bit hex, which its `revalidate` and `end` carry. */
		auth: z.string(),
	}),
	z.extend(BaseRequestSchema, {
		/** The grant asked to be re-checked on its cadence. */
		event: z.literal("revalidate"),
		/** The attached credential re-checked; absent for the connection itself. */
		auth: z.optional(z.string()),
	}),
	z.extend(BaseRequestSchema, {
		/** The session, or a credential attached to it, closed. */
		event: z.literal("end"),
		/** The attached credential that ended; absent when the connection did. */
		auth: z.optional(z.string()),
		/** Why it closed: `dropped`, `expired`, `refused`, `forbidden` (a re-check found the credential no longer reaching this path), `invalid`, `narrowed`, `shutdown`, `reconnect`, or the session's own classification. */
		reason: z.string(),
		/** How long it was admitted, in seconds. */
		duration: z.number().check(z.nonnegative()),
		/** What it moved. */
		bytes: BytesSchema,
		/** On a `forbidden` end, the detail of the refusal that ended it. Absent otherwise, and from a relay that predates it. */
		detail: z.optional(RefusalDetailSchema),
	}),
]);
/** A value parsed by {@link RequestSchema}. */
export type Request = z.infer<typeof RequestSchema>;

/**
 * The fields of a {@link Grant} as the wire spells them, before {@link GrantSchema} checks them.
 * `corpus.test.ts` checks its keys, read through {@link GrantSchema}'s input, against the corpus
 * `fields` list Rust checks too. Not exported: `index.ts` re-exports this module with `*`.
 */
const GrantWireSchema = z.strictObject({
	/** What the session may publish, relative to the root; see {@link PublishSchema}. */
	publish: z.optional(PublishSchema),
	/** What the session may subscribe to, relative to the root: prefixes, or `{path, rate}` with a bitrate cap. */
	subscribe: z.optional(WrittenAccessSchema),
	/**
	 * Where the session may dial 1:1 tunnels, as prefixes relative to the root. Never implied by
	 * `publish` or `subscribe`, and written as bare prefixes (`svc`, never `svc/**`).
	 *
	 * A relay holds `dial` and `accept` for a transport that carries tunnels; a MoQ session has none.
	 * A 0.22 relay that predates them, as every release up to 0.22.4 does, refuses a grant that names
	 * one, and a relay before 0.22 ignores them, so send them only when the request's `relay` names a
	 * release that carries them.
	 */
	dial: z.optional(PrefixListSchema),
	/** Where the session may accept 1:1 tunnels, as prefixes relative to the root. Never implied by `publish` or `subscribe`. */
	accept: z.optional(PrefixListSchema),
	/**
	 * Where the session may push tracks to a listener, as bare prefixes relative to the root. Never
	 * implied by another verb, nor implies one: a pusher claims no path.
	 *
	 * A relay holds `push` and `listen` for a transport that carries pushes; a MoQ session has none.
	 * A 0.22 relay that predates them, as every release up to 0.22.6 does, refuses any grant that
	 * names one, and a relay before 0.22 ignores them, so send them only when the request's `relay`
	 * names a release that reads them.
	 */
	push: z.optional(PrefixListSchema),
	/** Where the session may listen for pushed tracks, as bare prefixes relative to the root. Never implied by another verb. */
	listen: z.optional(PrefixListSchema),
	/** The path the prefixes are relative to, replacing the dialed one. Absent means the dialed path. */
	root: z.optional(GrantPathSchema),
	/** Subtrees read from elsewhere: each path, relative to the root, resolves at the absolute path it maps to. Read-only. */
	mounts: z.optional(z.record(GrantPathSchema, GrantPathSchema)),
	/** When the session closes, as whole unix seconds. */
	expires: z.optional(UnixSecondsSchema),
	/** How long until the relay asks again, in whole seconds. Zero would be a tight loop. */
	revalidate: z.optional(z.int().check(z.positive())),
	/** Stats tier of up to 64 bytes in `/`-joined segments of ASCII letters, digits, `.`, `_`, and `-`. */
	tier: z.optional(TierSchema),
	/** The literal path this session's stats record under, independent of its root. Absent records under the empty label. */
	label: z.optional(PathSchema),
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
	metadata: z.optional(MetadataSchema),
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
	link: z.optional(LinkSchema),
	/**
	 * TEMPORARY(0.22): set it to `true` beside any `link`, since a relay before 0.22 reads it in
	 * place of `link`, as a plain peer even for an `upstream`: refuse such a relay (a request with
	 * no `relay`) when that matters. Alone, `true` reads as `link: "peer"`. A grant that names a
	 * `link` while this is `false` is refused, and parsing writes `true` beside any `link`. Removed at the next version migration.
	 */
	peer: z.optional(z.boolean()),
});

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
 * TEMPORARY MIGRATION: parsing spells each `publish` and `subscribe` prefix as the subtree
 * pattern a relay before 0.22 reads (`foo/**`, `**`), and reads one spelled that way back as its
 * prefix, while `dial`, `accept`, `push`, and `listen` stay bare and refuse it, so answer with
 * the parsed grant: such a relay reads a bare `foo` as the one path `foo`. Any other wildcard
 * is refused. Removed with `readPrefix` in `wire.ts` over the next two version migrations.
 *
 * TEMPORARY(0.22): parsing reads a legacy `peer: true` as `link: "peer"`, and writes `peer: true`
 * beside any `link` for a relay before 0.22, as the Rust crate does; `peer: false` alone is dropped.
 */
export const GrantSchema = z.pipe(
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
export type Grant = z.infer<typeof GrantSchema>;

/**
 * `grant` as the Rust crate writes it: without an empty `dial`, `accept`, `push`, `listen`, or `metadata`, which a
 * relay that predates them refuses, and TEMPORARY(0.22) with a legacy `peer: true` read as its link, and
 * `peer: true` beside any link.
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
>(grant: T): T {
	const { link, peer, ...rest } = withoutEmpty(grant, ["dial", "accept", "push", "listen", "metadata"]);
	const read = link ?? (peer ? "peer" : undefined);
	return (read === undefined ? rest : { ...rest, link: read, peer: true }) as T;
}

/** The reason and verified attribution an auth server returns with HTTP 403. */
export const RefusalSchema = z.object({
	/**
	 * Unknown reason strings read as `refused`.
	 *
	 * Rust's `moq_auth::refusal::Reason` also has `limit`, for a credential or address at its limit
	 * of live sessions. This union lacks it until the next API-breaking release, so it reads as
	 * `refused` here.
	 */
	reason: z.pipe(z.string(), z.catch(z.enum(["refused", "forbidden", "expired", "malformed"]), "refused")),
	/** A root named by a verified credential, never an unverified request path; read normalized, absent when no path can spell it. */
	root: z.optional(RefusalRootSchema),
	/** The tier resolved by the decider, as in a grant; absent uses the default tier. */
	tier: z.optional(TierSchema),
	/**
	 * The application's name for the refusal. An invalid detail is ignored,
	 * preserving the reason.
	 */
	detail: z.optional(z.catch(z.optional(RefusalDetailSchema), undefined)),
});
/** A typed refusal returned by an admission decider. */
export type Refusal = z.infer<typeof RefusalSchema>;
