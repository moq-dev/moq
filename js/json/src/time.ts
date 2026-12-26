// How a producer places a write's timestamp on its track: a group starts at its first frame's
// time in the track's timescale, or on a scale-less track at the key its unscaled timestamp names.
import * as Moq from "@moq/net";

/**
 * Whether a group whose first frame is at `at` would start past every group on `track`, which a
 * new group must: two groups never share a start. A timed group starts at its first frame's time
 * in the track's timescale, and a scale-less one at the key its unscaled timestamp names. False
 * while the track's timescale is unknown. Mirrors the Rust `starts_past`.
 */
function startsPast(track: Moq.Track.Producer, at: Moq.Time.Timestamp): boolean {
	const largest = track.largest();
	if (largest === undefined) return true;
	if (at.scale === undefined) return BigInt(at.value) > largest.group;
	const scale = track.timescale;
	if (scale === undefined) return false;
	// A scaled timestamp on a scale-less track is refused where the group opens.
	if (scale === null) return true;
	return BigInt(Moq.Time.floorAt(at, scale)) > largest.group;
}

// Track.largest() gives a frame ordinal, so retain the timestamp of the latest JSON edit
// for callers that ask for a clock stamp before knowing whether the encoder will roll.
const edits = new WeakMap<Moq.Track.Producer, Moq.Time.Timestamp>();

/** Record a successful snapshot or window edit for the next clock-stamped write. @internal */
export function noteEdit(track: Moq.Track.Producer, at: Moq.Time.Timestamp): void {
	if (at.scale !== undefined) edits.set(track, at);
}

/**
 * `at`, moved past the latest group start and JSON edit in track ticks when necessary.
 * Use this for clock-stamped updates that may open a new group in the same tick as a delta.
 * Leaves scale-less keys and writes before the track's timescale is known unchanged.
 */
export function next(track: Moq.Track.Producer, at: Moq.Time.Timestamp): Moq.Time.Timestamp {
	const largest = track.largest();
	const scale = track.timescale;
	if (largest === undefined || !scale || at.scale === undefined) return at;
	const edit = edits.get(track);
	const tick = edit && BigInt(Moq.Time.floorAt(edit, scale));
	const latest = tick !== undefined && tick > largest.group ? tick : largest.group;
	if (BigInt(Moq.Time.floorAt(at, scale)) > latest) return at;
	return new Moq.Time.Timestamp(Number(latest + 1n), scale);
}

/** A timed edit occupies its tick, while a scale-less op leaves the new key free. */
export function refreshTime(track: Moq.Track.Producer, at?: Moq.Time.Timestamp): Moq.Time.Timestamp | undefined {
	if (!at || !startsPast(track, at)) return undefined;
	const scale = track.timescale;
	if (!scale || at.scale === undefined) return at;
	const tick = Moq.Time.floorAt(at, scale);
	return tick < Number.MAX_SAFE_INTEGER ? new Moq.Time.Timestamp(tick + 1, scale) : undefined;
}

/**
 * `at` for a frame of `group`: a scale-less track's frames carry their group's key, so a frame
 * appended to an open group carries that group's key, whatever key the caller named. Mirrors the
 * Rust `frame_time`.
 */
export function frameTime(group: Moq.Group.Producer, at: Moq.Time.Timestamp): Moq.Time.Timestamp {
	return at.scale === undefined ? Moq.Time.Timestamp.unscaled(group.start) : at;
}

/**
 * Finish a track's last group whole: at its latest frame, written `at`, or just past its key on a
 * scale-less track. @internal
 */
export function finishLast(track: Moq.Track.Producer, group: Moq.Group.Producer, at?: Moq.Time.Timestamp): void {
	const scale = track.timescale;
	if (!at || !scale) {
		group.finishAt(group.start + 1n);
		return;
	}
	const latest = BigInt(Moq.Time.floorAt(at, scale));
	group.finishAt(latest < group.start ? group.start : latest);
}
