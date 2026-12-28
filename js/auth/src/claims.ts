/**
 * The payload of a token: a root, plus the prefixes granted beneath it under each role, and an
 * optional bitrate cap on `publish` and `subscribe`.
 *
 * @module
 */

import { Prefixes } from "@moq/net/prefix";
import * as z from "zod/mini";
import * as Path from "./path.ts";
import type { Shape } from "./shape.ts";
import {
	type Access,
	AccessSchema,
	boundedList,
	decodeGrants,
	PrefixListSchema,
	paths,
	readPrefixes,
	TokenIdSchema,
	UnixSecondsSchema,
	WireAccessSchema,
	WirePrefixListSchema,
	withoutEmpty,
} from "./wire.ts";

export { type Access, AccessSchema, PrefixListSchema, TokenIdSchema } from "./wire.ts";

/** A value parsed by {@link TokenIdSchema}. */
export type TokenId = string;

/** Parse a list of prefix texts into a reduced set; a wildcard throws `InvalidPrefix`. */
export function prefixes(texts: readonly string[] | undefined): Prefixes {
	return Prefixes.parse(texts ?? []);
}

// A legacy `put`/`get` list, before its slashes are normalized.
const LegacyListSchema = z.array(z.string()).check(boundedList);

/**
 * The fields of a key's scope as the wire spells them, before {@link ScopeSchema} reads them.
 * `corpus.test.ts` checks its keys against the corpus `fields` list Rust checks too.
 *
 * @internal
 */
export const ScopeWireSchema = z.strictObject({
	/** The root that every role is relative to. Defaults to the empty string. */
	root: z._default(z.string(), ""),
	/** Prefixes this key may grant to publishers, relative to `root`. */
	publish: z.optional(WirePrefixListSchema),
	/** Prefixes this key may grant to subscribers, relative to `root`. */
	subscribe: z.optional(WirePrefixListSchema),
	/** Prefixes this key may grant to those who push tracks to a listener, relative to `root`. */
	push: z.optional(PrefixListSchema),
	/** Prefixes this key may grant to those who listen for pushed tracks, relative to `root`. */
	listen: z.optional(PrefixListSchema),
	/** Legacy spelling of `publish`, read as the same prefixes. */
	put: z.optional(LegacyListSchema),
	/** Legacy spelling of `subscribe`, read as the same prefixes. */
	get: z.optional(LegacyListSchema),
});

/**
 * The immutable ceiling on what a key may grant, embedded in its JWK.
 *
 * `root` is optional on the wire to match the Rust `moq-auth` crate, which omits it
 * when the scope sits at the top level. A legacy `put`/`get` scope reads as the same
 * prefixes, and so does a member spelled as a subtree pattern, `foo/**` or `**`, as released
 * signers wrote it. A scope bounds paths, never bitrate, so a capped role is
 * refused, as is a malformed root (see `Path.validate`). The stricter `Path.signable` applies
 * only where a scope is minted, so keys minted before it still load. Any other field is refused.
 *
 * Parsed keys and public keys write bare prefixes. {@link Scope.allows} also reads 0.22
 * scopes. Empty `push` and `listen` lists are dropped for verifiers that predate them.
 */
export const ScopeSchema: z.ZodMiniType<Scope> = z.pipe(
	z.pipe(ScopeWireSchema, z.transform(decodeGrants)).check(
		z.refine(
			(data) => [data.publish, data.subscribe, data.push, data.listen].some((role) => paths(role).length > 0),
			{ message: "At least one of publish, subscribe, push, or listen must contain a prefix" },
		),
		z.superRefine((data, ctx) => {
			try {
				Path.validate(data.root);
			} catch (error) {
				ctx.addIssue({ code: "custom", message: error instanceof Error ? error.message : String(error) });
			}
		}),
	),
	z.transform((scope) => withoutEmpty(scope, ["push", "listen"])),
);

