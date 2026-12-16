import { expect, mock, spyOn, test } from "bun:test";
import { Duration, now, sleepUntil } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Legacy, MAX_AGE } from "@moq/hang/container";
import { Snapshot } from "@moq/json";
import { Connection, Identity, Origin, Path, Time } from "@moq/net";
import { Effect } from "@moq/signals";
import type { Frame, RateStep } from "../../../test/audio-quality/clients/js/src/schema.ts";
import { video } from "../../../test/audio-quality/clients/js/src/video.ts";
import recorded from "../../../test/audio-quality/traces/relay-mic-stall.json";
import { Reload } from "../../net/src/connection/reload.ts";
import { ALPN_07 } from "../../net/src/lite/version.ts";
import { createMockTransportPair, type MockTransport, manual } from "../../net/src/mock.ts";
import { wireOf } from "../../net/src/wire.ts";
import { QUANTUM } from "./audio/replay.test-util.ts";
import { defined } from "./defined.test-util.ts";
import { browser, DECODE, PACKET, QUANTUM_MS, RATE } from "./playback.test-util.ts";
import { STRETCH } from "./sync.ts";
import { type Indicators, observeIndicators } from "./ui/indicators.ts";
import * as playhead from "./video/playhead.ts";

// Skip only the Vite URL loader. The node runs the actual processor.
mock.module("./audio/render-worklet.ts?worklet", () => ({ default: async () => "blob:render" }));
const { Player } = await import("./player.ts");

const LINK = 2; // one-way mock transport delay, in ms
const FRAME = 40;
const GOP = 1000;
const REFRESH = 1000 / 60;
const DELAY = FRAME;
const START = 2 * PACKET;
const AUDIO = 100_000;
const LADDER = [
	{ name: "hd", height: 1080, bitrate: 4_000_000, framerate: 1000 / FRAME },
	{ name: "sd", height: 360, bitrate: 800_000, framerate: 1000 / FRAME },
];
const TOP = LADDER[0].bitrate / 0.8 + AUDIO;
const NAME = Path.from("live.hang");

function publish(server: Origin.Producer, publisher: number) {
	const route = server.route(NAME, { identity: { id: Identity.parse(`feed-${publisher}`), epoch: 0n } });
	const { broadcast } = route;
	const media = (name: string, kind: "audio" | "video") =>
		new Legacy.Producer(
			defined(broadcast.createTrack(name, { timescale: Time.Timescale.MICRO, maxAge: MAX_AGE })),
			new Legacy.Format(kind),
		);
	const audio = media("mic", "audio");
	const pictures = LADDER.map(({ name, height }) => ({ track: media(name, "video"), height }));
	const catalog = new Snapshot.Producer<Catalog.Root>({
		track: defined(broadcast.createTrack(Catalog.TRACK)),
		deltas: false,
	});
	catalog.update(
		{
			video: {
				renditions: Object.fromEntries(
					LADDER.map(({ name, height, bitrate, framerate }) => [
						name,
						Catalog.VideoConfigSchema.parse({
							codec: "avc1.640028",
							container: { kind: "legacy" },
							codedHeight: height,
							codedWidth: (height * 16) / 9,
							bitrate,
							framerate,
							jitter: name === "hd" ? FRAME : 2 * FRAME,
						}),
					]),
				),
			},
			audio: {
				renditions: {
					mic: Catalog.AudioConfigSchema.parse({
						codec: "opus",
						container: { kind: "legacy" },
						sampleRate: RATE,
						numberOfChannels: 1,
						bitrate: AUDIO,
					}),
				},
			},
		},
		Time.Timestamp.unscaled(0n),
	);
	return {
		write(timestamp: number, sound: boolean, picture: boolean) {
			const pts = Duration.millis(timestamp);
			if (sound) audio.encode(new Uint8Array([0xf8]), pts, true); // 20 ms Opus TOC
			if (!picture) return;
			const key = timestamp % GOP === 0;
			for (const { track, height } of pictures)
				track.encode(new Uint8Array([height / 10, publisher, Number(key)]), pts, key);
		},
		close() {
			route.close();
			audio.close();
			for (const { track } of pictures) track.close();
			catalog.close();
		},
	};
}

