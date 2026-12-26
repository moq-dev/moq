import type * as Path from "../path.ts";
import { type Reader, Writer } from "../stream.ts";
import type { Order } from "../track.ts";
import * as Filter from "./filter.ts";
import * as Message from "./message.ts";
import * as Namespace from "./namespace.ts";
import { Parameters } from "./parameters.ts";
import { DEFAULT_WIRE } from "./priority.ts";
import * as Properties from "./properties.ts";
import { RequestOk } from "./request.ts";
import { GroupOrder } from "./subscribe.ts";
import { tokenIntoRequest } from "./token.ts";
import { type IetfVersion, isDraft23 } from "./version.ts";

/**
 * The header that begins a fetch stream (draft-22 section 11.4), naming the request it
 * answers. Written by the publisher when serving a FETCH or a subscription's fill.
 */
export class FetchHeader {
	/** The uni stream type, not a control message id. */
	static type = 0x5;

	/** The SUBSCRIBE (or FETCH) request this stream carries objects for. */
	requestId: bigint;

	constructor({ requestId }: { requestId: bigint }) {
		this.requestId = requestId;
	}

	/** Write the stream type and the header in one write, like a subgroup header. */
	async encode(w: Writer, version: IetfVersion): Promise<void> {
		await w.write(
			await Writer.collect(version, async (h) => {
				await h.u53(FetchHeader.type);
				await h.u62(this.requestId);
			}),
		);
	}

	/** Read the header, with the stream type already consumed. */
	static async decode(r: Reader, _version: IetfVersion): Promise<FetchHeader> {
		return new FetchHeader({ requestId: await r.u62() });
	}
}

/** A `{Group, Object}` Location. */
export interface Location {
	/** The group's sequence number. */
	group: bigint;
	/** The object's id within that group. */
	object: bigint;
}

/**
 * What a FETCH asks for.
 *
 * Through draft-18 a Fetch Type tag picks one of the first three. Draft-22 dropped the tag
 * and the joining forms, leaving `filtered`.
 */
export type FetchType =
	/**
	 * A range of a track, through draft-18. `end` is one past the last object, or Object 0
	 * for the whole End Group.
	 */
	| { kind: "standalone"; trackNamespace: Path.Valid; trackName: string; start: Location; end: Location }
	/** The groups `offset` back from a subscription's Largest Object group, through draft-18. */
	| { kind: "relativeJoining"; subscription: bigint; offset: bigint }
	/** The groups from `group` up to a subscription's Largest Object group, through draft-18. */
	| { kind: "absoluteJoining"; subscription: bigint; group: bigint }
	/** A track with the range as a LOCATION_FILTER, from draft-22 on. */
	| { kind: "filtered"; trackNamespace: Path.Valid; trackName: string; filter: Filter.Filter };

/** The Fetch Type tags of draft-18. */
const STANDALONE = 0x1;
const RELATIVE_JOINING = 0x2;
const ABSOLUTE_JOINING = 0x3;

/** Write a tagged FETCH type (draft-18). @internal */
export async function encodeFetchType(w: Writer, type: FetchType): Promise<void> {
	switch (type.kind) {
		case "standalone":
			await w.u53(STANDALONE);
			await Namespace.encodeTrack(w, type.trackNamespace, type.trackName);
			await w.u62(type.start.group);
			await w.u62(type.start.object);
			await w.u62(type.end.group);
			await w.u62(type.end.object);
			break;
		case "relativeJoining":
			await w.u53(RELATIVE_JOINING);
			await w.u62(type.subscription);
			await w.u62(type.offset);
			break;
		case "absoluteJoining":
			await w.u53(ABSOLUTE_JOINING);
			await w.u62(type.subscription);
			await w.u62(type.group);
			break;
		case "filtered":
			throw new Error("filtered FETCH needs draft-22");
	}
}
/** Read a tagged FETCH type (draft-18). @internal */
export async function decodeFetchType(r: Reader): Promise<FetchType> {
	const fetchType = await r.u53();
	switch (fetchType) {
		case STANDALONE: {
			const { namespace, name } = await Namespace.decodeTrack(r);
			const start = { group: await r.u62(), object: await r.u62() };
			const end = { group: await r.u62(), object: await r.u62() };
			return { kind: "standalone", trackNamespace: namespace, trackName: name, start, end };
		}
		case RELATIVE_JOINING:
			return { kind: "relativeJoining", subscription: await r.u62(), offset: await r.u62() };
		case ABSOLUTE_JOINING:
			return { kind: "absoluteJoining", subscription: await r.u62(), group: await r.u62() };
		default:
			throw new Error(`unknown fetch type: ${fetchType}`);
	}
}

