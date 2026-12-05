import { StreamCode, Stream as StreamError } from "../error.ts";
import { Cursor, type Reader, type StreamVersion, type Writer } from "../stream.ts";
import { Timescale } from "../time.ts";
import { toNumber } from "../util/bigint.ts";
import { type IetfVersion, Version } from "./version.ts";

// ID_TIMESCALE (0x40B70), from draft-lcurley-moq-timestamp.
// Track scope: it declares the units of the track's Group IDs and Object IDs (`dts =
// Group ID + Object ID - TIMESTAMP_TIE`), and its presence is what makes the track timed.
// Distinct from LOC's TIMESCALE (0x08), which is forwarded as an unknown property on every draft.
const TIMESCALE = 0x40b70n;
const MAX_CACHE_DURATION = 0x04n;
// DELIVERY_TIMEOUT from draft-20 on; draft-18 gives 0x06 no such meaning.
const DELIVERY_TIMEOUT = 0x06n;
const DYNAMIC_GROUPS = 0x30n;
// The group-scoped DEFLATE codec (moq-flate), which this package never serves over moq-transport.
const COMPRESSION = 0x40b6cn;

// DEFAULT_PUBLISHER_GROUP_ORDER (0x22), the publisher's delivery preference for the track.
// It shares its number with the GROUP_ORDER *message parameter*, which is a different
// registry: that one is only legal in SUBSCRIBE, PUBLISH_OK, and FETCH, where the
// subscriber states its own preference.
const DEFAULT_PUBLISHER_PRIORITY = 0x0en;
/** Immutable Properties: a nested block of properties the publisher sealed. */
const IMMUTABLE = 0x0bn;
const DEFAULT_PUBLISHER_GROUP_ORDER = 0x22n;

/**
 * DEFAULT_PUBLISHER_GROUP_ORDER's descending value: the newest group first, which is what
 * we serve, matching moq-lite.
 */
export const DESCENDING = 0x02;

/** The most Track Properties one message may carry, as in Rust. */
const MAX_PROPERTIES = 64;

/**
 * The Track Properties moq-net acts on itself, which a hop restates from the track's info rather
 * than forwarding the publisher's: Rust's `UNDERSTOOD`. This package serves neither dynamic groups
 * nor compression over moq-transport, so it restates both as off.
 */
const UNDERSTOOD = new Set([
	MAX_CACHE_DURATION,
	TIMESCALE,
	DEFAULT_PUBLISHER_PRIORITY,
	DEFAULT_PUBLISHER_GROUP_ORDER,
	DYNAMIC_GROUPS,
	COMPRESSION,
]);

/** The most Track Properties a hop forwards, leaving room for every one it restates: Rust's `MAX_FORWARDED`. */
export const MAX_FORWARDED = MAX_PROPERTIES - UNDERSTOOD.size;

/** A Track Property this package does not act on, kept to forward: an even key's varint or an odd key's bytes. @internal */
export interface Property {
	id: bigint;
	value: bigint | Uint8Array;
}

/// The Track Properties block carried at the end of SUBSCRIBE_OK, PUBLISH, and FETCH_OK.
export interface Properties {
	/** The publisher's cache window in milliseconds, omitted when unconstrained. */
	maxCacheDuration?: bigint;

	/// The track's Timescale, which declares the units of its Group IDs.
	///
	/// `undefined` declares no timeline, so the track and its objects are untimed.
	timescale?: Timescale;

	/// Publisher priority for a group header without its priority flag. Omitted, it is the wire default 128, priority -1.
	priority?: number;

	/// The publisher's preference for prioritizing groups within a subscription,
	/// Ascending (0x1) or Descending (0x2).
	///
	/// `undefined` means the draft default, Ascending.
	groupOrder?: number;

	/** Everything else, Immutable Properties included, forwarded as the publisher sent it. */
	unknown?: readonly Property[];
}

