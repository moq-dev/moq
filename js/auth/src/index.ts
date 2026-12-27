/**
 * The authorization contract for Media over QUIC.
 *
 * A relay asks one question per session, "may this connect?", and this package holds
 * every piece of the answer: the {@link Request} it POSTs and the {@link Grant} it
 * gets back, the JWT {@link Claims}, and the {@link Key} that signs and verifies them.
 * Pass the signed JWT in `tokens`. With no JWT in the URL, the default client sends
 * the first token in SETUP when the negotiated version supports it. If any offered
 * version needs the URL fallback, the client also sets `?jwt=` before dialing.
 *
 * Grants and claims name paths with prefixes from `@moq/net/prefix`, re-exported here:
 * `foo` is `foo` and everything beneath it, and the empty prefix is everything. Signing
 * takes no wildcard: `foo/**` and `**` are refused, written `foo` and `""` instead. Until the
 * next two version migrations, a token, key scope, or parsed grant spells each prefix as the
 * subtree pattern releases before 0.22 read, `foo/**` or `**`, and reads that spelling back.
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
export * from "./renew.ts";
export * from "./set.ts";
