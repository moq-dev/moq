/** Reduce push-to-talk evidence without substituting missing observations with zero. @module */
import { join } from "node:path";
import type { measurement } from "./src/ptt";
import type { Sample } from "./src/schema";

// The driver's final write adds the page's state to the result.
type Result = ReturnType<typeof measurement.result> & { state?: ReturnType<typeof measurement.state> };
const [directory, ...rest] = process.argv.slice(2);
if (!directory || rest.length) throw new Error("usage: ptt-analyze.ts RUN_DIR");
const result: Result = await Bun.file(join(directory, "presses.json")).json();
// The native listener's `moq play --metrics`, on its own clock.
const native: Sample[] = (await Bun.file(join(directory, "native.ndjson")).text())
	.split("\n")
	.filter((line) => line.trim() !== "")
	.map((line) => JSON.parse(line));
// Where the native player resumed after each declared silence, by its first sample's timestamp.
const utterances = new Map(
	native
		.flatMap((sample) => sample.utterances ?? [])
		.map((utterance) => [Math.round(utterance.timestamp * 1000), utterance]),
);
// How far the native clock runs ahead of the page's, one sample per head: the head's resume, less
// its container write. The difference is local delivery, a few ms against mutes of seconds.
const clocks: number[] = [];
if (result.presses.length !== 44 || result.presses.some((press, i) => press.on !== (i % 2 === 0))) {
	throw new Error("expected 22 complete presses");
}
if (result.captureError || result.errors.length) throw new Error("invalid capture");
const encoded = new Map(result.encoded.map((frame) => [frame.timestamp, frame]));
const sent = new Map(result.sent.map((frame) => [frame.timestamp, frame]));
// Frames only: a declared end shares its timestamp with the next utterance's first frame.
const arrivals = new Map(result.arrivals.filter((a) => !a[4]).map((frame) => [Math.round(frame[1] * 1000), frame]));
// The playout target the ring held at `at`: it checks each write against the delay of that moment,
// which "auto" moves with its estimate.
const delayAt = (at: number) => result.delays.findLast((entry) => entry.at <= at)?.delay;
// The first decode of each timestamp; a later one would be a re-decode, not the frame's first.
const decoded = new Map<number, (typeof result.decoded)[number]>();
for (const frame of result.decoded) if (!decoded.has(frame.timestamp)) decoded.set(frame.timestamp, frame);
const presses = result.presses
	.filter((press) => press.on)
	.map((press, i) => {
		const release = result.presses[i * 2 + 1];
		if (!release || release.on) throw new Error(`press ${i + 1} has no release`);
		const input = result.submitted.filter((frame) => frame.at >= press.at && frame.at < release.at);
		const output = input.flatMap((frame) => encoded.get(frame.timestamp) ?? []);
		const published = output.flatMap((frame) => sent.get(frame.timestamp) ?? []);
		const received = published.flatMap((frame) => {
			const received = arrivals.get(frame.timestamp);
			return received ? [received] : [];
		});
		const earliest = received.toSorted((a, b) => a[0] - b[0])[0];
		// An onset during a zero-gap press may belong to its still-playing predecessor.
		// A looping tone has no utterance ID, so only separated presses have identifiable onsets.
		const separated = i === 0 || i >= 8;
		const audible = separated
			? result.audible.find(
					(frame) => frame.at >= press.at && frame.at < (result.presses[(i + 1) * 2]?.at ?? Infinity),
				)
			: undefined;
		// One-way delivery is the slowest frame the start waited on, measured from its first sample's
		// capture: it covers packetization, transport, queueing and retransmission. What remains of the
		// start is the player's own added latency; projected device output is reported apart from it.
		const head = input[0]?.timestamp;
		const waited = input.flatMap((frame) => {
			const arrival = arrivals.get(frame.timestamp);
			if (!audible || head === undefined || !arrival || arrival[0] > audible.rendered) return [];
			return [arrival[0] - press.at - (frame.timestamp - head) / 1000];
		});
		const delivery = waited.length ? Math.max(...waited) : null;
		// What "auto"'s jitter estimate reads off this utterance: how far its frames' arrivals stray
		// from their media timestamps, slowest minus fastest. An ideal path leaves only capture cadence.
		const offsets = received.map(([at, media]) => at - media);
		const spread = offsets.length ? Math.max(...offsets) - Math.min(...offsets) : null;
		const first = input[0];
		const resumed = first ? utterances.get(first.timestamp) : undefined;
		const written = first ? sent.get(first.timestamp) : undefined;
		if (resumed && written) clocks.push(resumed.at - written.at);
		// The first PCM that reached the delay from the head: the ring leaves its stall on it, and a
		// later frame decoded before the onset only adds to a ring already playing.
		const filled = input
			.flatMap((frame) => decoded.get(frame.timestamp) ?? [])
			.toSorted((a, b) => a.at - b.at)
			.find((frame) => {
				const delay = delayAt(frame.at);
				return delay !== undefined && frame.timestamp + (frame.duration ?? 0) - first.timestamp >= delay * 1000;
			});
		// The head frame's path from the press to projected output, one boundary after another, so
		// the parts sum to `audible`. Capture and packetization split at the head frame's end on the
		// media clock, placed against the newest captured chunk delivered before the press.
		const path = (() => {
			if (!audible || !first || !press.capture || !filled) return null;
			const write = sent.get(first.timestamp);
			const arrival = arrivals.get(first.timestamp);
			const output = decoded.get(first.timestamp);
			if (!write || !arrival || !output) return null;
			const pressed = press.capture.end / 1000 + (press.at - press.capture.at);
			const packetization = (first.timestamp + (first.duration ?? 0)) / 1000 - pressed;
			return {
				capture: first.at - press.at - packetization,
				packetization,
				encode: write.at - first.at,
				network: arrival[0] - write.at,
				decode: output.at - arrival[0],
				jitter_buffer: filled.at - output.at,
				render: audible.rendered - filled.at,
				device: audible.at - audible.rendered,
			};
		})();
		return {
			press: i + 1,
			gap: result.presses[i * 2 - 1] ? press.at - result.presses[i * 2 - 1].at : null,
			duration: release.at - press.at,
			submitted: input.length,
			encoded: output.length,
			sent: published.length,
			received: received.length,
			firstEncoded: input[0] ? encoded.has(input[0].timestamp) : false,
			firstReceived: input[0] ? arrivals.has(input[0].timestamp) : false,
			firstDecoded: input[0] ? decoded.has(input[0].timestamp) : false,
			arrival: earliest ? earliest[0] - press.at : null,
			audible: audible ? audible.at - press.at : null,
			onset: audible ? audible.rendered - press.at : null,
			delivery,
			spread,
			delay: filled ? (delayAt(filled.at) ?? null) : null,
			playout: audible && delivery !== null ? audible.rendered - press.at - delivery : null,
			output: audible ? audible.at - audible.rendered : null,
			path,
			// The native listener: whether it resumed on this utterance's head, and how much comfort
			// noise it played in the mute before it, filled in below once its clock is placed.
			// `lag` is its head's write-to-resume time, which includes the clocks' fixed offset.
			native: {
				head: resumed !== undefined,
				lag: resumed && written ? resumed.at - written.at : null,
				comfort: null as number | null,
			},
		};
	});
