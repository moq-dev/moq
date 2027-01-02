import type { Duration } from "@moq/clock";

interface SampleSpan {
	readonly timestamp: number;
	readonly sampleRate: number;
	readonly numberOfFrames: number;
}

/** The parts of a container read the terminal tracks. */
type Update =
	| { readonly kind: "frame"; readonly group: bigint; readonly frame: { readonly timestamp: Duration } }
	| { readonly kind: "gap" }
	| { readonly kind: "end"; readonly group: bigint; readonly end: Duration };

// How far, in microseconds, pre-roll output may end past the pre-roll: it absorbs the restamped
// timestamps' rounding, and is shorter than any codec frame (Opus's shortest is 2.5 ms).
const PREROLL_SLACK = 1_000;

/** The span of output a join or a gap discards while the codec warms up, in microseconds. */
interface Warmup {
	/** Where the first frame's output lands. */
	readonly start: number;
	/** Where output may start. */
	readonly end: number;
	/**
	 * Whether the first frame is now known to be the encoder's first packet, which owes no warmup.
	 * Asked until some of its output is trimmed: dropping the warmup after that would leave a hole.
	 */
	readonly waived?: () => boolean;
}

/** An encoded frame handed to the decoder, on the timeline the decoder saw it. */
export interface Encoded {
	/** Microseconds. */
	readonly timestamp: number;
	/** Microseconds. */
	readonly duration: number;
	readonly payload: Uint8Array;
}

/** The portion of decoded audio that belongs to the source timeline. */
export interface DecodedSpan {
	/** Source timestamp of the first retained frame, in microseconds. */
	readonly timestamp: number;
	/** Decoded frames to skip before copying. */
	readonly frameOffset: number;
	/** Decoded frames to retain after the offset. */
	readonly frames: number;
}

/** Track codec epochs and map decoded output onto the source timeline. */
export class Terminal {
	// Whether media has started on this timeline.
	#started = false;
	#end?: number;
	// Where the catalog closes the rendition, which no codec epoch moves.
	#window = Number.POSITIVE_INFINITY;
	// The group that carried `#end`. It bounds only the terminal packets that follow it there.
	#endGroup?: bigint;
	#epoch?: number;
	#preSkip = 0;
	#preSkipRemaining?: number;
	#warmup = 0;
	// The warmup the first frame owes instead, until it is read.
	#opening?: number;
	// Where output may start, in microseconds: a seek's target, which earlier frames only prime.
	#cutoff?: number;
	#prime = true;
	// Whether anything was read since `clear`: only the first read can be the track's start.
	#read = false;
	#before?: Warmup;
	// The newest frames decoded, back to back and covering the warmup, which re-prime the decoder a
	// gap restarts. Their output is pre-roll for the warmup to trim instead of the audio after the gap.
	#history: Encoded[] = [];
	#covered = 0;
	#preroll: Encoded[] = [];
	// Where the pre-roll ends: output before it only primes the decoder.
	#prerollEnd?: number;

