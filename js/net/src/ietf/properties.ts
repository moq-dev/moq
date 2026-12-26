import { Cursor, type Reader, type Writer } from "../stream.ts";
import { Timescale } from "../time.ts";
import { addU64, toNumber } from "../util/bigint.ts";

const MAX_CACHE_DURATION = 4n;

// ID_TIMESCALE (0x40B70), from draft-lcurley-moq-timestamp.
// Track scope: it declares the units of the track's Group IDs and Object IDs (`dts =
// Group ID + Object ID - TIMESTAMP_TIE`), and its presence is what makes the track timed.
// Distinct from LOC's TIMESCALE (0x08), which is skipped as an unknown property on every draft.
const TIMESCALE = 0x40b70n;

// DEFAULT_PUBLISHER_GROUP_ORDER (0x22), the publisher's delivery preference for the track.
// It shares its number with the GROUP_ORDER *message parameter*, which is a different
// registry: that one is only legal in SUBSCRIBE, PUBLISH_OK, and FETCH, where the
// subscriber states its own preference.
const DEFAULT_PUBLISHER_PRIORITY = 0x0en;
/** Immutable Properties: a nested block of properties the publisher sealed. */
const IMMUTABLE = 0x0bn;
const DEFAULT_PUBLISHER_GROUP_ORDER = 0x22n;
/** Whether the track takes NEW_GROUP_REQUEST, which we never send: only its value is checked. */
const DYNAMIC_GROUPS = 0x30n;

/** The most Track Properties a message may carry. */
const MAX_PROPERTIES = 64;

/** Mandatory Track Properties, none of which we understand. */
const isMandatory = (id: bigint) => id >= 0x4000n && id <= 0x7fffn;

/**
 * DEFAULT_PUBLISHER_GROUP_ORDER's descending value: the newest group first, which is what
 * we serve, matching moq-lite.
 */
export const DESCENDING = 0x02;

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

	/// A Mandatory Track Property the track carries, sealed or not, decoded only. We
	/// understand none, so a subscriber refuses the track.
	mandatory?: bigint;
}

/// Write the block, which is the final field of the message: no count and no length, so
/// the caller must not append anything after it.
///
/// Properties are serialized in ascending order by type, delta-encoded.
export async function encode(w: Writer, properties: Properties): Promise<void> {
	let prevType = 0n;

	if (properties.maxCacheDuration !== undefined) {
		await w.u62(MAX_CACHE_DURATION);
		await w.u62(properties.maxCacheDuration);
		prevType = MAX_CACHE_DURATION;
	}

	if (properties.priority !== undefined) {
		if (!Number.isInteger(properties.priority) || properties.priority < 0 || properties.priority > 255) {
			throw new RangeError(`invalid publisher priority: ${properties.priority}`);
		}
		await w.u62(DEFAULT_PUBLISHER_PRIORITY - prevType);
		await w.u62(BigInt(properties.priority));
		prevType = DEFAULT_PUBLISHER_PRIORITY;
	}

	if (properties.groupOrder !== undefined) {
		await w.u62(DEFAULT_PUBLISHER_GROUP_ORDER - prevType);
		await w.u62(BigInt(properties.groupOrder));
		prevType = DEFAULT_PUBLISHER_GROUP_ORDER;
	}

	if (properties.timescale !== undefined) {
		await w.u62(TIMESCALE - prevType);
		await w.u62(BigInt(properties.timescale));
		prevType = TIMESCALE;
	}
}

/// Parse Track Properties from the remaining bytes of a message.
///
/// Track Properties are delta-encoded Key-Value-Pairs (same format as
/// Message Parameters) but with NO count prefix: they extend to the
/// end of the message payload.
///
/// Unlike an unknown message parameter, an unknown property is skipped rather than fatal,
/// which is what lets a relay forward properties it does not implement. A mandatory one is
/// reported for the caller to refuse the track.
export async function decode(r: Reader): Promise<Properties> {
	const properties: Properties = {};
	// Each understood property holds one value, searched in both the top-level list and the
	// Immutable Properties block, so a second occurrence is malformed, as in Rust.
	const seen = new Set<bigint>();
	const once = (key: bigint) => {
		if (seen.has(key)) throw new Error(`repeated property: ${key}`);
		seen.add(key);
	};
	const apply = (abs: bigint, value: bigint) => {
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
		} else if (abs === DYNAMIC_GROUPS) {
			once(abs);
			if (value > 1n) throw new Error(`invalid DYNAMIC_GROUPS: ${value}`);
		}
	};
	let prevType = 0n;
	let count = 0;

	while (!(await r.done())) {
		if (++count > MAX_PROPERTIES) throw new Error("too many Track Properties");
		const abs = addU64(prevType, await r.u62());
		prevType = abs;
		if (isMandatory(abs)) properties.mandatory = abs;

		if (abs % 2n === 0n) {
			// Even type: single varint value
			apply(abs, await r.u62());
			continue;
		}
		// Odd type: length-prefixed bytes
		const bytes = await r.read(await r.u53());
		if (abs !== IMMUTABLE) continue;
		// One block, never nested, as in Rust: a second would leave the sealed keys ambiguous.
		once(IMMUTABLE);
		// A sealed property applies as a mutable one does: ID_TIMESCALE there still picks the
		// Object ID scheme.
		const block = new Cursor(bytes, r.version);
		let prev = 0n;
		while (block.remaining > 0) {
			const id = addU64(prev, block.u62());
			prev = id;
			if (isMandatory(id)) properties.mandatory = id;
			if (id === IMMUTABLE) throw new Error("nested Immutable Properties");
			if (id % 2n === 0n) apply(id, block.u62());
			else block.read(block.u53());
		}
	}

	return properties;
}

/** @internal Wire values checked against the protocol registry. */
export {
	DEFAULT_PUBLISHER_GROUP_ORDER,
	DEFAULT_PUBLISHER_PRIORITY,
	DYNAMIC_GROUPS,
	IMMUTABLE,
	isMandatory,
	MAX_CACHE_DURATION,
	MAX_PROPERTIES,
	TIMESCALE,
};