const summarize = (values: (number | null)[]) => {
	const sorted = values.flatMap((value) => (value === null ? [] : [value])).toSorted((a, b) => a - b);
	if (!sorted.length) return null;
	const middle = sorted.length / 2;
	const median = sorted.length % 2 ? sorted[Math.floor(middle)] : (sorted[middle - 1] + sorted[middle]) / 2;
	return { min: sorted[0], median, max: sorted[sorted.length - 1] };
};
const offset = summarize(clocks)?.median ?? null;
// A native event stamped on the render clock, placed on the native clock by its sample's reading.
const placed = (sample: Sample, render: number) =>
	sample.render === undefined ? sample.at : sample.at - (sample.render - render);
// The last native sample at or before a page instant.
const nativeAt = (at: number) => (offset === null ? undefined : native.findLast((sample) => sample.at <= at + offset));
// A separated press's mute lies inside the run: comfort noise is what the native player played
// between its release and the press, after the previous utterance's audio ran out.
for (const [i, press] of presses.entries()) {
	if (i < 8) continue;
	const before = nativeAt(result.presses[i * 2 - 1].at)?.comfort;
	const after = nativeAt(result.presses[i * 2].at)?.comfort;
	press.native.comfort = before !== undefined && after !== undefined ? after - before : null;
}
// The browser's playback counts from the first press, so the native one does too.
const start = offset === null ? undefined : result.presses[0].at + offset;
const windowed = native.filter((sample) => start !== undefined && sample.at >= start);
const nativePlayback = {
	// Each gap that ends in the window, so one open as it starts still counts.
	underruns: native.flatMap((sample) =>
		(sample.gaps ?? []).filter((gap) => start !== undefined && placed(sample, gap.at) + gap.ms >= start),
	).length,
	// Each stall that starts in the window, and one already open when it does.
	stalls:
		native.flatMap((sample) =>
			(sample.stalls ?? []).filter(
				(stall) => stall.stalled && start !== undefined && placed(sample, stall.at) >= start,
			),
		).length + (windowed[0]?.stalled ? 1 : 0),
};
const parts = ["capture", "packetization", "encode", "network", "decode", "jitter_buffer", "render", "device"] as const;
const summary = {
	latency: {
		// Press to render onset: everything but the device's own output.
		onset: summarize(presses.map((press) => press.onset)),
		delivery: summarize(presses.map((press) => press.delivery)),
		playout: summarize(presses.map((press) => press.playout)),
		output: summarize(presses.map((press) => press.output)),
		spread: summarize(presses.map((press) => press.spread)),
	},
	path: Object.fromEntries(
		parts.map((part) => [part, summarize(presses.map((press) => press.path?.[part] ?? null))]),
	),
	// The playout target each head filled.
	delay: summarize(presses.map((press) => press.delay)),
	presses,
	captures: result.captures,
	encoders: result.encoders,
	subscriptions: result.subscriptions,
	catalog: result.catalog,
	playback: result.playback,
	native: {
		offset,
		playback: nativePlayback,
		comfort: summarize(presses.map((press) => press.native.comfort)),
	},
	unencoded: result.submitted.filter((frame) => !encoded.has(frame.timestamp)).length,
	unsent: result.encoded.filter((frame) => !sent.has(frame.timestamp)).length,
	// An ideal path loses nothing, so every written frame must reach the listener.
	unreceived: result.sent.filter((frame) => !arrivals.has(frame.timestamp)).length,
};
await Bun.write(join(directory, "summary.json"), JSON.stringify(summary, null, 2));
// The report: the latency and its parts, and the completeness the run gates on. Per-press detail
// stays in summary.json.
const { latency, path, delay, unencoded, unsent, unreceived, playback } = summary;
console.log(
	JSON.stringify({ latency, path, delay, unencoded, unsent, unreceived, playback, native: summary.native }, null, 2),
);

