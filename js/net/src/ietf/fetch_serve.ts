/** Resolve a FETCH and the boundary its answer can promise. @module */
import type * as group from "../group.ts";
import { hooks } from "../internal.ts";
import type { Info, Order, Producer, Subscriber } from "../track.ts";
import { raceAborted, untilAborted } from "../util/abort.ts";
import { max, min, saturatingSub } from "../util/key.ts";
import type { FetchState } from "../wire.ts";
import type { FetchType, Location } from "./fetch.ts";
import type { Filter } from "./filter.ts";
import { timestampObjectId } from "./object.ts";
import type { Refusal } from "./request_stream.ts";
import { type IetfVersion, isDraft23, Version } from "./version.ts";

/** The span a FETCH answers. */
export interface FetchRange {
	start: Location;
	/** The exclusive end: Object 0 includes the whole group. */
	end: Location;
	kind: "explicit" | "largest" | "joining";
}

/** A {@link FetchRange} whose last group is known, which `end` may name keys past. */
export interface Selection extends FetchRange {
	/** The last group the answer holds. */
	key: bigint;
}

const unknown: Refusal = { condition: "not_supported", reasonPhrase: "unknown Largest Object" };

function largest(state?: FetchState): Location | undefined {
	if (!state) return;
	if (state.isLive || state.reported || (state.latestKey !== undefined && state.finalKey === state.latestKey + 1n))
		return state.largest;
	return undefined;
}

// A later upstream report might change the answer, unless the intervening groups are
// known empty or skipped. Jump a whole declared skip at a time, even for sparse keys.
function proven(state: FetchState, key: bigint): boolean {
	let at = state.reported?.group ?? key;
	while (at > key) {
		const skip = state.skippedBelow(at + 1n);
		if (skip) at -= skip;
		else {
			const group = state.group(at);
			if (!group || group.closed.peek() !== null || hooks.groupFrameCount(group) !== 0) return false;
			at--;
		}
	}
	return true;
}

type Bounds = FetchRange | { filter: Filter };

/** Reject an empty explicit range before asking a dynamic origin for it. */
export function fetchBounds(type: Extract<FetchType, { kind: "standalone" | "filtered" }>): Bounds | Refusal {
	let start: Location;
	let end: Location;
	if (type.kind === "standalone") ({ start, end } = type);
	else {
		const filter = type.filter;
		if (filter.kind !== "absolute" || filter.endGroup === undefined) return { filter };
		start = { group: filter.startGroup, object: filter.startObject };
		end = { group: filter.endGroup, object: filter.endObject === undefined ? 0n : filter.endObject + 1n };
	}
	if (start.group > end.group || (start.group === end.group && end.object !== 0n && start.object >= end.object))
		return { condition: "invalid_range", reasonPhrase: "empty range" };
	return { kind: "explicit", start, end };
}

/** Resolve the request without placing a live cursor on the source. */
export function selectFetch(bounds: Bounds, state?: FetchState): FetchRange | Refusal {
	const edge = largest(state);
	if ("filter" in bounds) {
		if (!state || !edge || !proven(state, edge.group)) return unknown;
		const { filter } = bounds;
		let start: Location;
		switch (filter.kind) {
			case "unfiltered":
				start = { group: 0n, object: 0n };
				break;
			case "nextObject":
				start = { group: edge.group, object: edge.object + 1n };
				break;
			case "relative":
				// Counting further back would be group arithmetic on keys that are starts.
				if (filter.groups > 1n)
					return {
						condition: "not_supported",
						reasonPhrase: "FETCH counting groups back from Largest Object",
					};
				start = { group: edge.group + 1n - filter.groups, object: 0n };
				break;
			case "absolute":
				start = { group: filter.startGroup, object: filter.startObject };
				break;
		}
		bounds = { kind: "largest", start, end: { group: edge.group, object: 0n } };
	}
	const { start } = bounds;
	if (edge && (start.group > edge.group || (start.group === edge.group && start.object > edge.object)))
		return state?.group(start.group)
			? { condition: "invalid_range", reasonPhrase: "start past Largest Object" }
			: { condition: "does_not_exist", reasonPhrase: "group past Largest Object" };
	if (state?.isLive && state.finalKey === undefined && state.sourced && bounds.start.group !== bounds.end.group) {
		const knownGroup = [edge?.group, state.latestKey, state.reported?.group].reduce<bigint | undefined>(
			(known, group) => (group === undefined ? known : known === undefined ? group : max(known, group)),
			undefined,
		);
		if (knownGroup === undefined || bounds.end.group > knownGroup)
			return { condition: "not_supported", reasonPhrase: "explicit FETCH past the live edge" };
	}
	return bounds;
}

/** Read the groups from `start` through `end` as history. */
export type ReadHistory = (start: bigint, end: bigint, order: Order) => Subscriber;

// Whether the copy holds group `key` from its first frame.
function holds(state: FetchState, key: bigint): boolean {
	const group = state.group(key);
	return group !== undefined && !(group.closed.peek() instanceof Error) && !hooks.groupHeadless(group);
}

// Whether the copy holds every group in `[start, end)`, the keys it lacks proven never produced.
function whole(state: FetchState, start: bigint, end: bigint): boolean {
	let next = start;
	for (const key of state.keys(start, end)) {
		if (key - next > state.skippedBelow(key) || !holds(state, key)) return false;
		next = key + 1n;
	}
	return end - next <= state.skippedBelow(end);
}

/**
 * Find the last group of `range`, past which its keys were never produced: FETCH_OK settles on it
 * before any group is written. A copy with no fill handler answers only a range it holds whole.
 * `release` once the group is held some other way. Mirrors the Rust `FindLast`.
 */
