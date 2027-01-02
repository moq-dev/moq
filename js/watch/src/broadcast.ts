import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Json from "@moq/json";
import * as Msf from "@moq/msf";
import type * as Moq from "@moq/net";
import { Errors as NetError, Path, Time, Track } from "@moq/net";
import { Derived, Effect, type Getter, getter, type Readonlys, Signal, type SignalInputs } from "@moq/signals";
import { status } from "./flow.ts";
import { type FromBroadcast, type FromConnection, type FromOrigin, resolveFrom } from "./from.ts";
import { historyWindow } from "./media.ts";
import type { Origin, Sync } from "./sync.ts";

type ReferencedRendition = {
	track?: string;
	broadcast?: Path.Relative;
};

// Whether a rendition's reference names something this consumer can play.
type Usable = (rel: Path.Relative | undefined) => boolean;

// Either the catalog's own broadcast, or a sibling to consume by path.
type RelativeTarget = { local: true } | { local: false; path: Moq.Path.Valid };

function filterRenditions<T extends ReferencedRendition>(
	renditions: Record<string, T>,
	usable: Usable,
): Record<string, T> {
	return Object.fromEntries(Object.entries(renditions).filter(([, config]) => usable(config.broadcast)));
}

interface Coverage {
	covered: Getter<boolean>;
	exact: Getter<boolean>;
	synced: Getter<boolean>;
}

// Whether an announced route covers `path`, and whether the origin has heard every attached
// session's initial announcements for it, until closed. Hidden routes count: a service claim
// under a `.`-named prefix is kept out of listings, but it still covers the renditions it would
// produce, and this is never shown to anyone.
function watchCovered(origin: Moq.Origin.Reader, path: Moq.Path.Valid): Coverage & { close: () => void } {
	// Only the path and its ancestors can cover it, so routes beneath it (a viewer's echo, say)
	// are neither listed nor waited on. `covering` and the check below keep a `Reader` that
	// ignores the internal `lookup` correct, if slower.
	const covered = new Signal(false);
	const exact = new Signal(false);
	let announced: Moq.Announce.Consumer;
	try {
		announced = origin.announced(path, { hidden: true, covering: true, lookup: true });
	} catch {
		// A path no session can ask about, such as one past the wire limits, is never covered.
		return { covered, exact, synced: new Signal(true), close: () => {} };
	}
	const active = new Set<Moq.Path.Valid>();
	void (async () => {
		try {
			for (;;) {
				const entry = await announced.next();
				if (!entry) break;
				if (!Path.hasPrefix(entry.prefix, path)) continue;
				if (entry.kind === "absent") active.delete(entry.prefix);
				else active.add(entry.prefix);
				covered.set(active.size > 0);
				exact.set(active.has(path));
			}
		} catch {
			// The origin closed under the watch; nothing covers the path any more.
		}
		covered.set(false);
		exact.set(false);
	})();
	return { covered, exact, synced: announced.synced, close: () => announced.close() };
}

// Every section carrying a `broadcast` reference must be listed here, same as `Catalog.checkResolvable`;
// one left out silently exempts its tracks from the reachability filter.
function filterCatalog(catalog: Catalog.Root, usable: Usable): Catalog.Root {
	return {
		...catalog,
		video: catalog.video
			? { ...catalog.video, renditions: filterRenditions(catalog.video.renditions, usable) }
			: undefined,
		audio: catalog.audio
			? { ...catalog.audio, renditions: filterRenditions(catalog.audio.renditions, usable) }
			: undefined,
		text: catalog.text
			? { ...catalog.text, renditions: filterRenditions(catalog.text.renditions, usable) }
			: undefined,
		thumbnail: catalog.thumbnail
			? { ...catalog.thumbnail, renditions: filterRenditions(catalog.thumbnail.renditions, usable) }
			: undefined,
		json: catalog.json ? { ...catalog.json, tracks: filterRenditions(catalog.json.tracks, usable) } : undefined,
		binary: catalog.binary
			? { ...catalog.binary, tracks: filterRenditions(catalog.binary.tracks, usable) }
			: undefined,
	};
}

// An include whose catalog has been read: its ID and its broadcast's path.
type Included = { id: string; path: Moq.Path.Valid; catalog: Catalog.Root };

type Rendition = Catalog.VideoConfig | Catalog.AudioConfig | Catalog.TextConfig;

// The broadcast and track a rendition reads, as one key: two entries with the same key are the
// same media, whatever their IDs.
function mediaKey(path: Moq.Path.Valid, track: string): string {
	return JSON.stringify([path, track]);
}

// Merge each include's usable renditions of one kind into `own`, keyed `<include>/<id>` and rebased
// so their `broadcast` reference resolves from `base`. Skips one that reads media already listed, such
// as the source an include relists, and one whose ID is taken, so the root's IDs are never shadowed.
// `first` is the first include that contributed a rendition.
function mergeRenditions<T extends Rendition>(
	own: Record<string, T> | undefined,
	includes: { include: Included; renditions: Record<string, T> | undefined }[],
	base: Moq.Path.Valid,
	taken: Set<string>,
	seen: Set<string>,
	usable: Usable,
): { renditions: Record<string, T>; first?: Included } {
	const merged: [string, T][] = Object.entries(own ?? {});
	let first: Included | undefined;
	for (const { include, renditions } of includes) {
		for (const [id, config] of Object.entries(renditions ?? {})) {
			// The include's catalog was checked against its own path, so this always resolves.
			const target =
				config.broadcast === undefined ? include.path : Path.tryResolve(include.path, config.broadcast);
			const name = `${include.id}/${id}`;
			if (target === undefined || taken.has(name)) continue;
			const track = Catalog.track(config, id);
			const key = mediaKey(target, track);
			if (seen.has(key)) continue;
			const broadcast = target === base ? undefined : Path.relative(target, base);
			if (target !== base && broadcast === undefined) continue;
			if (!usable(broadcast)) continue;
			const { broadcast: _broadcast, ...rest } = config;
			const rebased = { ...rest, track } as T;
			if (broadcast !== undefined) rebased.broadcast = broadcast;

			merged.push([name, rebased]);
			first ??= include;
			taken.add(name);
			seen.add(key);
		}
	}
	// fromEntries defines each ID as its own key, so `__proto__` stays a rendition.
	return { renditions: Object.fromEntries(merged), first };
}