	/** How far decoded output lands before its frame timestamp: the Opus pre-skip, or zero. */
	get delay(): number {
		return Math.round((this.#preSkip * 1_000_000) / 48_000);
	}

	/** The exclusive source endpoint most recently received. */
	get end(): number | undefined {
		return this.#end;
	}

	/** Close the rendition at a catalog end, in microseconds. It outlives every codec epoch and `clear`. */
	close(end: number): void {
		this.#window = Math.min(this.#window, end);
	}

	/**
	 * Reset with Opus pre-skip in 48 kHz frames and warmup in microseconds. Output before `cutoff`, in
	 * microseconds, only primes the decoder, as when a seek reads from before its target. The first frame
	 * owes `opening` rather than `warmup`, which each later gap still does: zero when nothing was read
	 * ahead of it to converge on, so none of it is lost.
	 */
	clear(preSkip = 0, warmup = 0, cutoff?: number, opening = warmup): void {
		this.#started = false;
		this.#cutoff = cutoff;
		this.#end = undefined;
		this.#endGroup = undefined;
		this.#preSkip = preSkip;
		this.#warmup = warmup;
		this.#opening = opening;
		this.#prime = true;
		this.#read = false;
		this.#before = undefined;
		this.#forget();
		this.#resetEpoch();
	}

	/** Whether applying a read would end a codec epoch, as `update` reports. */
	ends(read: Update): boolean {
		if (read.kind === "gap") return this.#started;
		return this.#endGroup !== undefined && read.group > this.#endGroup;
	}

	/**
	 * Apply one ordered consumer read and report whether a codec epoch ended before it. When the
	 * publisher skipped every group below the first frame's (`track`), that frame is the encoder's
	 * first packet: the codec's pre-skip is all the priming it owes, so it takes no warmup. That skip
	 * can arrive after the frame, so `track` is asked again until its output is trimmed.
	 */
	update(read: Update, track: { isSkipped(start: bigint, end: bigint): boolean }): boolean {
		if (read.kind === "gap") {
			this.#read = true;
			this.#prime = true;
			this.#before = undefined;
			this.#preroll = [];
			this.#prerollEnd = undefined;
			this.#resetEpoch();
			return this.#started;
		}
		if (read.kind === "end") {
			// A later group opening with its own end comes from a fresh encoder too.
			const reset = this.ends(read);
			if (reset) this.#restart();
			this.#end = read.end.asMicros();
			this.#endGroup = read.group;
			return reset;
		}
		// A later group after a declared end comes from a fresh encoder; the end's own group carries
		// the stopped encoder's final packets.
		const reset = this.ends(read);
		const first = !this.#read;
		this.#read = true;
		if (reset) this.#restart();
		this.#started = true;
		const warmup = this.#opening ?? this.#warmup;
		this.#opening = undefined;
		const timestamp = read.frame.timestamp.asMicros();
		this.#epoch ??= timestamp;
		if (this.#prime) {
			const primed = this.#reprime(timestamp);
			const { group } = read;
			// On the timeline `span` maps output onto, where this frame's output lands: a pre-skip early,
			// since an Opus packet decodes to the encoder's lookahead before its timestamp.
			const start = timestamp - this.delay;
			this.#before = {
				start,
				end: start + Math.max(0, warmup - primed),
				waived: first ? () => track.isSkipped(0n, group) : undefined,
			};
			this.#waive();
			this.#prime = false;
		}
		return reset;
	}

	/**
	 * Note a frame handed to the decoder, with its duration in microseconds if known. A frame of unknown
	 * duration cannot be restamped, so the pre-roll starts after it.
	 */
	decoded(frame: { readonly timestamp: Duration; readonly payload: Uint8Array }, duration?: Duration): void {
		if (this.#warmup === 0) return;
		const micros = duration?.asMicros() ?? 0;
		if (micros <= 0) {
			this.#history = [];
			this.#covered = 0;
			return;
		}
		this.#history.push({ timestamp: frame.timestamp.asMicros(), duration: micros, payload: frame.payload });
		this.#covered += micros;
		while (this.#covered - this.#history[0].duration >= this.#warmup) {
			this.#covered -= this.#history[0].duration;
			this.#history.shift();
		}
	}

	/** Take the frames to decode, output discarded, before the first frame after a gap. */
	preroll(): Encoded[] {
		const preroll = this.#preroll;
		this.#preroll = [];
		return preroll;
	}

	/** Drop packet history after a codec failure so a replacement cannot replay the corrupt packet. */
	forget(): void {
		this.#forget();
	}

	/**
	 * Whether a decoded sample is pre-roll output alone, which only primes the decoder. A sample
	 * reaching past the pre-roll holds the audio after the gap, so it is not.
	 */
	primes(sample: SampleSpan): boolean {
		const end = this.#prerollEnd;
		if (end === undefined) return false;
		const sampleEnd = sample.timestamp + (sample.numberOfFrames * 1_000_000) / sample.sampleRate;
		if (sampleEnd <= end + PREROLL_SLACK) return true;
		this.#prerollEnd = undefined;
		return false;
	}

	// Restamp the history to end where the first frame after a gap starts, as the pre-roll that
	// re-primes the restarted decoder, returning how much of the warmup it covers. Chrome stamps an
	// AudioDecoder's output from its first input, so the pre-roll carries the timestamps it plays at.
	#reprime(timestamp: number): number {
		let start = timestamp;
		const preroll: Encoded[] = [];
		for (let i = this.#history.length - 1; i >= 0; i--) {
			start -= this.#history[i].duration;
			preroll[i] = { ...this.#history[i], timestamp: start };
		}
		this.#history = preroll;
		this.#preroll = preroll;
		if (preroll.length === 0) return 0;
		this.#epoch = start;
		this.#prerollEnd = timestamp;
		return timestamp - start;
	}

	#forget(): void {
		this.#history = [];
		this.#covered = 0;
		this.#preroll = [];
		this.#prerollEnd = undefined;
	}

	// Start a fresh codec epoch after its declared end, on the same timeline.
	#restart(): void {
		this.#started = false;
		this.#end = undefined;
		this.#endGroup = undefined;
		this.#before = undefined;
		// A fresh encoder's first packets need no frames of the stopped one ahead of them, and no
		// warmup a join or a gap left pending: a wire before lite-07 names the run the publisher
		// skipped across its silence a drop, so after every pause a gap reaches this frame too.
		this.#prime = false;
		this.#forget();
		this.#resetEpoch();
	}

