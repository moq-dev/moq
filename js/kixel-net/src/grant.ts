import type { Wall } from "@moq/clock";
import { checkPrefix, minimal } from "./path.ts";

/**
 * What one end of a link lets the other do: a set of path prefixes for each right, where a prefix
 * covers itself and every path beneath it, and the empty one covers every path.
 */
export interface Grant {
	/** Where its holder may claim broadcasts. */
	readonly publish: readonly string[];
	/** Where its holder may discover and subscribe to broadcasts. */
	readonly subscribe: readonly string[];
	/** Where its holder may dial tunnels and datagram flows. */
	readonly dial: readonly string[];
	/** Where its holder may accept tunnels and datagram flows. */
	readonly accept: readonly string[];
	/** Where its holder may push tracks. */
	readonly push: readonly string[];
	/** Where its holder may listen for pushed tracks. */
	readonly listen: readonly string[];
}

/** One right of a {@link Grant}. */
export type Right = keyof Grant;

/** Why a credential earns nothing, or no longer does. */
export interface Refusal {
	/** Why, a `CloseCode` or a code of the application's. */
	readonly code: number;
	/** What the refusing end said of it. */
	readonly reason: string;
}

/** What a credential earns: a grant until another verdict replaces it, or a refusal. */
export type Verdict =
	| {
			/** What it earns. */
			readonly grant: Grant;
			/** When the grant lapses, or undefined for never. */
			readonly expires?: Wall;
			readonly refusal?: undefined;
	  }
	| {
			readonly grant?: undefined;
			readonly expires?: undefined;
			/** Why it earns nothing. */
			readonly refusal: Refusal;
	  };

/** The order the wire lists them in. @internal */
export const RIGHTS = ["publish", "subscribe", "dial", "accept", "push", "listen"] as const satisfies readonly Right[];

/** A grant of `of` for each right. @internal */
export function each(of: (right: Right) => readonly string[]): Grant {
	return {
		publish: of("publish"),
		subscribe: of("subscribe"),
		dial: of("dial"),
		accept: of("accept"),
		push: of("push"),
		listen: of("listen"),
	};
}

/** `grant` with each prefix checked, and none for a right it leaves out. @internal */
export function complete(grant: Partial<Grant>): Grant {
	return each((right) => minimal((grant[right] ?? []).map(checkPrefix)));
}

/** Everything any of `grants` allows. @internal */
export function union(grants: readonly Grant[]): Grant {
	return each((right) => minimal(grants.flatMap((grant) => grant[right])));
}

/** Every right, everywhere. @internal */
export const EVERYTHING: Grant = each(() => [""]);