export async function findLast(options: {
	range: FetchRange;
	source?: Producer;
	read: ReadHistory;
	signal: AbortSignal;
}): Promise<{ key: bigint; release(): void } | Refusal> {
	const { source, read, signal } = options;
	const start = options.range.start.group;
	const end = options.range.end.group;
	if (start === end) return { key: start, release: () => {} };
	const refused: Refusal = { condition: "not_supported", reasonPhrase: "FETCH range is not held whole" };
	if (!source) return refused;

	// Whether the keys from `next` through the end were never produced.
	const ends = (next: bigint) => {
		const { finalKey, skippedBelow } = hooks.fetchState(source);
		return next > end || (finalKey !== undefined && finalKey <= next) || end + 1n - next <= skippedBelow(end + 1n);
	};
	const state = hooks.fetchState(source);
	const cached = state.keys(start, end + 1n).at(-1);
	// Only the newest is judged: an older one has that group past it.
	const newest = cached !== undefined && holds(state, cached) ? cached : undefined;
	if (newest !== undefined && ends(newest + 1n)) {
		if (!state.sourced && !whole(state, start, newest)) return refused;
		return { key: newest, release: () => {} };
	}
	if (!state.sourced) return refused;

	// Only keys past the newest group held can hold a newer one. Groups arrive in any order.
	const reader = read(newest === undefined ? start : newest + 1n, end, "descending");
	let key = newest;
	let held: group.Consumer | undefined;
	const release = () => {
		held?.close();
		reader.close();
	};
	try {
		while (key === undefined || !ends(key + 1n)) {
			const next = await untilAborted(reader.recvGroup(), signal);
			if (!next) {
				// The read may end because the keys left were just skipped.
				if (key !== undefined && ends(key + 1n)) break;
				release();
				return { condition: "does_not_exist", reasonPhrase: "end of range unavailable" };
			}
			if (next.start < start || next.start > end || (key !== undefined && next.start <= key)) next.close();
			else {
				// Held open, so an unfinished one keeps arriving.
				held?.close();
				held = next;
				key = next.start;
			}
		}
		return { key, release };
	} catch (err) {
		release();
		throw err;
	}
}

/** The promised locations and the matching data stream, from one snapshot. */
export interface Boundary {
	endLocation: Location;
	largest?: Location;
	until?: bigint;
	complete: boolean;
	endOfTrack: boolean;
}

/** Wait for history or a saved join prefix, never for a future object on the live edge. */
export async function settleFetch(options: {
	selection: Selection;
	group: group.Consumer;
	source?: Producer;
	info: Info;
	version: IetfVersion;
	signal: AbortSignal;
}): Promise<Boundary | Refusal> {
	const { selection, group, source, info, version, signal } = options;
	const { key, kind, start, end: asked } = selection;
	const skip = key === start.group ? start.object : 0n;
	const requested = key === asked.group && asked.object > 0n ? asked.object : undefined;
	const joined = kind === "joining";
	for (;;) {
		signal.throwIfAborted();
		const closed = hooks.groupFinished(group).peek();
		if (closed) throw closed;
		const count = group.frameCount;
		const last =
			count === 0
				? undefined
				: info.timescale
					? hooks.groupTimedId(group, count - 1, info.timescale)
					: BigInt(count - 1);
		if ((count && last === undefined) || hooks.groupIndex(group) > (info.timescale ? 0 : Number(skip)))
			return unknown;
		// GROUP_FIN follows the last frame and participates in the range just like a data object.
		const end = group.end;
		const terminal = info.timescale && end !== undefined ? timestampObjectId(key, last, end).id : last;
		const edge = terminal === undefined ? 0n : terminal + 1n;
		const state = source && hooks.fetchState(source);
		const finished = closed === null;
		let until = requested;
		if (!finished && (until === undefined || until > edge)) {
			const live =
				!joined && state?.isLive && key >= (state.latestKey ?? key) && key >= (state.reported?.group ?? key);
			if (live && (kind !== "largest" || info.ietf !== undefined))
				return { condition: "not_supported", reasonPhrase: "explicit FETCH past the live edge" };
			if (!live || !edge || (state?.reported?.group === key && state.reported.frame >= count)) {
				await raceAborted([hooks.readerChanged(group)], signal);
				continue;
			}
			if (edge <= skip) return unknown;
			until = edge;
		}
		if (joined && finished && until !== undefined && edge < until)
			return { condition: "does_not_exist", reasonPhrase: "joining prefix unavailable" };
		const complete = finished && (until === undefined || until >= edge);
		const endOfTrack = !joined && complete && state?.finalKey === key + 1n;
		const stop = max(skip, until === undefined ? edge : min(until, edge));
		let endLocation: Location;
		// The end asked for, keys never produced short of it included, unless the track ends first.
		if (version === Version.DRAFT_18)
			endLocation = endOfTrack ? { group: key, object: until === undefined ? 0n : stop } : asked;
		else if (until === undefined) endLocation = { group: key, object: max(skip, saturatingSub(stop, 1n)) };
		else
			endLocation = {
				group: key,
				object: endOfTrack ? min(until - 1n, saturatingSub(stop, 1n)) : until - 1n,
			};

		// A capped live answer names the exact edge that also stops the stream. A
		// completed or explicitly bounded range reports Largest only when it reached it.
		const capped = !finished && kind === "largest";
		const at = capped ? { group: key, object: edge - 1n } : largest(state);
		const reached = at?.group === key && (until === undefined || at.object < until);
		return {
			endLocation,
			largest: isDraft23(version) && reached ? at : undefined,
			until: complete ? undefined : until,
			complete,
			endOfTrack,
		};
	}
}
