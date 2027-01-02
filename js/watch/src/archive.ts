import { Duration, type Wall } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { Path, Time } from "@moq/net";
import { Derived, Effect, type Getter, type Readonlys, Signal } from "@moq/signals";
import { choose as chooseAudio } from "./audio/selection.ts";
import type { Target as AudioTarget } from "./audio/source.ts";
import { Broadcast, type BroadcastControls, type BroadcastReader, openReader, type Playout } from "./broadcast.ts";
import type { Mode, Sync } from "./sync.ts";

// Which of the two broadcasts a time is on, or is played from.
type Side = "live" | "archive";

// A time to play from: one on a broadcast's own timeline, or a wall-clock one, both in microseconds.
type Target = { side: Side; at: number } | { side?: undefined; at: number };

/**
 * What to settle: a `seek` to a target, a `resume` of live history that may have aged out while
 * paused, or the `end` of the archive, which only the live broadcast plays on from.
 */
type Request =
	| { kind: "seek"; target: Target; from: { side: Side; at: number } }
	| { kind: "resume"; at: number }
	| { kind: "end"; at: number };

type Clocks = Partial<Record<Side, number>>;

// The wall time of PTS zero, in microseconds since the MoQ epoch.
function clockOf(catalog: Catalog.Root | null): number | undefined {
	const clock = catalog?.sync?.clock;
	return clock && Number((BigInt(clock.wall) * 1_000_000n) / BigInt(clock.timescale));
}

// Where `target` falls on `side`'s timeline, negative before its zero. The two broadcasts share a
// timeline unless both publish a clock that says otherwise. Undefined for a wall time neither can place.
function place(target: Target, side: Side, clocks: Clocks): number | undefined {
	const clock = clocks[side] ?? clocks[side === "live" ? "archive" : "live"];
	if (target.side === undefined) return clock === undefined ? undefined : target.at - clock;
	const own = clocks[target.side];
	return own === undefined || clock === undefined ? target.at : target.at + own - clock;
}

// The broadcast's catalog, null once there is none to read, or undefined while that is not known yet.
function read(effect: Effect, broadcast: BroadcastReader): Catalog.Root | null | undefined {
	const catalog = effect.get(broadcast.out.catalog);
	if (catalog) return catalog;
	const status = effect.get(broadcast.out.status);
	return status === "offline" || status === "error" || status === "unsupported" ? null : undefined;
}

// The first automatically selectable rendition's track of each kind being played, or of every kind the catalog has while none is.
// Undefined while one's broadcast is resolving.
function tracks(
	effect: Effect,
	broadcast: BroadcastReader,
	catalog: Catalog.Root,
	playing: { video: boolean; audio: boolean; audioTarget?: AudioTarget },
): Moq.Track.Consumer[] | undefined {
	const kinds = [
		{ played: playing.video, renditions: catalog.video?.renditions },
		{ played: playing.audio, renditions: catalog.audio?.renditions, target: playing.audioTarget },
	].flatMap(({ played, renditions, target }) => {
		const entries = Object.entries(renditions ?? {});
		const current = entries.filter(([, config]) => config.end === undefined);
		const newestStart = Math.max(
			...entries.map(([, config]) => Catalog.micros(config.start, config.timescale) ?? 0),
		);
		const liveEntries =
			current.length > 0
				? current
				: entries.filter(([, config]) => (Catalog.micros(config.start, config.timescale) ?? 0) === newestStart);
		const named =
			target?.name === undefined
				? undefined
				: entries.find(([name, config]) => name === target.name && config.enabled !== false);
		const byTarget =
			target === undefined
				? undefined
				: entries.find(
						([name]) =>
							name ===
							chooseAudio(Object.fromEntries(liveEntries), target, globalThis.navigator?.languages ?? []),
					);
		const first =
			named ??
			byTarget ??
			liveEntries.find(
				([, config]) => config.enabled !== false && !("autoselect" in config && config.autoselect === false),
			);
		return first ? [{ played, id: first[0], config: first[1] }] : [];
	});
	const some = kinds.some(({ played }) => played);
	const found: Moq.Track.Consumer[] = [];
	for (const { played, id, config } of kinds) {
		if (some && !played) continue;
		const active = broadcast.relativeBroadcast(effect, config.broadcast);
		if (!active) return undefined;
		found.push(active.track(Catalog.track(config, id)));
	}
	return found;
}

