/**
 * Reduces PCM a player rendered to what a listener would notice: each tone's pitch, how long it
 * sounded, how much silence interrupted it, and whether both channels survived.
 *
 * Pure, so it is tested against synthetic PCM and shipped into the page that records.
 *
 * @module
 */

/** What each stretch of the broadcast is encoded as. The tones tell them apart in a recording. */
export const STAGES = [
	{ name: "opus", codec: "opus", rate: 48_000, channels: 1, hz: 440, ms: 5000 },
	{ name: "aac", codec: "mp4a.40.2", rate: 44_100, channels: 1, hz: 660, ms: 4000 },
	{ name: "stereo", codec: "mp4a.40.2", rate: 44_100, channels: 2, hz: 880, ms: 4000 },
] as const;

/** The right channel's level over the left's in the stereo stage. */
export const BALANCE = 0.5;

/** One stretch of the broadcast: a tone the listener should hear for a known time. */
export type Phase = { hz: number; ms: number };

/** What a phase sounded like. */
export type Heard = {
	/** The pitch measured across the phase, in Hz. */
	hz: number;
	/** How long it sounded, in ms. */
	ms: number;
	/** Silence inside it, between its first and last sound, in ms. */
	gap: number;
	/** The right channel's level over the left's. */
	balance: number;
};

/** Blocks are long enough to hold several cycles of the lowest tone and short enough to place an edge. */
const BLOCK_MS = 10;
/** Quieter than this is silence. The tones play at 0.35 RMS. */
const FLOOR = 0.01;
/** Blocks in a row that make a tone rather than a codec's transient: longer than two AAC packets. */
const RUN = 5;

const rms = (pcm: Float32Array): number => Math.sqrt(pcm.reduce((sum, x) => sum + x * x, 0) / pcm.length);

/** The pitch of a clean tone, from the time between its first and last rising zero crossing. */
export function pitch(pcm: Float32Array, rate: number): number {
	let first: number | undefined;
	let last = 0;
	let cycles = -1;
	for (let i = 1; i < pcm.length; i++) {
		const [a, b] = [pcm[i - 1], pcm[i]];
		if (a >= 0 || b < 0) continue;
		last = i - 1 + a / (a - b);
		first ??= last;
		cycles++;
	}
	return first === undefined || cycles < 1 ? 0 : (cycles * rate) / (last - first);
}

/** Split a recording into its phases, by which tone each block is nearest. Unheard phases are undefined. */
export function hear(left: Float32Array, right: Float32Array, rate: number, phases: Phase[]): (Heard | undefined)[] {
	const size = Math.round((rate * BLOCK_MS) / 1000);
	const blocks: { phase: number | undefined; start: number }[] = [];
	for (let start = 0; start + size <= left.length; start += size) {
		const block = left.subarray(start, start + size);
		const hz = pitch(block, rate);
		const nearest = phases.reduce(
			(best, phase, i) => (Math.abs(phase.hz - hz) < Math.abs(phases[best].hz - hz) ? i : best),
			0,
		);
		blocks.push({ phase: rms(block) < FLOOR ? undefined : nearest, start });
	}
	return phases.map((_, index) => {
		// A codec starting cold rings at any pitch for a packet, so an edge takes a run of the tone.
		const holds = (at: number) =>
			at + RUN <= blocks.length && blocks.slice(at, at + RUN).every((block) => block.phase === index);
		const from = blocks.findIndex((_, at) => holds(at));
		if (from < 0) return undefined;
		const to = blocks.findLastIndex((_, at) => holds(at)) + RUN;
		const inside = blocks.slice(from, to);
		const silent = inside.filter((block) => block.phase === undefined).length;
		// Each edge block straddles a transition, so the pitch and level come from between them.
		const start = blocks[Math.min(from + 1, to - 1)].start;
		const end = blocks[Math.max(to - 2, from)].start + size;
		return {
			hz: pitch(left.subarray(start, end), rate),
			ms: inside.length * BLOCK_MS,
			gap: silent * BLOCK_MS,
			balance: rms(right.subarray(start, end)) / rms(left.subarray(start, end)),
		};
	});
}