/** A FETCH request. */
export class Fetch implements Message.Encode {
	static id = 0x16;

	requestId: bigint;

	/** What the request asks for. */
	type: FetchType;

	/** The SUBSCRIBER_PRIORITY wire byte, lower first. */
	subscriberPriority: number;

	/** The order the response's groups go out in, or the publisher's pick when absent. */
	groupOrder?: Order;

	/** Whether the request carried Range Filters, which we refuse. Never encoded. */
	rangeFilters: boolean;

	/** Whether the requester wants Track Properties in FETCH_OK (INCLUDE_PROPERTIES, draft-22). */
	propertiesWanted: boolean;

	/** The AUTHORIZATION TOKEN to send, the session credential. Decoding leaves it unset. */
	token?: Uint8Array;

	constructor({
		requestId,
		type,
		subscriberPriority = DEFAULT_WIRE,
		groupOrder,
		rangeFilters = false,
		propertiesWanted = true,
		token,
	}: {
		requestId: bigint;
		type: FetchType;
		subscriberPriority?: number;
		groupOrder?: Order;
		rangeFilters?: boolean;
		propertiesWanted?: boolean;
		token?: Uint8Array;
	}) {
		this.requestId = requestId;
		this.type = type;
		this.subscriberPriority = subscriberPriority;
		this.groupOrder = groupOrder;
		this.rangeFilters = rangeFilters;
		this.propertiesWanted = propertiesWanted;
		this.token = token;
	}

	async #encode(w: Writer, version: IetfVersion): Promise<void> {
		await w.u62(this.requestId);

		const params = new Parameters();
		params.subscriberPriority = this.subscriberPriority;
		if (this.token) tokenIntoRequest(params, this.token);
		if (this.groupOrder !== undefined)
			params.groupOrder = this.groupOrder === "ascending" ? GroupOrder.Ascending : GroupOrder.Descending;

		const type = this.type;
		if (Filter.isDraft20(version)) {
			// The joining forms and the Fetch Type tag are gone in draft-22.
			if (type.kind !== "filtered") throw new Error(`${type.kind} FETCH needs draft-18`);
			await Namespace.encodeTrack(w, type.trackNamespace, type.trackName);
			if (type.filter.kind !== "unfiltered") params.subscriptionFilter = type.filter;
			// The default is 1, so only the opt-out is worth bytes.
			if (!this.propertiesWanted) params.includeProperties = false;
		} else {
			await encodeFetchType(w, type);
		}
		await params.encode(w, version);
	}

	async encode(w: Writer, version: IetfVersion): Promise<void> {
		return Message.encode(w, (mw) => this.#encode(mw, version));
	}

	static async decode(r: Reader, version: IetfVersion): Promise<Fetch> {
		return Message.decode(r, (mr) => Fetch.#decode(mr, version));
	}

	static async #decode(r: Reader, version: IetfVersion): Promise<Fetch> {
		const requestId = await r.u62();

		let type: FetchType;
		if (Filter.isDraft20(version)) {
			// Draft-22 names the track up front and moves the range into LOCATION_FILTER.
			const { namespace, name } = await Namespace.decodeTrack(r);
			// Placeholder until the parameters name the filter.
			type = { kind: "filtered", trackNamespace: namespace, trackName: name, filter: { kind: "unfiltered" } };
		} else {
			type = await decodeFetchType(r);
		}

		const params = await Parameters.decode(r, version, "fetch");
		// An absent LOCATION_FILTER fetches the whole track.
		if (type.kind === "filtered") type.filter = params.subscriptionFilter ?? { kind: "unfiltered" };

		const order = params.groupOrder;
		return new Fetch({
			requestId,
			type,
			subscriberPriority: params.subscriberPriority ?? DEFAULT_WIRE,
			// Parameters refuses anything but Ascending or Descending.
			groupOrder: order === undefined ? undefined : order === GroupOrder.Ascending ? "ascending" : "descending",
			rangeFilters: params.rangeFilters,
			// Defaults to 1, so an absent parameter means the requester wants them.
			propertiesWanted: params.includeProperties ?? true,
		});
	}
}

