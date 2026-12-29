/**
 * The authorization contract for Media over QUIC.
 *
 * A relay asks one question per session, "may this connect?", and this package holds
 * every piece of the answer: the {@link Request} it POSTs and the {@link Grant} it
 * gets back, the JWT {@link Claims}, and the {@link SigningKey} and {@link VerifyingKey} used with them.
 * Pass the signed JWT in `tokens`. With no JWT in the URL, the default client sends
 * the first token in SETUP when the negotiated version supports it. If any offered
 * version needs the URL fallback, the client also sets `?jwt=` before dialing.
 *
 * Grants and claims name paths with prefixes from `@moq/net/prefix`, re-exported here:
 * `foo` is `foo` and everything beneath it, and the empty prefix is everything. Signing
 * takes no wildcard. Tokens, key scopes and grants write bare prefixes. For compatibility
 * with 0.22, `publish` and `subscribe` also read `foo/**` as `foo` and `**` as `""`.
 *
 * @module
 */

export { InvalidPrefix, Prefix, Prefixes } from "@moq/net/prefix";
export * from "./algorithm.ts";
export {
	type Access,
	AccessSchema,
	Claims,
	type ClaimsInput,
	ClaimsSchema,
	type Permissions,
	PrefixListSchema,
	Scope,
	ScopeSchema,
	type TokenId,
	TokenIdSchema,
} from "./claims.ts";
export * from "./contract.ts";
export * from "./key.ts";
/** Normalize grant roots. */
export * as Path from "./public-path.ts";
export * from "./set.ts";
