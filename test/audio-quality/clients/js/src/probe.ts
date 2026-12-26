/**
 * Samples a `<moq-watch>` every 250 ms, from its public signals and a tap on its output.
 *
 * Nothing here patches the player, and it reaches past its `out` surface only for the renderer's
 * `@internal` painted frame, since a picture's paint time is the A/V rows' measure and no public
 * signal carries it. What the player does not publish (how full each render quantum was) is read off
 * its output by the tap in `tap.ts`, every quantum rather than a sample of them.
 *
 * Adapted from the black-box probe in `debug-findings/analysis/blackbox.js` on the reporter's fork
 * (`fperex/moq`, branch `debug/rt-audio`). See ../../../README.md.
 *
 * @module
 */
import { Duration } from "@moq/clock";
import { Effect } from "@moq/signals";
import type MoqWatch from "@moq/watch/element";
import { Capture } from "./capture.ts";
import {
	type Arrival,
	type Environment,
	type Frame,
	RECORD_CHANNELS,
	SAMPLE_INTERVAL_MS,
	type Sample,
	SILENCE_RMS,
	type Stall,
} from "./schema.ts";
import { Recorder, type Tap, tap } from "./tap.ts";

/** Chromium's render capacity surface, which is not in lib.dom. */
type RenderCapacity = {
	start(options: { updateInterval: number }): void;
	addEventListener(type: "update", listener: (event: { averageLoad: number }) => void): void;
	removeEventListener(type: "update", listener: (event: { averageLoad: number }) => void): void;
};

/** What the probe has collected, until someone drains it. */
export type Probe = {
	/** Samples taken since the last drain. */
	drain(): Sample[];
	/** Arrivals on the same session, before the container orders them, when capture is enabled. */
	arrivals(): Arrival[];
	/** The failure that stopped arrival capture, if any. */
	error(): string | undefined;
	/** End the measurement: take one last sample, with any gap still open closed into it. */
	finish(): Promise<void>;
	/** What the page is, once the catalog says the session is up. */
	environment(): Environment | undefined;
	/** Console warnings and errors so far. */
	notes(): string[];
	/** Whether the ring has a playhead and is not stalled. */
	playing(): boolean;
	/**
	 * When recording, the PCM the tap heard since the last call: interleaved {@link RECORD_CHANNELS}
	 * float32, base64, contiguous on the render clock from `frame`. Undefined with nothing new.
	 */
	recorded(): { frame: number; rate: number; pcm: string } | undefined;
	/** Mute or unmute the player, as a viewer's button does. */
	mute(muted: boolean): void;
};

