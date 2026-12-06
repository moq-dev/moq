import { Duration } from "@moq/clock";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { Decoder } from "./decoder.ts";

// How long a volume change ramps for.
const FADE = Duration.millis(200);

/** Signals the emitter reads. */
export type EmitterInput = {
	volume: Getter<number>;

	// Silences the audio and stops the download. Muted samples aren't worth the bandwidth,
	// and the decoder keeps the AudioContext warm so unmuting is still instant.
	muted: Getter<boolean>;

	// Pauses playback, which also stops the download.
	paused: Getter<boolean>;
};

/** Constructor properties for {@link Emitter}. */
export type EmitterProps = Inputs<EmitterInput> & {
	/** Decoder supplying PCM. */
	decoder: Decoder;
};

/** Signals the emitter derives. */
export type EmitterOutput = {
	// Whether audio should be downloaded. Wired into the decoder's `enabled` input by the owner.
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

			const release = this.#signals.run((chain) => this.#runChain(chain, root));
			// The decoder can keep a replaced graph playing out its tail, so its chain stays connected
			// until the decoder closes that graph's context.
			effect.cleanup(() => onClosed(root.context, release));
		});
	}

	// Route `root` to the speakers through a gain that follows the volume, mute, and pause.
	#runChain(effect: Effect, root: AudioNode): void {
		// Seed the level without subscribing: rebuilding the node on a volume change would jump
		// straight to the new level and skip the fade below.
		const gain = new GainNode(root.context, { gain: this.in.muted.peek() ? 0 : this.in.volume.peek() });
		root.connect(gain);

		effect.run((inner) => {
			// We only connect/disconnect when enabled to save power.
			// Otherwise the worklet keeps running in the background returning 0s.
			const enabled = inner.get(this.#out.enabled);
			if (!enabled) return;

			gain.connect(root.context.destination); // speakers
			inner.cleanup(() => gain.disconnect());
		});

		effect.run((inner) => {
			// On a change, hold wherever the ramp in progress has reached, so the next one starts from
			// there. Cancelling alone would snap back to the level the ramp started from.
			inner.cleanup(() => {
				const now = gain.context.currentTime;
				const level = gain.gain.value;
				gain.gain.cancelScheduledValues(now);
				gain.gain.setValueAtTime(level, now);
			});

			// Linear, like the publisher's gain: an exponential ramp can't start from or reach silence.
			const volume = inner.get(this.in.muted) ? 0 : inner.get(this.in.volume);
			gain.gain.linearRampToValueAtTime(volume, gain.context.currentTime + FADE.asSecs());
		});
	}

	/** Stop and release everything this holds. */
	close() {
		this.#signals.close();
	}
}

// Run `fn` once `context` has closed.
function onClosed(context: BaseAudioContext, fn: () => void): void {
	if (context.state === "closed") {
		fn();
		return;
	}
	const check = () => {
		if (context.state !== "closed") return;
		context.removeEventListener("statechange", check);
		fn();
	};
	context.addEventListener("statechange", check);
}