/**
 * The answer to a FETCH, sent before its fetch stream: the FETCH_OK message (0x18) through
 * draft-22, and a REQUEST_OK (0x07) from draft-23 on (section 9.3).
 */
export class FetchOk {
	static id = 0x18;

	/** Whether the response holds the track's final object. Through draft-22 only. */
	endOfTrack: boolean;

	/**
	 * Where the response ends. Draft-18 uses the last object plus one, or Object 0 for the
	 * whole End Group; draft-22 an inclusive End Location. Draft-23 has none: the answer ends
	 * at {@link largest} when set, and at the requested end otherwise (section 3.2).
	 */
	endLocation: Location;

	/** Draft-23's LARGEST_OBJECT, where the answer ends when the requested range reaches it. */
	largest?: Location;

	/** The track's properties, as SUBSCRIBE_OK carries them. */
	properties: Properties.Properties;

	constructor({
		endOfTrack,
		endLocation,
		largest,
		properties = {},
	}: {
		endOfTrack: boolean;
		endLocation: Location;
		largest?: Location;
		properties?: Properties.Properties;
	}) {
		this.endOfTrack = endOfTrack;
		this.endLocation = endLocation;
		this.largest = largest;
		this.properties = properties;
	}

	/** The message type answering a FETCH on `version`; FETCH_OK's own is reserved from draft-23. */
	static idFor(version: IetfVersion): number {
		return isDraft23(version) ? RequestOk.id : FetchOk.id;
	}

	async #encode(w: Writer, version: IetfVersion): Promise<void> {
		const params = new Parameters();
		if (isDraft23(version)) {
			if (this.largest) params.largest = { groupId: this.largest.group, objectId: this.largest.object };
		} else {
			await w.bool(this.endOfTrack);
			await w.u62(this.endLocation.group);
			await w.u62(this.endLocation.object);
		}
		await params.encode(w, version);
		// Track Properties are the final field, so nothing may follow.
		await Properties.encode(w, this.properties);
	}

	async encode(w: Writer, version: IetfVersion): Promise<void> {
		return Message.encode(w, (mw) => this.#encode(mw, version));
	}

	static async decode(r: Reader, version: IetfVersion): Promise<FetchOk> {
		return Message.decode(r, (mr) => FetchOk.#decode(mr, version));
	}

	static async #decode(r: Reader, version: IetfVersion): Promise<FetchOk> {
		if (isDraft23(version)) {
			// EXPIRES is read and ignored, like SUBSCRIBE_OK's.
			const params = await Parameters.decode(r, version, "fetch-ok");
			const properties = await Properties.decode(r);
			const at = params.largest;
			const largest = at && { group: at.groupId, object: at.objectId };
			return new FetchOk({
				endOfTrack: false,
				endLocation: largest ?? { group: 0n, object: 0n },
				largest,
				properties,
			});
		}
		const endOfTrack = await r.bool();
		const endLocation = { group: await r.u62(), object: await r.u62() };
		// FETCH_OK lists no parameters, so any is a protocol violation.
		await Parameters.decode(r, version, "fetch-ok");
		const properties = await Properties.decode(r);
		return new FetchOk({ endOfTrack, endLocation, properties });
	}
}