/** Start sampling `watch`, from before it has produced anything, so startup is on the record too. */
export function probe(watch: MoqWatch, capture = false, record = false): Probe {
	const samples: Sample[] = [];
	const notes: string[] = [];
	const note = (line: string) => {
		if (notes.length < 200) notes.push(line.slice(0, 200));
	};

	const { audio, video, sync, broadcast } = watch;
	const recording = capture
		? new Capture({
				broadcast: audio.source.in.broadcast,
				track: audio.source.out.track,
				config: audio.source.out.config,
				delay: sync.out.delay,
				maxDelay: sync.out.maxDelay,
			})
		: undefined;

	const signals = new Effect();
	// Peeking does not request PROBE reports on an audio-only page.
	signals.watch(watch.connection.probe, () => {});

	// Stall changes are taken as they happen: a re-stall shorter than the sample grid is exactly the
	// one a 250 ms read would miss, and it is what tells a stall from an underrun.
	let stalls: Stall[] = [];
	signals.cleanup(
		audio.out.stalled.subscribe((stalled) => {
			const context = audio.out.context.peek();
			if (context) stalls.push({ at: context.currentTime * 1000, stalled });
		}),
	);

	// The tap follows the output node, which the player rebuilds with its graph. A tap left on the old
	// node would report a perfect run as one long silence.
	// The playhead the player last reported, and when. It reports once per render callback, so a sample
	// projects it at real time to the instant it is read, as the native player's is.
	// A stall ending re-anchors it too: the playhead held through the stall, so it resumes from now.
	let reported: { timestamp: number; at: number } | undefined;
	signals.run((effect) => {
		const timestamp = effect.get(audio.out.timestamp);
		effect.get(audio.out.stalled);
		reported = timestamp === undefined ? undefined : { timestamp: timestamp.asMillis(), at: performance.now() };
	});
	const playhead = (at: number): number | undefined => {
		if (!reported) return undefined;
		return audio.out.stalled.peek() ? reported.timestamp : reported.timestamp + (at - reported.at);
	};

	// Every picture as the canvas paints it, not a sample of them: a freeze is the gap between two of
	// them. Painted, not decoded, since a decoded frame the next replaced before a paint was never seen.
	// A repaint of the same picture (a resize) is not a new one. The frame is read in the notification,
	// before the renderer can replace and close it.
	let frames: Frame[] = [];
	let lastPainted: number | undefined;
	signals.cleanup(
		watch.renderer.painted.subscribe((frame) => {
			if (!frame || frame.timestamp === lastPainted) return;
			lastPainted = frame.timestamp;
			const at = performance.now();
			frames.push({ at, timestamp: frame.timestamp / 1000, height: frame.displayHeight, audio: playhead(at) });
		}),
	);

	const recorder = new Recorder(note);
	let tapped: AudioNode | undefined;
	let current: Tap | undefined;
	let renderLoad: number | undefined;
	let unlisten: (() => void) | undefined;
	const attach = () => {
		const root = audio.out.root.peek();
		if (!root || root === tapped) return;
		tapped = root;
		// What the old tap recorded and nobody drained yet is still what the listener heard.
		if (current) recorder.add(current.recorded());
		current?.close();
		current = undefined;

		tap(root, { floor: SILENCE_RMS, record }).then(
			(t) => {
				if (tapped === root) current = t;
				else t.close();
			},
			(err: unknown) => note(`tap: ${err instanceof Error ? err.message : String(err)}`),
		);

		// The previous root's context stops reporting into this one's reading.
		unlisten?.();
		unlisten = undefined;
		const capacity = (root.context as unknown as { renderCapacity?: RenderCapacity }).renderCapacity;
		if (!capacity) {
			note("renderCapacity: unavailable, render_load will be null");
			return;
		}
		const update = (event: { averageLoad: number }) => {
			renderLoad = event.averageLoad;
		};
		capacity.addEventListener("update", update);
		unlisten = () => capacity.removeEventListener("update", update);
		// A whole second: shorter intervals are refused by some builds, and load is smooth anyway.
		capacity.start({ updateInterval: 1 });
	};

	const sample = (): Sample => {
		attach();
		const context = audio.out.context.peek();
		const counts = current?.counts();
		const gaps = current?.take() ?? [];
		const taken = stalls;
		stalls = [];
		const pictures = frames;
		frames = [];
		const at = performance.now();
		return {
			// Read back to back, so the pair calibrates the render clock against the viewer's.
			at,
			render: context ? context.currentTime * 1000 : undefined,
			timestamp: playhead(at),
			stalled: audio.out.stalled.peek(),
			clock: sync.now()?.asMillis(),
			delay: sync.out.delay.peek().asMillis(),
			playerUnderruns: audio.out.stats.peek()?.underruns,
			playerSkips: audio.out.stats.peek()?.skips,
			trimmed: audio.out.stats.peek()?.trimmed.asMillis(),
			accelerated: audio.out.stats.peek()?.accelerated.asMillis(),
			rtt: watch.connection.probe.peek()?.rtt?.asMillis(),
			estimate: watch.connection.probe.peek()?.estimatedRecvRate,
			rendition: video.source.out.track.peek(),
			jitter: audio.source.out.config.peek()?.jitter,
			renditionDelay: audio.source.out.config.peek()?.delay,
			outputLatency: context ? context.outputLatency * 1000 : undefined,
			baseLatency: context ? context.baseLatency * 1000 : undefined,
			renderLoad,
			quanta: counts?.quanta,
			quiet: counts?.quiet,
			clicks: counts?.clicks,
			buzz: counts?.buzz,
			clipped: counts?.clipped,
			truePeak: current?.truePeak(),
			gaps: gaps.length > 0 ? gaps : undefined,
			stalls: taken.length > 0 ? taken : undefined,
			frames: pictures.length > 0 ? pictures : undefined,
			videoLate: video.out?.stats.peek()?.late,
		};
	};

	// Console output is evidence: a decoder reset shows up here before it shows up in a count.
	for (const level of ["warn", "error"] as const) {
		const original = console[level];
		console[level] = (...args: unknown[]) => {
			note(`${level}: ${args.map(String).join(" ")}`);
			original(...args);
		};
		signals.cleanup(() => {
			console[level] = original;
		});
	}

	signals.interval(() => samples.push(sample()), Duration.millis(SAMPLE_INTERVAL_MS));

	return {
		drain: () => samples.splice(0, samples.length),
		arrivals: () => recording?.drain() ?? [],
		error: () => recording?.error(),
		async finish() {
			try {
				attach();
				await current?.finish();
				samples.push(sample());
				await recording?.close();
			} finally {
				signals.close();
			}
		},
		environment() {
			const catalog = broadcast.out.catalog.peek();
			if (!catalog) return undefined;
			// One rendition is published per broadcast here, so the first is the one playing.
			const config = Object.values(catalog.audio?.renditions ?? {})[0];
			return {
				transport: watch.connection.transport.peek(),
				codec: config?.codec,
				rate: config?.sampleRate,
				jitter: config?.jitter,
				config,
				largest: recording?.largest(),
				contextRate: audio.out.context.peek()?.sampleRate,
				bitrate: config?.bitrate,
				video: catalog.video
					? Object.entries(catalog.video.renditions).map(([name, rendition]) => ({
							name,
							bitrate: rendition.bitrate,
							height: rendition.codedHeight,
							framerate: rendition.framerate,
						}))
					: undefined,
				timeOrigin: performance.timeOrigin,
			};
		},
		notes: () => notes.slice(),
		mute(muted) {
			watch.muted = muted;
		},
		recorded() {
			if (current) recorder.add(current.recorded());
			const context = audio.out.context.peek();
			// Without a context there is no rate yet, and what is held waits for one.
			if (!context) return undefined;
			const run = recorder.drain();
			return run && { ...run, rate: context.sampleRate };
		},
		playing: () => audio.out.timestamp.peek() !== undefined && !audio.out.stalled.peek(),
	};
}
