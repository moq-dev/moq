import { Distributor, type Fanout } from "@moq/browser/video";
import { Duration, Instant, now, sleepUntil } from "@moq/clock";
import { Effect, type Getter, getter, type Inputs, type Readonlys, race, Signal } from "@moq/signals";
import * as MediaClock from "../media-clock.ts";
import { TrackProcessor } from "./processor.ts";
import { epochs, normalizeSource, type Source, type StreamTrack } from "./types.ts";

/** Signals the capture reads. */
export type CaptureInput = {
	/** The raw capture source to pump frames from. */
	source: Getter<Source | undefined>;
	/**
	 * Clockwise turn a landscape frame needs to appear upright, usually a Camera's `orientation`.
	 * Ignored for portrait frames and for frames that carry their own rotation. Defaults to 0.
	 */
	orientation: Getter<number>;
};

/** Constructor options for {@link Capture}. */
export type CaptureProps = Inputs<CaptureInput>;

// The captured dimensions and source scale of one frame.
type CaptureDisplay = { width: number; height: number; scale?: number };

/** Signals the capture derives. */
export type CaptureOutput = {
	/**
	 * Captured frames, replaced whenever the source changes. A subscriber starts with a copy of
	 * the current picture and must close each frame it receives. Use
	 * `latestFrame(effect, capture.out.frames)` to follow replacements and borrow the latest.
	 */
	frames: Getter<Fanout<VideoFrame> | undefined>;
	/** The captured dimensions and source scale, sampled together for each frame. */
	display: Getter<
		| {
				/** The frame width in pixels. */
				width: number;
				/** The frame height in pixels. */
				height: number;
				/** Native pixels per logical pixel, from the source config; undefined for a source without one. */
				scale?: number;
		  }
		| undefined
	>;
	/**
	 * Clockwise rotation needed to show the live frames upright. Frames never carry their own
	 * VideoFrame.rotation: it is moved here, so every reader applies exactly one turn.
	 */
	rotation: Getter<number>;
};

/**
 * Pumps frames off a capture {@link Source} and distributes them to any number of readers.
 *
 * Split out of the encoders so one capture feeds every rendition, the preview, and the stats. Each
 * reader gets its own copy of every frame and closes what it receives; a reader that falls behind
 * loses its own oldest rather than stalling the capture. A new reader starts with the current
 * picture, so a still source (a screen share of an unchanging slide) is visible to it, and a source
 * that goes quiet repeats its last picture at least every 250 ms while anyone reads.
 */
export class Capture {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<CaptureInput>;

	readonly #out = {
		frames: new Signal<Fanout<VideoFrame> | undefined>(undefined),
		display: new Signal<CaptureDisplay | undefined>(undefined),
		rotation: new Signal(0),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<CaptureOutput> = this.#out;

	// The turn the newest frame declared via VideoFrame.rotation, or undefined where unsupported.
	#native = new Signal<number | undefined>(undefined);

	#signals = new Effect();

	constructor(props?: CaptureProps) {
		this.in = {
			source: getter(props?.source),
			orientation: getter(props?.orientation ?? 0),
		};

		this.#signals.run(this.#run.bind(this));
		this.#signals.run(this.#runRotation.bind(this));
	}

	#run(effect: Effect) {
		const source = effect.get(this.in.source);
		if (!source) return;