	/** Whether a submitted packet can leave audio after the trims applied by span(). */
	playable(timestamp: Duration, duration: Duration | undefined): boolean {
		this.#waive();
		const start = timestamp.asMicros() - this.delay;
		const first = Math.max(start, this.#epoch ?? start, this.#first ?? start);
		if (first >= this.#limit) return false;
		// Only a known packet end can prove the whole packet is priming.
		return duration === undefined || start + duration.asMicros() > first;
	}

	/** Remove codec pre-skip and terminal padding from one decoded sample. */
	span(sample: SampleSpan): DecodedSpan {
		this.#waive();
		const epoch = this.#epoch ?? sample.timestamp;
		this.#epoch = epoch;

		const delayFrames = Math.floor((this.#preSkip * sample.sampleRate) / 48_000);
		const remaining = this.#preSkipRemaining ?? delayFrames;
		let frameOffset = Math.min(remaining, sample.numberOfFrames);
		this.#preSkipRemaining = remaining - frameOffset;

		const delay = Math.round((delayFrames * 1_000_000) / sample.sampleRate);
		let timestamp = Math.max(epoch, sample.timestamp - delay);
		let frames = sample.numberOfFrames - frameOffset;
		const first = this.#first;
		if (first !== undefined && timestamp < first) {
			const trim = Math.min(frames, Math.ceil(((first - timestamp) * sample.sampleRate) / 1_000_000));
			if (trim > 0 && this.#before) this.#before = { ...this.#before, waived: undefined };
			frameOffset += trim;
			frames -= trim;
			timestamp = timestamp + Math.round((trim * 1_000_000) / sample.sampleRate);
		}
		if (this.#limit <= timestamp) {
			frames = 0;
		} else if (Number.isFinite(this.#limit)) {
			const terminalFrames = Math.round(((this.#limit - timestamp) * sample.sampleRate) / 1_000_000);
			frames = Math.min(frames, terminalFrames);
		}

		return { timestamp, frameOffset, frames };
	}

	// Where output stops: at the source's endpoint or the catalog's, whichever is first.
	get #limit(): number {
		return Math.min(this.#end ?? Number.POSITIVE_INFINITY, this.#window);
	}

	// Drop a warmup the first frame turns out not to owe.
	#waive(): void {
		if (this.#before?.waived?.()) this.#before = { start: this.#before.start, end: this.#before.start };
	}

	// Where output starts: past both the warmup and the cutoff.
	get #first(): number | undefined {
		const before = this.#before?.end;
		if (this.#cutoff === undefined) return before;
		return Math.max(before ?? this.#cutoff, this.#cutoff);
	}

	#resetEpoch(): void {
		this.#epoch = undefined;
		this.#preSkipRemaining = undefined;
	}
}