// Latency, underruns, and stalls are reported, never gated: zero underruns is not a goal.
const failures: string[] = [];
if (presses.some((press, i) => (i === 0 || i >= 8) && press.audible === null)) {
	failures.push("a separated utterance never reached the output");
}
if (result.captures.length) failures.push("capture reopened");
if (result.encoders.length) failures.push("an encoder was created again");
if (result.subscriptions.length) failures.push("subscription reopened");
if (result.catalog.length) failures.push("a mute disabled or dropped the rendition");
if (presses.some((press) => !press.submitted || !press.firstEncoded)) failures.push("utterance head was not encoded");
if (summary.unencoded || summary.unsent) failures.push("submitted audio was not encoded and sent completely");
if (presses.some((press) => !press.firstReceived)) failures.push("utterance head was not received");
if (presses.some((press) => press.firstReceived && !press.firstDecoded))
	failures.push("utterance head was not decoded");
if (summary.unreceived) failures.push("written audio did not all reach the listener");
// The native listener: each utterance resumes on its head, and every separated mute plays comfort
// noise.
if (presses.some((press) => !press.native.head)) failures.push("native: an utterance did not resume on its head");
if (presses.some((press, i) => i >= 8 && !press.native.comfort))
	failures.push("native: a mute played no comfort noise");
if (start === undefined || !windowed.length) failures.push("native: no playback from the first press");
// Presses 2-8 each follow the one before with no gap, so they share one schedule. A resume that
// re-buffers adds up to a playout delay to its head's lag, and repeated ones compound, so the run
// must end within one delay of where it started.
const nativeDelay = summarize(native.map((sample) => sample.delay ?? null))?.median;
const [firstLag, lastLag] = [presses[1].native.lag, presses[7].native.lag];
if (nativeDelay === undefined || firstLag === null || lastLag === null || lastLag - firstLag >= nativeDelay) {
	failures.push("native: back-to-back presses grew the latency by a playout delay");
}
if (failures.length) {
	console.error(failures.join("; "));
	process.exitCode = 1;
}