// The oldest media time in microseconds the track's cache still answers, by the max age its publisher
// declares: that far behind the newest group, which runs up to `interval` past its start. Undefined for
// an untimed or empty track.
async function oldest(track: Moq.Track.Consumer, interval: Duration, signal: AbortSignal): Promise<number | undefined> {
	const { timescale, maxAge } = await track.info({ signal });
	if (!timescale || signal.aborted) return undefined;
	if (maxAge === null) return 0;
	const sub = track.subscribe();
	const close = () => sub.close();
	signal.addEventListener("abort", close, { once: true });
	try {
		// The publisher places a live join, while `largest()` can name what an earlier read last heard of.
		const group = await sub.recvGroup();
		if (!group) return undefined;
		const edge = Duration.micros(new Time.Timestamp(Number(group.start), timescale).asMicros());
		group.close();
		return edge.add(interval).saturatingSub(maxAge).asMicros();
	} finally {
		signal.removeEventListener("abort", close);
		close();
	}
}

/** What {@link Rewind} plays and how: where the broadcast is, its settings, and its playout. @internal */
export type RewindProps = Readonlys<Omit<Playout, "sync">> & {
	/** Where the live broadcast and its archive are named. */
	origin: Getter<Moq.Origin.Reader | undefined>;
	/** The live broadcast, when its caller holds it. Its archive is not reachable. */
	broadcast?: Getter<Moq.Broadcast.Consumer | undefined>;
	/** The settings of the live broadcast, shared with it. */
	settings: BroadcastControls;
	archive: Getter<Path.Valid | undefined>;
	mode: Getter<Mode>;
	sync: Sync;
	/** Which media is being played, as opposed to hidden or muted. */
	media: { video: Getter<boolean>; audio: Getter<boolean>; audioTarget: Getter<AudioTarget | undefined> };
	/** Whether all the media being played reached its end. */
	ended: Getter<boolean>;
};

/**
 * Chooses which broadcast DVR playback reads: the live one while its cache still holds the time, and
 * past its max age the archive at another path, until playback returns to live.
 * @internal
 */
export class Rewind {
	readonly live: Broadcast;
	readonly archive: BroadcastReader;
	// Reads the live broadcast's latest catalog while a request settles, since `live` may be playing
	// an older one.
	readonly #edge: BroadcastReader;
	/** The broadcast being played. */
	readonly playing: Getter<BroadcastReader>;

	readonly #props: RewindProps;
	readonly #side = new Signal<Side>("live");
	readonly #request = new Signal<Request | undefined>(undefined);
	// The name and archive the position belongs to, and the clock that archive's timeline has.
	#name: Path.Valid;
	#archive: Path.Valid | undefined;
	#clock: number | undefined;
	#signals = new Effect();