// The root catalog with each include's usable video, audio and text renditions beside its own, as one
// set to select from. The root's settings govern them all, since an include shares its timeline.
// `root` is already filtered, so a stale entry of its own never hides an include's playable one, while
// `raw` keeps every ID the root publishes reserved, so an include's ID never takes one over.
function withIncludes(
	raw: Catalog.Root,
	root: Catalog.Root,
	base: Moq.Path.Valid,
	includes: Included[],
	usable: Usable,
): Catalog.Root {
	if (includes.length === 0) return root;

	const taken = new Set([...Object.keys(raw.video?.renditions ?? {}), ...Object.keys(raw.audio?.renditions ?? {})]);
	const seen = new Set<string>();
	for (const renditions of [root.video?.renditions, root.audio?.renditions, root.text?.renditions]) {
		for (const [id, config] of Object.entries(renditions ?? {})) {
			const path = config.broadcast === undefined ? base : Path.tryResolve(base, config.broadcast);
			if (path !== undefined) seen.add(mediaKey(path, Catalog.track(config, id)));
		}
	}

	const video = mergeRenditions(
		root.video?.renditions,
		includes.map((include) => ({ include, renditions: include.catalog.video?.renditions })),
		base,
		taken,
		seen,
		usable,
	);
	const audio = mergeRenditions(
		root.audio?.renditions,
		includes.map((include) => ({ include, renditions: include.catalog.audio?.renditions })),
		base,
		taken,
		seen,
		usable,
	);
	// Only video and audio share an ID namespace (Catalog.checkRenditions).
	const text = mergeRenditions(
		root.text?.renditions,
		includes.map((include) => ({ include, renditions: include.catalog.text?.renditions })),
		base,
		new Set(Object.keys(raw.text?.renditions ?? {})),
		seen,
		usable,
	);

	// A root without a section of its own takes the display settings of the first include whose
	// renditions made it in, so they describe media actually listed.
	const videoSection = root.video ?? video.first?.catalog.video;
	const audioSection = root.audio ?? audio.first?.catalog.audio;
	const textSection = root.text ?? text.first?.catalog.text;
	return {
		...root,
		video: videoSection && { ...videoSection, renditions: video.renditions },
		audio: audioSection && { ...audioSection, renditions: audio.renditions },
		text: textSection && { ...textSection, renditions: text.renditions },
	};
}

/**
 * Watch supports the on-the-wire catalog formats from `@moq/hang`, plus a "manual" mode where the
 * user supplies the catalog directly without fetching.
 */
export const CATALOG_FORMATS = [...Catalog.FORMATS, "manual"] as const;
/** A catalog format the watcher can read; see {@link CATALOG_FORMATS}. */
export type CatalogFormat = (typeof CATALOG_FORMATS)[number];

/** Where the broadcast is read from. */
export type BroadcastInput = {
	/**
	 * The read-side origin to borrow: a connection's, or one given instead. Independent of any connection:
	 * whichever sessions feed the origin resolve the broadcast, and the handle spans their reconnects.
	 * Undefined reads "connecting", like an origin with no session attached, never "offline".
	 */
	origin: Getter<Moq.Origin.Reader | undefined>;

	/** The broadcast given to read, or undefined when it is resolved by name; see `out.active` for either. */
	broadcast: Getter<Moq.Broadcast.Consumer | undefined>;
};

/** The broadcast's writable settings: set one any time, or pass a Signal to share it. */
export type BroadcastControls = {
	/** Whether to start downloading the broadcast. Defaults to true. */
	enabled: Signal<boolean>;

	/** The broadcast name. Unused when reading a broadcast you hold, whose path names it. */
	name: Signal<Moq.Path.Valid>;

	/**
	 * Whether to follow the broadcast's announcements (`Origin.follow`), waiting for one before
	 * subscribing and moving to each restart. Defaults to true; pass false to request it once
	 * (`Origin.request`), ranking routes after covering sessions deliver their initial announcements.
	 * Unused when reading a broadcast you hold.
	 */
	follow: Signal<boolean>;

	/**
	 * Which catalog format to use. When `undefined` (the default), the format is
	 * auto-detected from the broadcast name extension (`.hang`, `.msf`), falling
	 * back to `"hang"` if the name has no recognized extension. Set to a
	 * specific value to override auto-detection.
	 */
	catalogFormat: Signal<CatalogFormat | undefined>;

	/**
	 * The catalog source when `catalogFormat` is `"manual"`. Read `out.catalog` for the effective catalog.
	 * Use `catalog.set(parsed, true)` when supplying parsed catalogs. Two values that differ only
	 * in their skipped entries compare equal to a Signal.
	 */
	catalog: Signal<Catalog.Root | undefined>;
};

/** What the `Player` drives a broadcast's playout with. @internal */
export type Playout = {
	/**
	 * Whether playback still has media of the broadcast left to play once its publisher finished it.
	 * A finished broadcast reads "live" until this is false. Defaults to true, so a broadcast nothing
	 * plays out (one no Player drives, or an included one) reads "live" until it closes.
	 */
	tail: Getter<boolean>;

	/**
	 * The clock whose DVR origin the catalog is read at, then followed as playback advances.
	 * Without one, or in live mode, the catalog is the latest.
	 */
	sync: Getter<Sync | undefined>;

	/**
	 * Whether nothing at the DVR origin can start playback under the catalog last read, so the next
	 * snapshot applies without waiting for playback to reach it.
	 */
	starved: Getter<boolean>;
};

/**
 * Constructor options for {@link Broadcast}: one source and the settings. A broadcast you hold is
 * already resolved, so it takes no name.
 */
export type BroadcastProps = (
	| ((FromConnection | FromOrigin) & SignalInputs<BroadcastControls>)
	| (FromBroadcast &
			SignalInputs<Omit<BroadcastControls, "name" | "follow">> & {
				/** The broadcast's own path names it. */
				name?: never;
				/** The broadcast is already resolved. */
				follow?: never;
			})
) & {
	/** What a player drives its playout with. @internal */
	playout?: Partial<Readonlys<Playout>>;
};

/**
 * Where a broadcast stands.
 *
 * - `"connecting"`: no session can answer yet: none is attached, as while the connection dials,
 *   redials, or was refused, or one is still delivering its initial announcements.
 * - `"offline"`: one could answer and the broadcast is not there, or its publisher finished it and
 *   playback has nothing of it left to play.
 * - `"loading"`: the broadcast is there and no catalog was accepted yet.
 * - `"live"`: the catalog has a readable entry or is intentionally empty.
 * - `"error"`: the broadcast was refused, or its catalog could not be read. See `error`.
 * - `"unsupported"`: the catalog itself or every entry in it requires a newer player.
 *   In the latter case `out.catalog` still holds the parsed catalog and later updates can restore `"live"`.
 */
export type Status = "connecting" | "offline" | "loading" | "live" | "error" | "unsupported";

