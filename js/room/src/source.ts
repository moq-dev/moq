import type * as Moq from "@moq/net";
import { type Effect, type GetterInit, getter } from "@moq/signals";
import type * as Watch from "@moq/watch";

/**
 * Where remote participants are read from: a `connection`, borrowed, which also supplies the receive
 * estimate their players share, or an `origin` of your own. Exactly one of the two. Its root already
 * carries the room prefix.
 */
export type Source =
	| (Watch.FromConnection & {
			/** A connection supplies its own viewers. */
			viewers?: never;
	  })
	| (Watch.FromOrigin & {
			/** The viewers of the connection feeding the origin, which each member's player claims from. */
			viewers?: GetterInit<Watch.Viewers | undefined>;
	  });

/** The {@link Source} alone out of a component's props, refusing one that names both or neither. @internal */
export function pick(props: Source): Source {
	const { connection, origin, viewers } = props;
	if (connection !== undefined) {
		if (origin !== undefined) throw new TypeError("a connection supplies its own origin: pass one or the other");
		if (viewers !== undefined) throw new TypeError("a connection supplies its own viewers");
		return { connection };
	}
	if ("connection" in props && !("origin" in props)) return { connection };
	if (!("origin" in props)) throw new TypeError("expected a connection or an origin");
	return { origin, viewers };
}

/** Read the origin of a {@link Source}, following whichever connection supplies it. @internal */
export function reader(source: Source): (effect: Effect) => Moq.Origin.Reader | undefined {
	if (source.connection === undefined) {
		const origin = getter<Moq.Origin.Reader | undefined>(source.origin);
		return (effect) => effect.get(origin);
	}
	const connection = getter<Moq.Connection | undefined>(source.connection);
	return (effect) => {
		const current = effect.get(connection);
		return current && effect.get(current.origin);
	};
}
