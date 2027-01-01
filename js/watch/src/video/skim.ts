import { Duration, now } from "@moq/clock";
import { Thumbnail } from "@moq/hang";
import * as Catalog from "@moq/hang/catalog";
import * as Moq from "@moq/net";
import { Effect, type Getter, race } from "@moq/signals";
import { resolveContainer } from "../container.ts";
import type { Sync } from "../sync.ts";
import type * as Stills from "../thumbnail.ts";
import { displayAspect, hardwareAcceleration } from "./config.ts";
import type { Decoder } from "./decoder.ts";
import type { Source } from "./source.ts";

// The least wall time between pictures, so the work is bounded however fast the playhead moves. At the
// slowest skimming speed a step passes about one group of a typical second or two.
const STEP = Duration.millis(250);

// How long a picture may keep its turn waiting before the viewer hears that playback is buffering.
const OVERDUE = Duration.millis(500);

// The most wall time to ask ahead, so one stuck request doesn't throw the next far past the playhead.
const LEAD = Duration.secs(1);

/** Constructor properties for {@link Skimmer}. */
export type SkimmerProps = {
	/** The video whose lightest rendition stands in where no still covers the playhead. */
	source: Source;
	/** The stills to prefer. */
	stills: Stills.Source;
	/** The historical playhead to follow. */
	sync: Sync;
	/** The decoder whose output shows the pictures while it is disabled. */
	decoder: Decoder;
	/** Whether to skim rather than play. */
	enabled: Getter<boolean>;
	/** Delivery priority of what it reads. */
	priority: Getter<number>;
};

// A picture for one step, and whether it is a catalog still rather than a video keyframe.
type Picture = { frame: VideoFrame; still: boolean };

// Reads the picture showing at `at`, or undefined when there is none newer than `after`.
type Read = (at: Moq.Time.Timestamp, after: Duration | undefined, signal: AbortSignal) => Promise<Picture | undefined>;

// The key in `track` of the group showing at `at`.
async function ticks(track: Moq.Track.Consumer, at: Moq.Time.Timestamp, signal: AbortSignal): Promise<bigint> {
	const { timescale } = await track.info({ signal });
	if (!timescale) throw new Error("DVR playback requires timed tracks");
	return BigInt(Moq.Time.floorAt(at, timescale));
}

/**
 * Shows history too fast to decode whole: one picture at a time along the playhead, from the catalog's
 * thumbnail track, or the keyframe of the group there in the lightest video rendition where no still
 * covers the playhead. The next step starts once the last one showed, so a slow link or codec sees
 * fewer pictures rather than a backlog.
 */
export class Skimmer {
	readonly #props: SkimmerProps;
	#signals = new Effect();

	constructor(props: SkimmerProps) {
		this.#props = props;
		this.#signals.run(this.#run.bind(this));
	}

	#run(effect: Effect): void {
		const { source, stills, sync, decoder, enabled } = this.#props;
		if (!effect.get(enabled)) return;
		const speed = effect.get(sync.speed);
		effect.cleanup(() => decoder.overdue.set(false));
		const still = this.#stills(effect, stills);
		const key = this.#keyframes(effect, source);
		if (!still && !key) return;

		const signal = effect.abort;
		effect.spawn(() => this.#step(signal, speed, still, key));
	}

	async #step(signal: AbortSignal, speed: number, still: Read | undefined, key: Read | undefined): Promise<void> {
		const { sync, decoder } = this.#props;
		const stride = STEP.mul(speed);
		// How far ahead of the playhead to ask, so the picture is here when its turn comes.
		let lead = Duration.ZERO;
		let last: Duration | undefined;
		// Whether the last step found a still. When it didn't, the next asks for a keyframe as well.
		let covered = still !== undefined;