type Arrival = { at: number; timestamp: number; sound: boolean; picture: boolean };
type Display = { at: number; timestamp?: number; ui: NonNullable<ReturnType<Indicators["peek"]>>; stalled: boolean };
type Scenario = {
	duration: number;
	latency?: Duration;
	arrivals?: Arrival[];
	schedule?: RateStep[];
	animationHold?: { from: number; to: number };
	fault?: "goaway" | "drop" | "restart";
};
const FAULT = START + GOP + 15 * FRAME;
const RESTART = FAULT + GOP;

function paced(duration: number): Arrival[] {
	return Array.from({ length: Math.ceil(duration / PACKET) }, (_, i) => {
		const timestamp = i * PACKET;
		return { at: timestamp, timestamp, sound: true, picture: timestamp % FRAME === 0 };
	});
}

async function replay({
	duration,
	latency,
	arrivals = paced(duration),
	schedule = [],
	fault,
	animationHold,
}: Scenario) {
	using clock = manual();
	clock.jump(Duration.secs(1)); // A performanceTime of zero means the speaker has no position yet.
	const start = now();
	const elapsed = () => now().since(start).asMillis();
	const url = new URL("https://relay.example/");
	const server = new Origin.Producer();
	const origin = new Origin.Producer();
	const sessions: Connection.Session[] = [];
	const failures: unknown[] = [];
	const links: MockTransport[] = [];
	const source = server.consume();
	using device = browser(function Dial() {
		const { server, client } = createMockTransportPair(ALPN_07, { latency, stats: { estimatedSendRate: 2 * TOP } });
		if (fault === "drop" && links.length) server.hold();
		links.push(server);
		void Connection.accept({ transport: server, url, publish: source }).then(
			(session) => sessions.push(session),
			(error: unknown) => failures.push(error),
		);
		return client;
	});
	const reload = new Reload({
		url,
		consume: origin,
		websocket: { enabled: false },
		backoff: { initial: Duration.ZERO },
	});
	// A second full-size viewer shares the PROBE bandwidth equally.
	using neighbor = reload.viewers.watch(TOP);
	const player = new Player({
		origin,
		name: NAME,
		catalogFormat: "hang",
		delay: Duration.millis(DELAY),
		viewer: { viewers: reload.viewers },
		video: { canvas: device.canvas, backend: "2d", visible: "always" },
	});
	const signals = new Effect();
	const indicators = observeIndicators(signals, {
		video: player.video,
		audio: player.audio,
		broadcast: player.broadcast,
		connection: reload,
		controls: player.in,
	});
	const stamps: { connected?: number; catalog?: number; group?: number } = {};
	signals.watch(reload.status, (status) => {
		if (status === "connected") stamps.connected ??= elapsed();
	});
	signals.watch(player.broadcast.out.catalog, (catalog) => {
		if (catalog) stamps.catalog ??= elapsed();
	});
	signals.watch(player.video.out.stats, (stats) => {
		if (stats?.arrival) stamps.group ??= elapsed();
	});

	const frames: (Frame & { publisher: number })[] = [];
	const display: Display[] = [];
	const audible: Span[] = [];
	const grants: number[] = [];
	const jitter: number[] = [];
	signals.watch(player.video.out.jitter, (delay) => {
		if (delay) jitter.push(delay.asMillis());
	});
	let publication: ReturnType<typeof publish> | undefined;
	const to = START + duration;
	// Give the worklet, screen and network independent deadlines. Manual drains all the
	// work a deadline wakes before advancing to the next one, including deliveries at
	// identical timestamps. Only one timer per periodic source needs to be armed.
	const until = (at: number) => sleepUntil(start.saturatingAdd(Duration.millis(at)), { signal: signals.abort });
	async function periodic(period: number, tick: (at: number) => void) {
		for (let i = 1; i * period <= to; i++) {
			await until(i * period);
			tick(elapsed());
		}
	}
	const paint = (at: number) => {
		if (!animationHold || at < animationHold.from || at >= animationHold.to) device.refresh();
		const picture = device.painted;
		const timestamp = picture && picture.timestamp / 1000;
		const last = frames.at(-1);
		if (picture && (last?.timestamp !== timestamp || last?.publisher !== picture.publisher)) {
			frames.push({
				at,
				timestamp: picture.timestamp / 1000,
				publisher: picture.publisher,
				height: picture.displayHeight,
				audio: player.audio.out.timestamp.peek()?.asMillis(),
			});
		}
		display.push({ at, timestamp, ui: defined(indicators.peek()), stalled: player.video.out.stalled.peek() });
		const grant = neighbor.peek();
		if (grant !== undefined && grants.at(-1) !== grant) grants.push(grant);
	};
	const send = async () => {
		// Leave one packet for the handshake, another for discovery, catalog and subscriptions.
		await until(PACKET);
		// Arrival traces are already timed at the subscriber. Exercise transport for
		// startup, PROBE and failover, without sending a recording over a second link.
		publication = publish(latency || fault || schedule.length ? server : origin, 0);
		for (const { at, timestamp, sound, picture } of arrivals) {
			await until(START + at);
			const pts = fault === "restart" && START + at >= RESTART ? START + at - RESTART : timestamp;
			publication?.write(pts, sound, picture);
		}
	};
	const disrupt = async () => {
		if (!fault) return;
		await until(FAULT);
		if (fault === "goaway") {
			wireOf(sessions[0]).leave();
			// Give the replacement a GOP to take over, then take the old relay
			// away. An open replacement alone does not prove it carries media.
			await until(RESTART);
			expect(sessions).toHaveLength(2);
			sessions[0].abort();
		} else if (fault === "drop") {
			sessions[0].abort();
			await until(RESTART);
			links[1].release();
		} else {
			publication?.close();
			publication = undefined;
			await until(RESTART);
			publication = publish(server, 1);
		}
	};
	try {
		// Finish advancing before teardown even if an individual driver fails.
		const results = await Promise.allSettled([
			periodic(QUANTUM_MS, (at) => {
				const output = device.quantum();
				if (output) record(audible, samples(at), output);
			}),
			periodic(REFRESH, paint),
			disrupt(),
			send(),
			...schedule.slice(1).map(async ({ at, bps }) => {
				await until(at);
				links[0].stats.estimatedSendRate = 2 * bps;
			}),
			clock.advance(Duration.millis(to)),
		]);
		for (const result of results) if (result.status === "rejected") throw result.reason;
		expect(failures).toEqual([]);
		expect(sessions.length).toBe(links.length);
		if (fault === "goaway") expect(sessions[0].closed.peek()).toBeDefined();
		if (schedule.length) expect(reload.viewers.target.peek()).toBe(2 * TOP);
		expect(player.renderer.out.error.peek()).toBeUndefined();
		expect(player.video.out.error.peek()).toBeUndefined();
		expect(player.audio.out.error.peek()).toBeUndefined();
		expect(device.readings).toBeGreaterThan(0);
		// Repainting old frames in a loop must not count as progress. Only a new
		// publisher can rewind this timeline.
		for (const [index, frame] of frames.entries()) {
			const previous = frames[index - 1];
			if (previous?.publisher === frame.publisher && frame.timestamp <= previous.timestamp)
				throw new Error(
					`picture rewound from ${previous.timestamp} to ${frame.timestamp} ms at ${frame.at} ms`,
				);
		}
		const stages = {
			...stamps,
			submitted: device.submitted?.since(start).asMillis(),
			decoded: device.decoded?.since(start).asMillis(),
			rendered: frames[0]?.at,
		};
		return {
			frames,
			display,
			audible,
			grants,
			jitter,
			stages,
			sessions: sessions.length,
			to,
			schedule,
			ladder: LADDER,
			audioBitrate: AUDIO,
		};
	} finally {
		signals.close();
		player.close();
		reload.close();
		for (const session of sessions) session.abort();
		publication?.close();
		origin.close();
		server.close();
		await clock.advance(Duration.ZERO);
	}
}

