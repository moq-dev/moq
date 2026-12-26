/**
 * Fan the tap worklet out from a player's output node, and collect what it reports.
 *
 * The tap reaches the destination through a zero gain, because Web Audio only renders what the
 * destination pulls: left dangling it would never be asked for a quantum. The zero gain keeps it out
 * of what the listener hears.
 *
 * @module
 */
import type { Counts } from "./quantum.ts";
import { type Gap, RECORD_CHANNELS } from "./schema.ts";
import TapWorklet from "./tap-worklet.ts?worklet";

/** What the worklet is constructed with. */
export type TapInit = {
	/** The silence floor, as an RMS level. */
	floor: number;
	/** Post the PCM the player rendered, for listening. */
	record?: boolean;
};

/** Recorded PCM: interleaved quanta, contiguous from the render frame the first started at. */
export type Recording = {
	frame: number;
	chunks: Float32Array[];
};

/** One AudioWorklet render quantum, in frames. */
const QUANTUM = 128;

/**
 * Recorded quanta gathered across a player's rebuilt graphs, until drained as one run of interleaved
 * float32 PCM. A tap about to close hands over what it still holds, so a rebuild loses none of it.
 */
export class Recorder {
	#pending: Recording[] = [];
	// The render frame the next recorded quantum should start at.
	#expected: number | undefined;
	readonly #note: (message: string) => void;

	constructor(note: (message: string) => void) {
		this.#note = note;
	}

	add(recordings: Recording[]): void {
		for (const r of recordings) {
			// A rebuilt graph starts a new render clock, which a listener hears as a cut. Chromium's
			// currentFrame occasionally labels one report a quantum early and the next back on the
			// chain, with every quantum still present, so a single-quantum slip is not a cut.
			if (this.#expected !== undefined && Math.abs(r.frame - this.#expected) > QUANTUM)
				this.#note(`record: discontinuity at frame ${r.frame}, expected ${this.#expected}`);
			this.#expected = r.frame + r.chunks.reduce((n, c) => n + c.length / RECORD_CHANNELS, 0);
			this.#pending.push(r);
		}
	}

	/** Everything added since the last drain: the render frame it starts at, and its PCM as base64. */
	drain(): { frame: number; pcm: string } | undefined {
		const recordings = this.#pending.splice(0, this.#pending.length);
		const first = recordings[0];
		if (!first) return undefined;
		const chunks = recordings.flatMap((r) => r.chunks);
		const bytes = new Uint8Array(chunks.reduce((n, chunk) => n + chunk.byteLength, 0));
		let offset = 0;
		for (const chunk of chunks) {
			bytes.set(new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength), offset);
			offset += chunk.byteLength;
		}
		let binary = "";
		for (let i = 0; i < bytes.length; i += 0x8000) binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
		return { frame: first.frame, pcm: btoa(binary) };
	}
}

/** The ledger's counts, plus the click detector's and the peak meter's since the tap started. */
export type TapCounts = Counts & {
	/** Clicks at the output. */
	clicks: number;
	/** Output inside buzzing blocks, in ms. */
	buzz: number;
	/** Output samples at or past full scale. */
	clipped: number;
};

/** What the worklet posts every few dozen quanta. */
export type TapReport = {
	/** Cumulative since the first audible quantum, but for the detector's and the meter's, cumulative since the tap started. */
	counts: TapCounts;
	/** Gaps closed since the last report. */
	gaps: Gap[];
	/** The true peak since the last report, as a linear amplitude. */
	truePeak: number;
	/** Whether this answers a finish, so no gap is still open. */
	finished: boolean;
	/** The quanta rendered since the last report, when recording. */
	pcm?: Recording;
};

/** A running tap. */
export type Tap = {
	/** The latest cumulative counts, or undefined before the first report. */
	counts(): TapCounts | undefined;
	/** Gaps closed since the last call. */
	take(): Gap[];
	/** The true peak reported since the last call, as a linear amplitude, or undefined with no report since. */
	truePeak(): number | undefined;
	/** Recorded quanta since the last call, when recording. */
	recorded(): Recording[];
	/** Close a gap still open, and resolve once its report is in for {@link take}. */
	finish(): Promise<void>;
	close(): void;
};

/** Attach a tap to `root`. */
export async function tap(root: AudioNode, init: TapInit): Promise<Tap> {
	const context = root.context as AudioContext;
	await context.audioWorklet.addModule(await TapWorklet());

	const node = new AudioWorkletNode(context, "audio-quality-tap", {
		numberOfInputs: 1,
		numberOfOutputs: 1,
		outputChannelCount: [1],
		// A recording keeps a fixed layout: the player's output mixed to stereo.
		...(init.record ? { channelCount: RECORD_CHANNELS, channelCountMode: "explicit" as const } : {}),
		processorOptions: init,
	});
	const mute = new GainNode(context, { gain: 0 });
	root.connect(node);
	node.connect(mute);
	mute.connect(context.destination);

	let counts: TapCounts | undefined;
	const gaps: Gap[] = [];
	let truePeak: number | undefined;
	const recordings: Recording[] = [];
	let reported: (() => void) | undefined;
	node.port.onmessage = (event: MessageEvent<TapReport>) => {
		counts = event.data.counts;
		gaps.push(...event.data.gaps);
		truePeak = Math.max(truePeak ?? 0, event.data.truePeak);
		if (event.data.pcm) recordings.push(event.data.pcm);
		// A periodic report already in flight is not the answer, and may still miss the open gap.
		if (event.data.finished) reported?.();
	};

	return {
		counts: () => counts,
		take: () => gaps.splice(0, gaps.length),
		truePeak() {
			const peak = truePeak;
			truePeak = undefined;
			return peak;
		},
		recorded: () => recordings.splice(0, recordings.length),
		finish() {
			const done = new Promise<void>((resolve) => {
				reported = resolve;
			});
			node.port.postMessage("finish");
			return done;
		},
		close() {
			node.port.onmessage = null;
			root.disconnect(node);
			node.disconnect();
			mute.disconnect();
		},
	};
}