/// Write the block, which is the final field of the message: no count and no length, so
/// the caller must not append anything after it.
///
/// Properties are serialized in ascending order by type, delta-encoded.
export async function encode(w: Writer, properties: Properties): Promise<void> {
	if (properties.priority !== undefined) {
		if (!Number.isInteger(properties.priority) || properties.priority < 0 || properties.priority > 255) {
			throw new RangeError(`invalid publisher priority: ${properties.priority}`);
		}
	}
	const unknown = properties.unknown ?? [];
	// A property the publisher sealed inside Immutable Properties travels there, so it is not
	// restated in the mutable list.
	const sealedIds = new Set(sealed(unknown, w.version).map((property) => property.id));
	const known: Property[] = [];
	const state = (id: bigint, value: bigint | undefined) => {
		if (value !== undefined && !sealedIds.has(id)) known.push({ id, value });
	};
	state(MAX_CACHE_DURATION, properties.maxCacheDuration);
	state(DEFAULT_PUBLISHER_PRIORITY, properties.priority === undefined ? undefined : BigInt(properties.priority));
	state(
		DEFAULT_PUBLISHER_GROUP_ORDER,
		properties.groupOrder === undefined ? undefined : BigInt(properties.groupOrder),
	);
	state(TIMESCALE, properties.timescale === undefined ? undefined : BigInt(properties.timescale));
	// Delta types require ascending order; the sort is stable, so equal types keep the publisher's order.
	const all = [...known, ...unknown].sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
	let prevType = 0n;
	for (const property of all) {
		await w.u62(property.id - prevType);
		prevType = property.id;
		if (typeof property.value === "bigint") await w.u62(property.value);
		else {
			await w.u53(property.value.byteLength);
			await w.write(property.value);
		}
	}
}

/// Parse Track Properties from the remaining bytes of a message.
///
/// Track Properties are delta-encoded Key-Value-Pairs (same format as
/// Message Parameters) but with NO count prefix: they extend to the
/// end of the message payload.
///
/// Unlike an unknown message parameter, an unknown property is kept rather than fatal, which
/// is what lets a relay forward properties it does not implement.
export async function decode(r: Reader): Promise<Properties> {
	const properties: Properties = {};
	// Each understood property holds one value, searched in both the top-level list and the
	// Immutable Properties block, so a second occurrence is malformed, as in Rust.
	const seen = new Set<bigint>();
	const once = (key: bigint) => {
		if (seen.has(key)) throw new Error(`repeated property: ${key}`);
		seen.add(key);
	};
	// Whether `abs` is one this package acts on, applying it if so.
	const apply = (abs: bigint, value: bigint): boolean => {
		if (abs === MAX_CACHE_DURATION) {
			once(abs);
			properties.maxCacheDuration = value;
		} else if (abs === TIMESCALE) {
			once(abs);
			// A zero timescale is invalid; treat it as no declaration rather than
			// failing the whole message over one property we could have ignored.
			if (value > 0n) properties.timescale = Timescale(toNumber(value));
		} else if (abs === DEFAULT_PUBLISHER_PRIORITY) {
			once(abs);
			if (value > 255n) throw new Error(`invalid publisher priority: ${value}`);
			properties.priority = Number(value);
		} else if (abs === DEFAULT_PUBLISHER_GROUP_ORDER) {
			once(abs);
			// Only Ascending (0x1) and Descending (0x2) are defined here. Unlike the draft-14
			// fields, 0x0 has no "publisher decides" meaning to fall back on.
			if (value < 1n || value > 2n) {
				throw new Error(`unknown group order: ${value}`);
			}
			properties.groupOrder = Number(value);
		}
		return UNDERSTOOD.has(abs);
	};
	const unknown: Property[] = [];
	let prevType = 0n;
	let i = 0;

	while (!(await r.done())) {
		if (i >= MAX_PROPERTIES) throw new Error("too many Track Properties");
		const delta = await r.u62();
		const abs = i === 0 ? delta : prevType + delta;
		prevType = abs;
		i++;

		if (abs % 2n === 0n) {
			// Even type: single varint value
			const value = await r.u62();
			if (!apply(abs, value)) unknown.push({ id: abs, value });
			continue;
		}
		// Odd type: length-prefixed bytes, copied so a kept one does not pin the message's buffer.
		const bytes = (await r.read(await r.u53())).slice();
		unknown.push({ id: abs, value: bytes });
		if (abs !== IMMUTABLE) continue;
		// One block, never nested, as in Rust: a second would leave the sealed keys ambiguous.
		once(IMMUTABLE);
		// A sealed property applies as a mutable one does: ID_TIMESCALE there still picks the
		// Object ID scheme.
		const block = new Cursor(bytes, r.version);
		let prev = 0n;
		while (block.remaining > 0) {
			const id = prev + block.u62();
			prev = id;
			if (id === IMMUTABLE) throw new Error("nested Immutable Properties");
			if (id % 2n === 0n) apply(id, block.u62());
			else block.read(block.u53());
		}
	}

	if (unknown.length > 0) properties.unknown = unknown;
	return properties;
}

