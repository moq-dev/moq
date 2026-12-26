// Report every run of contiguous silent render quanta, including one still open at the end.
// Where the player's render worklet reports the samples each quantum's ring left missing, which its
// page learns only once the main thread runs again.
const RENDERED = Symbol.for("@moq/watch/rendered");

// A device pulls several quanta at once, so only a longer wait than that is a pause.
const PAUSE_MS = 40;

class Gap extends AudioWorkletProcessor {
	quiet = 0;
	// When the open run started, on the epoch the page's samples share.
	since = 0;
	// What the ring left missing in the open run, in samples, and in the quantum being rendered.
	missing = 0;
	short = 0;
	// Bounded by the measurement window: each run takes a silent quantum and an audible one.
	silences = [];
	rendered = 0;
	// Where the audio thread stopped, at most one per PAUSE_MS of that window, and when it last ran.
	pauses = [];
	ran = 0;
	done = false;

	constructor(options) {
		super();
		this.floor = options.processorOptions.floor;
		globalThis[RENDERED] = (_frame, missing) => {
			this.short = missing;
		};
		this.port.onmessage = () => {
			this.done = true;
			this.close();
			this.port.postMessage({ rendered: this.rendered, silences: this.silences, pauses: this.pauses });
		};
	}

	close() {
		if (this.quiet) {
			this.silences.push({
				at: this.since,
				duration: (1000 * this.quiet) / sampleRate,
				missing: (1000 * this.missing) / sampleRate,
			});
		}
		this.quiet = 0;
		this.missing = 0;
	}

	process([input]) {
		if (this.done) return false;
		if (!this.rendered) this.port.postMessage("ready");
		const now = Date.now();
		if (this.ran && now - this.ran >= PAUSE_MS) this.pauses.push({ at: this.ran, duration: now - this.ran });
		this.ran = now;
		const frames = input[0]?.length ?? 128;
		let power = 0;
		for (const channel of input) {
			for (const value of channel) power += value * value;
		}
		if (power > frames * input.length * this.floor ** 2) this.close();
		else {
			if (!this.quiet) this.since = now;
			this.quiet += frames;
			this.missing += this.short;
		}
		this.rendered += frames;
		return true;
	}
}

registerProcessor("gap", Gap);
