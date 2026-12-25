import { ProtocolViolation } from "../error.ts";
import type * as Path from "../path.ts";
import type { Reader, Writer } from "../stream.ts";
import { addU64 } from "../util/bigint.ts";
import * as Filter from "./filter.ts";
import * as Namespace from "./namespace.ts";
import { AUTHORIZATION_TOKEN, type Token, tokenFromRequest, unique } from "./token.ts";
import { type IetfVersion, isDraft23, Version } from "./version.ts";

// ---- Message Parameters (used in Subscribe, Publish, Fetch, etc.) ----
// A count, then definition-specific Type-Value pairs with delta-encoded types.

/// The most Message Parameters one message may carry.
const MAX_PARAMETERS = 64;

// Varint parameter IDs (even)
const MSG_PARAM_DELIVERY_TIMEOUT = 0x02n;
/// FILL_TIMEOUT, on a FETCH: accepted and ignored, as a one-group read ends with the group.
const MSG_PARAM_FILL_TIMEOUT = 0x0an;
/// NEW_GROUP_REQUEST. Ignored, as the draft lets a publisher without dynamic groups do.
const MSG_PARAM_NEW_GROUP_REQUEST = 0x32n;
/// SUBGROUP_DELIVERY_TIMEOUT, alongside the per-object one above.
const MSG_PARAM_SUBGROUP_DELIVERY_TIMEOUT = 0x06n;
/// RENDEZVOUS_TIMEOUT, how long a SUBSCRIBE may wait for a publisher.
const MSG_PARAM_RENDEZVOUS_TIMEOUT = 0x04n;
const MSG_PARAM_EXPIRES = 0x08n;
const MSG_PARAM_PUBLISHER_PRIORITY = 0x0en;
const MSG_PARAM_NAMESPACE_PREFIX = 0x34n;
const MSG_PARAM_FORWARD = 0x10n;
/// PAUSED, draft-23's FORWARD with the opposite sense (section 9.19.18).
const MSG_PARAM_PAUSED = 0x11n;
const MSG_PARAM_SUBSCRIBER_PRIORITY = 0x20n;
const MSG_PARAM_GROUP_ORDER = 0x22n;
/// SUBSCRIBE_TRACKS_ID, which draft-23 lets a PUBLISH carry (section 9.8). Read and dropped.
const MSG_PARAM_SUBSCRIBE_TRACKS_ID = 0x36n;
/// INCLUDE_PROPERTIES, draft-22's opt-out from Track Properties.
const MSG_PARAM_INCLUDE_PROPERTIES = 0x35n;
/// ROUTE_COST, from the MoQ Cluster extension. See `cluster.ts`.
const MSG_PARAM_ROUTE_COST = 0x40b58n;
/// HIDDEN, from the MoQ Hidden extension. See `hidden.ts`.
const MSG_PARAM_HIDDEN = 0x40b5en;

// Bytes parameter IDs (odd)
/// AUTHORIZATION TOKEN. Decoded, but grants nothing: the session's grant is what authorizes a request.
const MSG_PARAM_AUTHORIZATION_TOKEN = AUTHORIZATION_TOKEN;
const MSG_PARAM_LARGEST_OBJECT = 0x09n;
const MSG_PARAM_SUBSCRIPTION_FILTER = 0x21n;
/// FILL_PARAMETERS, draft-22's request for a backfill.
const MSG_PARAM_FILL_PARAMETERS = 0x23n;
/// HOP_PATH, from the MoQ Cluster extension. See `cluster.ts`.
const MSG_PARAM_HOP_PATH = 0x40b57n;
/// ACTIVE_COUNT, from the MoQ Active Count extension.
const MSG_PARAM_ACTIVE_COUNT = 0x40b66n;

/** Which control message the parameter block belongs to. Omitted keeps the unfiltered decode. */
type ControlMessage =
	| "subscribe"
	| "subscribe-ok"
	| "subscribe-update"
	| "subscribe-namespace"
	| "subscribe-tracks"
	| "publish"
	| "publish-namespace"
	| "fetch"
	| "fetch-ok"
	| "request-ok"
	| "request-update"
	| "namespace"
	| "namespace-update";