	constructor(props: RewindProps) {
		this.#props = props;
		const { origin, broadcast, settings, mode, sync, archive, tail, starved } = props;
		// Live playback has only one broadcast to read.
		const side = new Derived([mode, this.#side], (mode, side) => (mode === "live" ? "live" : side));
		// The broadcast not playing follows its latest catalog, ready to be switched to.
		const wired = (of: Side) => ({
			tail: new Derived([side, tail], (side, tail) => side === of && tail),
			sync: new Derived([side], (side) => (side === of ? sync : undefined)),
			starved,
		});
		const { enabled, catalogFormat, catalog } = settings;
		const playout = wired("live");
		this.live = new Broadcast(
			broadcast ? { broadcast, enabled, catalogFormat, catalog, playout } : { origin, ...settings, playout },
		);
		const name = this.live.path;
		this.#name = name.peek();
		this.#archive = archive.peek();
		this.#edge = openReader({
			...settings,
			origin,
			broadcast,
			name,
			enabled: new Derived([enabled, this.#request], (enabled, request) => enabled && request !== undefined),
		});
		this.archive = openReader({
			...settings,
			...wired("archive"),
			origin,
			name: new Derived([archive], (name) => name ?? Path.empty()),
			enabled: new Derived(
				[enabled, mode, archive],
				(enabled, mode, name) => enabled && mode === "dvr" && name !== undefined,
			),
			// An archive keeps the tracks of the broadcast it recorded, so an unmarked name reads the same.
			catalogFormat: new Derived(
				[catalogFormat, archive, name],
				(format, archive, live) =>
					format ??
					(archive === undefined ? undefined : Catalog.detectFormat(archive)) ??
					Catalog.detectFormat(live),
			),
		});
		this.playing = new Derived([side], (side) => this[side]);

		this.#signals.run((effect) => {
			if (effect.get(mode) !== "live") return;
			this.#request.set(undefined);
			this.#side.set("live");
		});
		this.#signals.run((effect) => {
			effect.get(name);
			effect.get(archive);
			this.#renamed();
		});
		this.#signals.run(this.#runEnd.bind(this));
		this.#signals.run(this.#runRequest.bind(this));
	}

	/** Play from `target`: a media time on the timeline being played, or a wall-clock time. */
	seek(target: Duration | Wall): void {
		const { sync, mode, archive } = this.#props;
		if (mode.peek() !== "dvr") throw new Error("seeking requires DVR mode");
		// A path written in the same turn changes what the position belongs to, but not this target.
		this.#renamed();
		const side = this.#side.peek();
		if (Duration.is(target) && archive.peek() === undefined && side === "live") {
			this.#request.set(undefined);
			sync.seek(target);
			return;
		}
		const at: Target = Duration.is(target)
			? this.#target(side, target.asMicros())
			: { at: (target.asUnixMillis() - Catalog.MOQ_EPOCH_UNIX_MILLIS) * 1000 };
		// A seek superseding one still settling falls back to where that one left.
		const pending = this.#request.peek();
		const from = pending?.kind === "seek" ? pending.from : { side, at: this.#position() };
		sync.hold();
		this.#request.set({ kind: "seek", target: at, from });
	}

	// Where playback is, in microseconds on the timeline being played.
	#position(): number {
		const { sync } = this.#props;
		return (sync.now() ?? sync.origin.peek().start).asMicros();
	}

	// A media time on `side`, which outlives the archive it was on when that has a clock.
	#target(side: Side, at: number): Target {
		return side === "archive" && this.#clock !== undefined ? { at: at + this.#clock } : { side, at };
	}

	// Leave what a changed name or archive path takes away.
	#renamed(): void {
		const { archive, mode, sync } = this.#props;
		const name = this.live.path;
		const renamed = name.peek() !== this.#name;
		const moved = archive.peek() !== this.#archive;
		this.#name = name.peek();
		this.#archive = archive.peek();
		const archived = this.#side.peek() === "archive";
		const pending = this.#request.peek();
		// The archive belongs to the broadcast it was sought from, and so does its timeline.
		if (renamed) {
			this.#request.set(undefined);
			if ((archived || pending?.kind === "seek") && mode.peek() === "dvr") this.#play("live", 0);
			return;
		}
		if (!moved || !archived || mode.peek() !== "dvr") return;
		// The same moment plays on from the new archive, or from the live broadcast without one.
		const kept = pending?.kind === "seek" ? pending.target : this.#target("archive", this.#position());
		const target: Target = kept.side === "archive" ? { side: "live", at: kept.at } : kept;
		sync.hold();
		this.#side.set("live");
		this.#request.set({ kind: "seek", target, from: { side: "live", at: 0 } });
	}

	/** Move to the archive if the live cache let go of the position while playback was paused. */
	resume(): void {
		const { sync, mode, archive } = this.#props;
		if (mode.peek() !== "dvr" || archive.peek() === undefined || this.#side.peek() !== "live") return;
		const at = sync.now();
		if (at !== undefined && this.#request.peek() === undefined)
			this.#request.set({ kind: "resume", at: at.asMicros() });
	}

	#play(side: Side, at: number): void {
		this.#request.set(undefined);
		this.#side.set(side);
		this.#props.sync.seek(Duration.micros(Math.max(0, at)));
	}

	// Playback that reached the end of the archive continues on the live broadcast.
	#runEnd(effect: Effect): void {
		const { sync, mode, ended, starved, tail } = this.#props;
		if (effect.get(mode) !== "dvr" || effect.get(this.#side) !== "archive") return;
		const origin = effect.get(sync.origin);
		// Once the archive reached its catalog edge on this origin and resolved to an all-skipped
		// catalog with no media playing, fall back to live even if the archive track is still open.
		// Gating on origin.id and atEdge preserves seeks into earlier readable history as well as
		// unreadable stretches that precede a later readable catalog snapshot.
		const unsupported =
			!origin.pending &&
			effect.get(this.archive.origin)?.id === origin.id &&
			effect.get(this.archive.atEdge) &&
			effect.get(this.archive.out.status) === "unsupported" &&
			!effect.get(tail);
		// Media that never started has nothing to end, unless there was nothing to start.
		const over =
			(effect.get(this.archive.drained) || unsupported) &&
			((effect.get(sync.anchored) && effect.get(ended)) || effect.get(starved));
		const pending = this.#request.peek();
		if (over && !pending) this.#request.set({ kind: "end", at: this.#position() });
		else if (!over && pending?.kind === "end") this.#request.set(undefined);
	}

	#runRequest(effect: Effect): void {
		const request = effect.get(this.#request);
		// A disabled player asks nobody, so the request waits.
		if (!request || !effect.get(this.#props.settings.enabled)) return;
		const live = read(effect, this.#edge);
		if (live === undefined) return;
		if (request.kind === "end") {
			// Without a live broadcast the archive's end stands, until one shows up.
			if (!live) return;
			const clocks = { live: clockOf(live), archive: clockOf(this.archive.out.catalog.peek() ?? null) };
			const at = place({ side: "archive", at: request.at }, "live", clocks);
			if (at !== undefined) this.#play("live", at);
			return;
		}

		const archived = effect.get(this.#props.archive) !== undefined;
		const { video, audio, audioTarget } = this.#props.media;
		const playing = { video: effect.get(video), audio: effect.get(audio), audioTarget: effect.get(audioTarget) };
		const reads = live && archived ? tracks(effect, this.#edge, live, playing) : [];
		if (!reads) return;
		const interval = Duration.millis(live?.sync?.interval ?? 0);
		const signal = effect.abort;
		effect.spawn(async () => {
			// Like DVR startup, this waits for every kind of media being played.
			const settled = await Promise.allSettled(reads.map((track) => oldest(track, interval, signal)));
			if (signal.aborted) return;
			const floors = settled.flatMap((result) =>
				result.status === "fulfilled" && result.value !== undefined ? [result.value] : [],
			);
			const floor = floors.length ? Math.max(...floors) : undefined;
			if (!archived) this.#settle(request, { live, archive: null, floor });
			else effect.run((inner) => this.#settle(request, { live, archive: read(inner, this.archive), floor }));
		});
	}

	// Settle a request on whichever broadcast is there, waiting for the archive only once it matters.
	#settle(
		request: Exclude<Request, { kind: "end" }>,
		{ live, archive, floor }: { live: Catalog.Root | null; archive?: Catalog.Root | null; floor?: number },
	): void {
		// The playhead moved on while a resume settled.
		const target: Target =
			request.kind === "seek"
				? request.target
				: { side: "live", at: this.#props.sync.now()?.asMicros() ?? request.at };
		const clocks = { live: clockOf(live), archive: clockOf(archive ?? null) };
		const at = place(target, "live", clocks);
		// Until the archive's clock is known, only the live broadcast's own can place a time on it.
		const placed = archive !== undefined || target.side === "live" || (!target.side && clocks.live !== undefined);
		if (placed && at !== undefined && floor !== undefined && at >= floor) {
			if (request.kind === "seek") this.#play("live", at);
			else this.#request.set(undefined);
			return;
		}
		if (archive === undefined) return;

		const past = place(target, "archive", clocks);
		if (archive && past !== undefined) {
			this.#clock = clocks.archive;
			this.#play("archive", past);
		} else if (request.kind === "resume") this.#request.set(undefined);
		// Without an archive, a time the cache let go of plays from the oldest media it kept.
		else if (at !== undefined) this.#play("live", at);
		// With nothing to read a clock from, the seek waits for either broadcast to show up.
		else if (live || archive) {
			console.error("cannot seek to a wall-clock time: the catalog publishes no sync.clock");
			this.#play(request.from.side, request.from.at);
		}
	}

	/** Release every broadcast. */
	close(): void {
		this.#signals.close();
		this.live.close();
		this.#edge.close();
		this.archive.close();
	}
}
