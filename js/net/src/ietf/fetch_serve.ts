/** Resolve a single-group FETCH and the boundary its answer can promise. @module */
import type * as group from "../group.ts";
import { hooks } from "../internal.ts";
import type { Info, Producer } from "../track.ts";
import { raceAborted } from "../util/abort.ts";
import { max, min, saturatingSub } from "../util/key.ts";
import type { FetchState } from "../wire.ts";
import type { FetchType, Location } from "./fetch.ts";
import type { Filter } from "./filter.ts";
import { timestampObjectId } from "./object.ts";
import type { Refusal } from "./request_stream.ts";
import { type IetfVersion, isDraft23, Version } from "./version.ts";

/** One group, with an exclusive object bound or the reason it was left open. */
export interface Selection {
	key: bigint;
	skip: bigint;
	until?: bigint;
	kind: "explicit" | "largest" | "joining";
}

const multiple: Refusal = { condition: "not_supported", reasonPhrase: "FETCH spans more than one group" };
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

type Bounds = Selection | { filter: Filter };

/** Reject an invalid or multi-group explicit range before asking a dynamic origin for it. */
export function fetchBounds(type: Extract<FetchType, { kind: "standalone" | "filtered" }>): Bounds | Refusal {
	let start: Location;
	let end: bigint;
	let until: bigint | undefined;
	if (type.kind === "standalone") {
		start = type.start;
		end = type.end.group;
		if (type.end.object !== 0n) until = type.end.object;
	} else {
		const filter = type.filter;
		if (filter.kind !== "absolute" || filter.endGroup === undefined) return { filter };
		start = { group: filter.startGroup, object: filter.startObject };
		end = filter.endGroup;
		if (filter.endObject !== undefined) until = filter.endObject + 1n;
	}
	if (start.group > end || (start.group === end && until !== undefined && start.object >= until))
		return { condition: "invalid_range", reasonPhrase: "empty range" };
	if (start.group !== end) return multiple;
	return { kind: "explicit", key: start.group, skip: start.object, until };
}

/** Resolve the request without placing a live cursor on the source. */
export function selectFetch(bounds: Bounds, state?: FetchState): Selection | Refusal {
	const edge = largest(state);
	if ("filter" in bounds) {
		if (!state || !edge || !proven(state, edge.group)) return unknown;
		const { filter } = bounds;
		let skip = 0n;
		switch (filter.kind) {
			case "unfiltered":
				if (edge.group !== 0n) return multiple;
				break;
			case "nextObject":
				skip = edge.object + 1n;
				break;
			case "relative":
				if (filter.groups !== 1n) return multiple;
				break;
			case "absolute":
				if (filter.startGroup !== edge.group) return multiple;
				skip = filter.startObject;
				break;
		}
		bounds = { kind: "largest", key: edge.group, skip };
	}
	if (edge && (bounds.key > edge.group || (bounds.key === edge.group && bounds.skip > edge.object)))
		return state?.group(bounds.key)
			? { condition: "invalid_range", reasonPhrase: "start past Largest Object" }
			: { condition: "does_not_exist", reasonPhrase: "group past Largest Object" };
	return bounds;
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
	const { key, skip, kind } = selection;
	const requested = selection.until;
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
		let object: bigint;
		if (version === Version.DRAFT_18) object = until === undefined ? 0n : endOfTrack ? stop : until;
		else if (until === undefined) object = max(skip, saturatingSub(stop, 1n));
		else object = endOfTrack ? min(until - 1n, saturatingSub(stop, 1n)) : until - 1n;

		// A capped live answer names the exact edge that also stops the stream. A
		// completed or explicitly bounded range reports Largest only when it reached it.
		const capped = !finished && kind === "largest";
		const at = capped ? { group: key, object: edge - 1n } : largest(state);
		const reached = at?.group === key && (until === undefined || at.object < until);
		return {
			endLocation: { group: key, object },
			largest: isDraft23(version) && reached ? at : undefined,
			until: complete ? undefined : until,
			complete,
			endOfTrack,
		};
	}
}
