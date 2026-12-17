import type { Message, Reading, State } from "./render.ts";
import { Renderer } from "./renderer.ts";
import { AudioRingBuffer } from "./ring-buffer.ts";

// Where a measuring worklet in this context's global scope, such as the audio-quality harness's
// output tap, learns what each quantum left missing, which the faded and filled PCM no longer shows.
const RENDERED = Symbol.for("@moq/watch/rendered");
type Observer = { [RENDERED]?: (frame: number, missing: number) => void };

class Render extends AudioWorkletProcessor {
	// Created by the main thread's init message.
	#renderer?: Renderer;
	#underflow = 0;
	#stateCounter = 0;
	#epoch = 0;
	#playing = true;
	// The shared clock's latest reading, which the ring plays onto.
	#clock?: Reading;

	constructor() {
		super();

		this.port.onmessage = (event: MessageEvent<Message>) => {
			const msg = event.data;
			const ring = this.#renderer?.ring;
			if (msg.type === "init") {
				this.#playing = msg.playing ?? true;
				this.#renderer = new Renderer(new AudioRingBuffer(msg), this.#playing);
				this.#underflow = 0;
				this.#clock = undefined;
			} else if (msg.type === "data") {
				ring?.write(msg.timestamp, msg.data);
			} else if (msg.type === "received") {
				ring?.received(msg.end);
			} else if (msg.type === "clock") {
				this.#clock = msg;
			} else if (msg.type === "latency") {
				ring?.setLatency(msg.latency, msg);
				// The clock moves with the delay, so the terms carry where it stands under them.
				this.#clock = msg.clock;
			} else if (msg.type === "end") {
				ring?.end(msg.timestamp);
			} else if (msg.type === "truncate") {
				ring?.truncate(msg.timestamp);
			} else if (msg.type === "reset") {
				if (msg.next) ring?.next();
				else {
					ring?.reset();
					this.#renderer?.reset();
				}
				this.#epoch = msg.epoch;
				this.#playing = msg.playing ?? true;
				// A reset ends the timeline the clock was read on.
				this.#clock = undefined;
			} else if (msg.type === "playing" && msg.epoch === this.#epoch) {
				this.#playing = msg.playing;
			}
			if (this.#renderer) this.#renderer.playing = this.#playing;
		};
	}

	process(_inputs: Float32Array[][], outputs: Float32Array[][], _parameters: Record<string, Float32Array>) {
		const output = outputs[0];
		const renderer = this.#renderer;
		if (!renderer) return true;
		const ring = renderer.ring;
		const clock = this.#clock;
		ring.clock(
			clock?.timestamp !== undefined ? clock.timestamp + (currentTime - clock.time) * 1_000_000 : undefined,
		);
		const samplesRead = renderer.render(output);
		const missing = renderer.missing(output[0].length, samplesRead);
		(globalThis as Observer)[RENDERED]?.(currentFrame, missing);

		if (samplesRead < output[0].length) {
			this.#underflow += missing;
		} else if (this.#underflow > 0) {
			console.debug(`audio underflow: ${Math.round((1000 * this.#underflow) / ring.rate)}ms`);
			this.#underflow = 0;
		}

		// The main thread can't read worklet state directly, so ship it across periodically.
		this.#stateCounter++;
		if (this.#stateCounter >= 5) {
			this.#stateCounter = 0;
			const state: State = {
				type: "state",
				timestamp: ring.timestamp,
				time: currentTime + output[0].length / ring.rate,
				stalled: ring.stalled,
				anchored: ring.anchored,
				underruns: ring.underruns,
				skips: ring.skips,
				trimmed: ring.trimmed,
				accelerated: ring.accelerated,
				silent: ring.silent,
				epoch: this.#epoch,
			};
			this.port.postMessage(state);
		}

		return true;
	}
}

registerProcessor("render", Render);