type Row = Awaited<ReturnType<typeof replay>>;

// The initial poster can stand for the playout delay plus a frame. Grade movement once
// its successor is due, including any silence/freeze at the trailing edge of the window.
const PLAYING = START + DELAY + FRAME + REFRESH + LINK;
const BUFFERING = 500; // Video.Decoder promises the viewer a warning after half a second.

function startup({ stages }: Row) {
	const connect = defined(stages.connected);
	const catalog = defined(stages.catalog) - connect;
	const arrival = defined(stages.group) - defined(stages.catalog);
	// Measure the codec independently. The sum will miss any idle time between
	// receiving the first group and actually submitting it to the decoder.
	const decode = defined(stages.decoded) - defined(stages.submitted);
	const paint = defined(stages.rendered) - defined(stages.decoded);
	expect(decode).toBe(DECODE);
	expect(Math.min(connect, catalog, arrival, paint)).toBeGreaterThanOrEqual(0);
	// Handshake, then announcement, catalog request and reply, then the first push.
	expect(connect).toBeLessThanOrEqual(2 * LINK);
	expect(connect + catalog).toBeLessThanOrEqual(PACKET + 3 * LINK);
	expect(connect + catalog + arrival).toBeLessThanOrEqual(START + LINK);
	expect(paint).toBeLessThanOrEqual(REFRESH);
	const total = connect + catalog + arrival + decode + paint;
	expect(total).toBe(stages.rendered);
	expect(total).toBeLessThanOrEqual(START + LINK + DECODE + REFRESH);
}