/** True when this draft's definition of `message` includes `id`. */
function allows(message: ControlMessage, version: IetfVersion, id: bigint): boolean {
	const from20 = version >= Version.DRAFT_20;
	const from23 = isDraft23(version);
	const auth = id === MSG_PARAM_AUTHORIZATION_TOKEN;
	const forward = id === forwardId(version);
	const priority = id === MSG_PARAM_SUBSCRIBER_PRIORITY;
	const filter = id === MSG_PARAM_SUBSCRIPTION_FILTER;
	const order = id === MSG_PARAM_GROUP_ORDER;
	const expires = id === MSG_PARAM_EXPIRES;
	const largest = id === MSG_PARAM_LARGEST_OBJECT;
	const objectTimeout = id === MSG_PARAM_DELIVERY_TIMEOUT;
	const subgroupTimeout = id === MSG_PARAM_SUBGROUP_DELIVERY_TIMEOUT;
	const range = id >= 0x25n && id <= 0x28n && from20;
	const trackRange = id === MSG_PARAM_TRACK_PROPERTY_FILTER && from20;
	const fill = id === MSG_PARAM_FILL_PARAMETERS && from20;
	const include = id === MSG_PARAM_INCLUDE_PROPERTIES && from20;
	const newGroup = id === MSG_PARAM_NEW_GROUP_REQUEST;

	switch (message) {
		case "subscribe-tracks":
			return (
				auth ||
				forward ||
				(from20 &&
					(objectTimeout ||
						id === MSG_PARAM_RENDEZVOUS_TIMEOUT ||
						subgroupTimeout ||
						priority ||
						filter ||
						order ||
						fill ||
						range ||
						trackRange ||
						newGroup ||
						include))
			);
		case "subscribe":
			return (
				objectTimeout ||
				auth ||
				id === MSG_PARAM_RENDEZVOUS_TIMEOUT ||
				subgroupTimeout ||
				forward ||
				priority ||
				filter ||
				order ||
				fill ||
				range ||
				newGroup ||
				include
			);
		case "subscribe-ok":
			return expires || largest;
		case "subscribe-update":
		case "request-update":
			return (
				objectTimeout ||
				auth ||
				subgroupTimeout ||
				forward ||
				priority ||
				filter ||
				fill ||
				range ||
				trackRange ||
				newGroup
			);
		case "namespace-update":
			return auth || id === MSG_PARAM_NAMESPACE_PREFIX;
		case "subscribe-namespace":
			return auth || id === MSG_PARAM_HIDDEN;
		case "publish":
			return (
				(objectTimeout && from20) ||
				auth ||
				(subgroupTimeout && from20) ||
				expires ||
				largest ||
				forward ||
				(priority && from20) ||
				(filter && from20) ||
				(order && from20) ||
				// Draft-23 adds these two (section 9.8); neither changes the refusal ahead.
				(from23 && (fill || id === MSG_PARAM_SUBSCRIBE_TRACKS_ID))
			);
		case "publish-namespace":
			return auth || id === MSG_PARAM_HOP_PATH || id === MSG_PARAM_ROUTE_COST;
		case "fetch":
			return auth || id === MSG_PARAM_FILL_TIMEOUT || priority || (filter && from20) || order || range || include;
		case "fetch-ok":
			// Draft-23 answers a FETCH with REQUEST_OK, which carries these two (section 9.3).
			return isDraft23(version) && (expires || largest);
		case "request-ok":
			return expires || largest || id === MSG_PARAM_ACTIVE_COUNT;
		case "namespace":
			return id === MSG_PARAM_HOP_PATH || id === MSG_PARAM_ROUTE_COST;
	}
}

/// The object Range Filters (draft-22): SUBGROUP, OBJECTID, PRIORITY and OBJECT_PROPERTY.
/// Each is length prefixed whatever the parity of its id.
const MSG_PARAM_RANGE_FILTERS: readonly bigint[] = [0x25n, 0x26n, 0x27n, 0x28n];
/// TRACK_PROPERTY_FILTER, the Range Filter legal only on SUBSCRIBE_TRACKS and its updates.
const MSG_PARAM_TRACK_PROPERTY_FILTER = 0x29n;

/// The parameters whose definitions let them repeat within one message.
const MSG_PARAM_REPEATABLE: readonly bigint[] = [
	MSG_PARAM_AUTHORIZATION_TOKEN,
	...MSG_PARAM_RANGE_FILTERS,
	MSG_PARAM_TRACK_PROPERTY_FILTER,
];

