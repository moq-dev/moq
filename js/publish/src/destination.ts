import { follow } from "@moq/browser";
import type * as Moq from "@moq/net";
import { Derived, type Getter, type GetterInit, getter, type Inputs, type Readonlys } from "@moq/signals";

/** What a publisher reads from where it publishes: the origin, and what its connection measures. */
export type DestinationInput = {
	/**
	 * The origin to publish into. Independent of any connection: whichever sessions serve the
	 * origin announce the broadcast, and it survives their reconnects.
	 */
	origin: Getter<Moq.Origin.Table | undefined>;

	/** The bandwidth allocator the broadcast's encoders draw from, unless given one of their own. */
	bandwidth: Getter<Moq.Bandwidth.Handle | undefined>;

	/**
	 * The connection's PROBE estimates, whose round-trip time the stats track reports. Observed only
	 * while the stats track has a subscriber, since observing it asks the peer for PROBE updates.
	 */
	probe: Getter<Moq.Connection.Probe | undefined>;

	/** Transport counters observed while the stats track has a subscriber. */
	sample: Getter<Moq.Connection.Sample | undefined>;

	/** The wire transport carrying the reporting connection. */
	transport: Getter<Moq.Connection.Transport | undefined>;
};

/**
 * Where to publish: a `connection`, which supplies everything else, or an `origin` of your own with
 * whatever bandwidth and measurements you have for it. Exactly one of the two.
 */
export type Destination =
	| ({
			/** The connection to publish over, borrowed: its origin, bandwidth allocator, and measurements. */
			connection: GetterInit<Moq.Connection | undefined>;
	  } & { [K in keyof DestinationInput]?: never })
	| ({
			/** A connection supplies its own origin. */
			connection?: never;
			/** The origin to publish into. See {@link DestinationInput.origin}. */
			origin: GetterInit<Moq.Origin.Table | undefined>;
	  } & Inputs<Omit<DestinationInput, "origin">>);

/** Resolve a {@link Destination}, refusing one that names both or neither. @internal */
export function destination(props: Destination): Readonlys<DestinationInput> {
	const given = Object.keys(EMPTY).filter((key) => props[key as keyof DestinationInput] !== undefined);
	if (props.connection !== undefined) {
		if (given.length > 0)
			throw new TypeError(`a connection supplies its own ${given.join(", ")}: pass one or the other`);
		const connection = getter<Moq.Connection | undefined>(props.connection);
		return {
			origin: follow(new Derived([connection], (connection) => connection?.origin)),
			bandwidth: follow(new Derived([connection], (connection) => connection?.allocator)),
			probe: follow(new Derived([connection], (connection) => connection?.probe)),
			sample: follow(new Derived([connection], (connection) => connection?.sample)),
			transport: follow(new Derived([connection], (connection) => connection?.transport)),
		};
	}
	if (!("connection" in props) && !("origin" in props)) throw new TypeError("expected a connection or an origin");
	return {
		origin: getter(props.origin),
		bandwidth: getter(props.bandwidth),
		probe: getter(props.probe),
		sample: getter(props.sample),
		transport: getter(props.transport),
	};
}

// Every key a connection supplies, checked against the type.
const EMPTY: { [K in keyof DestinationInput]: undefined } = {
	origin: undefined,
	bandwidth: undefined,
	probe: undefined,
	sample: undefined,
	transport: undefined,
};
