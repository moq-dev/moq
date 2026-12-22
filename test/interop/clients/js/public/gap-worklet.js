// Count contiguous silent render quanta, including silence still open at the end of the measurement.
class Gap extends AudioWorkletProcessor {
	quiet = 0;
	longest = 0;
	// Where the longest silence started, in frames since the first quantum.
	start = 0;
	rendered = 0;
	done = false;

	constructor(options) {
		super();
		this.floor = options.processorOptions.floor;
		this.port.onmessage = () => {
			this.done = true;
			this.port.postMessage({
				rendered: this.rendered,
				millis: (1000 * this.longest) / sampleRate,
				at: (1000 * this.start) / sampleRate,
			});
		};
	}

	process([input]) {
		if (this.done) return false;
		if (!this.rendered) this.port.postMessage("ready");
		const frames = input[0]?.length ?? 128;
		let power = 0;
		for (const channel of input) {
			for (const value of channel) power += value * value;
		}
		this.quiet = power > frames * input.length * this.floor ** 2 ? 0 : this.quiet + frames;
		this.rendered += frames;
		if (this.quiet > this.longest) {
			this.longest = this.quiet;
			this.start = this.rendered - this.quiet;
		}
		return true;
	}
}

registerProcessor("gap", Gap);
