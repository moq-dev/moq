import { rotateDimensions } from "@moq/browser/video";
import { Duration, now } from "@moq/clock";
import { Report, Stats } from "@moq/hang";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Moq from "@moq/net";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal, type SignalInputs } from "@moq/signals";
import { CatalogProducer, serveCatalog } from "./catalog.ts";
import { type Destination, type DestinationInput, destination } from "./destination.ts";
import { asError } from "./error.ts";
import { end, type Identity, identity, type Listing, Publication, type Slot } from "./publication.ts";
import type { Kind, Rendition, RenditionInfo } from "./rendition.ts";
import { makeRendition } from "./rendition-internal.ts";
import { thumbnail } from "./video/thumbnail.ts";

// The refresh video tracks advertise: a joiner forces a keyframe once a group's deltas outweigh
// twice its keyframe. Matches moq-video's capture `REFRESH`; see it for the measurements.
const VIDEO_REFRESH = { ratio: 2 };

/**
 * Signals the broadcast reads: where it publishes, plus what a capture reports about its picture.
 * Whoever owns the backing Signal does the writing.
 */
export type BroadcastInput = DestinationInput & {
	/**
	 * The captured picture size, shared by all video renditions. Usually wired from a
	 * Video.Capture's `display` output. The catalog display swaps it for a quarter-turn `rotation`,
	 * since it is the size to render at. Omitted from the catalog when undefined.
	 */
	display: Getter<
		| {
				/** The width in pixels. */
				width: number;
				/** The height in pixels. */
				height: number;
		  }
		| undefined
	>;

	/**
	 * Clockwise video rotation in degrees. Usually wired from a Video.Capture's `rotation` output.
	 * Catalog video-section metadata.
	 */
	rotation: Getter<number>;
};

/** The broadcast's writable settings: set one any time, or pass a Signal to share it. */
export type BroadcastControls = {
	/** Whether to create the broadcast. Defaults to true. */
	enabled: Signal<boolean>;

	/**
	 * Whether to announce the broadcast. Defaults to true. Until it is announced nobody can
	 * see or subscribe to it. The flip rather than a gate on creating it: tracks can be
	 * populated while this is false, then announced once ready. The catalog is served from the
	 * first announce, so its first snapshot is the one current at announce time.
	 * Turning it off withdraws the route, and turning it back on continues the same stream.
	 */
	announce: Signal<boolean>;

	/** The broadcast name. */
	name: Signal<Moq.Path.Valid>;

	/** Whether the video should be flipped horizontally on playback. Catalog video-section metadata. */
	flip: Signal<boolean>;

	/**
	 * How long, in milliseconds, a superseded group of this broadcast's media tracks stays fresh,
	 * so a fetch can still reach it. Declared on every media track we accept; see
	 * {@link Container.trackInfo}. Omitted (`undefined`) is `Container.MAX_AGE`, 30 seconds,
	 * sized so a segmented egress (HLS/DASH) can serve a full playlist window; `null` sets no
	 * publisher limit. The catalog and HLS record tracks keep `@moq/net`'s zero default.
	 *
	 * A freshness bound, not a delivery budget, so lowering it does not reduce latency: it only
	 * shortens how far back a fetch can reach. A track's max age is fixed when it is created,
	 * so changing this publishes a new network broadcast.
	 */
	maxAge: Signal<Duration | null | undefined>;

	/**
	 * Whether to publish a stats track and name it in the catalog's `stats` section. Defaults to
	 * false. The track reports each rendition's {@link Rendition.stats} under its ID, plus the
	 * connection's transport counters and PROBE round-trip time, about once a second while someone subscribes.
	 */
	stats: Signal<boolean>;

	/**
	 * Where viewers may publish feedback, relative to the broadcast as a rendition's `broadcast`
	 * reference is: from `room/live`, `viewers` is `room/viewers`. Sets the catalog's `echo` section,
	 * which solicits it; undefined (the default) solicits none. A path that walks above the root from
	 * the broadcast name is left out of the catalog with a warning, since every viewer would refuse it.
	 *
	 * @deprecated 0.23.0 replaces `.echo` broadcasts with `feedbackPath` over `LISTEN`/`PUBLISH`.
	 */
	echoPath: Signal<Moq.Path.Relative | undefined>;

	/** Offer JPEG stills on demand from the first enabled video encoder. Defaults to true. */
	thumbnail: Signal<boolean>;

	/** Which renditions wait for a subscriber before encoding. Defaults to `"retain"`. */
	onDemand: Signal<OnDemand>;
};

