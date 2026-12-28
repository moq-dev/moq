import { expect, test } from "bun:test";
import { Duration, now, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import type * as Moq from "@moq/net";
import { Path } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import type { PlayerQuality } from "./quality.ts";
import { observeQuality } from "./quality.ts";
import type { PlayerState } from "./state.ts";

function fixture() {
	const state = new Signal<PlayerState>({ kind: "playing", live: true, audioBlocked: false });
	const started = new Signal(now());
	const first = new Signal<ReturnType<typeof now> | undefined>(now());
	const active = new Signal<Moq.Broadcast.Consumer | undefined>(undefined);
	const broadcast = {
		path: new Signal(Path.from("room/live.hang")),
		out: { active },
	};
	const broadcastSource = new Signal(broadcast);
	const delay = new Signal(Duration.millis(100));
	const playhead = new Signal(Duration.millis(1_000));
	const videoStats = new Signal({ frames: 0, bytes: 0, late: 0, errors: 0, stalls: 0, stalled: Duration.ZERO });
	const videoTimestamp = new Signal(Duration.millis(1_000));
	const videoStalled = new Signal(false);
	let videoStallStarted: ReturnType<typeof now> | undefined;
	videoStalled.subscribe((stalled) => {
		if (stalled) videoStallStarted ??= now();
		else videoStallStarted = undefined;
	});
	const videoConfig = new Signal({ codec: "vp8", codedWidth: 1280, codedHeight: 720 });
	const videoTrack = new Signal("video");
	const videoBuffered = new Signal([{ start: Duration.millis(1_000), end: Duration.millis(1_500) }]);
	let feedbackCalls = 0;
	const video = {
		source: { out: { config: videoConfig, track: videoTrack } },
		out: {
			stats: videoStats,
			timestamp: videoTimestamp,
			buffered: videoBuffered,
			stalled: videoStalled,
			ended: new Signal(false),
		},
		feedback: (_path: Moq.Path.Valid) => {
			feedbackCalls++;
			if (videoStalled.peek()) videoStallStarted ??= now();
			else videoStallStarted = undefined;
			return {
				video: {
					decoded: videoStats.peek()?.frames ?? 0,
					stalled: videoStallStarted ? now().since(videoStallStarted).asMillis() : 0,
				},
			};
		},
	};
	const audioStats = new Signal({
		frames: 0,
		bytes: 0,
		late: 0,
		errors: 0,
		stalls: 0,
		stalled: Duration.ZERO,
		underruns: 0,
		skips: 0,
		trimmed: Duration.ZERO,
		accelerated: Duration.ZERO,
	});
	const audioTimestamp = new Signal(Duration.millis(1_000));
	const audioBlocked = new Signal(false);
	const audioEnabled = new Signal(true);
	const audio = {
		in: { enabled: audioEnabled },
		source: {
			out: {
				config: new Signal({ codec: "opus", sampleRate: 48_000, numberOfChannels: 2 }),
				track: new Signal("audio"),
			},
		},
		out: {
			stats: audioStats,
			timestamp: audioTimestamp,
			blocked: audioBlocked,
			stalled: new Signal(false),
			jitter: new Signal(Duration.millis(4)),
			buffered: new Signal([{ start: Duration.millis(1_000), end: Duration.millis(1_400) }]),
			ended: new Signal(false),
		},
		feedback: (_path: Moq.Path.Valid) => {
			feedbackCalls++;
			return { audio: { stalled: 0 } };
		},
	};
	const renderer = { out: { timestamp: new Signal(Duration.millis(1_000)) } };
	const parent = new Effect();
	const quality = observeQuality(parent, {
		started,
		first,
		state,
		grant: new Signal(1_000_000),
		connection: new Signal(undefined),
		broadcast: broadcastSource,
		sync: { out: { delay }, now: () => playhead.peek() },
		video,
		audio,
		renderer,
	} satisfies Parameters<typeof observeQuality>[1]);
	return {
		parent,
		quality,
		videoStats,
		videoStalled,
		videoBuffered,
		state,
		playhead,
		started,
		first,
		active,
		audioTimestamp,
		audioBlocked,
		audioEnabled,
		renderer,
		feedbackCalls: () => feedbackCalls,
	};
}

test("PlayerQuality is plain data that survives JSON and structured clone", () => {
	const quality: PlayerQuality = {
		startupMs: 250,
		delayMs: 400,
		avSkewMs: -12,
		video: {
			rendition: "main",
			codec: "av01.0.08M.08",
			width: 1280,
			height: 720,
			bitrateBps: 1_000_000,
			fps: 30,
			bufferedMs: 300,
			frames: 90,
			bytes: 100_000,
			late: 1,
			errors: 0,
			stalls: 0,
			stalledMs: 0,
		},
		transport: { transport: "webtransport", rttMs: 30, estimatedRecvBps: 2_000_000, grantBps: 1_500_000 },
		verdict: "healthy",
		evidence: {
			transport: [{ input: "rtt", value: 30, verdict: "healthy" }],
			renditions: { main: [{ input: "late", value: 1 / 90, verdict: "healthy" }] },
		},
	};

	expect(JSON.parse(JSON.stringify(quality))).toEqual(quality);
	expect(structuredClone(quality)).toEqual(quality);
});

test("quality stays observed across reactive Effect.get updates and reports decoded rates", async () => {
	const clock = new Manual();
	const installed = clock.install();
	try {
		const { parent, quality, videoStats, playhead } = fixture();
		const effect = new Effect();
		let updates = 0;
		let seen: PlayerQuality | undefined;
		const stop = effect.run((inner) => {
			seen = inner.get(quality);
			updates++;
		});
		await yieldNow();
		videoStats.set({ ...videoStats.peek(), frames: 30, bytes: 10_000 });
		playhead.set(Duration.millis(1_100));
		await clock.advance(Duration.secs(1));
		await yieldNow();
		expect(quality.peek().video?.fps).toBe(30);
		expect(seen?.video?.fps).toBe(30);
		expect(quality.peek().video?.bufferedMs).toBe(400);
		expect(updates).toBeGreaterThan(1);
		stop();
		parent.close();
	} finally {
		installed.close();
	}
});

test("quality starts lazily and preserves startup timing across late readers and broadcasts", async () => {
	const clock = new Manual();
	const installed = clock.install();
	try {
		const { parent, quality, started, first, active, videoStats, feedbackCalls } = fixture();
		expect(feedbackCalls()).toBe(0);
		started.set(now());
		await clock.advance(Duration.millis(500));
		first.set(now());
		const stop = quality.subscribe(() => {});
		await yieldNow();
		expect(quality.peek().startupMs).toBe(500);

		await clock.advance(Duration.secs(1));
		started.set(now());
		first.set(undefined);
		active.set({ identity: "next" } as Moq.Broadcast.Consumer);
		await yieldNow();
		await clock.advance(Duration.millis(200));
		first.set(now());
		videoStats.set({ ...videoStats.peek(), frames: 1 });
		await yieldNow();
		await clock.advance(Duration.secs(1));
		expect(quality.peek().startupMs).toBe(200);
		expect(feedbackCalls()).toBeGreaterThan(0);
		stop();
		parent.close();
	} finally {
		installed.close();
	}
});

test("quality gates verdicts to playback state", async () => {
	const clock = new Manual();
	const installed = clock.install();
	try {
		const { parent, quality, state } = fixture();
		const stop = quality.subscribe(() => {});
		await yieldNow();
		state.set({ kind: "paused", live: true });
		await yieldNow();
		expect(quality.peek().verdict).toBe("unknown");
		state.set({ kind: "failed", paused: false, source: "video", message: "failed" });
		await yieldNow();
		expect(quality.peek().verdict).toBe("unhealthy");
		stop();
		parent.close();
	} finally {
		installed.close();
	}
});

test("quality includes an in-progress stall and gates skew while stalled", async () => {
	const clock = new Manual();
	const installed = clock.install();
	try {
		const { parent, quality, videoStats, videoStalled } = fixture();
		const stop = quality.subscribe(() => {});
		await yieldNow();
		videoStats.set({ ...videoStats.peek(), stalls: 1 });
		videoStalled.set(true);
		await yieldNow();
		await clock.advance(Duration.millis(1_000));
		await yieldNow();
		expect(quality.peek().video?.stalledMs).toBeGreaterThanOrEqual(1_000);
		expect(quality.peek().avSkewMs).toBeUndefined();
		stop();
		parent.close();
	} finally {
		installed.close();
	}
});

test("quality reports signed A/V skew from fixed timestamps", async () => {
	const clock = new Manual();
	const installed = clock.install();
	try {
		const { parent, quality, audioTimestamp, renderer } = fixture();
		const stop = quality.subscribe(() => {});
		await yieldNow();

		renderer.out.timestamp.set(Duration.millis(1_135));
		audioTimestamp.set(Duration.millis(1_010));
		await clock.advance(Duration.secs(1));
		expect(quality.peek().avSkewMs).toBe(125);

		audioTimestamp.set(Duration.millis(1_260));
		await clock.advance(Duration.secs(1));
		expect(quality.peek().avSkewMs).toBe(-125);

		stop();
		parent.close();
	} finally {
		installed.close();
	}
});

test("quality waits for a held playhead to move before reporting skew", async () => {
	const clock = new Manual();
	const installed = clock.install();
	try {
		const { parent, quality, state, audioTimestamp, audioBlocked, renderer } = fixture();
		const stop = quality.subscribe(() => {});
		await yieldNow();

		// The picture plays on while the browser blocks audio, whose playhead stays where it was.
		audioBlocked.set(true);
		state.set({ kind: "playing", live: true, audioBlocked: true });
		renderer.out.timestamp.set(Duration.millis(1_800));
		await yieldNow();
		audioBlocked.set(false);
		state.set({ kind: "playing", live: true, audioBlocked: false });
		await yieldNow();
		expect(quality.peek().avSkewMs).toBeUndefined();
		audioTimestamp.set(Duration.millis(1_790));
		await clock.advance(Duration.secs(1));
		expect(quality.peek().avSkewMs).toBe(10);

		// A pause holds the picture: audio resuming first is not skew against the poster.
		state.set({ kind: "paused", live: true });
		await yieldNow();
		state.set({ kind: "playing", live: true, audioBlocked: false });
		audioTimestamp.set(Duration.millis(5_000));
		await yieldNow();
		await clock.advance(Duration.secs(1));
		expect(quality.peek().avSkewMs).toBeUndefined();
		renderer.out.timestamp.set(Duration.millis(5_020));
		await clock.advance(Duration.secs(1));
		expect(quality.peek().avSkewMs).toBe(20);
		stop();
		parent.close();
	} finally {
		installed.close();
	}
});

test("quality reports no skew against audio that is turned off", async () => {
	const clock = new Manual();
	const installed = clock.install();
	try {
		const { parent, quality, audioTimestamp, audioEnabled, renderer } = fixture();
		const stop = quality.subscribe(() => {});
		await yieldNow();
		renderer.out.timestamp.set(Duration.millis(1_100));
		audioTimestamp.set(Duration.millis(1_090));
		await clock.advance(Duration.secs(1));
		expect(quality.peek().avSkewMs).toBe(10);

		audioEnabled.set(false);
		// What the ring still held as it drained.
		audioTimestamp.set(Duration.millis(1_110));
		renderer.out.timestamp.set(Duration.millis(4_000));
		await clock.advance(Duration.secs(1));
		expect(quality.peek().avSkewMs).toBeUndefined();

		audioEnabled.set(true);
		await clock.advance(Duration.secs(1));
		expect(quality.peek().avSkewMs).toBeUndefined();
		audioTimestamp.set(Duration.millis(4_005));
		await clock.advance(Duration.secs(1));
		expect(quality.peek().avSkewMs).toBe(-5);
		stop();
		parent.close();
	} finally {
		installed.close();
	}
});

test("quality does not count a disjoint future buffer range", async () => {
	const clock = new Manual();
	const installed = clock.install();
	try {
		const { parent, quality, videoBuffered, playhead, renderer } = fixture();
		const stop = quality.subscribe(() => {});
		await yieldNow();
		videoBuffered.set([
			{ start: Duration.millis(0), end: Duration.millis(100) },
			{ start: Duration.millis(2_000), end: Duration.millis(3_000) },
		]);
		playhead.set(Duration.millis(500));
		await yieldNow();
		await clock.advance(Duration.secs(1));
		expect(quality.peek().video?.bufferedMs).toBe(0);
		videoBuffered.set([{ start: Duration.millis(1_025), end: Duration.millis(1_500) }]);
		renderer.out.timestamp.set(Duration.millis(1_025));
		await yieldNow();
		await clock.advance(Duration.secs(1));
		expect(quality.peek().video?.bufferedMs).toBe(475);
		stop();
		parent.close();
	} finally {
		installed.close();
	}
});