function steady(row: Row, from: number, to: number) {
	const { video_freezes_total, video_skew_ms } = video({ ...row, from, to });
	expect(video_freezes_total).toBe(0);
	// Audio reports every five quanta, and we sample the canvas on refresh. Neither
	// quantization should move the two playheads a whole video frame apart.
	expect(video_skew_ms.length).toBeGreaterThan(0);
	expect(video_skew_ms.length).toBe(row.frames.filter((f) => f.at >= from && f.at <= to).length);
	expect(Math.max(...video_skew_ms.map(Math.abs))).toBeLessThanOrEqual(FRAME);
	continuous(row, from, to);
}

// Half-open sample ranges avoid rounding the packet boundary in milliseconds.
type Span = { start: number; end: number };
const samples = (ms: number) => Math.round((ms * RATE) / 1000);

function record(audible: Span[], at: number, output: Float32Array) {
	// A packet spans several quanta, so only the edges can contribute to a packet-sized gap.
	const first = output.findIndex((value) => value !== 0);
	if (first < 0) return;
	const last = output.findLastIndex((value) => value !== 0);
	audible.push({ start: at + first, end: at + last + 1 });
}

function continuous({ audible }: Pick<Row, "audible">, from: number, to: number) {
	let cursor = samples(from);
	const stop = samples(to);
	let longest = 0;
	for (const { start, end } of audible) {
		if (end <= cursor) continue;
		if (start >= stop) break;
		longest = Math.max(longest, start - cursor);
		cursor = end;
	}
	expect(cursor).toBeGreaterThan(samples(from));
	expect(Math.max(longest, stop - cursor)).toBeLessThan(samples(PACKET));
}

test("a packet of silence fails at every quantum alignment", () => {
	function gap(offset: number, length: number) {
		const pcm = new Float32Array(2 * samples(PACKET)).fill(1);
		pcm.fill(0, offset, offset + length);
		const audible: Span[] = [];
		for (let at = 0; at < pcm.length; at += QUANTUM) record(audible, at, pcm.subarray(at, at + QUANTUM));
		continuous({ audible }, 0, 2 * PACKET);
	}
	for (let offset = 0; offset < QUANTUM; offset++) {
		gap(offset, samples(PACKET) - 1);
		expect(() => gap(offset, samples(PACKET))).toThrow();
	}
});

function neverFrozenSilently(display: Display[]) {
	let last: Display | undefined;
	for (const sample of display) {
		if (sample.timestamp !== undefined && last?.timestamp !== sample.timestamp) last = sample;
		if (!last || sample.at - last.at < BUFFERING) continue;
		const { ui } = sample;
		if (
			ui.buffering ||
			ui.offline ||
			ui.refused ||
			ui.unsupported ||
			ui.badge?.variant === "connecting" ||
			ui.badge?.variant === "error"
		)
			continue;
		throw new Error(`silent freeze at ${sample.at} ms since ${last.at} ms`);
	}
	expect(display.at(-1)).toMatchObject({
		stalled: false,
		ui: { badge: { variant: "live" }, buffering: false, offline: false },
	});
}

