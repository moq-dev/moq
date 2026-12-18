import { Duration } from "@moq/clock";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { Decoder } from "./decoder.ts";

// How long a volume change ramps for.
const FADE = Duration.millis(200);
const MUTE = Duration.millis(5);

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

	// The gain node used to adjust the volume.
	#gain = new Signal<GainNode | undefined>(undefined);

	constructor(props: EmitterProps) {
		this.decoder = props.decoder;
		this.in = {
			volume: getter(props?.volume ?? 0.5),
			muted: getter(props?.muted ?? false),
			paused: getter(props?.paused ?? false),
		};

		// Only download while playing and unmuted. Volume is an independent output level.
		this.#signals.run((effect) => {
			const enabled = !effect.get(this.in.paused) && !effect.get(this.in.muted);
			this.#out.enabled.set(enabled);
		});

		this.#signals.run((effect) => {
			const root = effect.get(this.decoder.out.root);
			if (!root) return;

			// Seed the level without subscribing: rebuilding the node on a volume change would jump
			// straight to the new level and skip the fade below.
			const gain = new GainNode(root.context, { gain: this.#out.enabled.peek() ? this.in.volume.peek() : 0 });
			root.connect(gain);

			effect.set(this.#gain, gain);

			effect.cleanup(() => gain.disconnect());
			effect.run((inner) => {
				if (inner.get(this.#out.enabled)) gain.connect(root.context.destination);
				else {
					// Leave the node connected through the ramp and a device callback.
					// Re-enabling cancels the disconnect, even during the ramp.
					const latency = "baseLatency" in root.context ? root.context.baseLatency : 0;
					const seconds = typeof latency === "number" && Number.isFinite(latency) ? Math.max(0, latency) : 0;
					inner.timer(() => gain.disconnect(), MUTE.add(Duration.secs(seconds)));
				}
			});
		});

		this.#signals.run((effect) => {
			const gain = effect.get(this.#gain);
			if (!gain) return;

			// On a change, hold wherever the ramp in progress has reached, so the next one starts from
			// there. Cancelling alone would snap back to the level the ramp started from.
			effect.cleanup(() => {
				const now = gain.context.currentTime;
				const level = gain.gain.value;
				gain.gain.cancelScheduledValues(now);
				gain.gain.setValueAtTime(level, now);
			});

			// Linear, like the publisher's gain: an exponential ramp can't start from or reach silence.
			const enabled = effect.get(this.#out.enabled);
			const volume = enabled ? effect.get(this.in.volume) : 0;
			gain.gain.linearRampToValueAtTime(volume, gain.context.currentTime + (enabled ? FADE : MUTE).asSecs());
		});
	}

	/** Stop and release everything this holds. */
	close() {
		this.#signals.close();
	}
}
