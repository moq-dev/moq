import { Duration, type Wall } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import type * as Moq from "@moq/net";
import { Path, Time } from "@moq/net";
import { Derived, Effect, type Getter, Signal } from "@moq/signals";
import type { Broadcast, BroadcastInput, BroadcastProps } from "./broadcast.ts";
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
function read(effect: Effect, broadcast: Broadcast): Catalog.Root | null | undefined {
	const catalog = effect.get(broadcast.out.catalog);
	if (catalog) return catalog;
	const status = effect.get(broadcast.out.status);
	return status === "offline" || status === "error" || status === "unsupported" ? null : undefined;
}

// The first enabled rendition's track of each kind being played, or of every kind the catalog has while none is.
// Undefined while one's broadcast is resolving.
function tracks(
	effect: Effect,
	broadcast: Broadcast,
	catalog: Catalog.Root,
	playing: { video: boolean; audio: boolean },
): Moq.Track.Consumer[] | undefined {
	const kinds = [
		{ played: playing.video, renditions: catalog.video?.renditions },
		{ played: playing.audio, renditions: catalog.audio?.renditions },
	].flatMap(({ played, renditions }) => {
		const first = Object.entries(renditions ?? {}).find(([, { enabled }]) => enabled !== false);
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

/** What {@link Rewind} reads: the broadcast inputs it shares, and where the archive is. @internal */
export type RewindProps = Readonly<Omit<BroadcastInput, "sync">> & {
	archive: Getter<Path.Valid | undefined>;
	archived: Signal<Broadcast | undefined>;
	mode: Getter<Mode>;
	sync: Sync;
	/** Which media is being played, as opposed to hidden or muted. */
	media: { video: Getter<boolean>; audio: Getter<boolean> };
	/** Whether all the media being played reached its end. */
	ended: Getter<boolean>;
};

/**
 * Chooses which broadcast DVR playback reads: the live one while its cache still holds the time, and
 * past its max age the archive at another path, until playback returns to live.
 * @internal
 */
export class Rewind {
	readonly #archiveBroadcast: Broadcast;
	// Reads the live broadcast's latest catalog while a request settles, since `live` may be playing
	// an older one.
	readonly #edge: Broadcast;

	readonly #props: RewindProps;
	readonly #side: Getter<Side>;
	readonly #request = new Signal<Request | undefined>(undefined);
	// The name and archive the position belongs to, and the clock that archive's timeline has.
	#name: Path.Valid;
	#archive: Path.Valid | undefined;
	#clock: number | undefined;
	#signals = new Effect();

	// Let the player own the broadcast implementation so this lazy chunk never imports
	// the player chunk back, keeping both out of selective consumers.
	constructor(props: RewindProps, open: (props: BroadcastProps) => Broadcast) {
		this.#props = props;
		const { mode, sync, archive, archived, tail, media: _media, ended: _ended, ...shared } = props;
		this.#name = props.name.peek();
		this.#archive = archive.peek();
		this.#side = new Derived([archived], (active) => (active ? "archive" : "live"));
		const playing = new Derived([mode, archived], (mode, active) => mode === "dvr" && !!active);
		this.#edge = open({
			...shared,
			enabled: new Derived(
				[props.enabled, this.#request],
				(enabled, request) => enabled && request !== undefined,
			),
		});
		this.#archiveBroadcast = open({
			...shared,
			tail: new Derived([playing, tail], (playing, tail) => playing && tail),
			sync: new Derived([playing], (playing) => (playing ? sync : undefined)),
			name: new Derived([archive], (name) => name ?? Path.empty()),
			enabled: new Derived(
				[props.enabled, mode, archive],
				(enabled, mode, name) => enabled && mode === "dvr" && name !== undefined,
			),
			// An archive keeps the tracks of the broadcast it recorded, so an unmarked name reads the same.
			catalogFormat: new Derived(
				[props.catalogFormat, archive, props.name],
				(format, name, live) =>
					format ??
					(name === undefined ? undefined : Catalog.detectFormat(name)) ??
					Catalog.detectFormat(live),
			),
		});

		this.#signals.run((effect) => {
			if (effect.get(mode) !== "live") return;
			this.#request.set(undefined);
			this.#props.archived.set(undefined);
		});
		this.#signals.run((effect) => {
			effect.get(props.name);
			effect.get(archive);
			this.#renamed();
		});
		this.#signals.run(this.#runEnd.bind(this));
		this.#signals.run(this.#runRequest.bind(this));
	}

	/** Play from `target`: a media time on the timeline being played, or a wall-clock time. */
	seek(target: Duration | Wall, previous?: Duration): void {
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
		const from = pending?.kind === "seek" ? pending.from : { side, at: previous?.asMicros() ?? this.#position() };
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
		const { name, archive, mode, sync } = this.#props;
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
		this.#props.archived.set(undefined);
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
		this.#props.archived.set(side === "archive" ? this.#archiveBroadcast : undefined);
		this.#props.sync.seek(Duration.micros(Math.max(0, at)));
	}

	// Playback that reached the end of the archive continues on the live broadcast.
	#runEnd(effect: Effect): void {
		const { sync, mode, ended, starved } = this.#props;
		if (effect.get(mode) !== "dvr" || effect.get(this.#side) !== "archive") return;
		// Media that never started has nothing to end, unless there was nothing to start.
		const over =
			effect.get(this.#archiveBroadcast.drained) &&
			((effect.get(sync.anchored) && effect.get(ended)) || effect.get(starved));
		const pending = this.#request.peek();
		if (over && !pending) this.#request.set({ kind: "end", at: this.#position() });
		else if (!over && pending?.kind === "end") this.#request.set(undefined);
	}

	#runRequest(effect: Effect): void {
		const request = effect.get(this.#request);
		// A disabled player asks nobody, so the request waits.
		if (!request || !effect.get(this.#props.enabled)) return;
		const live = read(effect, this.#edge);
		if (live === undefined) return;
		if (request.kind === "end") {
			// Without a live broadcast the archive's end stands, until one shows up.
			if (!live) return;
			const clocks = { live: clockOf(live), archive: clockOf(this.#archiveBroadcast.out.catalog.peek() ?? null) };
			const at = place({ side: "archive", at: request.at }, "live", clocks);
			if (at !== undefined) this.#play("live", at);
			return;
		}

		const archived = effect.get(this.#props.archive) !== undefined;
		const { video, audio } = this.#props.media;
		const playing = { video: effect.get(video), audio: effect.get(audio) };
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
			else
				effect.run((inner) =>
					this.#settle(request, { live, archive: read(inner, this.#archiveBroadcast), floor }),
				);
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
		this.#edge.close();
		this.#archiveBroadcast.close();
	}
}