/** A value parsed by {@link ScopeSchema}. */
export type Scope = {
	/** The root that every role is relative to; empty when the key omits it. */
	root: string;
	/** Prefixes this key may grant to publishers, relative to `root`. */
	publish?: string[] | undefined;
	/** Prefixes this key may grant to subscribers, relative to `root`. */
	subscribe?: string[] | undefined;
	/** Prefixes this key may grant to those who push tracks to a listener, relative to `root`. */
	push?: string[] | undefined;
	/** Prefixes this key may grant to those who listen for pushed tracks, relative to `root`. */
	listen?: string[] | undefined;
};

/**
 * {@link Claims} as this library names them, the one definition of their fields. The wire
 * spells the times and ID as the registered `exp`, `iat`, `nbf`, and `jti`, which
 * {@link ClaimsSchema} reads. {@link SigningKey.sign} parses with it, so a misspelled field,
 * such as the wire's `exp` or a legacy `put`, is refused.
 *
 * @internal
 */
export const ClaimsFieldsSchema = z
	.strictObject({
		root: z._default(z.string(), ""),
		publish: z.optional(AccessSchema),
		subscribe: z.optional(AccessSchema),
		push: z.optional(PrefixListSchema),
		listen: z.optional(PrefixListSchema),
		expires: z.optional(UnixSecondsSchema),
		issued: z.optional(UnixSecondsSchema),
		notBefore: z.optional(UnixSecondsSchema),
		id: z.optional(TokenIdSchema),
	} satisfies Shape<Claims>)
	.check(
		// Emptiness, not just presence: `publish: []` grants nothing, and the Rust crate
		// rejects such a token as useless. Checking `!== undefined` here would mint
		// tokens that Rust then refuses to verify.
		z.refine(
			(data) => [data.publish, data.subscribe, data.push, data.listen].some((role) => paths(role).length > 0),
			{ message: "At least one of publish, subscribe, push, or listen must grant a prefix" },
		),
	);

/**
 * The payload of a token, as {@link SigningKey.sign} takes it and {@link VerifyingKey.verify} returns it.
 *
 * A prefix covers itself and everything beneath it: `alice` is `alice` and its subtree, and
 * the empty prefix `""` is everything under the root. A member holding a `*` is refused,
 * at signing and at verification alike. `publish` or `subscribe` may instead be an
 * {@link Access} with a cap, `{"path": [...], "rate": bps}`. A release that predates `push`
 * and `listen` refuses a token naming either. The times and ID are written
 * as the registered `exp`, `iat`, `nbf`, and `jti` claims.
 */
export type Claims = {
	/** The root that every role is relative to; empty when the token omits it. */
	root: string;
	/** What the holder may publish, relative to `root`, optionally with a bitrate cap. */
	publish?: Access | undefined;
	/** What the holder may subscribe to, relative to `root`, optionally with a bitrate cap. */
	subscribe?: Access | undefined;
	/** Where the holder may push tracks to a listener, relative to `root`. Never implied by another role. */
	push?: string[] | undefined;
	/** Where the holder may listen for pushed tracks, relative to `root`. Never implied by another role. */
	listen?: string[] | undefined;
	/** When the token expires (`exp`), as a whole unix timestamp in seconds. */
	expires?: number | undefined;
	/** When the token was issued (`iat`), as a whole unix timestamp in seconds. Informational. */
	issued?: number | undefined;
	/** The time before which the token is refused (`nbf`), as a whole unix timestamp in seconds. */
	notBefore?: number | undefined;
	/** The token's identifier (`jti`), which its issuer may record to revoke it. */
	id?: string | undefined;
};

/** {@link Claims} as {@link SigningKey.sign} takes them: `root` may be omitted, meaning the empty root. */
export type ClaimsInput = Omit<Claims, "root"> & {
	/** The root the roles are relative to; omitted means the empty root. */
	root?: string;
};

// Registered claims that narrow nothing: an issuer's bookkeeping, read and dropped.
// Every other claim is refused, since an unknown one may narrow the grant, and a
// misspelled `root` would otherwise widen it to everything.
const IgnoredFields = {
	/** The issuer, read and ignored. */
	iss: z.optional(z.unknown()),
	/** The subject, read and ignored. */
	sub: z.optional(z.unknown()),
};