test("a cold viewer paints the first keyframe without waiting for audio", async () => {
	const duration = GOP;
	const arrivals = paced(duration);
	for (const frame of arrivals) frame.sound = frame.at >= STRETCH.asMillis();
	const row = await replay({ duration, arrivals, latency: Duration.millis(LINK) });
	startup(row);
	expect(row.frames[0].at).toBeLessThan((row.audible[0].start * 1000) / RATE);
	const from = START + STRETCH.asMillis() + DELAY + FRAME;
	steady(row, from, row.to);
	// Catch a missed refresh and extra audio lag independently.
	expect(() => startup({ ...row, stages: { ...row.stages, rendered: row.frames[0].at + REFRESH } })).toThrow();
	const late = row.frames.map((f) => ({ ...f, audio: f.timestamp - 2 * FRAME }));
	expect(() => steady({ ...row, frames: late }, from, row.to)).toThrow();
});

test("the canvas stays in sync while the browser withholds animation callbacks", async () => {
	// Chromium can keep running media tasks and canvas reads between long animation frames.
	const row = await replay({ duration: 3 * GOP, animationHold: { from: GOP, to: 2 * GOP } });
	steady(row, PLAYING, row.to);
});

const staircase = [
	{ at: 0, bps: TOP },
	// One viewer could keep HD on this link. Two competing viewers cannot.
	{ at: GOP + GOP / 4, bps: 3_000_000 },
	{ at: 3 * GOP + GOP / 4, bps: TOP },
];

function downgrade(metrics: ReturnType<typeof video>) {
	expect(metrics.video_downgrade_ms_max).toBeLessThanOrEqual(GOP);
}

test("the shared PROBE grant takes the picture down and back up once per step", async () => {
	const row = await replay({ duration: 5 * GOP, schedule: staircase });
	expect(row.jitter).toEqual([FRAME, 2 * FRAME, FRAME]);
	expect(row.grants).toEqual(staircase.map(({ bps }) => bps));
	const metrics = video({ ...row, from: PLAYING });
	downgrade(metrics);
	expect(metrics.video_upgrade_ms_max).toBeLessThanOrEqual(GOP);
	expect(metrics.video_reversals_max).toBe(0);
	expect(metrics.video_switches_total).toBe(2);
	expect(row.frames.at(-1)?.height).toBe(LADDER[0].height);
	steady(row, PLAYING, row.to);
	neverFrozenSilently(row.display);
});

test("a selector change without a caught-up decoder fails the downgrade budget", async () => {
	const handoff = spyOn(playhead, "caughtUp").mockReturnValue(false);
	try {
		const schedule = staircase.slice(0, 2);
		const row = await replay({ duration: 3 * GOP, schedule });
		expect(handoff).toHaveBeenCalled();
		expect(row.grants).toEqual(schedule.map(({ bps }) => bps));
		const metrics = video({ ...row, from: PLAYING });
		expect(metrics.video_downgrade_ms_max).toBeGreaterThan(GOP);
		expect(() => downgrade(metrics)).toThrow();
	} finally {
		handoff.mockRestore();
	}
});

// The microphone recording has a 1.5 s outage at 15 s, then drains at twice real time
// until 18 s. Replay its FIFO delivery times from two GOPs before the outage. A packet
// reordered ahead of its predecessor waits for it. Every other packet also carries video.
function recording() {
	const begin = 15_000 - 2 * GOP;
	const frames = recorded.arrivals.filter(([at]) => at >= begin && at < 22_000).sort((a, b) => a[1] - b[1]);
	let previous = 0;
	return frames.map(([at, pts]) => {
		const timestamp = Math.round(pts - frames[0][1]);
		previous = Math.max(previous, at - begin);
		return { at: previous, timestamp, picture: timestamp % FRAME === 0, sound: true };
	});
}

// A blocked FIFO holds one stretch window of packets, then tail-drops until
// the path reopens at the next keyframe. Deliver its backlog before live media.
function queue() {
	const blocked = 2 * GOP;
	const clear = blocked + GOP;
	return paced(clear + 3 * GOP)
		.filter(({ at }) => at < blocked + STRETCH.asMillis() || at >= clear)
		.map((arrival) => (arrival.at < blocked ? arrival : { ...arrival, at: Math.max(clear, arrival.at) }));
}