/** Signals the component derives. */
export type BroadcastOutput = {
	/** Where the broadcast stands. */
	status: Getter<Status>;
	/** The broadcast being read, or undefined until it is. */
	active: Getter<Moq.Broadcast.Consumer | undefined>;

	/**
	 * Why the broadcast was refused or its catalog could not be read. A refusal requires a fresh
	 * request. A failed catalog clears once the broadcast leaves, restarts, or is disabled, or a
	 * `manual` one is replaced.
	 */
	error: Getter<Error | undefined>;

	/**
	 * The effective catalog: the fetched one, or a copy of input.catalog in manual mode, minus
	 * any rendition this consumer can't use. A rendition referencing another
	 * broadcast appears once that broadcast is announced, so this can change without a new catalog.
	 *
	 * It selects every include the catalog lists, as an HLS master does: it reads each include's
	 * catalog and lists its video, audio and text renditions alongside its own as `<include>/<id>`, with a
	 * `broadcast` reference to where the media lives, so one selection spans them all. Only the
	 * selected rendition subscribes to media. One reading media already listed, such as the source
	 * an include relists, is left out, and an include's own `include` is never expanded.
	 */
	catalog: Getter<Catalog.Root | undefined>;
};

// What the catalog run reports, where "absent" means no handle to read; `#runStatus` turns that
// into "connecting" or "offline".
type Progress = Exclude<Status, "connecting" | "offline"> | "absent";

// A catalog read: the catalog, the timeline origin it was read at when that matters, whether it
// already reads the track's live edge, and its group key in track ticks for history reads.
type Read = { catalog: Catalog.Root; origin?: Origin; edge?: boolean; group?: bigint };
type Reads = AsyncGenerator<Read, void, undefined>;

// One catalog encoding, read oldest first from a subscription: each snapshot and when it takes effect.
type Timeline = (
	scope: Effect,
	sub: Moq.Track.Subscriber,
) => () => Promise<{ value: Catalog.Root; at: Moq.Time.Timestamp } | undefined>;

const hangTimeline: Timeline = (scope, sub) => {
	const consumer = new Json.Snapshot.Consumer<Catalog.Root>({
		...Catalog.SNAPSHOT,
		// The snapshot consumer would join live. History reads the window it is handed.
		track: { subscribe: () => sub },
	});
	scope.cleanup(() => consumer.close());
	return () => consumer.next();
};

// The synchronous MSF converter reads CMAF init segments. Load it only for MSF catalogs.
async function decodeMsf(payload: Uint8Array, name: Path.Valid): Promise<Catalog.Root> {
	const { toHang } = await import("./msf.ts");
	return toHang(Msf.decode(payload), name);
}

// MSF carries one catalog per group, whose payload holds no time: keep the frame's timestamp.
const msfTimeline =
	(name: Path.Valid): Timeline =>
	(_scope, sub) => {
		const ordered = sub.ordered();
		return async () => {
			for (;;) {
				const group = await ordered.nextGroup();
				if (!group) return undefined;
				try {
					const frame = await group.readFrame();
					if (frame) return { value: await decodeMsf(frame.payload, name), at: frame.timestamp };
				} finally {
					group.close();
				}
			}
		};
	};

// Read the catalog in effect at a DVR origin, or the oldest held after it, then each later snapshot
// once playback reaches its timestamp, as when a new ingest session renamed the tracks. It reads a
// window of the sync's max delay ahead of the playhead, so a pause parks the read. While nothing at
// the origin can start the clock (`starved`), as across a gap between sessions or a catalog naming
// no playable media, the next snapshot applies at once. A catalog track without a timescale has no
// history to look up, so it reads the `latest`.
async function* readHistory(
	scope: Effect,
	track: Moq.Track.Consumer,
	props: { sync: Sync; origin: Origin; starved: Getter<boolean>; timeline: Timeline; latest: () => Reads },
): Reads {
	const { sync, origin, starved } = props;
	const signal = scope.abort;
	const { timescale } = await track.info({ signal });
	if (signal.aborted) return;
	if (!timescale) return yield* props.latest();
	const window = historyWindow(scope, sync, track, {
		timescale,
		start: origin.start,
		priority: Catalog.PRIORITY.catalog,
	});
	const next = props.timeline(scope, window.sub);

	// Wait on playback, giving up once nothing at the origin can start it.
	const paced = async <T>(wait: (signal: AbortSignal) => Promise<T>): Promise<T> => {
		const controller = new AbortController();
		const stop = () => controller.abort();
		signal.addEventListener("abort", stop);
		const dispose = starved.subscribe((value) => {
			if (value) stop();
		});
		if (starved.peek()) stop();
		try {
			return await wait(controller.signal);
		} finally {
			dispose();
			signal.removeEventListener("abort", stop);
		}
	};

	let applied = false;
	for (;;) {
		const snapshot = await next();
		if (signal.aborted) return;
		if (!snapshot) {
			// A drained window widens once playback nears its end, or probes ahead at once before the
			// opening applied or while nothing plays.
			if (applied && !starved.peek()) {
				if (await paced((wait) => window.next(true, wait))) continue;
				if (signal.aborted || !starved.peek()) return;
			}
			if (await window.next(false)) continue;
			return;
		}
		const at = Duration.micros(snapshot.at.asMicros());
		// Key the group directly from the snapshot's full-precision timestamp in track ticks so
		// non-millisecond timescales (e.g. 90 kHz) never drift across Duration's nanosecond rounding.
		const group = BigInt(Time.floorAt(snapshot.at, timescale));
		window.open(group);
		// The opening snapshot names what to subscribe at the origin, so it applies at once, as does one
		// the clock already skipped past.
		if (applied) await paced((wait) => sync.waitForWindow(at, wait));
		if (signal.aborted) return;
		applied = true;
		yield { catalog: snapshot.value, origin, group };
	}
}

// Probe whether a history snapshot at `group` ticks is at the track's live edge via a live
// subscription's `answered()`, reading no group or frame. Both hang (`Catalog.SNAPSHOT` uses
// `snapshotOnly: true`, ignoring any later delta frames in a group) and MSF carry one catalog per
// group keyed by its start in ticks, so comparing `group` against `answered.group` is exact.
// (`broadcast.meta()` does not expose `answered()`, so this subscribes on `track` and closes at once.)
//
// - `undefined` (empty track): no newer snapshot exists, so the snapshot already held is at the edge.
// - `Position`: at the edge iff `group >= answered.group`.
// - rejection (refused, aborted, or closed before answered): return `false` so playback never jumps
//   to live without a vouched edge answer.
async function probeAtEdge(
	signal: AbortSignal,
	track: Moq.Track.Consumer,
	format: "hang" | "msf",
	group: bigint,
): Promise<boolean> {
	if (signal.aborted) return false;
	const subscription =
		format === "hang"
			? Catalog.SNAPSHOT.subscription
			: {
					ranges: (Track.Subscription.default().ranges ?? []).map((range) => ({
						...range,
						priority: Catalog.PRIORITY.catalog,
					})),
				};
	const sub = track.subscribe(subscription);
	const close = () => sub.close();
	signal.addEventListener("abort", close, { once: true });
	try {
		const answered = await sub.answered();
		return answered === undefined || group >= answered.group;
	} catch {
		return false;
	} finally {
		signal.removeEventListener("abort", close);
		close();
	}
}

