import { Duration } from "@moq/clock";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { Fanout } from "./fanout.ts";
import type * as Encoder from "./video/index.ts";

/** Signals the transcoder reads. */
export type TranscodeInput = {
	// The captured frames to re-encode. We subscribe for our own copies and close them.
	source: Getter<Fanout<VideoFrame> | undefined>;
	// The resolved WebCodecs config to mirror.
	config: Getter<VideoEncoderConfig | undefined>;
	// The rendition's encoder settings, read for keyframe cadence so the preview's GOP matches the wire.
	settings: Getter<Encoder.Config | undefined>;
};

/** Constructor options for {@link Transcode}. */
export type TranscodeProps = Inputs<TranscodeInput>;

/** Signals the transcoder derives. */
export type TranscodeOutput = {
	// The decoded output frame. Owned here, closed on each update and on close().
	frame: Getter<VideoFrame | undefined>;
};

/**
 * Encodes the captured frames with the live rendition settings and decodes the result, so the
 * output frame is what a viewer would actually see after transmission.
 */
export class Transcode {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<TranscodeInput>;

	readonly #out = {
		frame: new Signal<VideoFrame | undefined>(undefined),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<TranscodeOutput> = this.#out;

	#signals = new Effect();
	#active?: {
		effect: Effect;
		encoder: VideoEncoder;
		codec: string;
		width: number;
		height: number;
	};

	constructor(props?: TranscodeProps) {
		this.in = {
			source: getter(props?.source),
			config: getter(props?.config),
			settings: getter(props?.settings),
		};
		this.#signals.run(this.#run.bind(this));
		this.#signals.cleanup(() => {
			this.#active?.effect.close();
			this.#active = undefined;
		});
	}

	#run(effect: Effect): void {
		let config = effect.get(this.in.config);
		// Quantizer mode needs a QP with every frame, which the rendition's own control supplies; the
		// preview lets the browser's rate control aim at the same budget instead.
		if (config?.bitrateMode === "quantizer") config = { ...config, bitrateMode: "variable" };
		// A zero grant: the rendition sends nothing, and configure() refuses bitrate 0.
		if (config?.bitrate === 0) config = undefined;
		const active = this.#active;
		if (!config) {
			active?.effect.close();
			this.#active = undefined;
			return;
		}

		if (
			active &&
			active.encoder.state !== "closed" &&
			active.codec === config.codec &&
			active.width === config.width &&
			active.height === config.height
		) {
			try {
				active.encoder.configure(config);
			} catch (error) {
				console.warn("preview: encode configuration error", error);
				active.effect.close();
			}
			return;
		}

		active?.effect.close();
		this.#active = undefined;
		// Config notifications may reconfigure a healthy encoder; only codec/size changes or a
		// previous failure replace the codec pair and its frame ownership scope.
		const run = new Effect();
		try {
			const encoder = this.#start(run, config);
			this.#active = { effect: run, encoder, codec: config.codec, width: config.width, height: config.height };
		} catch (error) {
			console.warn("preview: codec setup error", error);
			run.close();
		}
	}

	#start(effect: Effect, config: VideoEncoderConfig): VideoEncoder {
		const decoder = new VideoDecoder({
			output: (frame: VideoFrame) => {
				if (effect.abort.aborted) {
					frame.close();
					return;
				}
				this.#out.frame.update((prev) => {
					prev?.close();
					return frame;
				});
			},
			error: (err: Error) => {
				console.warn("preview: decode error", err);
				effect.close();
			},
		});
		effect.cleanup(() => {
			if (decoder.state !== "closed") decoder.close();
		});

		const encoder = new VideoEncoder({
			output: (chunk: EncodedVideoChunk) => {
				if (effect.abort.aborted || decoder.state !== "configured") return;
				try {
					decoder.decode(chunk);
				} catch (error) {
					console.warn("preview: decode error", error);
					effect.close();
				}
			},
			error: (err: Error) => {
				console.warn("preview: encode error", err);
				effect.close();
			},
		});
		effect.cleanup(() => {
			if (encoder.state !== "closed") encoder.close();
		});

		effect.cleanup(() => {
			this.#out.frame.update((prev) => {
				prev?.close();
				return undefined;
			});
		});
		encoder.configure(config);

		// The encoder emits Annex B (inline SPS/PPS on keyframes), so the decoder needs no description.
		decoder.configure({ codec: config.codec, optimizeForLatency: true });

		// Re-key on the same cadence as the real encoder so the decoder can start and recover.
		// Microseconds.
		let lastKeyframe: number | undefined;

		effect.run((inner) => {
			const fanout = inner.get(this.in.source);
			if (!fanout) return;

			// Only the newest matters: this feeds a preview, not the wire.
			const reader = fanout.subscribe(inner, 1).getReader();
			inner.cleanup(() => {
				reader.cancel().catch(() => {});
			});

			// Not raced against teardown, which would drop a frame whose read had already resolved.
			inner.spawn(async () => {
				for (;;) {
					const { value: frame } = await reader.read();
					if (!frame) break;

					// Ours now, so close it once the encoder has taken what it needs.
					try {
						if (inner.abort.aborted) break;
						if (encoder.state !== "configured") continue;

						// Mirror Encoder.serve: default to a 2s GOP unless the rendition overrides it.
						const settings = this.in.settings.peek();
						const interval = (settings?.join ?? Duration.secs(2)).asMicros();

						const timestamp = frame.timestamp;
						const keyFrame = lastKeyframe === undefined || lastKeyframe + interval <= timestamp;
						if (keyFrame) lastKeyframe = timestamp;

						encoder.encode(frame, { keyFrame });
					} catch (error) {
						console.warn("preview: encode error", error);
						effect.close();
						break;
					} finally {
						frame.close();
					}
				}
			});
		});

		return encoder;
	}

	/** Stop transcoding and close the last output frame. */
	close(): void {
		this.#signals.close();
		this.#out.frame.update((prev) => {
			prev?.close();
			return undefined;
		});
	}
}