// Legacy `put`/`get` took one prefix or a list.
const LegacyPrefixListSchema = z.union([z.string(), LegacyListSchema]);

/**
 * The fields of a token's payload as the wire spells them, before {@link ClaimsSchema} reads them.
 * `corpus.test.ts` checks its keys against the corpus `fields` list Rust checks too.
 *
 * @internal
 */
export const ClaimsWireSchema = z.strictObject({
	/** The root every role is relative to; absent means the empty root. */
	root: z.optional(z.string()),
	/** What the token may publish, relative to `root`. */
	publish: z.optional(WireAccessSchema),
	/** What the token may subscribe to, relative to `root`. */
	subscribe: z.optional(WireAccessSchema),
	/** Where the token may push tracks to a listener, relative to `root`, as bare prefixes. */
	push: z.optional(PrefixListSchema),
	/** Where the token may listen for pushed tracks, relative to `root`, as bare prefixes. */
	listen: z.optional(PrefixListSchema),
	/** When the token expires, in Unix seconds. */
	exp: z.optional(UnixSecondsSchema),
	/** When the token was issued, in Unix seconds. */
	iat: z.optional(UnixSecondsSchema),
	/** When the token becomes valid, in Unix seconds. */
	nbf: z.optional(UnixSecondsSchema),
	/** The token ID. */
	jti: z.optional(TokenIdSchema),
	...IgnoredFields,
	/** Legacy spelling of `publish`: one prefix or a list. */
	put: z.optional(LegacyPrefixListSchema),
	/** Legacy spelling of `subscribe`: one prefix or a list. */
	get: z.optional(LegacyPrefixListSchema),
});

/**
 * A token's JSON payload, parsed into {@link Claims}.
 *
 * `root` is optional on the wire: a token scoped to the top-level path omits it, so
 * it defaults to the empty string to match the Rust `moq-auth` crate. Legacy `moq-token`
 * claims read too, each `put`/`get` prefix as the same prefix; signing always
 * writes bare `publish` and `subscribe` prefixes. The subtree patterns 0.22 writes
 * (`foo/**`, `**`) read as `foo` and `""`. Any other
 * wildcard fails verification. `exp`, `iat`, `nbf`, and `jti` read as `expires`,
 * `issued`, `notBefore`, and `id`. The registered `iss` and `sub` claims are read and
 * dropped; any other field fails verification.
 */
export const ClaimsSchema: z.ZodMiniType<Claims> = z.pipe(
	z.pipe(
		ClaimsWireSchema,
		// Fed to the strict fields, so a claim misnamed here is refused rather than dropped.
		z.transform(
			({ iss: _iss, sub: _sub, exp, iat, nbf, jti, ...grants }, ctx): z.input<typeof ClaimsFieldsSchema> => ({
				...decodeGrants(grants, ctx),
				...(exp !== undefined && { expires: exp }),
				...(iat !== undefined && { issued: iat }),
				...(nbf !== undefined && { notBefore: nbf }),
				...(jti !== undefined && { id: jti }),
			}),
		),
	),
	ClaimsFieldsSchema,
);

/**
 * The access a {@link Claims} grants at a specific path, with every prefix rebased so
 * it is relative to that path.
 *
 * Produced by {@link Claims.authorize}. The empty prefix grants the path itself and
 * everything beneath it.
 */
export interface Permissions {
	/** Prefixes the holder may subscribe to, relative to the authorized path. */
	subscribe: Prefixes;
	/** Prefixes the holder may publish to, relative to the authorized path. */
	publish: Prefixes;
	/** Prefixes the holder may push tracks to, relative to the authorized path. {@link Claims.authorize} always sets it. */
	push?: Prefixes;
	/** Prefixes the holder may listen for pushed tracks at, relative to the authorized path. {@link Claims.authorize} always sets it. */
	listen?: Prefixes;
}

