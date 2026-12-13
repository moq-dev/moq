import { Path } from "@moq/net";

/** The prefix a relay publishes its stats broadcasts under by default. */
export const PREFIX = ".stats";

const PRESENCE = "presence.json";
const PREFIX_TRACK = "prefix.json";
const BUCKET = /^bucket\.([^/]+)\.json$/;

/** Whether `key` is the one spelling of a path. */
function valid(key: string): boolean {
	try {
		Path.from(key);
		return true;
	} catch {
		return false;
	}
}

/** `<key>/<kind>`, or `<kind>` for the empty key. */
function keyed(key: string, kind: string): string {
	return key === "" ? kind : `${Path.from(key)}/${kind}`;
}

/** The totals track's name. */
export function totalsTrack(): string {
	return "totals.json";
}

/**
 * The presence track for a stats label: `<label>/presence.json`, served only while requested and
 * keyed by wall-clock milliseconds, so each hold opens its first group past every group an earlier
 * hold of the name wrote, and drops the keys below it as not found. Mirrors the Rust
 * `presence_track`.
 */
export function presenceTrack(label: string): string {
	return keyed(label, PRESENCE);
}

/**
 * The prefix track for a broadcast prefix: `<path>/prefix.json`, served only while requested and
 * keyed by wall-clock milliseconds like {@link presenceTrack}. Mirrors the Rust `prefix_track`.
 */
export function prefixTrack(path: string): string {
	return keyed(path, PREFIX_TRACK);
}

/** The track for one counter run of a bucket: `<bucket>/bucket.<epoch>.json`. */
export function bucketTrack(bucket: string, epoch: string): string {
	if (!epoch || epoch.includes("/")) throw new Error("expected a nonempty epoch without slashes");
	return keyed(bucket, `bucket.${epoch}.json`);
}

/** The bucket and run a bucket track name carries, or `undefined` for any other name. */
export function parseBucketTrack(name: string): { bucket: string; epoch: string } | undefined {
	const slash = name.lastIndexOf("/");
	const bucket = slash < 0 ? "" : name.slice(0, slash);
	// Only a valid bucket round-trips, so each bucket has exactly one name.
	if (slash >= 0 && (bucket === "" || !valid(bucket))) return undefined;
	const epoch = BUCKET.exec(name.slice(slash + 1))?.[1];
	return epoch ? { bucket, epoch } : undefined;
}

/**
 * The node a stats broadcast path names: `<prefix>/node/<node>` yields `<node>`, `<prefix>/node` the
 * empty node, and any other path `undefined`.
 */
export function parseNodePath(prefix: Path.Valid, path: Path.Valid): Path.Valid | undefined {
	const rest = Path.stripPrefix(prefix, path);
	if (rest === null) return undefined;
	return Path.stripPrefix(Path.from("node"), rest) ?? undefined;
}

/** Session outcomes for a label on the node broadcast. */
export function outcomesTrack(label: string): string {
	return keyed(label, "outcomes.json");
}