// Read the newest hang catalog snapshot each time, at `origin` when the timeline has one.
async function* readLatest(scope: Effect, track: Moq.Track.Consumer, origin?: Origin): Reads {
	const consumer = new Json.Snapshot.Consumer<Catalog.Root>({
		...Catalog.SNAPSHOT,
		track,
	});
	scope.cleanup(() => consumer.close());
	for (;;) {
		const latest = await consumer.latest();
		if (!latest) return;
		yield { catalog: latest.value, origin, edge: true };
	}
}

// Read each MSF catalog as it is published, one blob per group, at `origin` when the timeline has one.
async function* readMsf(scope: Effect, track: Moq.Track.Consumer, name: Path.Valid, origin?: Origin): Reads {
	const sub = track.subscribe({
		ranges: (Track.Subscription.default().ranges ?? []).map((range) => ({
			...range,
			priority: Catalog.PRIORITY.catalog,
		})),
	});
	scope.cleanup(() => sub.close());
	const ordered = sub.ordered();
	for (;;) {
		let group = await ordered.nextGroup();
		if (!group) return;
		// The track hands over every group it holds, and only the newest catalog matters. An error it
		// ends with waits for the read after this group.
		for (;;) {
			let newer: Moq.Group.Consumer | undefined;
			try {
				newer = ordered.tryNextGroup();
			} catch {
				break;
			}
			if (!newer) break;
			group.close();
			group = newer;
		}
		// A group that fails is that group's gap: the next one carries a whole catalog.
		const frame = await group.readFrame().catch(() => undefined);
		group.close();
		if (frame) yield { catalog: await decodeMsf(frame.payload, name), origin, edge: true };
	}
}

// Counts every catalog snapshot applied at an origin, across broadcasts, since playback can switch
// from one to another.
let applied = 0;

/** What a {@link BroadcastReader} reads, each setting a readable its owner drives. @internal */
export type Wiring = Readonlys<Omit<BroadcastInput, "broadcast"> & BroadcastControls> & {
	/** The broadcast to read instead of resolving `name`, when its caller holds one. */
	broadcast?: Getter<Moq.Broadcast.Consumer | undefined>;
} & Partial<Readonlys<Playout>>;

/** Read a broadcast whose settings are all driven by something else. @internal */
export let openReader: (wiring: Wiring) => BroadcastReader;

/**
 * A broadcast being read: where it stands, its catalog, and its includes. {@link Broadcast} is one
 * you open and control; others, such as {@link BroadcastReader.include | an include} or a player's
 * archive, are driven by what they belong to.
 */
export class BroadcastReader {
	/** Where it is read from, read-only. */
	readonly in: Readonlys<BroadcastInput>;
	/** The path that names it, which relative references in its catalog resolve against. */
	readonly path: Getter<Moq.Path.Valid>;
	/** Whether it may download. */
	readonly enabled: Getter<boolean>;
	/** The clock its catalog is read by, while a player's playout drives it. @internal */
	readonly sync: Getter<Sync | undefined>;

	readonly #in: Wiring & Readonlys<Playout>;

	readonly #out = {
		status: new Signal<Status>("connecting"),
		active: new Signal<Moq.Broadcast.Consumer | undefined>(undefined),
		error: new Signal<Error | undefined>(undefined),
		catalog: new Signal<Catalog.Root | undefined>(undefined),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<BroadcastOutput> = this.#out;

	// The timeline origin `#raw` was read at, and the one `out.catalog` holds, published together.
	readonly #rawOrigin = new Signal<Origin | undefined>(undefined);
	readonly #origin = new Signal<Origin | undefined>(undefined);
	/** The timeline origin whose catalog `out.catalog` holds. @internal */
	readonly origin: Getter<Origin | undefined> = this.#origin;
	// Which snapshot `#raw` and `out.catalog` hold, so two snapshots at one origin still tell apart.
	readonly #rawSnapshot = new Signal<number | undefined>(undefined);
	readonly #snapshot = new Signal<number | undefined>(undefined);
	/** The sequence of the catalog snapshot `out.catalog` holds, while it has an origin. @internal */
	readonly snapshot: Getter<number | undefined> = this.#snapshot;

	// One announcement watch per referenced broadcast, shared by callers, so the origin only asks
	// its relay about the broadcasts a catalog actually references.
	readonly #watches = new Map<
		Moq.Path.Valid,
		Coverage & {
			origin: Moq.Origin.Reader;
			close: () => void;
			users: number;
		}
	>();

	// `#runCatalog`'s view of the broadcast, before "absent" is told apart.
	readonly #progress = new Signal<Progress>("absent");
	// Whether the publisher finished the catalog, which it does only when it ends the broadcast.
	readonly #finished = new Signal(false);
	// Whether the last applied catalog snapshot already reached the track's live edge.
	readonly #atEdge = new Signal(false);
	readonly #manual = new Signal(false);

	// A failed catalog request ends the read.
	readonly #requestError = new Signal<Error | undefined>(undefined);

	readonly #catalogError = new Signal<Error | undefined>(undefined);
	/** Why the catalog could not be read, which `out.error` also reports. @internal */
	readonly catalogError: Getter<Error | undefined> = this.#catalogError;

	// Requests are shared by callers; each owns its restart watch in the origin.
	readonly #references = new Map<
		Moq.Path.Valid,
		{
			origin: Moq.Origin.Reader;
			follow: boolean;
			request: Moq.Origin.Requesting | Moq.Origin.Following;
			users: number;
		}
	>();
	readonly #refusals = new Signal<
		{ source: Moq.Origin.Reader; follow: boolean; paths: ReadonlySet<Moq.Path.Valid> } | undefined
	>(undefined);

	// The catalog as published, before renditions this consumer cannot use are dropped. Kept
	// separate so the effective catalog can be re-derived when a reference becomes reachable.
	//
	// Writes notify unconditionally. A manual catalog can be mutated in place, and the rerun that
	// delivers it lands inside the same flush, where a value-compare coalesces the write away and
	// strands the filtered copy on the previous contents.
	readonly #raw = new Signal<Catalog.Root | undefined>(undefined);

	// The include IDs the published catalog lists, notifying only when the set changes.
	readonly #includeIds: Getter<string[] | undefined>;

	// The include this root selects for each ID, kept across catalog updates so a new entry opens
	// only its own catalog. Its owner closes it once the entry is gone.
	readonly #children = new Map<string, { owner: Effect; child: BroadcastReader }>();
	readonly #included = new Signal<[string, BroadcastReader][]>([]);

