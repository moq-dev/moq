import { follow } from "@moq/browser";
import type * as Moq from "@moq/net";
import { Derived, type Getter, type GetterInit, getter } from "@moq/signals";

/** Read over a connection, borrowed: its origin, and the receive estimate its viewers share. */
export type FromConnection = {
	/** The connection to read over. Assign another through a signal to move to it. */
	connection: GetterInit<Moq.Connection | undefined>;
	/** A connection supplies its own origin. */
	origin?: never;
	/** A connection resolves the broadcast by name. */
	broadcast?: never;
};

/** Read from an origin of your own, which any number of sessions, or none, may feed. */
export type FromOrigin = {
	/** The origin to resolve broadcasts in, borrowed without its lifecycle. */
	origin: GetterInit<Moq.Origin.Reader | undefined>;
	/** An origin stands in for a connection. */
	connection?: never;
	/** An origin resolves the broadcast by name. */
	broadcast?: never;
};

/**
 * Read one broadcast you already hold, borrowed. Its own path names it, and nothing else is
 * reachable from it: a rendition or include that refers to another broadcast is left out.
 */
export type FromBroadcast = {
	/** The broadcast to read. It reads as offline while undefined and once closed. */
	broadcast: GetterInit<Moq.Broadcast.Consumer | undefined>;
	/** The broadcast is already resolved. */
	connection?: never;
	/** The broadcast is already resolved. */
	origin?: never;
};

/** The part of a connection's viewer registry a player claims from. */
export type Viewers = Pick<Moq.Bandwidth.Viewers, "watch">;

/** What a source resolves to. @internal */
export interface Resolved {
	connection: Getter<Moq.Connection | undefined>;
	origin: Getter<Moq.Origin.Reader | undefined>;
	broadcast: Getter<Moq.Broadcast.Consumer | undefined>;
	viewers: Getter<Viewers | undefined>;
	/** Whether the caller holds the broadcast, rather than naming one to resolve. */
	held: boolean;
}

const SOURCES = ["connection", "origin", "broadcast"] as const;

/** Resolve where to read from, refusing props that name more than one source or none. @internal */
export function resolveFrom(
	props: (FromConnection | FromOrigin | FromBroadcast) & { viewers?: GetterInit<Viewers | undefined> },
): Resolved {
	const given = SOURCES.filter((key) => props[key] !== undefined);
	if (given.length > 1) throw new TypeError(`expected one source, got ${given.join(" and ")}`);
	// A source may be undefined for now, but one that was never named is a mistake.
	const source = given[0] ?? SOURCES.find((key) => key in props);
	if (!source) throw new TypeError(`expected a source: one of ${SOURCES.join(", ")}`);

	const connection = getter<Moq.Connection | undefined>(props.connection);
	if (source === "connection" && props.viewers !== undefined)
		throw new TypeError("a connection supplies its own viewers");
	return {
		connection,
		origin:
			source === "connection"
				? follow(new Derived([connection], (connection) => connection?.origin))
				: getter<Moq.Origin.Reader | undefined>(props.origin),
		broadcast: getter<Moq.Broadcast.Consumer | undefined>(props.broadcast),
		viewers:
			source === "connection"
				? follow(new Derived([connection], (connection) => connection?.viewers))
				: getter<Viewers | undefined>(props.viewers),
		held: source === "broadcast",
	};
}