/**
 * The access `claims` grants at `path`, rebased so each returned prefix is relative
 * to `path`.
 *
 * `path` and `claims.root` must overlap, in either direction:
 *
 * - `path` extends the root (root `demo`, path `demo/room`), so the extra `room`
 *   narrows each prefix and drops the ones outside it.
 * - `path` is a parent of the root (root `demo`, empty path), so `demo` is prepended to
 *   each prefix to keep it anchored where the token points.
 *
 * Matching is segment-aware, so a root of `foo` does not cover `foobar`. Slashes at
 * the boundaries are implicit: `/demo/` and `demo` are the same path.
 *
 * Throws when the two don't overlap, and when they do but every prefix falls outside
 * `path`.
 *
 * This is authorization only. Verify the signature first with {@link VerifyingKey.verify} or
 * {@link VerifyingSet.verify}, which is where expiry is enforced.
 */
function authorize(claims: Claims, path: string): Permissions {
	const target = Path.normalize(path);
	const root = Path.normalize(claims.root);

	// Exactly one of these is non-empty: `suffix` is how far the path reaches past
	// the root, `prefix` is how far the root reaches past the path.
	const beyondRoot = Path.stripPrefix(target, root);
	const beyondPath = Path.stripPrefix(root, target);

	let scope: (granted: Prefixes) => Prefixes;
	if (beyondRoot !== undefined) {
		// The path reaches into the grant; keep what each prefix says below it.
		scope = (granted) => granted.rebase(beyondRoot);
	} else if (beyondPath !== undefined) {
		// The grant sits below the path; name it from there.
		scope = (granted) => granted.rooted(beyondPath);
	} else {
		throw new Error(`path "${target}" does not overlap the token root "${root}"`);
	}

	const permissions = {
		subscribe: scope(prefixes(paths(claims.subscribe))),
		publish: scope(prefixes(paths(claims.publish))),
		push: scope(prefixes(claims.push)),
		listen: scope(prefixes(claims.listen)),
	};
	if (Object.values(permissions).every((role) => role.size === 0)) {
		throw new Error(`token grants no access to path "${target}"`);
	}

	return permissions;
}

/**
 * Whether every prefix `claims` grants is covered by `scope`, per role.
 *
 * Both sides are placed beneath their own root before comparing, so the same grant
 * expressed as `root: "demo"` + `publish: ["room"]` or as `publish: ["demo/room"]`
 * is treated identically. Coverage is segment-aware, so a scope of `live` does not
 * cover `lively`, and the roles are checked independently: a publish-only scope never
 * authorizes a subscribe grant.
 *
 * Must stay in lockstep with `Scope::allows` in the Rust `moq-auth` crate, which
 * checks the same keys.
 */
function allows(scope: Scope, claims: Claims): boolean {
	const covers = (granted: string[] | undefined, requested: string[] | undefined) => {
		try {
			// TEMPORARY MIGRATION (see `wire.ts`): a caller may pass a 0.22 scope directly.
			return prefixes(readPrefixes(granted)).rooted(scope.root).covers(prefixes(requested).rooted(claims.root));
		} catch {
			// A root too deep to place the prefixes beneath cannot be granted either way.
			return false;
		}
	};

	return (
		covers(scope.publish, paths(claims.publish)) &&
		covers(scope.subscribe, paths(claims.subscribe)) &&
		covers(scope.push, claims.push) &&
		covers(scope.listen, claims.listen)
	);
}

/**
 * Scope verified claims to a connection path.
 *
 * The counterpart of the Rust `moq-auth` crate's `Claims` methods.
 */
export const Claims = {
	/** The access `claims` grants at `path`, rebased so each returned prefix is relative to `path`. */
	authorize,
};

/**
 * Check claims against a key's scope.
 *
 * The counterpart of the Rust `moq-auth` crate's `Scope` methods.
 */
export const Scope = {
	/** Whether every prefix `claims` grants is covered by `scope`, per role. */
	allows,
};