// The id that carries the Forward State on `version`'s wire.
function forwardId(version: IetfVersion): bigint {
	return isDraft23(version) ? MSG_PARAM_PAUSED : MSG_PARAM_FORWARD;
}

type MessageParamKind = "varint" | "uint8" | "forward" | "location" | "filter" | "bytes" | "namespace";
/** A `{Group, Object}` pair carried by a message parameter, such as LARGEST_OBJECT. */
export type MessageLocation = { groupId: bigint; objectId: bigint };

function getMessageParamKind(id: bigint): MessageParamKind {
	switch (id) {
		case MSG_PARAM_NAMESPACE_PREFIX:
			return "namespace";
		case MSG_PARAM_DELIVERY_TIMEOUT:
		case MSG_PARAM_FILL_TIMEOUT:
		case MSG_PARAM_NEW_GROUP_REQUEST:
		case MSG_PARAM_SUBGROUP_DELIVERY_TIMEOUT:
		case MSG_PARAM_RENDEZVOUS_TIMEOUT:
		case MSG_PARAM_EXPIRES:
		case MSG_PARAM_ROUTE_COST:
		case MSG_PARAM_HIDDEN:
		case MSG_PARAM_ACTIVE_COUNT:
		case MSG_PARAM_SUBSCRIBE_TRACKS_ID:
			return "varint";
		case MSG_PARAM_PUBLISHER_PRIORITY:
		case MSG_PARAM_SUBSCRIBER_PRIORITY:
		case MSG_PARAM_GROUP_ORDER:
		case MSG_PARAM_INCLUDE_PROPERTIES:
			return "uint8";
		case MSG_PARAM_FORWARD:
		case MSG_PARAM_PAUSED:
			return "forward";
		case MSG_PARAM_LARGEST_OBJECT:
			return "location";
		case MSG_PARAM_SUBSCRIPTION_FILTER:
			return "filter";
		case MSG_PARAM_AUTHORIZATION_TOKEN:
		case MSG_PARAM_FILL_PARAMETERS:
		case MSG_PARAM_HOP_PATH:
			return "bytes";
		default:
			if (MSG_PARAM_REPEATABLE.includes(id)) return "bytes";
			throw new Error(`unknown message parameter id: ${id.toString()}`);
	}
}

/** Message parameters used in control messages. */
export class Parameters {
	vars: Map<bigint, bigint>;
	bytes: Map<bigint, Uint8Array>;
	/** TRACK_NAMESPACE_PREFIX on a namespace update, decoded only. */
	namespacePrefix: Path.Valid | undefined;
	#locations: Map<bigint, MessageLocation>;
	/** LOCATION_FILTER, kept decoded because its framing depends on the draft. */
	#filter: Filter.Filter | undefined;
	/** The Forward State: FORWARD, or draft-23's PAUSED inverted. */
	#forward: boolean | undefined;
	/** Every instance of a parameter that may repeat, decoded only; we never send one. */
	#repeated: Map<bigint, Uint8Array[]>;
	/** Every AUTHORIZATION TOKEN, checked for repeats once the block decoded. */
	#tokens: Token[];

	constructor() {
		this.vars = new Map();
		this.bytes = new Map();
		this.#locations = new Map();
		this.#repeated = new Map();
		this.#tokens = [];
	}

