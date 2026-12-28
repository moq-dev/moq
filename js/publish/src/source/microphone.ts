import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type * as Audio from "../audio/index.ts";
import { captureDevice, confirmDevice, Device, type DeviceProps } from "./device.ts";
import { mediaDevices } from "./media-devices.ts";
import { Retry } from "./retry.ts";
import { ended, type Media, OFF, Phase, type State } from "./types.ts";

/** Signals the microphone reads. */
export type MicrophoneInput = {
	/** Whether to hold the microphone open. Defaults to true. When false the track is stopped and `out.state` turns `off`. */
	enabled: Getter<boolean>;
};

/** Constructor options: the wired inputs, the live-editable constraints, and the device seed. */
export interface MicrophoneProps extends Inputs<MicrophoneInput> {
	/** Seed the device selection; also live-editable via `microphone.device`. */
	device?: DeviceProps;
	/** Seed the capture constraints; also live-editable via `microphone.constraints`. */
	constraints?: Audio.Constraints | Signal<Audio.Constraints | undefined>;
}

/** Signals the microphone derives. */
export type MicrophoneOutput = {
	/** The capture's phase: `prompting` covers the permission prompt and any retry of a failed or lost device. */
	state: Getter<State>;
	/** The live microphone track, otherwise undefined. */
	source: Getter<Media | undefined>;
	/**
	 * What the browser reported once the device could not be opened or reopened, also in `state`. Clears on
	 * the next attempt. A refused permission is the user's choice rather than an error: `state` reports
	 * it as `dismissed`.
	 */
	error: Getter<Error | undefined>;
};

/** Captures audio from a microphone, tracking the available devices. */
export class Microphone {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<MicrophoneInput>;

	/** The available microphones and which one to use. */
	readonly device: Device<"audio">;

	/** The live-editable capture constraints. */
	readonly constraints: Signal<Audio.Constraints | undefined>;

	readonly #state = new Phase();
	readonly #out = {
		state: this.#state.state,
		source: this.#state.source,
		error: this.#state.error,
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<MicrophoneOutput> = this.#out;

	#signals = new Effect();
	#retry = new Retry();

	constructor(props?: MicrophoneProps) {
		this.in = {
			enabled: getter(props?.enabled ?? true),
		};
		this.device = new Device("audio", props?.device);
		this.constraints = Signal.from(props?.constraints);

		this.#signals.run(this.#run.bind(this));
	}

	#run(effect: Effect): void {
		const enabled = effect.get(this.in.enabled);
		if (!enabled) {
			// Being switched off is the app's reset, so a later enable starts with a full budget.
			this.#retry.refund();
			this.#state.set(OFF);
			return;
		}

		// Read the settings before checking the budget, so changing one both reruns this effect and
		// buys it a fresh budget.
		const device = effect.get(this.device.out.requested);
		const constraints = effect.get(this.constraints);

		if (!this.#retry.begin(effect, [device, constraints])) {
			// `failure` is set only when nothing remains, so a backoff stays prompting.
			const failure = this.#retry.spent();
			this.#state.set(failure ? ended(failure) : { kind: "prompting" });

			// Waiting out a backoff, or out of budget entirely, with the same settings. Either way
			// a change to what is plugged in is new information worth acting on now, so watch the
			// device list here and not while healthy, where a rerun would restart a working capture
			// for unrelated device churn.
			const spent = this.device.out.available.peek();
			effect.watch(this.device.out.available, (available) => {
				if (available !== spent) this.#retry.refund();
			});
			const permitted = this.device.out.permission.peek();
			effect.watch(this.device.out.permission, (granted) => {
				if (granted && !permitted) this.#retry.refund();
			});
			return;
		}

		this.#state.set({ kind: "prompting" });

		const finalConstraints: MediaTrackConstraints = {
			...constraints,
			deviceId: device ? { exact: device } : undefined,
		};

		effect.spawn(async () => {
			if (device && !(await confirmDevice(this.device, effect, device))) return;

			let stream: MediaStream | undefined;
			try {
				// Inside the try, since an insecure page or a bad constraint throws without a promise.
				const media = mediaDevices("microphone").getUserMedia({ audio: finalConstraints });

				// If the effect is cancelled, stop any stream that arrives after cancellation too.
				effect.cleanup(() =>
					media.then(
						(stream) =>
							stream.getTracks().forEach((track) => {
								track.stop();
							}),
						() => {},
					),
				);

				stream = await effect.race([media]);
			} catch (error) {
				// Either outcome reruns this effect, which reports a spent budget as `ended`.
				if (!effect.abort.aborted) this.#retry.rejected(error);
				return;
			}

			// A torn-down run is not a failed attempt: whatever cancelled it reruns us.
			if (effect.abort.aborted || !stream) return;

			const track = stream.getAudioTracks()[0] as Audio.StreamTrack | undefined;
			const settings = track?.getSettings();

			// getUserMedia resolved, so we have permission even if no track came back.
			effect.cleanup(captureDevice(this.device, settings?.deviceId));

			// A track that arrives dead already fired "ended", so nothing would ever rerun us.
			if (!track || track.readyState === "ended") {
				this.#retry.ended();
				return;
			}

			this.#retry.succeeded(effect, track);
			this.#state.set({ kind: "live", media: { audio: { track, kind: "voice" } } });
		});
	}

	/** Retry a failed capture immediately with a fresh budget. */
	retry(): void {
		if (this.#retry.waiting && !this.#signals.abort.aborted && this.in.enabled.peek()) this.#retry.refund();
	}

	/** Stop the capture and release the device. */
	close() {
		this.#signals.close();
		this.device.close();
		this.#state.set(OFF);
	}
}
