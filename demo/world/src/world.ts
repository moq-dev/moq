/**
 * The non-UI viewer: plays a world's video, publishes this viewer's controls, and measures the
 * round trip between them.
 *
 * @module
 */

import { type Instant as ClockInstant, Instant, now } from "@moq/clock";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import { Player } from "@moq/watch";
import { Controls } from "./controls.ts";
import { Latency, type Paint, remember, type Sample } from "./latency.ts";
import { MARKER_HEIGHT, MARKER_WIDTH, readMarker } from "./marker.ts";
import { type Timing, TimingSchema } from "./schemas.ts";

/** Inputs of {@link World}. */
interface WorldProps {
	/** The relay connection, borrowed. */
	connection: Moq.Connection;
	/** Path of the world's broadcast. */
	broadcast: Moq.Signals.Getter<Moq.Path.Valid>;
	/** The prefix viewers publish their controls beneath. */
	viewerPrefix: Moq.Signals.Getter<Moq.Path.Valid>;
	/** Whether this is known to be the only viewer, so the pixel marker can only answer it. */
	singleViewer: Moq.Signals.Getter<boolean>;
	/** Where to draw. */
	canvas?: HTMLCanvasElement;
}

/** Plays and steers one world. */
export class World {
	/** This viewer's input. */
	readonly controls: Controls;
	/** The video pipeline. */
	readonly player: Player;
	/** The newest measured round trip. */
	readonly sample: Moq.Signals.Getter<Sample | undefined>;
	/** The newest painted frame. */
	readonly paint: Moq.Signals.Getter<Paint | undefined>;
	/** What the producer reports of its video, if it does. */
	readonly video: Moq.Signals.Getter<Timing["video"] | undefined>;

	#sample = new Moq.Signals.Signal<Sample | undefined>(undefined);
	#paint = new Moq.Signals.Signal<Paint | undefined>(undefined);
	#video = new Moq.Signals.Signal<Timing["video"] | undefined>(undefined);
	#latency: Latency;
	#arrived = new Map<number, ClockInstant>();
	#decoded = new Map<number, ClockInstant>();
	#connection: Moq.Connection;
	#signals = new Moq.Signals.Effect();

	constructor(props: WorldProps) {
		const { connection, canvas } = props;
		this.#connection = connection;
		this.sample = this.#sample;
		this.paint = this.#paint;
		this.video = this.#video;
		this.#latency = new Latency(props.singleViewer);

		this.controls = new Controls({
			origin: new Moq.Signals.Derived([connection.status, connection.origin], (status, origin) =>
				status === "connected" ? origin : undefined,
			),
			viewerPrefix: props.viewerPrefix,
			latency: this.#latency,
		});
		this.#signals.cleanup(() => this.controls.close());

		const player = new Player({
			origin: connection.origin,
			name: props.broadcast,
			delay: "instant",
			video: { canvas, backend: "2d", visible: "always" },
			audio: { muted: true },
		});
		this.player = player;
		this.#signals.cleanup(() => player.close());

		this.#signals.cleanup(
			player.sync.out.timestamp.subscribe((at) => at && remember(this.#arrived, micros(at), now())),
		);
		this.#signals.cleanup(
			player.video.out.timestamp.subscribe((at) => at && remember(this.#decoded, micros(at), now())),
		);
		// Reading back pixels is slow, so tell the canvas to expect it.
		const context = canvas?.getContext("2d", { willReadFrequently: props.singleViewer.peek() });
		this.#signals.cleanup(
			player.renderer.out.timestamp.subscribe((at) => {
				if (!at) return;
				const paint = this.#measure(micros(at));
				this.#paint.set(paint);
				const sample = this.#latency.painted(paint, () => {
					if (!context) return undefined;
					return readMarker(context.getImageData(0, 0, MARKER_WIDTH, MARKER_HEIGHT).data);
				});
				if (sample) this.#sample.set(sample);
			}),
		);
		this.#signals.run(this.#runTiming.bind(this));
	}

	/** A sentence on what the viewer is doing, or why it cannot. Tracked by `effect`. */
	status(effect: Moq.Signals.Effect): string {
		const { video, renderer, broadcast } = this.player;
		const playback =
			effect.get(video.source.out.error) ?? effect.get(video.out.error) ?? effect.get(renderer.out.error);
		if (playback) return playback.message;
		const failed = effect.get(this.#connection.error);
		if (failed) return `Could not connect: ${failed.message}`;
		const status = effect.get(this.#connection.status);
		if (status === "connecting") return "Connecting…";
		if (status !== "connected") return "Disconnected";
		if (!effect.get(broadcast.out.active)) return "Waiting for the world…";
		return effect.get(renderer.out.timestamp) ? "Connected" : "Waiting for a frame…";
	}

	/** Stop playback and input. Idempotent. */
	close(): void {
		this.#signals.close();
	}

	#measure(timestampUs: number): Paint {
		const at = now();
		const arrived = this.#arrived.get(timestampUs);
		const decoded = this.#decoded.get(timestampUs);
		return {
			timestampUs,
			at: at.since(Instant.ZERO).asMillis(),
			decodeMs: arrived && decoded?.since(arrived).asMillis(),
			renderMs: decoded && at.since(decoded).asMillis(),
		};
	}

	#runTiming(effect: Moq.Signals.Effect): void {
		// Nothing measured on another broadcast describes this one.
		this.#latency.timing = undefined;
		this.#sample.set(undefined);
		this.#paint.set(undefined);
		this.#video.set(undefined);
		const active = effect.get(this.player.broadcast.out.active);
		if (!active) return;

		const timing = new Json.Snapshot.Consumer({ track: active.track("frame-timing"), schema: TimingSchema });
		effect.cleanup(() => timing.close());
		effect.spawn(async () => {
			try {
				for (;;) {
					const snapshot = (await timing.next())?.value;
					if (!snapshot) break;
					this.#latency.timing = true;
					this.#video.set(snapshot.video);
					const sample = this.#latency.timed(snapshot.frames, this.controls.viewer.peek());
					if (sample) this.#sample.set(sample);
				}
			} catch (error) {
				// Optional: a world model need not publish it.
				if (!effect.abort.aborted) console.debug("frame timing unavailable", error);
			} finally {
				timing.close();
			}
			if (effect.abort.aborted) return;
			this.#video.set(undefined);
			this.#latency.timing = false;
		});
	}
}

function micros(at: { asMicros(): number }): number {
	return Math.trunc(at.asMicros());
}