	// Set only on an include: its broadcast resolves through the parent catalog's references,
	// so the two never resolve one path independently.
	readonly #resolve = new Signal<((effect: Effect) => Moq.Broadcast.Consumer | undefined) | undefined>(undefined);

	/**
	 * Whether the publisher finished the broadcast and nothing of it is left to play, while it is still
	 * there to read. @internal
	 */
	readonly drained: Getter<boolean>;
	/** Whether no later catalog is on its way: the publisher finished it, or the caller supplies it. @internal */
	readonly settled: Getter<boolean>;
	/** Whether the catalog read reached the track's live edge with no later published snapshot pending. @internal */
	readonly atEdge: Getter<boolean> = this.#atEdge;

	#signals: Effect;

	/** A caller opens a {@link Broadcast} instead. */
	protected constructor(wiring?: never);
	protected constructor(wiring?: Wiring) {
		if (!wiring) throw new TypeError("open a Broadcast instead");
		this.#signals = new Effect();
		this.#in = {
			...wiring,
			tail: wiring.tail ?? getter(true),
			sync: wiring.sync ?? NONE,
			starved: wiring.starved ?? getter(false),
		};
		this.in = { origin: wiring.origin, broadcast: wiring.broadcast ?? NONE };
		this.path = wiring.name;
		this.enabled = wiring.enabled;
		this.sync = this.#in.sync;

