import { Duration } from "@moq/clock";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { Decoder } from "./decoder.ts";

// How long a volume or pan change ramps for.
const FADE = Duration.millis(200);
const MUTE = Duration.millis(5);
const anchored = new WeakSet<AudioParam>();

/** Signals the emitter reads. */
export type EmitterInput = {
	/** The playback volume, from 0 to 1. */
	volume: Getter<number>;

	/**
	 * Silences the audio and stops the download. Muted samples aren't worth the bandwidth,
	 * and the decoder keeps the AudioContext warm so unmuting is still instant.
	 */
	muted: Getter<boolean>;

	/** Pauses playback, which also stops the download. */
	paused: Getter<boolean>;

	/**
	 * Stereo position from -1 (left) to 1 (right). A value outside that range is clamped to it, and one
	 * that is not a finite number centers. Undefined (the default) bypasses the panner; at `0`, Web
	 * Audio's equal-power panner reduces a mono signal by about 3 dB per channel.
	 */
	pan: Getter<number | undefined>;
};

/** Constructor properties for {@link Emitter}. */
export type EmitterProps = Inputs<EmitterInput> & {
	/** Decoder supplying PCM. */
	decoder: Decoder;
};

/** Signals the emitter derives. */
export type EmitterOutput = {
	/** Whether audio should be downloaded. Wired into the decoder's `enabled` input by the owner. */
	enabled: Getter<boolean>;
};

/** A helper that emits audio directly to the speakers. */
export class Emitter {
	/** The decoder supplying samples. */
	readonly decoder: Decoder;

	/** The wired inputs, read-only. */
	readonly in: Readonlys<EmitterInput>;

	readonly #out = {
		enabled: new Signal<boolean>(false),
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<EmitterOutput> = this.#out;

	#signals = new Effect();

	constructor(props: EmitterProps) {
		this.decoder = props.decoder;
		this.in = {
			volume: getter(props.volume ?? 0.5),
			muted: getter(props.muted ?? false),
			paused: getter(props.paused ?? false),
			pan: getter<number | undefined>(props.pan),
		};
		const { pan } = this.in;

		// Only download while playing and unmuted. Volume is an independent output level.
		this.#signals.run((effect) => {
			const enabled = !effect.get(this.in.paused) && !effect.get(this.in.muted);
			this.#out.enabled.set(enabled);
		});

		this.#signals.run((effect) => {
			const root = effect.get(this.decoder.out.root);
			if (!root) return;

			// Seed without subscribing so volume changes fade on the same node.
			const initial = this.#out.enabled.peek() ? this.in.volume.peek() : 0;
			const gain = new GainNode(root.context, { gain: Number.isFinite(initial) ? initial : 0 });
			root.connect(gain);
			effect.cleanup(() => {
				gain.disconnect();
				try {
					root.disconnect(gain);
				} catch {}
			});

			effect.run((inner) => {
				const enabled = inner.get(this.#out.enabled);
				const volume = enabled ? inner.get(this.in.volume) : 0;
				ramp(inner, gain, gain.gain, volume, enabled ? FADE : MUTE);
			});

			// A mute deadline belongs to the gain ramp. Changing the output route must
			// neither restart that deadline nor reconnect a player that's already silent.
			const connected = new Signal(false);
			effect.run((inner) => {
				if (inner.get(this.#out.enabled)) {
					connected.set(true);
					return;
				}
				const latency = "baseLatency" in root.context ? root.context.baseLatency : 0;
				const seconds = typeof latency === "number" && Number.isFinite(latency) ? Math.max(0, latency) : 0;
				inner.timer(() => connected.set(false), MUTE.add(Duration.secs(seconds)));
			});

			// Only entering or leaving panning changes the graph. Seed the position without
			// subscribing here so moves between two positions preserve the running ramp.
			const panning = effect.computed((inner) => inner.get(pan) !== undefined);
			effect.run((route) => {
				const initial = route.get(panning) ? pan.peek() : undefined;
				const panner =
					initial === undefined ? undefined : new StereoPannerNode(root.context, { pan: clampPan(initial) });
				if (panner) {
					gain.connect(panner);
					route.cleanup(() => gain.disconnect());
					route.run((inner) => {
						const position = inner.get(pan);
						if (position !== undefined) ramp(inner, panner, panner.pan, clampPan(position), FADE);
					});
				}

				const tail = panner ?? gain;
				route.run((inner) => {
					if (!inner.get(connected)) return;
					tail.connect(root.context.destination);
					inner.cleanup(() => tail.disconnect());
				});
			});
		});
	}

	/** Stop and release everything this holds. */
	close() {
		this.#signals.close();
	}
}

// Setting an AudioParam to NaN or infinity throws, which would silence the player.
function clampPan(value: number): number {
	return Number.isFinite(value) ? Math.max(-1, Math.min(1, value)) : 0;
}

// Hold the current value on a mid-ramp change. Cancelling alone would snap back
// to the start of the ramp. Linear ramps can also start at or cross zero.
function ramp(effect: Effect, node: AudioNode, param: AudioParam, value: number, duration: Duration) {
	const now = node.context.currentTime;
	const level = Number.isFinite(param.value) ? param.value : 0;
	if (!anchored.has(param)) {
		param.setValueAtTime(level, now);
		anchored.add(param);
	}
	effect.cleanup(() => {
		const current = node.context.currentTime;
		const held = Number.isFinite(param.value) ? param.value : 0;
		param.cancelScheduledValues(current);
		param.setValueAtTime(held, current);
	});
	const target = Number.isFinite(value) ? value : 0;
	param.linearRampToValueAtTime(target, now + duration.asSecs());
}