/** Constructor options for {@link Broadcast}: where to publish, the capture's wires, and the settings. */
export type BroadcastProps = Destination &
	Inputs<Omit<BroadcastInput, keyof DestinationInput>> &
	SignalInputs<BroadcastControls>;

/** Signals the broadcast derives. */
export type BroadcastOutput = {
	/**
	 * The underlying network broadcast, recreated when the name, enabled state, or maxAge changes,
	 * and is `undefined` in between. It lives in the origin rather than any session, so it spans
	 * reconnects. Exposed so an application can serve its own tracks alongside the built-in
	 * catalog/audio/video, e.g. `active.createTrack("meta.json")` plus a matching `catalog` section.
	 * Names under a rendition's ID (`video/1`) are reserved for that rendition's replacement tracks.
	 * Reacquire it via an effect, since a rename swaps in a fresh producer.
	 */
	active: Getter<Moq.Broadcast.Producer | undefined>;

	/**
	 * The catalog's `sync.interval` the current network broadcast declared: the longest group any
	 * video or audio rendition promised when media was first listed. Fixed for the network
	 * broadcast, so an encoder holds its groups within it. Undefined until declared.
	 */
	join: Getter<Duration | undefined>;

	/**
	 * The registered renditions keyed by catalog ID, replaced on every registration and removal.
	 * Read-only views: their producers keep writing config and stats and own their teardown.
	 */
	renditions: Getter<ReadonlyMap<string, RenditionInfo>>;

	/**
	 * Why the broadcast or one of its renditions stopped: the first failure still standing, or undefined
	 * while everything is healthy. The other renditions keep publishing; read each one's `error` in
	 * {@link renditions} to tell them apart, and retry through its producer, such as an encoder's `retry()`.
	 */
	error: Getter<Error | undefined>;
};

/**
 * Which renditions wait for a subscriber before encoding. Capture stays open in every mode.
 *
 * - `"off"`: every rendition encodes continuously.
 * - `"retain"`: audio retains raw PCM until subscribed, then encodes from it; video and text
 *   encode continuously.
 * - `"all"`: audio retains, and video and text also wait for a subscriber, losing their
 *   unsubscribed past.
 *
 * Retained audio keeps raw history up to the broadcast's `maxAge`, or 30 seconds when it is `null`.
 */
export type OnDemand = "off" | "retain" | "all";

// The longest group among the video and audio renditions, the catalog's `sync.interval`: the
// promise that every one starts a group at least that often. Undefined while none declares one, so a
// later listing tries again; it reads every hint until then, since none is fixed yet.
function longestGroup(effect: Effect, renditions: ReadonlyMap<string, Rendition<unknown>>): Catalog.U53 | undefined {
	let longest: number | undefined;
	for (const rendition of renditions.values()) {
		if (rendition.kind === "text") continue;
		const hint = effect.get(rendition.join);
		if (hint === undefined || hint.isZero()) continue;
		longest = Math.max(longest ?? 0, Math.ceil(hint.asMillis()));
	}
	return longest === undefined ? undefined : Catalog.u53(longest);
}

/**
 * A published broadcast: the network broadcast plus a catalog producer and its rendition tracks.
 *
 * Register renditions with {@link video} / {@link audio}; each returns a {@link Rendition} whose
 * producer (usually an encoder) fills the catalog config and encodes into its track.
 * The broadcast owns only its own network/catalog wiring, so {@link close} does not close the
 * renditions' producers.
 *
 * @example
 * ```ts
 * import { Broadcast } from "@moq/publish";
 * import { type Connection, Path } from "@moq/net";
 * declare const connection: Connection;
 * const broadcast = new Broadcast({ connection, name: Path.from("alice.hang") });
 * // Call broadcast.close() when publishing ends.
 * ```
 */
export class Broadcast implements Readonly<BroadcastControls> {
	/** The catalog track name served to subscribers. */
	static readonly CATALOG_TRACK = Catalog.TRACK;

	/** The wired inputs, read-only. */
	readonly in: Readonlys<BroadcastInput>;