/** The properties sealed inside the Immutable Properties among `values`, in order. */
function sealed(values: readonly Property[], version: StreamVersion): Property[] {
	const block = values.find((property) => property.id === IMMUTABLE)?.value;
	if (!(block instanceof Uint8Array)) return [];
	const out: Property[] = [];
	// Ingress checked the block, so it decodes.
	const r = new Cursor(block, version);
	let id = 0n;
	while (r.remaining > 0) {
		id += r.u62();
		out.push({ id, value: id % 2n === 0n ? r.u62() : r.read(r.u53()) });
	}
	return out;
}

const hasDeliveryTimeout = (version: IetfVersion) => version !== Version.DRAFT_18;

/**
 * The unknown Track Properties a track received from a `from` publisher forwards to a `to`
 * subscriber beside the `restated` ones, as Rust's ingress and egress judge them together: a track
 * whose properties no hop may forward is refused with NOT_SUPPORTED.
 *
 * Refused: a Mandatory Track Property (0x4000-0x7FFF), which this package does not understand; a
 * sealed property this hop restates at another value; more than {@link MAX_FORWARDED}; and a sealed
 * 0x06 between draft-18 and a later draft, where it means something else. A mutable 0x06 is dropped
 * there instead.
 */
export function forwarded(
	values: readonly Property[],
	from: IetfVersion,
	to: IetfVersion,
	restated: Properties,
): Property[] {
	const refuse = (message: string): never => {
		throw new StreamError(StreamCode.NotSupported, { message });
	};
	const seal = sealed(values, from);
	const mandatory = (property: Property) => property.id >= 0x4000n && property.id <= 0x7fffn;
	if (values.some(mandatory) || seal.some(mandatory)) refuse("a Mandatory Track Property is not understood");
	for (const { id, value } of seal) {
		const differs =
			(id === TIMESCALE && (value === 0n ? undefined : Number(value)) !== restated.timescale) ||
			(id === DEFAULT_PUBLISHER_PRIORITY && Number(value) !== restated.priority) ||
			// Neither is ever served, so only a sealed 0 agrees.
			((id === DYNAMIC_GROUPS || id === COMPRESSION) && value !== 0n);
		if (differs) refuse(`sealed Track Property ${id} contradicts the track`);
	}
	if (values.length > MAX_FORWARDED) refuse("too many Track Properties to forward");
	if (hasDeliveryTimeout(from) === hasDeliveryTimeout(to)) return [...values];
	if (seal.some((property) => property.id === DELIVERY_TIMEOUT))
		refuse("a sealed 0x06 changes meaning across drafts");
	return values.filter((property) => property.id !== DELIVERY_TIMEOUT);
}