		while (!signal.aborted) {
			const playhead = sync.now();
			if (!playhead) return;
			const next = playhead.add(lead);
			const at = last ? next.max(last.add(stride)) : next;
			last = at;

			const step = new AbortController();
			const stop = () => step.abort();
			signal.addEventListener("abort", stop);
			const time = Moq.Time.Timestamp.fromMicros(at.asMicros());
			const after = decoder.shown();
			const ask = (read: Read | undefined) =>
				read?.(time, after, step.signal).catch((err: unknown) => {
					if (!step.signal.aborted) console.warn("skipped a skimmed picture", err);
					return undefined;
				});

			void sync.waitForWindow(at.add(OVERDUE.mul(speed)), step.signal).then((due) => {
				if (due && !step.signal.aborted) decoder.overdue.set(true);
			});

			const started = now();
			// A still already shown doesn't cover the playhead any more: a keyframe is nearer.
			const stills = ask(still);
			let picture: Picture | undefined;
			// The next step's turn is the latest a still can arrive.
			const late = () => sync.waitForWindow(at.add(stride), step.signal).then(() => undefined);
			if (covered) picture = await race([stills, late()]);
			if (!picture && !signal.aborted) {
				const keyframe = ask(key);
				picture = await (keyframe ?? stills);
				// Prefer a still that came in meanwhile.
				picture = (await race([stills, Promise.resolve(undefined)])) ?? picture;
				covered = still !== undefined && (!key || !!picture?.still);
				void keyframe?.then((frame) => frame !== picture && frame?.frame.close());
			}
			void stills?.then((other) => other !== picture && other?.frame.close());
			step.abort();
			decoder.overdue.set(false);
			signal.removeEventListener("abort", stop);
			lead = now().since(started).min(LEAD).mul(speed);

			await sync.waitForWindow(at, signal);
			if (!picture) continue;
			if (signal.aborted) picture.frame.close();
			else decoder.show(picture.frame, picture.still);
		}
	}

	#stills(effect: Effect, source: Stills.Source): Read | undefined {
		const values = effect.getAll([source.in.broadcast, source.out.track, source.out.config]);
		if (!values) return undefined;
		const [broadcast, id, { broadcast: rel, mime, ...config }] = values;
		const active = broadcast.relativeBroadcast(effect, rel);
		if (!active) return undefined;
		const track = active.track(Catalog.track(config, id));

		return async (at, after, signal) => {
			const time = await ticks(track, at, signal);
			if (signal.aborted) return undefined;
			const consumer = new Thumbnail.Consumer(track, { start: time, end: time });
			const close = () => consumer.close();
			signal.addEventListener("abort", close);
			try {
				const still = await consumer.next();
				if (!still || signal.aborted) return undefined;
				const timestamp = still.timestamp.asMicros();
				if (after?.ge(Duration.micros(timestamp))) return undefined;
				// A copy, since a Blob takes only bytes backed by a plain ArrayBuffer.
				const bitmap = await createImageBitmap(new Blob([still.payload.slice()], { type: mime }));
				try {
					if (signal.aborted) return undefined;
					return { frame: new VideoFrame(bitmap, { timestamp }), still: true };
				} finally {
					bitmap.close();
				}
			} finally {
				signal.removeEventListener("abort", close);
				consumer.close();
			}
		};
	}

	#keyframes(effect: Effect, source: Source): Read | undefined {
		const broadcast = effect.get(source.in.broadcast);
		const lightest = effect.get(source.lightest);
		if (!broadcast || !lightest) return undefined;
		const { id, playback } = lightest;
		const active = broadcast.relativeBroadcast(effect, playback.broadcast);
		if (!active) return undefined;
		const track = active.track(Catalog.track(playback, id));
		const config = playback.decoder;

		const container = resolveContainer(config, "video", effect.abort);
		// Each read reports the failure.
		container.catch(() => {});
		let codec: { decoder: VideoDecoder; output?: VideoFrame } | undefined;
		effect.cleanup(() => {
			if (codec && codec.decoder.state !== "closed") codec.decoder.close();
			codec?.output?.close();
			codec = undefined;
		});
		// One codec for every step, replaced only after it failed.
		const open = (description: Uint8Array | undefined) => {
			if (codec && codec.decoder.state !== "closed") return codec;
			codec?.output?.close();
			const opened: NonNullable<typeof codec> = {
				decoder: new VideoDecoder({
					output: (frame) => {
						if (codec !== opened) return frame.close();
						opened.output?.close();
						opened.output = frame;
					},
					error: (err) => console.warn("skimming decoder failed", err),
				}),
			};
			opened.decoder.configure({
				codec: config.codec,
				description,
				...displayAspect(config),
				optimizeForLatency: true,
				hardwareAcceleration: hardwareAcceleration(config),
			});
			codec = opened;
			return opened;
		};

		return async (at, after, signal) => {
			const demux = await container;
			if (!demux) return undefined;
			const time = await ticks(track, at, signal);
			if (signal.aborted) return undefined;
			const sub = track
				.subscribe({
					ranges: [{ start: time, end: time, order: "ascending", priority: this.#props.priority.peek() }],
				})
				.ordered();
			const close = () => sub.close();
			signal.addEventListener("abort", close);
			let group: Awaited<ReturnType<typeof sub.nextGroup>>;
			try {
				group = await sub.nextGroup();
				const object = await group?.readFrame();
				if (!object || signal.aborted) return undefined;
				const [frame] = demux.format.decode(object.payload, object.timestamp);
				if (!frame?.payload.byteLength || after?.ge(frame.timestamp)) return undefined;
				// The rest of the group is never decoded, and closing the read cancels what is in flight.
				close();
				const opened = open(demux.description);
				opened.decoder.decode(
					new EncodedVideoChunk({
						type: "key",
						data: frame.payload,
						timestamp: frame.timestamp.asMicros(),
					}),
				);
				await opened.decoder.flush();
				const { output } = opened;
				opened.output = undefined;
				if (!output) return undefined;
				if (!signal.aborted) return { frame: output, still: false };
				output.close();
				return undefined;
			} finally {
				group?.close();
				signal.removeEventListener("abort", close);
				close();
			}
		};
	}

	/** Stop and release everything this holds. */
	close(): void {
		this.#signals.close();
	}
}