	/** Whether to create the broadcast. See {@link BroadcastControls.enabled}. */
	readonly enabled: Signal<boolean>;
	/** Whether to announce the broadcast. See {@link BroadcastControls.announce}. */
	readonly announce: Signal<boolean>;
	/** The broadcast name. */
	readonly name: Signal<Moq.Path.Valid>;
	/** Whether the video should be flipped horizontally on playback. */
	readonly flip: Signal<boolean>;
	/** How long a superseded media group stays fetchable. See {@link BroadcastControls.maxAge}. */
	readonly maxAge: Signal<Duration | null | undefined>;
	/** Whether to publish a stats track. See {@link BroadcastControls.stats}. */
	readonly stats: Signal<boolean>;
	/**
	 * Where viewers may publish feedback. See {@link BroadcastControls.echoPath}.
	 *
	 * @deprecated 0.23.0 replaces `.echo` broadcasts with `feedbackPath` over `LISTEN`/`PUBLISH`.
	 */
	readonly echoPath: Signal<Moq.Path.Relative | undefined>;
	/** Whether to offer JPEG stills on demand. */
	readonly thumbnail: Signal<boolean>;
	/** Which renditions wait for a subscriber before encoding. See {@link OnDemand}. */
	readonly onDemand: Signal<OnDemand>;

	/**
	 * The catalog, editable at any time regardless of whether anyone is subscribed. The base
	 * `video`/`audio` sections and `sync.interval` are folded from the registered renditions (see
	 * {@link Rendition.join}); an application adds its own
	 * root sections (e.g. `scte35`) by locking it too.
	 */
	readonly catalog = new CatalogProducer();

	// Replaced on add/remove so signal subscribers see every registry change.
	readonly #renditions = new Signal<ReadonlyMap<string, Rendition<unknown>>>(new Map());