for (const [name, arrivals, outage, congestion] of [
	["recorded", recording(), 1500, 3000],
	["tail drop", queue(), GOP, GOP],
] as const) {
	test(`${name} bufferbloat freezes once, drains and returns to lip sync`, async () => {
		const blocked = START + 2 * GOP;
		const clear = blocked + congestion;
		const row = await replay({ duration: defined(arrivals.at(-1)).at + PACKET, arrivals });
		const metrics = video({
			...row,
			from: PLAYING,
			schedule: [
				{ at: blocked, bps: 0 },
				{ at: clear, bps: TOP },
			],
		});
		expect(metrics.video_freezes_total).toBe(1);
		expect(metrics.video_freeze_ms_max).toBeLessThanOrEqual(outage + FRAME + REFRESH);
		expect(metrics.video_recover_ms_max).toBeLessThanOrEqual(DELAY + FRAME + REFRESH);
		steady(row, PLAYING, blocked);
		// The tracks follow the clock independently. Allow the blocked interval to cost
		// its media, then one refill. The stretch can spend 200 ms at 10% plus the
		// 500 ms trough and gain windows converging before the final steady GOP.
		const resumed = (defined(row.audible.find(({ start }) => start >= samples(clear))).start * 1000) / RATE;
		expect(resumed).toBeLessThanOrEqual(clear + DELAY + PACKET);
		continuous(row, resumed, row.to);
		steady(row, clear + (congestion === GOP ? DELAY + FRAME : STRETCH.asMillis() / 0.1 + 1000), row.to);
		neverFrozenSilently(row.display);
	});
}

test.each(["goaway", "drop", "restart"] as const)("%s recovers on the same player", async (fault) => {
	const row = await replay({ duration: 4 * GOP, fault });
	const metrics = video({ ...row, from: PLAYING });
	expect(row.sessions).toBe(fault === "restart" ? 1 : 2);
	steady(row, PLAYING, FAULT);
	if (fault === "goaway") {
		// The picture and audio keep moving even after the predecessor exits.
		steady(row, PLAYING, row.to);
	} else {
		const during = row.display.filter(({ at }) => at >= FAULT + BUFFERING && at < RESTART);
		expect(during.length).toBeGreaterThan(0);
		expect(during.every(({ ui }) => (fault === "restart" ? ui.offline : ui.badge?.variant === "connecting"))).toBe(
			true,
		);
		// The outage itself, one GOP to get a keyframe, and a playout/paint.
		expect(metrics.video_freeze_ms_max).toBeLessThanOrEqual(RESTART - FAULT + GOP + DELAY + REFRESH);
		const resumed = row.frames.filter((frame) => frame.at >= RESTART);
		if (fault === "restart") {
			expect(resumed[0]?.timestamp).toBe(0);
			expect(resumed.every((frame) => frame.publisher === 1)).toBe(true);
		} else {
			expect(resumed[0]?.timestamp).toBeGreaterThanOrEqual(FAULT - START);
		}
		steady(row, RESTART + GOP, row.to);
	}
	neverFrozenSilently(row.display);
});

test("a video-only stall trips the freeze budget and a stuck live UI fails NeverFrozenSilently", async () => {
	const duration = 3 * GOP;
	const arrivals = paced(duration);
	for (const frame of arrivals) {
		if (frame.at >= GOP && frame.at < 2 * GOP) frame.picture = false;
	}
	const row = await replay({ duration, arrivals });
	expect(video({ ...row, from: PLAYING }).video_freezes_total).toBe(1);
	expect(() => steady(row, PLAYING, row.to)).toThrow();
	const frozen = row.display.filter(
		({ at }) => at > START + GOP + DELAY + BUFFERING + REFRESH && at < START + 2 * GOP,
	);
	expect(frozen.length).toBeGreaterThan(0);
	expect(frozen.every(({ stalled, ui }) => stalled && ui.buffering && ui.badge?.variant === "live")).toBe(true);
	neverFrozenSilently(row.display);
	const stuck = row.display.map((sample) => ({ ...sample, ui: { ...sample.ui, buffering: false } }));
	expect(() => neverFrozenSilently(stuck)).toThrow();
});
