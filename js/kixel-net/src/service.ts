import type { Getter } from "@moq/signals";
import type { Claims } from "./claims.ts";
import type { Grant, Right } from "./grant.ts";
import type { BidirectionalStream, OpenOptions } from "./transport.ts";

/** The number of each service a link can carry: the first stream type of its range. */
export const ServiceId = {
	/** Byte streams dialed by path. */
	Stream: 0x10,
	/** Datagram flows dialed by path. */
	Datagram: 0x11,
	/** MoQ tracks, hop by hop. */
	Moq: 0x20,
	/** MoQ tracks pushed to one listener. */
	MoqPush: 0x30,
} as const;

/** One of {@link ServiceId}. */
export type ServiceId = (typeof ServiceId)[keyof typeof ServiceId];

/** The rights each service reads: one to claim a path, and one to hear of claims and open streams for them. @internal */
export const RIGHTS_OF: Record<ServiceId, { claim: Right; request: Right }> = {
	[ServiceId.Stream]: { claim: "accept", request: "dial" },
	[ServiceId.Datagram]: { claim: "accept", request: "dial" },
	[ServiceId.Moq]: { claim: "publish", request: "subscribe" },
	[ServiceId.MoqPush]: { claim: "listen", request: "push" },
};

/** The service that owns a stream type or datagram context, or undefined for one reserved or unknown. @internal */
export function serviceOf(type: bigint): ServiceId | undefined {
	if (type === 0x10n) return ServiceId.Stream;
	if (type === 0x11n) return ServiceId.Datagram;
	if (type >= 0x20n && type <= 0x2fn) return ServiceId.Moq;
	if (type >= 0x30n && type <= 0x3fn) return ServiceId.MoqPush;
	return undefined;
}

/** What the peer opened for a service, read up to and including its type. */
export interface Opened {
	/** The stream type, within the service's range. */
	readonly type: number;
	/** Bytes already read past the type, which come before those of the stream. */
	readonly buffer: Uint8Array;
}

/** What a service does with what the peer sends it. A stream it has no handler for is refused. */
export interface Handler {
	/** The peer opened a unidirectional stream. */
	uni?(opened: Opened & { readonly readable: ReadableStream<Uint8Array> }): void;
	/** The peer opened a bidirectional stream. */
	bi?(opened: Opened & BidirectionalStream): void;
	/** The peer sent a datagram, given without its context. */
	datagram?(context: number, payload: Uint8Array): void;
}

/** What a link gives each {@link Service} it runs. */
export interface Port {
	/** Aborted once the link no longer runs the service, for a `ResetError` or `LinkError`. */
	readonly signal: AbortSignal;
	/** What this end lets the peer do, which the service enforces for each stream it takes. */
	readonly issued: Getter<Grant>;
	/** What the peer lets this end do. */
	readonly granted: Getter<Grant>;
	/** Open a bidirectional stream. The service writes its type first. */
	openBi(options?: OpenOptions): Promise<BidirectionalStream>;
	/** Open a unidirectional stream. The service writes its type first. */
	openUni(options?: OpenOptions): Promise<WritableStream<Uint8Array>>;
	/** Send a datagram behind its context, which may be dropped. */
	sendDatagram(context: number, payload: Uint8Array): void;
	/** The service failed: a `LinkError` closes the link with its code, and anything else as an internal error. */
	fail(err: unknown): void;
}

/**
 * What a link can carry, such as `Stream.Switch`. It outlives the links it is attached to, one at a
 * time, so what it claims carries over to the next.
 */
export interface Service {
	/** Which service it is. */
	readonly id: ServiceId;
	/** What it claims, and what the peer claims for it. */
	readonly claims: Claims;
	/** Run over a link, until {@link Port.signal} aborts. */
	attach(port: Port): Handler;
}