		// A finished archive can hand playback back to live even if its last snapshot was unsupported.
		this.drained = new Derived([this.#finished, this.#in.tail], (finished, tail) => finished && !tail);
		this.settled = new Derived([this.#finished, this.#manual], (finished, manual) => finished || manual);
		this.#includeIds = this.#signals.computed((effect) => Object.keys(effect.get(this.#raw)?.include ?? {}));

		this.#signals.run(this.#runBroadcast.bind(this));
		this.#signals.run(this.#runCatalog.bind(this));
		this.#signals.run(this.#runIncludes.bind(this));
		this.#signals.run(this.#runFiltered.bind(this));
		this.#signals.run(this.#runStatus.bind(this));
	}

	static {
		openReader = (wiring) => new BroadcastReader(wiring as never);
	}

	// Without a handle, the broadcast is offline only once a session could have announced it.
	// A connection holds the origin's announcements unsynced while it is not established, and
	// a bare origin has no session at all; either way nobody has answered yet.
	#runStatus(effect: Effect): void {
		const error = effect.get(this.#requestError) ?? effect.get(this.#catalogError);
		this.#out.error.set(error);
		if (error) {
			this.#out.status.set("error");
			return;
		}
		const progress = effect.get(this.#progress);
		if (progress !== "absent") {
			const finished = progress === "live" && effect.get(this.#finished);
			this.#out.status.set(status(progress, false, finished, finished && effect.get(this.#in.tail)));
			return;
		}

		// A disabled broadcast asks nobody, so there is no answer to wait for.
		if (!effect.get(this.#in.enabled)) {
			this.#out.status.set("offline");
			return;
		}

		// Nobody else can supply a broadcast the caller holds.
		if (this.#in.broadcast) {
			this.#out.status.set("offline");
			return;
		}

		const origin = effect.get(this.#in.origin);
		const discovery = origin && effect.get(origin.discovery);
		let connecting = discovery === undefined;
		// A session without discovery never announces, so there is nothing to wait for.
		if (origin && discovery === true) {
			const watch = this.#watchPath(effect, origin, effect.get(this.#in.name));
			// An exact announcement can sync before the follower delivers its handle.
			// A broader claim alone says nothing about this broadcast being live.
			connecting =
				!effect.get(watch.synced) ||
				(!effect.get(this.#resolve) &&
					effect.get(this.#in.follow) &&
					!effect.get(this.out.active) &&
					effect.get(watch.exact));
		}
		this.#out.status.set(status(progress, connecting, false, false));
	}

	// Omit unreachable renditions. Announcements can restore a rendition, and a new origin or
	// request mode can make a previously refused reference usable again.
	#runFiltered(effect: Effect): void {
		const raw = effect.get(this.#raw);
		const refusals = effect.get(this.#refusals);
		if (!raw) {
			this.#refusals.set(undefined);
			return;
		}

		const included: Included[] = [];
		for (const [id, child] of effect.get(this.#included)) {
			const listed = raw.include !== undefined && Object.hasOwn(raw.include, id);
			const catalog = effect.get(child.out.catalog);
			if (listed && catalog) included.push({ id, path: effect.get(child.path), catalog });
		}

		const source = effect.get(this.#in.origin);
		const applicable =
			refusals && refusals.source === source && refusals.follow === effect.get(this.#in.follow)
				? refusals
				: undefined;
		const retained = new Set<Moq.Path.Valid>();
		const base = effect.get(this.#in.name);
		const usable: Usable = (rel) => {
			const target = this.#relativeTarget(effect, rel);
			if (!target) return false;
			if (!target.local && applicable?.paths.has(target.path)) {
				retained.add(target.path);
				return false;
			}
			return true;
		};
		const catalog = withIncludes(raw, filterCatalog(raw, usable), base, included, usable);
		effect.set(this.#out.catalog, catalog);
		effect.set(this.#origin, effect.get(this.#rawOrigin));
		effect.set(this.#snapshot, effect.get(this.#rawSnapshot));
		// Only remember refusals for references the current catalog still lists.
		if (applicable !== refusals || (applicable && retained.size !== applicable.paths.size)) {
			this.#refusals.set(applicable && retained.size ? { ...applicable, paths: retained } : undefined);
		}
	}

	// Select every include the catalog lists, opening each one's catalog but none of its media. An
	// include never expands its own includes: each needs a selection of its own.
	#runIncludes(effect: Effect): void {
		const ids = new Set(effect.get(this.#resolve) ? [] : effect.get(this.#includeIds));
		for (const [id, { owner }] of this.#children) {
			if (ids.has(id)) continue;
			owner.close();
			this.#children.delete(id);
		}
		for (const id of ids) {
			if (this.#children.has(id)) continue;
			const owner = new Effect();
			this.#children.set(id, { owner, child: this.include(owner, id) });
		}
		this.#included.set([...this.#children].map(([id, { child }]) => [id, child]));
	}

	// Watch the announcements covering exactly `path`, shared by every caller asking about it
	// until the effect reruns. `covered` gates `relativeBroadcast`'s cross-broadcast refs:
	// announcements are prefix routes, so a route at "room/" covers "room/alice/cam.hang" without
	// naming it. That is how a rendition produced only on demand gets selected: its service claims
	// a covering prefix, and nothing announces the exact path until this subscribes. `synced` tells
	// `#runStatus` whether the broadcast's absence is known yet.
	#watchPath(effect: Effect, origin: Moq.Origin.Reader, path: Moq.Path.Valid): Coverage {
		let entry = this.#watches.get(path);
		if (!entry || entry.origin !== origin) {
			entry?.close();
			entry = { origin, ...watchCovered(origin, path), users: 0 };
			this.#watches.set(path, entry);
		}

		const held = entry;
		held.users += 1;
		effect.cleanup(() => {
			held.users -= 1;
			// Deferred, so a caller's rerun reuses the watch rather than closing and reopening it.
			queueMicrotask(() => {
				if (held.users > 0 || this.#watches.get(path) !== held) return;
				this.#watches.delete(path);
				held.close();
			});
		});
		return held;
	}

	#requestBroadcast(
		origin: Moq.Origin.Reader,
		path: Moq.Path.Valid,
		follow: boolean,
		refused: (error: Error) => void,
	): Moq.Origin.Requesting | Moq.Origin.Following | undefined {
		try {
			return follow ? origin.follow(path) : origin.request(path);
		} catch (error) {
			refused(toError(error));
			return undefined;
		}
	}

	// Share one origin request across callers reading the same referenced broadcast.
	#requestReference(
		effect: Effect,
		origin: Moq.Origin.Reader,
		path: Moq.Path.Valid,
		refused: (error: Error) => void,
	): Moq.Broadcast.Consumer | undefined {
		const follow = effect.get(this.#in.follow);
		let entry = this.#references.get(path);
		if (!entry || entry.origin !== origin || entry.follow !== follow) {
			entry?.request.close();
			this.#references.delete(path);
			const request = this.#requestBroadcast(origin, path, follow, refused);
			if (!request) return undefined;
			entry = { origin, follow, request, users: 0 };
			this.#references.set(path, entry);
		}

		const held = entry;
		held.users += 1;
		effect.cleanup(() => {
			held.users -= 1;
			// Deferred, so a caller's rerun reuses the request rather than closing and reopening it.
			queueMicrotask(() => {
				if (held.users > 0 || this.#references.get(path) !== held) return;
				this.#references.delete(path);
				held.request.close();
			});
		});
		return effect.get(held.request.active);
	}

	// The origin owns restart following; mirror its current handle and terminal refusal.
	#runBroadcast(effect: Effect): void {
		const enabled = effect.get(this.#in.enabled);
		if (!enabled) return;

		const resolve = effect.get(this.#resolve);
		if (resolve) {
			effect.set(this.#out.active, resolve(effect), undefined);
			return;
		}

		if (this.#in.broadcast) {
			const held = effect.get(this.#in.broadcast);
			if (held && effect.get(held.closed) === undefined) effect.set(this.#out.active, held, undefined);
			return;
		}

		const name = effect.get(this.#in.name);
		const origin = effect.get(this.#in.origin);
		if (!origin) return;

		const follow = effect.get(this.#in.follow);

		const request = this.#requestBroadcast(origin, name, follow, (error) =>
			effect.set(this.#requestError, error, undefined),
		);
		if (!request) return;
		effect.cleanup(() => request.close());
		let resolved = false;
		effect.run((nested) => {
			const active = nested.get(request.active);
			if (active) resolved = true;
			nested.set(this.#out.active, active, undefined);
		});
		effect.run((nested) => {
			const closed = nested.get(request.closed);
			if (!closed) return;
			// A follower outlives its identities, so only a refusal ends it. A plain request
			// ends with its accepted identity losing its route, which reads as offline rather
			// than an error.
			const offline = !follow && resolved && NetError.retry(closed) === NetError.Retry.Reroute;
			if (!offline) nested.set(this.#requestError, closed, undefined);
		});
	}

	#runCatalog(effect: Effect): void {
		const enabled = effect.get(this.#in.enabled);
		if (!enabled) return;

		// Even a manual catalog is unplayable once the origin refuses its media. `#runBroadcast`
		// clears the error on a fresh request, and this run's cleanup drops back to "absent".
		if (effect.get(this.#requestError)) {
			effect.set(this.#progress, "error", "absent");
			return;
		}
		effect.cleanup(() => this.#progress.set("absent"));

		const catalogFormat = effect.get(this.#in.catalogFormat);
		const name = effect.get(this.#in.name);
		// Explicit override beats name-derived auto-detection. When neither is
		// set we fall back to the default, keeping legacy names that have no
		// extension working.
		const format: CatalogFormat = catalogFormat ?? Catalog.detectFormat(name) ?? Catalog.DEFAULT_FORMAT;

		if (format === "manual") {
			effect.set(this.#manual, true, false);
			// Parse the caller-supplied catalog into the effective output with the same schema and
			// checks as a fetched one, minus the throw: this runs in the effect body, where an
			// exception would surface as an unhandled error.
			const catalog = effect.get(this.#in.catalog);
			let accepted: Catalog.Root | undefined;
			let status: Progress = "loading";
			try {
				accepted =
					catalog &&
					Catalog.checkResolvable(Catalog.checkRenditions(Catalog.RootSchema.parse(catalog)), name);
				if (accepted) status = catalogStatus(name, accepted, catalog);
			} catch (err) {
				if (err instanceof Catalog.UnsupportedVersion) status = "unsupported";
				else {
					status = "error";
					effect.set(this.#catalogError, toError(err), undefined);
				}
				console.error("rejecting catalog", name, err);
			}
			this.#raw.set(accepted, true);
			this.#atEdge.set(true);
			// A catalog that does not vary along the timeline holds at every origin.
			effect.run((inner) => {
				const sync = inner.get(this.#in.sync);
				const origin = sync && inner.get(sync.origin);
				if (origin && !origin.pending) this.#place({ ...origin });
			});
			effect.cleanup(() => {
				this.#raw.set(undefined, true);
				this.#place(undefined);
				this.#atEdge.set(false);
			});
			this.#progress.set(status);
			return;
		}

		const broadcast = effect.get(this.out.active);
		// A withdrawn handle can close before its removal propagates through the active signal.
		if (!broadcast || effect.get(broadcast.closed) !== undefined) return;

		this.#progress.set("loading");

		// The snapshot outlives a clean end of the catalog track, so it clears with this run.
		effect.cleanup(() => {
			this.#raw.set(undefined);
			this.#place(undefined);
			this.#finished.set(false);
			this.#atEdge.set(false);
		});

		// The hang catalog is one snapshot per group, read via @moq/json compressed or not; MSF stays on
		// its own one-blob-per-group fetch.
		const track = broadcast.track(format === "hang" ? Catalog.TRACK : "catalog");
		const latest = (scope: Effect, origin?: Origin) =>
			format === "hang" ? readLatest(scope, track, origin) : readMsf(scope, track, name, origin);
		const timeline = format === "hang" ? hangTimeline : msfTimeline(name);
		// Each seek or mode change, or another clock, reads the catalog again at its origin. The catalog
		// it left stays until the read at the new origin replaces it.
		effect.run((scope) => {
			const sync = scope.get(this.#in.sync);
			if (!sync) {
				scope.cleanup(() => {
					this.#finished.set(false);
					this.#atEdge.set(false);
				});
				this.#readCatalog(scope, name, format, latest(scope));
				return;
			}
			const origin = scope.get(sync.origin);
			if (origin.pending) return;
			const dvr = scope.get(sync.mode) === "dvr";
			scope.cleanup(() => {
				this.#finished.set(false);
				this.#atEdge.set(false);
			});
			const reads = dvr
				? readHistory(scope, track, {
						sync,
						origin,
						starved: this.#in.starved,
						timeline,
						latest: () => latest(scope, origin),
					})
				: latest(scope, origin);
			const probeEdge = dvr
				? (signal: AbortSignal, group: bigint) => probeAtEdge(signal, track, format, group)
				: undefined;
			this.#readCatalog(scope, name, format, reads, probeEdge);
		});
	}

	// Note the origin the next raw catalog was read at, as a new snapshot.
	#place(origin: Origin | undefined): void {
		this.#rawOrigin.set(origin);
		this.#rawSnapshot.set(origin && ++applied);
	}

	// Apply each catalog `reads` yields until it ends or `scope` reruns, which leaves its catalog to the
	// read replacing it.
	#readCatalog(
		scope: Effect,
		name: Path.Valid,
		format: CatalogFormat,
		reads: Reads,
		probeEdge?: (signal: AbortSignal, group: bigint) => Promise<boolean>,
	): void {
		const abort = scope.abort;
		let edgeProbe: AbortController | undefined;
		scope.cleanup(() => edgeProbe?.abort());
		scope.spawn(async () => {
			let status: Progress = "absent";
			let received = false;
			let finished = false;
			try {
				for (;;) {
					const next = (await scope.race([reads.next()]))?.value;
					if (abort.aborted) return;
					// A finished catalog means the publisher ended the broadcast. It keeps serving its tail
					// until it closes or is withdrawn, which reruns this, so keep playing it, and read
					// offline once `tail` has nothing left. One that ended empty has nothing to play.
					if (!next) {
						finished = received;
						this.#finished.set(finished);
						break;
					}
					received = true;
					const update = next.catalog;
					edgeProbe?.abort();
					edgeProbe = undefined;

					console.debug("received catalog", format, this.#in.name.peek(), update);

					const nextStatus = catalogStatus(name, update);
					this.#raw.set(Catalog.checkResolvable(Catalog.checkRenditions(update), name), true);
					if (next.origin) this.#place(next.origin);
					this.#atEdge.set(next.edge ?? false);
					this.#progress.set(nextStatus);
					if (nextStatus === "unsupported" && !next.edge && next.group !== undefined && probeEdge) {
						const group = next.group;
						const probe = new AbortController();
						edgeProbe = probe;
						const onAbort = () => probe.abort();
						abort.addEventListener("abort", onAbort, { once: true });
						void probeEdge(probe.signal, group)
							.then((atEdge) => {
								if (probe.signal.aborted || edgeProbe !== probe) return;
								if (atEdge) this.#atEdge.set(true);
							})
							.catch(() => {})
							.finally(() => abort.removeEventListener("abort", onAbort));
					}
				}
			} catch (err) {
				// The broadcast leaving, or the session carrying it, is no fault of the catalog.
				if (err instanceof NetError.Stream || NetError.retry(err) !== NetError.Retry.Never) {
					console.debug("catalog subscription ended", this.#in.name.peek(), err);
				} else {
					console.error("error fetching catalog", this.#in.name.peek(), err);
					if (err instanceof Catalog.UnsupportedVersion) status = "unsupported";
					else if (!abort.aborted) {
						status = "error";
						this.#catalogError.set(toError(err));
						// A seek or mode switch reads again, so go back to loading along with the error, unless
						// the broadcast was reset first.
						scope.cleanup(() => {
							this.#catalogError.set(undefined);
							if (this.#progress.peek() === "error") this.#progress.set("loading");
						});
					}
				}
			} finally {
				edgeProbe?.abort();
				edgeProbe = undefined;
				if (!finished && !abort.aborted) {
					this.#raw.set(undefined);
					this.#place(undefined);
					this.#atEdge.set(false);
					this.#progress.set(status);
				}
			}
		});
	}

	// Where a rendition's `broadcast` reference points once resolved and gated on the announcement
	// stream, or `undefined` when it names nothing consumable right now. Playback and rendition
	// selection both go through this so they cannot disagree about what is reachable.
	#relativeTarget(effect: Effect, rel: Path.Relative | undefined): RelativeTarget | undefined {
		if (!rel) return { local: true };

		const base = effect.get(this.#in.name);
		const resolved = Path.tryResolve(base, rel);
		if (resolved === undefined) {
			console.warn(
				"ignoring rendition: broadcast reference escapes the root or exceeds the path limits",
				base,
				rel,
			);
			return undefined;
		}

		// A reference that walks back to the catalog's own broadcast is served by the
		// catalog broadcast itself, avoiding a duplicate subscription on the same path.
		if (resolved === base) return { local: true };

		// Only the broadcast the caller holds is reachable without an origin.
		if (this.#in.broadcast) return undefined;

		const origin = effect.get(this.#in.origin);
		// Nothing to ask yet. `relativeBroadcast` still bails on the missing origin, and this
		// keeps a reconnect from briefly hiding every cross-broadcast rendition from selection.
		if (!origin) return { local: false, path: resolved };

		// Without an announcement gate (disabled, or no session supports discovery),
		// resolve blind rather than waiting for an announcement that never comes. With the
		// gate, only report the path usable once it is announced: the request then resolves
		// from the table, never blind.
		if (effect.get(this.#in.follow) && effect.get(origin.discovery) !== false) {
			if (!effect.get(this.#watchPath(effect, origin, resolved).covered)) return undefined;
		}

		return { local: false, path: resolved };
	}

	/**
	 * Resolve the `Moq.Broadcast.Consumer` that publishes a given track.
	 *
	 * If `rel` is set (a rendition's catalog `broadcast` field), treat it as a path
	 * relative to this broadcast's name and consume the resolved broadcast on the same
	 * connection. Otherwise return the catalog's own active broadcast.
	 *
	 * Returns `undefined` for a reference that walks above the root: hang requires such a
	 * rendition to be ignored, since clamping at the root would point it at an unrelated
	 * broadcast.
	 *
	 * The consumer is scoped to the caller's `effect` (closed on its next run), so a
	 * reference resolves lazily and reacts to `enabled` / connection / announcement
	 * changes exactly like the catalog broadcast.
	 *
	 * @internal
	 */
	relativeBroadcast(effect: Effect, rel: Path.Relative | undefined): Moq.Broadcast.Consumer | undefined {
		return this.#relativeBroadcast(effect, rel);
	}

	#relativeBroadcast(
		effect: Effect,
		rel: Path.Relative | undefined,
		child?: BroadcastReader,
	): Moq.Broadcast.Consumer | undefined {
		const target = this.#relativeTarget(effect, rel);
		if (!target) return undefined;
		if (target.local) return effect.get(this.out.active);

		if (!effect.get(this.#in.enabled)) return undefined;

		const source = effect.get(this.#in.origin);
		if (!source) return undefined;
		const path = target.path;
		const reject = (error: Error) => {
			if (child) {
				effect.set(child.#requestError, error, undefined);
				return;
			}
			const follow = this.#in.follow.peek();
			const previous = this.#refusals.peek();
			const paths = previous?.source === source && previous.follow === follow ? previous.paths : undefined;
			if (paths?.has(path)) return;
			this.#refusals.set({ source, follow, paths: new Set([...(paths ?? []), path]) });
			console.warn("broadcast reference refused", path, error);
		};
		return this.#requestReference(effect, source, path, reject);
	}

	/**
	 * Read a whole include on its own, opening its catalog only while the caller owns this effect.
	 *
	 * `out.catalog` already lists every include's renditions; this reads one include's catalog
	 * as its own broadcast, such as to play it apart from the root. The child tracks
	 * the catalog entry and resolves through this broadcast's `relativeBroadcast`, sharing
	 * its request: while following announcements it follows the include's restarts, and
	 * otherwise it requests the first identity once. An absent entry leaves the child disabled,
	 * and an unavailable include reads as offline. Its rendition IDs are its own catalog's, and it never
	 * expands its own includes.
	 *
	 * ```ts
	 * effects.run((effect) => {
	 *   const child = broadcast.include(effect, "alice");
	 *   const source = new Video.Source({ broadcast: child });
	 *   effect.cleanup(() => source.close());
	 *   // Feed source into a decoder as with any broadcast.
	 * });
	 * ```
	 */
	include(effect: Effect, id: string): BroadcastReader {
		// Each computed notifies only on a real change, so an update that leaves the child's path
		// alone (such as a new `version`) never restarts its catalog.
		const entry = effect.computed((run) => {
			// The published catalog, since the effective one is derived from this include's own.
			const include = run.get(this.#raw)?.include;
			return include && Object.hasOwn(include, id) ? include[id] : undefined;
		});
		const name = effect.computed((run) => {
			// An empty reference is present: it names the catalog's own broadcast.
			const selected = run.get(entry);
			return selected && Path.tryResolve(run.get(this.#in.name), selected.broadcast);
		});
		const enabled = effect.computed((run) => run.get(entry) !== undefined);
		const child = openReader({
			origin: this.#in.origin,
			broadcast: this.#in.broadcast,
			name: new Derived([name], (name) => name ?? Path.empty()),
			enabled: new Derived([enabled], (enabled) => enabled === true),
			follow: this.#in.follow,
			catalogFormat: NONE,
			catalog: NONE,
		});
		child.#resolve.set((run) => {
			const selected = run.get(entry);
			return selected && this.#relativeBroadcast(run, selected.broadcast, child);
		});
		effect.cleanup(() => child.close());
		return child;
	}

	/** Stop and release everything this holds. */
	close() {
		this.#signals.close();
		for (const entry of this.#references.values()) entry.request.close();
		this.#references.clear();
		for (const entry of this.#watches.values()) entry.close();
		this.#watches.clear();
		for (const { owner } of this.#children.values()) owner.close();
		this.#children.clear();
	}
}

function toError(err: unknown): Error {
	return err instanceof Error ? err : new Error(String(err));
}

// A setting nothing drives.
const NONE: Getter<undefined> = new Signal(undefined);

/**
 * A broadcast you open and control: resolve it by name over a connection or an origin, or read one
 * you already hold, then read its catalog.
 *
 * @example
 * ```ts
 * import { Broadcast } from "@moq/watch";
 * import { type Connection, Path } from "@moq/net";
 * declare const connection: Connection;
 * const broadcast = new Broadcast({ connection, name: Path.from("alice.hang") });
 * broadcast.enabled.set(false); // Every setting is a Signal: write it any time.
 * // Call broadcast.close() when done.
 * ```
 */
export class Broadcast extends BroadcastReader implements Readonly<BroadcastControls> {
	/** Whether to download the broadcast. */
	declare readonly enabled: Signal<boolean>;
	/** The broadcast name. See {@link BroadcastControls.name}, and `path` for the one in use. */
	readonly name: Signal<Moq.Path.Valid>;
	/** Whether to follow the broadcast's announcements. See {@link BroadcastControls.follow}. */
	readonly follow: Signal<boolean>;
	/** The catalog format to read, or undefined to detect it from the name. */
	readonly catalogFormat: Signal<CatalogFormat | undefined>;
	/** The manual catalog. See {@link BroadcastControls.catalog} for updating parsed catalogs. */
	readonly catalog: Signal<Catalog.Root | undefined>;

	constructor(props: BroadcastProps) {
		const { origin, broadcast, held } = resolveFrom(props);
		const name = Signal.from(props.name ?? Path.empty());
		const follow = Signal.from(props.follow ?? true);
		const enabled = Signal.from(props.enabled ?? true);
		const catalogFormat = Signal.from(props.catalogFormat);
		const catalog = Signal.from(props.catalog);
		const wiring: Wiring = {
			origin,
			broadcast: held ? broadcast : undefined,
			name: held ? new Derived([broadcast], (broadcast) => broadcast?.path ?? Path.empty()) : name,
			enabled,
			follow,
			catalogFormat,
			catalog,
			...props.playout,
		};
		super(wiring as never);
		this.name = name;
		this.follow = follow;
		this.catalogFormat = catalogFormat;
		this.catalog = catalog;
	}
}

// Check the parsed maps before filtering by reachability. Even an unannounced entry is readable.
function catalogStatus(name: Moq.Path.Valid, root: Catalog.Root, manual?: Catalog.Root): "live" | "unsupported" {
	// Revalidating an already parsed manual catalog creates fresh maps without its skip records.
	const skipped = Catalog.skipped(root) ?? (manual && Catalog.skipped(manual));
	if (!skipped) return "live";
	console.warn("catalog entries need moq-hang draft", skipped.version, "to read", name, skipped);

	const sections = [
		root.video?.renditions,
		root.audio?.renditions,
		root.text?.renditions,
		root.thumbnail?.renditions,
		root.json?.tracks,
		root.binary?.tracks,
		root.include,
	];
	return sections.some((entries) => entries && Object.keys(entries).length > 0) ? "live" : "unsupported";
}