	#repeat(id: bigint, value: Uint8Array) {
		// Every token decodes, so one this endpoint cannot use closes the session.
		if (id === MSG_PARAM_AUTHORIZATION_TOKEN) this.#tokens.push(tokenFromRequest(value));
		const values = this.#repeated.get(id) ?? [];
		values.push(value);
		this.#repeated.set(id, values);
	}

	/** Every AUTHORIZATION TOKEN the decoded block carried. */
	get tokens(): readonly Token[] {
		return this.#tokens;
	}

	/**
	 * Whether the message carried a Range Filter. We advertise no MAX_FILTER_RANGES, so a
	 * request with one is refused rather than served unfiltered.
	 */
	get rangeFilters(): boolean {
		return MSG_PARAM_RANGE_FILTERS.some((id) => this.#repeated.has(id));
	}

	/** Whether the message carried TRACK_PROPERTY_FILTER, which only a SUBSCRIBE_TRACKS may. */
	get trackPropertyFilter(): boolean {
		return this.#repeated.has(MSG_PARAM_TRACK_PROPERTY_FILTER);
	}

	// --- Numeric accessors ---

	get subscriberPriority(): number | undefined {
		const v = this.vars.get(MSG_PARAM_SUBSCRIBER_PRIORITY);
		return v !== undefined ? Number(v) : undefined;
	}

	set subscriberPriority(v: number) {
		this.vars.set(MSG_PARAM_SUBSCRIBER_PRIORITY, BigInt(v));
	}

	get groupOrder(): number | undefined {
		const v = this.vars.get(MSG_PARAM_GROUP_ORDER);
		return v !== undefined ? Number(v) : undefined;
	}

	set groupOrder(v: number) {
		this.vars.set(MSG_PARAM_GROUP_ORDER, BigInt(v));
	}

	get forward(): boolean | undefined {
		return this.#forward;
	}

	set forward(v: boolean) {
		this.#forward = v;
	}

	/** HIDDEN (MoQ Hidden): also advertise hidden namespaces. Absent and 0 both mean no. */
	get hidden(): boolean {
		const v = this.vars.get(MSG_PARAM_HIDDEN);
		if (v === undefined || v === 0n) return false;
		if (v === 1n) return true;
		throw new Error(`invalid HIDDEN parameter: ${v}`);
	}

	set hidden(v: boolean) {
		if (v) this.vars.set(MSG_PARAM_HIDDEN, 1n);
		else this.vars.delete(MSG_PARAM_HIDDEN);
	}

	/** How many NAMESPACE messages follow a REQUEST_OK before the subscription is synced (MoQ Active Count). */
	get activeCount(): number | undefined {
		const v = this.vars.get(MSG_PARAM_ACTIVE_COUNT);
		if (v === undefined) return undefined;
		if (v > BigInt(Number.MAX_SAFE_INTEGER)) throw new ProtocolViolation(`ACTIVE_COUNT too large: ${v}`);
		return Number(v);
	}

	set activeCount(v: number | undefined) {
		if (v === undefined) this.vars.delete(MSG_PARAM_ACTIVE_COUNT);
		else this.vars.set(MSG_PARAM_ACTIVE_COUNT, BigInt(v));
	}

	// --- Bytes accessors ---

	get largest(): MessageLocation | undefined {
		const location = this.#locations.get(MSG_PARAM_LARGEST_OBJECT);
		return location && { ...location };
	}

	set largest(v: MessageLocation) {
		this.#locations.set(MSG_PARAM_LARGEST_OBJECT, { ...v });
	}

	/** LOCATION_FILTER: which Objects the subscription delivers. See `filter.ts`. */
	get subscriptionFilter(): Filter.Filter | undefined {
		return this.#filter;
	}

	set subscriptionFilter(v: Filter.Filter) {
		this.#filter = v;
	}

	/** FILL_PARAMETERS: the backfill request, as its count and Parameters. */
	get fillParameters(): Uint8Array | undefined {
		return this.bytes.get(MSG_PARAM_FILL_PARAMETERS);
	}

	set fillParameters(v: Uint8Array) {
		this.bytes.set(MSG_PARAM_FILL_PARAMETERS, v);
	}

	/** INCLUDE_PROPERTIES: whether the peer wants Track Properties on the response. */
	get includeProperties(): boolean | undefined {
		const v = this.vars.get(MSG_PARAM_INCLUDE_PROPERTIES);
		if (v === undefined) return undefined;
		// The draft allows exactly 0 or 1; anything else is a protocol violation.
		if (v > 1n) throw new Error(`invalid INCLUDE_PROPERTIES value: ${v}`);
		return v === 1n;
	}

	set includeProperties(v: boolean) {
		this.vars.set(MSG_PARAM_INCLUDE_PROPERTIES, v ? 1n : 0n);
	}

	/** HOP_PATH: the hop chain an advertisement traversed, as its raw parameter value. */
	get hopPath(): Uint8Array | undefined {
		return this.bytes.get(MSG_PARAM_HOP_PATH);
	}

	set hopPath(v: Uint8Array) {
		this.bytes.set(MSG_PARAM_HOP_PATH, v);
	}

	/** ROUTE_COST: the accumulated cost of that path. Absent means 0. */
	get routeCost(): bigint | undefined {
		return this.vars.get(MSG_PARAM_ROUTE_COST);
	}

	set routeCost(v: bigint) {
		this.vars.set(MSG_PARAM_ROUTE_COST, v);
	}

	/** Encode the block. */
	async encode(w: Writer, version: IetfVersion) {
		const filter = this.#filter;
		const forward = this.#forward;
		await w.u53(
			this.vars.size +
				this.bytes.size +
				this.#locations.size +
				(filter ? 1 : 0) +
				(forward !== undefined ? 1 : 0),
		);

		// Merge all parameter storage and sort by key, for delta encoding.
		const keys = [...this.vars.keys(), ...this.bytes.keys(), ...this.#locations.keys()];
		if (filter) keys.push(MSG_PARAM_SUBSCRIPTION_FILTER);
		if (forward !== undefined) keys.push(forwardId(version));
		keys.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));

		let prevId = 0n;
		for (let i = 0; i < keys.length; i++) {
			const key = keys[i];
			const delta = i === 0 ? key : key - prevId;
			prevId = key;
			await w.u62(delta);

			switch (getMessageParamKind(key)) {
				case "varint": {
					const value = this.vars.get(key);
					if (value === undefined) throw new Error(`invalid varint message parameter: ${key.toString()}`);
					await w.u62(value);
					break;
				}
				case "uint8": {
					const value = this.vars.get(key);
					if (value === undefined || value < 0n || value > 0xffn) {
						throw new Error(`invalid uint8 message parameter: ${key.toString()}`);
					}
					await w.u8(Number(value));
					break;
				}
				case "forward":
					await w.bool(key === MSG_PARAM_PAUSED ? !forward : !!forward);
					break;
				case "location": {
					const location = this.#locations.get(key);
					if (location === undefined)
						throw new Error(`invalid Location message parameter: ${key.toString()}`);
					// Section 10.2 has no Length on a Message Parameter and defines a Location
					// value as "Two consecutive varints (Group, Object)", so they go out bare.
					await w.u62(location.groupId);
					await w.u62(location.objectId);
					break;
				}
				case "filter": {
					if (!filter) throw new Error(`invalid LOCATION_FILTER message parameter: ${key.toString()}`);
					await w.write(Filter.encodeParam(filter, version));
					break;
				}
				case "bytes": {
					const value = this.bytes.get(key);
					if (value === undefined) throw new Error(`invalid bytes message parameter: ${key.toString()}`);
					// A counted FILL_PARAMETERS ends where its own count says, so it has no Length.
					if (key !== MSG_PARAM_FILL_PARAMETERS || !Filter.isCountedFill(version)) await w.u53(value.length);
					await w.write(value);
					break;
				}
				case "namespace":
					// Decoded into `namespacePrefix`, never sent; a raw entry would go out without a value.
					throw new Error(`cannot encode namespace message parameter: ${key.toString()}`);
			}
		}
	}

	/**
	 * Decode a parameter block.
	 *
	 * `message`, when set, is the allow-list for that control message: any other id closes
	 * the session. Omitting `message` stores every id.
	 *
	 * Only a request may carry an AUTHORIZATION TOKEN, and every one decodes.
	 *
	 * @throws {MalformedAuthToken} once the block decoded, for tokens that repeat.
	 */
	static async decode(r: Reader, version: IetfVersion, message?: ControlMessage): Promise<Parameters> {
		const count = await r.u53();
		if (count > MAX_PARAMETERS) throw new ProtocolViolation(`too many message parameters: ${count}`);
		const params = new Parameters();

		let prevType = 0n;

		for (let i = 0; i < count; i++) {
			const id = addU64(prevType, await r.u62());
			prevType = id;

			// A parameter value has no length, so an unlisted id cannot be skipped.
			if (message !== undefined && !allows(message, version, id)) {
				throw new ProtocolViolation(`message parameter ${id} is not defined for ${message}`);
			}

			if (MSG_PARAM_REPEATABLE.includes(id)) {
				const size = await r.u53();
				params.#repeat(id, await r.read(size));
				continue;
			}

			const filter = id === MSG_PARAM_SUBSCRIPTION_FILTER && params.#filter !== undefined;
			if (
				params.vars.has(id) ||
				params.bytes.has(id) ||
				params.#locations.has(id) ||
				filter ||
				((id === MSG_PARAM_FORWARD || id === MSG_PARAM_PAUSED) && params.#forward !== undefined) ||
				(id === MSG_PARAM_NAMESPACE_PREFIX && params.namespacePrefix !== undefined)
			) {
				throw new Error(`duplicate message parameter id: ${id.toString()}`);
			}

			switch (getMessageParamKind(id)) {
				case "varint":
					params.vars.set(id, await r.u62());
					break;
				case "uint8": {
					const value = await r.u8();
					if (id === MSG_PARAM_GROUP_ORDER && value !== 1 && value !== 2) {
						throw new ProtocolViolation(`invalid group order: ${value}`);
					}
					params.vars.set(id, BigInt(value));
					break;
				}
				case "forward": {
					const value = await r.u8();
					if (value !== 0 && value !== 1) {
						throw new ProtocolViolation(`invalid message parameter value: ${id}`);
					}
					params.#forward = id === MSG_PARAM_PAUSED ? value === 0 : value === 1;
					break;
				}
				case "location": {
					// Two bare varints; see the matching comment in encode.
					const groupId = await r.u62();
					const objectId = await r.u62();
					params.#locations.set(id, { groupId, objectId });
					break;
				}
				case "namespace":
					params.namespacePrefix = await Namespace.decode(r);
					break;
				case "filter":
					params.#filter = await Filter.decodeParam(r, version);
					break;
				case "bytes": {
					// Every message body is buffered whole, so a counted fill is measured in place.
					const size =
						id === MSG_PARAM_FILL_PARAMETERS && Filter.isCountedFill(version)
							? await r.peek((c) => Filter.fillSize(c.read(c.remaining), version))
							: await r.u53();
					const value = await r.read(size);
					params.bytes.set(id, value);
					break;
				}
			}
		}

		unique(params.#tokens);
		// Check duplicates before dropping parameters the session ignores. In particular,
		// decoding then encoding an answer must not restate a peer's expiry or timeouts.
		if (message === "request-ok" || message === "publish") params.vars.delete(MSG_PARAM_EXPIRES);
		if (message === "subscribe-update" || message === "publish") {
			params.vars.delete(MSG_PARAM_DELIVERY_TIMEOUT);
			params.vars.delete(MSG_PARAM_SUBGROUP_DELIVERY_TIMEOUT);
		}
		if (message === "publish") {
			params.vars.delete(MSG_PARAM_SUBSCRIBE_TRACKS_ID);
			params.bytes.delete(MSG_PARAM_FILL_PARAMETERS);
		}
		return params;
	}
}

/** @internal Wire values checked against the protocol registry. */
export {
	MAX_PARAMETERS,
	MSG_PARAM_ACTIVE_COUNT,
	MSG_PARAM_AUTHORIZATION_TOKEN,
	MSG_PARAM_DELIVERY_TIMEOUT,
	MSG_PARAM_EXPIRES,
	MSG_PARAM_FILL_PARAMETERS,
	MSG_PARAM_FILL_TIMEOUT,
	MSG_PARAM_FORWARD,
	MSG_PARAM_GROUP_ORDER,
	MSG_PARAM_HIDDEN,
	MSG_PARAM_HOP_PATH,
	MSG_PARAM_INCLUDE_PROPERTIES,
	MSG_PARAM_LARGEST_OBJECT,
	MSG_PARAM_NAMESPACE_PREFIX,
	MSG_PARAM_NEW_GROUP_REQUEST,
	MSG_PARAM_PAUSED,
	MSG_PARAM_PUBLISHER_PRIORITY,
	MSG_PARAM_RANGE_FILTERS,
	MSG_PARAM_RENDEZVOUS_TIMEOUT,
	MSG_PARAM_ROUTE_COST,
	MSG_PARAM_SUBGROUP_DELIVERY_TIMEOUT,
	MSG_PARAM_SUBSCRIBE_TRACKS_ID,
	MSG_PARAM_SUBSCRIBER_PRIORITY,
	MSG_PARAM_SUBSCRIPTION_FILTER,
	MSG_PARAM_TRACK_PROPERTY_FILTER,
};