	readonly #out = {
		active: new Signal<Moq.Broadcast.Producer | undefined>(undefined),
		join: new Signal<Duration | undefined>(undefined),
		// Every Rendition is the RenditionInfo of its own kind, which the map's erased config hides.
		renditions: this.#renditions as Getter<ReadonlyMap<string, RenditionInfo>>,
	};

	/** The derived outputs, read-only. */
	readonly out: Readonlys<BroadcastOutput>;

	// The writable signals backing each Rendition's read-only `track` and `slot`, keyed by name.
	// A static network track is exposed here while it is open. On-demand gates non-audio tracks
	// on a subscriber; audio keeps its handle so it can buffer PCM across demand changes.
	// The slot is the current publication's, while there is one.
	readonly #handles = new Map<
		string,
		{ track: Signal<Moq.Track.Producer | undefined>; slot: Signal<Slot | undefined> }
	>();

	// The renditions of the current network broadcast, undefined while there is none.
	readonly #publication = new Signal<Publication | undefined>(undefined);

	// Each catalog ID in the latest catalog fold, which seeds a new network broadcast's publication.
	#listed = new Map<string, Listing>();
	readonly #thumbnailNames = new Set<string>();

	// Why the origin refused the current name.
	readonly #refused = new Signal<Error | undefined>(undefined);

	readonly #started = now();
	#signals = new Effect();

	constructor(props: BroadcastProps) {
		this.in = {
			...destination(props),
			display: getter(props.display),
			rotation: getter(props.rotation ?? 0),
		};
		this.enabled = Signal.from(props.enabled ?? true);
		this.announce = Signal.from(props.announce ?? true);
		this.name = Signal.from(props.name ?? Moq.Path.empty());
		this.flip = Signal.from(props.flip ?? false);
		this.maxAge = Signal.from(props.maxAge);
		this.stats = Signal.from(props.stats ?? false);
		this.echoPath = Signal.from(props.echoPath);
		this.thumbnail = Signal.from(props.thumbnail ?? true);
		this.onDemand = Signal.from<OnDemand>(props.onDemand ?? "retain");

		this.out = {
			...this.#out,
			error: this.#signals.computed((effect) => {
				const refused = effect.get(this.#refused);
				if (refused) return refused;
				for (const rendition of effect.get(this.#renditions).values()) {
					const error = effect.get(rendition.error);
					if (error) return error;
				}
				return undefined;
			}),
		};

		this.#signals.run(this.#runCatalog.bind(this));
		this.#signals.run(this.#runEcho.bind(this));
		this.#signals.run(this.#run.bind(this));

		const device = this.#signals.computed((effect) => {
			if (!effect.get(this.thumbnail)) return;
			for (const rendition of effect.get(this.#renditions).values()) {
				const capture = rendition.capture && effect.get(rendition.capture);
				if (capture) return capture;
			}
			return undefined;
		});
		let revision = 0;
		this.#signals.run((effect) => {
			const active = effect.get(this.out.active);
			const capture = effect.get(device);
			if (!active || !capture) return;
			const taken = this.#reserved();
			let name: string;
			do {
				name = `thumbnail/${++revision}`;
			} while (taken.has(name) || this.#thumbnailNames.has(name));
			this.#thumbnailNames.add(name);
			thumbnail(effect, active, this.catalog, capture, effect.get(this.in.rotation), effect.get(this.flip), name);
		});
	}

	/**
	 * Register a video rendition under a full track name (e.g. `"video/hd"`). Throws if the name is taken.
	 *
	 * Its track advertises a refresh ratio, so its producer opens a group with a keyframe whenever
	 * `track.demand().refresh` asks for one, as the video `Encoder` does.
	 */
	video(name: string): Rendition<Catalog.VideoConfig> {
		return this.#register<Catalog.VideoConfig>(name, "video");
	}

	/** Register an audio rendition under a full track name (e.g. `"audio/data"`). Throws if the name is taken. */
	audio(name: string): Rendition<Catalog.AudioConfig> {
		return this.#register<Catalog.AudioConfig>(name, "audio");
	}

	/**
	 * Register a text (caption/subtitle) rendition under a full track name (e.g. `"captions/en"`).
	 * Throws if the name is taken.
	 *
	 * Set the returned rendition's `config` to a {@link Catalog.TextConfig}, then write one cue per
	 * group into its `track` with `Hang.Container.Legacy.Producer` (each cue is a keyframe, so it opens
	 * its own group). See the module docs for the cue framing. Call the producer's `cut` with the last
	 * cue's end before closing the broadcast, which resets a group still open. Stamp cues with `MediaClock.now()` in
	 * microseconds, the broadcast clock the catalog advertises.
	 */
	text(name: string): Rendition<Catalog.TextConfig> {
		return this.#register<Catalog.TextConfig>(name, "text");
	}

	#register<C>(name: string, kind: Kind): Rendition<C> {
		if (this.#renditions.peek().has(name)) {
			throw new Error(`rendition already registered: ${name}`);
		}
		const publication = this.#publication.peek();
		publication?.check(name, kind);
		publication?.take(name);

		const handle = {
			track: new Signal<Moq.Track.Producer | undefined>(undefined),
			slot: new Signal<Slot | undefined>(undefined),
		};
		this.#handles.set(name, handle);

		// The slot is the one its producer fills, so it holds this rendition's config.
		const slot = handle.slot as Getter<Slot<C> | undefined>;
		const rendition = makeRendition<C>(name, kind, handle.track, slot, () => this.#unregister(name));
		this.#renditions.update((renditions) => new Map(renditions).set(name, rendition as Rendition<unknown>));

		return rendition;
	}

	#unregister(name: string): void {
		const handle = this.#handles.get(name);
		if (handle) {
			// The network track stays with the broadcast, so registering the name again continues it.
			this.#publication.peek()?.leave(name);
			handle.track.set(undefined);
			handle.slot.set(undefined);
			this.#handles.delete(name);
		}

		this.#renditions.update((renditions) => {
			if (!renditions.has(name)) return renditions;
			const next = new Map(renditions);
			next.delete(name);
			return next;
		});
	}

	// Keep the base catalog sections in sync with the registered renditions, leaving extension sections
	// alone. A section with zero defined configs is deleted.
	#runCatalog(effect: Effect) {
		const enabled = effect.get(this.enabled);
		const renditions = effect.get(this.#renditions);
		const publication = effect.get(this.#publication);
		if (publication) effect.get(publication.renames);

		const video: Record<string, Catalog.VideoConfig> = Object.create(null);
		const audio: Record<string, Catalog.AudioConfig> = Object.create(null);
		const text: Record<string, Catalog.TextConfig> = Object.create(null);
		const listed = new Map<string, Listing>();
		const served: [Rendition<unknown>, string, Identity][] = [];

		for (const rendition of renditions.values()) {
			const source = enabled ? effect.get(rendition.config) : undefined;
			if (source === undefined) continue;
			// The rendition's media is this broadcast's own track, so its config can't point elsewhere.
			const target = source as { broadcast?: string; track?: string };
			if (target.broadcast !== undefined || target.track !== undefined) {
				throw new Error(`rendition ${rendition.name} config sets broadcast or track, which the broadcast owns`);
			}
			const media = identity(rendition.kind, source);
			listed.set(rendition.name, { kind: rendition.kind, identity: media });
			const track = publication?.name(rendition, media) ?? rendition.name;
			served.push([rendition, track, media]);
			const config = track !== rendition.name ? { ...(source as object), track } : source;

			if (rendition.kind === "video") {
				video[rendition.name] = config as Catalog.VideoConfig;
			} else if (rendition.kind === "audio") {
				audio[rendition.name] = config as Catalog.AudioConfig;
			} else {
				text[rendition.name] = config as Catalog.TextConfig;
			}
		}

		const display = effect.get(this.in.display);
		const flip = effect.get(this.flip);
		const rotation = effect.get(this.in.rotation);

		// Fixed by the first listing of video or audio, since an export numbers segments on it.
		if (
			publication &&
			publication.join === undefined &&
			Object.keys(video).length + Object.keys(audio).length > 0
		) {
			publication.join = longestGroup(effect, renditions);
		}
		const join = publication?.join;
		this.#out.join.set(join === undefined ? undefined : Duration.millis(join));

		this.catalog.mutate((catalog) => {
			if (join !== undefined) {
				catalog.sync = { ...catalog.sync, interval: join };
			} else if (catalog.sync) {
				delete catalog.sync.interval;
			}

			if (Object.keys(video).length > 0) {
				const section: Catalog.Video = { renditions: video };
				// display is optional in the schema, so it gates only itself, not the whole section.
				if (display) {
					const { width, height } = rotateDimensions(display, rotation);
					section.display = { width: Catalog.u53(width), height: Catalog.u53(height) };
				}
				if (flip) section.flip = true;
				if (rotation) section.rotation = rotation;
				catalog.video = section;
			} else {
				delete catalog.video;
			}

			if (Object.keys(audio).length > 0) {
				catalog.audio = { renditions: audio };
			} else {
				delete catalog.audio;
			}

			if (Object.keys(text).length > 0) {
				catalog.text = { renditions: text };
			} else {
				delete catalog.text;
			}
		});
		this.#listed = listed;

		// Only once the catalog holds them, so the track loop never ends a track the catalog still lists.
		if (publication) for (const [rendition, track, media] of served) publication.commit(rendition, track, media);
	}

	// Solicit feedback in the catalog's `echo` section. A path above the root names no broadcast, and a
	// viewer refuses the whole catalog for it, so it is left out instead.
	#runEcho(effect: Effect) {
		const path = effect.get(this.echoPath);
		if (path === undefined) return;
		const name = effect.get(this.name);
		if (Moq.Path.tryResolve(name, path) === undefined) {
			console.warn(
				`not soliciting feedback: echo path ${JSON.stringify(path)} walks above the root from ${name} or exceeds the path limits`,
			);
			return;
		}
		this.catalog.mutate((catalog) => {
			catalog.echo = { path };
		});
		effect.cleanup(() =>
			this.catalog.mutate((catalog) => {
				delete catalog.echo;
			}),
		);
	}

	// Name the stats track in the catalog and write a report every interval while someone subscribes.
	// The track lives as long as the network broadcast, so disabling stats only stops reporting.
	#runStats(effect: Effect, report: () => Report.Writer<Stats.Snapshot, Stats.SnapshotInput>) {
		if (!effect.get(this.stats)) return;
		const writer = report();

		this.catalog.mutate((catalog) => {
			catalog.stats = { track: Stats.TRACK };
		});
		effect.cleanup(() =>
			this.catalog.mutate((catalog) => {
				delete catalog.stats;
			}),
		);

		// Observing the probe asks the peer for PROBE updates, so only do it while someone reads them.
		const watched = writer.track.demand().wanted;
		effect.run((demand) => {
			if (demand.get(watched)) {
				demand.cleanup(this.in.probe.subscribe(() => {}));
				demand.cleanup(this.in.sample.subscribe(() => {}));
			}
		});

		effect.interval(() => writer.update(this.#stats()), Report.INTERVAL);
	}

	// What each listed rendition has sent, keyed by its catalog ID, alongside the current transport measurements.
	#stats(): Stats.SnapshotInput {
		const renditions: Record<string, Stats.RenditionInput> = Object.create(null);
		for (const rendition of this.#renditions.peek().values()) {
			const stats = rendition.stats.peek();
			if (stats && rendition.config.peek() !== undefined) renditions[rendition.name] = stats;
		}
		return {
			transport: Report.transport(
				"send",
				this.#started,
				this.in.probe.peek(),
				this.in.sample.peek(),
				this.in.transport.peek(),
			),
			renditions,
		};
	}

	// The names outside a publication's own that a replacement must avoid: every registered ID, and
	// every ID and track name in the catalog, including an application's own sections.
	#reserved(): Set<string> {
		const taken = new Set(this.#renditions.peek().keys());
		// A no-op edit is the catalog's only read; it publishes nothing.
		this.catalog.mutate((catalog) => {
			for (const entries of [
				catalog.audio?.renditions,
				catalog.video?.renditions,
				catalog.text?.renditions,
				catalog.thumbnail?.renditions,
				catalog.json?.tracks,
				catalog.binary?.tracks,
			]) {
				for (const [key, config] of Object.entries(entries ?? {})) {
					taken.add(key);
					taken.add(Catalog.track(config, key));
				}
			}
		});
		return taken;
	}

	#run(effect: Effect) {
		const values = effect.getAll([this.enabled, this.in.origin]);
		if (!values) return;
		const [_enabled, origin] = values;

		const name = effect.get(this.name);
		const maxAge = effect.get(this.maxAge);
		if (Catalog.detectFormat(name) === undefined) {
			console.warn(
				`You should append .hang to broadcast name ${JSON.stringify(name)} to make the catalog format explicit.`,
			);
		}

		// Routing into the origin outlives any single session: a reconnect re-announces the
		// broadcast and new subscriptions land on the same producer. Hidden until the catalog is
		// served. The route mints one identity, kept across withdraw and announce, so toggling
		// `announce` continues the same stream for viewers; a new route is a new stream.
		let route: Moq.Origin.Route;
		try {
			route = origin.route(name, { hidden: true });
		} catch (error) {
			// Such as a name past the wire limits, or outside a scoped origin.
			effect.set(this.#refused, asError(error), undefined);
			console.error("failed to publish the broadcast", name, error);
			return;
		}
		const broadcast = route.broadcast;
		effect.cleanup(() => route.close());

		// Expose it before serving so an application reacting to `out.active` can insert its own tracks.
		this.#out.active.set(broadcast);
		effect.cleanup(() => {
			if (this.#out.active.peek() === broadcast) this.#out.active.set(undefined);
		});

		// Each track lives as long as the broadcast: a track name always means the same content,
		// so a re-announce or a rendition change keeps writing to it instead of restarting its
		// group sequence under the same identity. The publication keeps rendition tracks by catalog
		// ID, so registering an ID again finds its track; the catalog's stay out of reach of a
		// colliding rendition.
		const publication = new Publication(this.#listed, () => this.#reserved());
		this.#publication.set(publication);
		effect.cleanup(() => {
			publication.close();
			if (this.#publication.peek() === publication) this.#publication.set(undefined);
		});

		// Created on first use and kept with the broadcast, like a rendition's track.
		let stats: Report.Writer<Stats.Snapshot, Stats.SnapshotInput> | undefined;
		const report = () => {
			stats ??= new Report.Writer(broadcast, Stats.TRACK, Stats.SnapshotSchema);
			return stats;
		};
		effect.cleanup(() => stats?.finish());
		effect.run((inner) => this.#runStats(inner, report));

		let serving = false;
		effect.run((inner) => {
			if (!inner.get(this.announce)) {
				route.withdraw();
				return;
			}

			// Serve the catalog from the first announce. Nobody can find the broadcast before then, so
			// an earlier catalog would only leave a stale first snapshot behind; this way the first one
			// is whatever the catalog holds at announce time.
			if (!serving) {
				serving = true;
				// The media's max age, as Rust's catalog track takes: a viewer holding each update until
				// its timestamp plays as far behind as the media, so a superseded snapshot stays
				// deliverable as long. A catalog may publish once and stay unchanged for the broadcast's
				// whole life, and a viewer arriving long after still bootstraps from it: max age only
				// stales a superseded group, and the cache never ages out an open track's newest group.
				const track = broadcast.createTrack(Broadcast.CATALOG_TRACK, {
					// Each catalog snapshot is stamped when written.
					timescale: Moq.Time.Timescale.MILLI,
					maxAge: maxAge === undefined ? Container.MAX_AGE : maxAge,
					priority: Catalog.PRIORITY.catalog,
					// Catalog JSON is small and repetitive.
					compression: "deflate",
				});
				if (!track) throw new Error(`the track ${Broadcast.CATALOG_TRACK} already exists`);
				effect.cleanup(() => {
					track.finish();
					track.close();
				});
				serveCatalog(this.catalog, track, effect);
			}

			route.announce();
		});

		// Static tracks fan out to every subscriber. The encoder-facing handle stays set while the
		// track is open. Audio keeps it while buffering PCM; on-demand video gates it on a subscriber.
		effect.cleanup(() => {
			for (const handle of this.#handles.values()) handle.track.set(undefined);
		});
		effect.run((inner) => {
			const renditions = inner.get(this.#renditions);
			inner.get(publication.renames);

			for (const rendition of renditions.values()) {
				const handle = this.#handles.get(rendition.name);
				if (!handle) continue;

				const entry = publication.entry(rendition);
				const create = (name: string) => {
					const info = Container.trackInfo({ maxAge, priority: Catalog.PRIORITY[rendition.kind] });
					const track = broadcast.createTrack(
						name,
						rendition.kind === "video" ? { ...info, refresh: VIDEO_REFRESH } : info,
					);
					if (!track) throw new Error(`the track ${name} already exists`);
					return track;
				};
				if (rendition.kind === "audio")
					entry.slot.prepare = (media) => publication.prepare(entry, media, create);
				inner.set(handle.slot, entry.slot);
				// A replacement registration is a new producer, so the last one's failure no longer holds.
				if (entry.owner && entry.owner !== rendition) entry.slot.error.set(undefined);
				const cause = inner.get(entry.slot.error);
				// Including an idle track, which no producer holds to close.
				if (entry.track && cause) entry.track.close();
				if (entry.track && entry.track.name !== entry.name) {
					// The catalog moved this rendition to a new name for new media. End the old track
					// cleanly on its last identity, so its subscribers follow the catalog. A producer
					// still encoding it for them ends it instead.
					if (entry.track !== entry.slot.outgoing) {
						void end(entry.track, entry.slot.drain?.(entry.track));
					}
					entry.track = undefined;
				} else if (entry.track && entry.track.closed.peek() !== undefined) {
					// A failure leaves this rendition down until it clears. It then recovers under a fresh
					// track name, so its group sequence can start over.
					handle.track.set(undefined);
					if (!cause) publication.rename(entry);
					continue;
				}
				const prepared = entry.slot.prepared.peek();
				if (!entry.track)
					entry.track = prepared?.track.name === entry.name ? prepared.track : create(entry.name);
				entry.owner = rendition;
				const served = entry.track;
				// Set directly rather than undone on cleanup: this effect reruns for every rendition when
				// any one registers or renames, and the gate's rerun lands a microtask after its cleanup,
				// so an unchanged rendition would see its track vanish and return. Audio ends its epoch on
				// any track change.
				inner.run((gate) => {
					const closed = gate.get(served.closed);
					if (closed !== undefined) {
						// A producer closing its track unfinished fails the rendition the same way.
						if (closed && !entry.slot.error.peek()) entry.slot.error.set(closed);
						handle.track.set(undefined);
						return;
					}
					const idle =
						rendition.kind !== "audio" &&
						gate.get(this.onDemand) === "all" &&
						!gate.get(served.demand().wanted);
					handle.track.set(idle ? undefined : served);
					if (entry.slot.prepared.peek()?.track === served) entry.slot.prepared.set(undefined);
				});
			}
		});
	}

	/** Stop and release everything this holds. */
	close() {
		this.#signals.close();
	}
}
