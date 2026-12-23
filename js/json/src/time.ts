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

/**
 * `at`, or the first tick after everything `track` holds: {@link Moq.Track.Producer.atOrAfter}, but
 * leaving a scale-less key, or a write before the track's timescale is known, unchanged.
 *
 * @deprecated Use `track.atOrAfter(at)`.
 */
export function next(track: Moq.Track.Producer, at: Moq.Time.Timestamp): Moq.Time.Timestamp {
	return track.timescale && at.scale !== undefined ? track.atOrAfter(at) : at;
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