		const fanout = new Frames(source, { display: this.#out.display, native: this.#native });
		effect.cleanup(() => fanout.close());

		effect.set(this.#out.frames, fanout, undefined);
		effect.cleanup(() => {
			this.#out.display.set(undefined);
			this.#native.set(undefined);
		});
	}

	// Derived from the live frames rather than the track settings: Safari reports the requested size
	// until the first frame arrives, then the delivered size without an event.
	#runRotation(effect: Effect) {
		const display = effect.get(this.#out.display);
		if (!display) return;

		// A browser that exposes VideoFrame.rotation describes the frame fully, even when it says 0.
		const native = effect.get(this.#native);
		const landscape = display.width > display.height;
		const rotation = native ?? (landscape ? effect.get(this.in.orientation) : 0);
		effect.set(this.#out.rotation, rotation, 0);
	}

	/** Stop and release everything this holds. */
	close() {
		this.#signals.close();
	}
}

// The longest a still source goes without a frame. A player shows a stall after 500 ms without one,
// and a viewer joining mid-stillness waits for the next frame to open its group. An unchanged
// picture encodes as a skip frame of a few dozen bytes, so this costs next to nothing.
const REPEAT = Duration.millis(250);

// A fanout that holds the newest frame and opens every new reader with a copy of it. A still source
// delivers a frame only when its picture changes, so without this a reader that attaches later (a
// late viewer, an encoder resuming after a demand gap) waits for a change that may never come. For
// the readers already attached, the held frame repeats once the source is quiet for REPEAT.
// Video only: replaying audio would repeat sound.
class Frames extends Distributor<VideoFrame> {
	// The newest frame through, owned here and dropped once closed. Boxed because the source pull
	// that fills it is built before super().
	readonly #held: Held;

	// Zero parks the source; -1 wakes a parked pull during cancellation.
	readonly #active: Signal<number>;
	readonly #track?: StreamTrack;
	readonly #park: () => void;

	// Copies handed to new readers and not yet read, released on close like the fanout's own queues.
	readonly #unread = new Set<VideoFrame>();

	constructor(
		source: Source,
		state: { display: Signal<CaptureDisplay | undefined>; native: Signal<number | undefined> },
	) {
		const track = "frames" in source ? undefined : normalizeSource(source).track;
		// Metadata is sampled only for a frame we pull, before it is held or distributed.
		const measure = (input: VideoFrame): VideoFrame => {
			let frame = input;
			try {
				const scale = "frames" in source ? undefined : normalizeSource(source).scale;
				state.display.set({ width: frame.codedWidth, height: frame.codedHeight, scale });

				// Readers would otherwise turn a tagged frame twice: once natively when drawing, again
				// for `out.rotation`. The encoder would also copy it into its decoder config. A
				// constructor rotation adds to the frame's own, so cancel it here.
				const tagged = frame as VideoFrame & { rotation?: number; flip?: boolean };
				let native = tagged.rotation;
				if (native) {
					// A mirrored frame subtracts a constructor rotation, and its mirror, drawn natively first,
					// makes the picture need the opposite turn.
					frame = new VideoFrame(input, {
						rotation: tagged.flip ? native : 360 - native,
					} as VideoFrameInit);
					input.close();
					if (tagged.flip) native = 360 - native;
				}
				state.native.set(native);

				return frame;
			} catch (error) {
				frame.close();
				throw error;
			}
		};
		const held: Held = { at: Instant.ZERO, media: 0, replayed: 0 };
		// A stopped track is no longer live, so its last picture stops repeating. Stopping fires no
		// event, and the <video> fallback never ends the read it has pending, so check before each repeat.
		const ended = () => track?.readyState === "ended";
		const enabled = new Signal(track?.enabled ?? true);
		const active = new Signal(0);
		const open = () =>
			("frames" in source ? source.frames : TrackProcessor(normalizeSource(source).track, enabled)).getReader();
		let reader: ReadableStreamDefaultReader<VideoFrame> | undefined = open();
		// A read that lost to a repeat, kept for the next pull so its frame is not lost.
		let pending: ReturnType<ReadableStreamDefaultReader<VideoFrame>["read"]> | undefined;
		const cancel = (reason?: unknown) => {
			// A read that won just as demand disappeared may already own a frame.
			pending?.then(
				({ value }) => value?.close(),
				() => {},
			);
			pending = undefined;
			const current = reader;
			reader = undefined;
			return current?.cancel(reason);
		};
		// A stopped original fires no event to wake a parked pull. Release its clone on the
		// last detach, even mid-read, and finish draining before opening another. A caller's
		// FrameSource cannot be reopened, so keep its reader parked as before.
		let parking: Promise<void> | undefined;
		const park = () => {
			// Even if the preview detaches, the encoder needs the first picture's dimensions
			// before it can subscribe. Only a capture that has that picture can park.
			if (track && reader && held.frame) parking = cancel()?.catch(() => {});
		};
		let previous: number | undefined;
		let offset = 0;
		// Hold `frame` as the newest and pass it on.
		const deliver = (controller: ReadableStreamDefaultController<VideoFrame>, frame: VideoFrame) => {
			held.frame?.close();
			held.frame = frame.clone();
			if (held.epoch) epochs.set(frame, held.epoch);
			held.at = now();
			held.media = MediaClock.capture(held.at).asMicros();
			controller.enqueue(frame);
		};
		const demand = new ReadableStream<VideoFrame>(
			{
				async pull(controller) {
					let repeatAt = held.at.saturatingAdd(REPEAT);
					for (;;) {
						if (held.frame && active.peek() === 0) {
							park();
							await active.changed();
							continue;
						}
						if (active.peek() < 0) return;
						if (parking !== undefined) {
							await parking;
							parking = undefined;
							continue;
						}
						if (ended()) {
							held.frame?.close();
							held.frame = undefined;
							controller.close();
							await cancel();
							return;
						}
						reader ??= open();
						pending ??= reader.read();
						const read = pending;

						const last = held.frame;
						if (last) {
							const stop = new AbortController();
							const due = sleepUntil(repeatAt, { signal: stop.signal }).then(
								() => undefined,
								() => undefined,
							);
							const result = await race([read, due]);
							stop.abort();
							if (pending !== read) continue;
							if (!result) {
								// Every reader left while this waited; park instead of repeating to nobody.
								if (active.peek() <= 0 || held.frame !== last || ended()) continue;
								// A still source can stay mid-read across mute and unmute. Keep the
								// same cadence without replaying the old picture while disabled.
								if (track) enabled.set(track.enabled);
								if (!enabled.peek()) {
									repeatAt = now().saturatingAdd(REPEAT);
									continue;
								}
								// Stamped on the source's own timeline, which can run ahead of the clock, but never
								// below the clock or a replay: a frame that resolved while capture was parked is held
								// with its old stamp, and a reader that attached since drops anything not past its own.
								// Held time is measured on the media clock, so repeats follow its slew.
								const clock = MediaClock.capture(now()).asMicros();
								const elapsed = Math.max(clock - held.media, 0);
								const timestamp = Math.max(
									Math.round(Math.max(last.timestamp + elapsed, clock)),
									last.timestamp + 1,
									held.replayed + 1,
								);
								deliver(controller, new VideoFrame(last, { timestamp }));
								return;
							}
						}

						const { value } = await read;
						// A detach cancelled this reader. Its replacement starts on fresh demand.
						if (pending !== read) continue;
						pending = undefined;
						if (value) {
							// Compare source pictures only. A repeat can overtake a pending read without
							// the camera clock having restarted. Native capture already re-anchors resets.
							const epoch = epochs.get(value);
							if (epoch || (!track && previous !== undefined && value.timestamp < previous)) {
								held.epoch = epoch ?? {};
								offset = Math.max(
									0,
									Math.max(held.frame?.timestamp ?? 0, held.replayed) + 1 - value.timestamp,
								);
							}
							previous = value.timestamp;
							let frame = measure(value);
							const timestamp = Math.max(
								frame.timestamp + offset,
								(held.frame?.timestamp ?? -Infinity) + 1,
							);
							if (timestamp !== frame.timestamp) {
								let after: VideoFrame;
								try {
									after = new VideoFrame(frame, { timestamp });
								} finally {
									frame.close();
								}
								frame = after;
							}
							deliver(controller, frame);
						} else {
							// A finished source has no current picture to replay, so a reader attaching
							// now gets a clean end. Frames already queued or replayed still drain.
							held.frame?.close();
							held.frame = undefined;
							controller.close();
						}
						return;
					}
				},
				async cancel(reason) {
					active.set(-1);
					await (parking ?? cancel(reason));
				},
			},
			{ highWaterMark: 0 },
		);

		super(demand, {
			// A frame is a resource with an explicit lifetime, so every reader needs its own handle
			// and closes it. Sharing one would let the first reader close it under the others.
			clone: (frame) => {
				const copy = frame.clone();
				const epoch = epochs.get(frame);
				if (epoch) epochs.set(copy, epoch);
				return copy;
			},
			release: (frame) => frame.close(),
		});

		this.#held = held;
		this.#active = active;
		this.#track = track;
		this.#park = park;
	}

	override subscribe(effect: Effect, queue?: number): ReadableStream<VideoFrame> {
		const live = super.subscribe(effect, queue);
		const held =
			this.#track?.readyState === "ended" || this.#track?.enabled === false ? undefined : this.#held.frame;

		// Re-stamped to now. The held frame may be minutes old, and publishing it at its capture time
		// would deliver it that late, a delay the jitter estimate keeps for the life of the stream.
		// Capture stamps can run ahead of the clock (the first frame's arrival anchors them), so now
		// alone could fall below frames an earlier reader published, rewinding a track resumed after a
		// gap. Never stamp below the held stamp plus how long it was held, nor below an earlier replay.
		const clock = MediaClock.now().asMicros();
		const elapsed = Math.max(clock - this.#held.media, 0);
		const at = Math.round(Math.max(held ? held.timestamp + elapsed : 0, clock, this.#held.replayed));
		this.#held.replayed = at;
		let first = held ? new VideoFrame(held, { timestamp: at }) : undefined;
		if (first && this.#held.epoch) epochs.set(first, this.#held.epoch);
		if (first) this.#unread.add(first);
		let attached = this.#active.peek() >= 0;
		if (attached) this.#active.set(this.#active.peek() + 1);
		const release = () => {
			if (attached) {
				attached = false;
				if (this.#active.peek() >= 0) this.#active.set(this.#active.peek() - 1);
				if (this.#active.peek() === 0) this.#park();
			}
			if (first && this.#unread.delete(first)) first.close();
			first = undefined;
		};
		effect.cleanup(release);

		const reader = live.getReader();
		let cancelled = false;
		return new ReadableStream<VideoFrame>(
			{
				pull: async (controller) => {
					const copy = first;
					first = undefined;
					// Already released if the capture closed first.
					if (copy && this.#unread.delete(copy)) {
						controller.enqueue(copy);
						return;
					}

					for (;;) {
						const { value } = await reader.read();
						if (!value) {
							if (!cancelled) controller.close();
							return;
						}

						// Cancelled while this read was resolving, so the stream can no longer take it.
						if (cancelled) {
							value.close();
							return;
						}

						// A frame captured just before the copy's stamp would run time backwards.
						if (!held || value.timestamp > at) {
							controller.enqueue(value);
							return;
						}

						value.close();
					}
				},
				cancel: async (reason) => {
					cancelled = true;
					release();
					await reader.cancel(reason);
				},
			},
			// Pull on demand, so the fanout's queue stays the only buffer and its drop policy holds.
			{ highWaterMark: 0 },
		);
	}

	override close(failure?: { error: unknown }): void {
		super.close(failure);
		this.#held.frame?.close();
		this.#held.frame = undefined;

		for (const frame of this.#unread) frame.close();
		this.#unread.clear();
	}
}

// The newest frame and when it came through, and the latest stamp handed to a new reader. Live frames
// follow the source's order, but a replay is stamped at the clock, and a later frame can be held below it.
// `at` is when the frame was held, and `media` the media clock then, in microseconds.
type Held = { frame?: VideoFrame; epoch?: object; at: Instant; media: number; replayed: number };
