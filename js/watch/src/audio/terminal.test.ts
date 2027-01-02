import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Moq from "@moq/net";
import { accept, connect } from "../../../net/src/connection/index.ts";
import { SubscribeSkip } from "../../../net/src/lite/subscribe.ts";
import { ALPN_07 } from "../../../net/src/lite/version.ts";
import { createMockTransportPair, manual } from "../../../net/src/mock.ts";
import { wireOf } from "../../../net/src/wire.ts";
import { defined } from "../defined.test-util.ts";
import { waitFor } from "../wait-for.test-util.ts";
import { type DecodedSpan, Terminal } from "./terminal.ts";

const URL = new globalThis.URL("https://localhost/");
// A mono 20 ms CELT fullband packet: TOC config 31, one frame.
const OPUS_20MS = new Uint8Array([0xf8, 0xff, 0xfe]);
// The Opus pre-skip at 48 kHz, as libopus states it.
const PRE_SKIP = 312;
// Where the encoder's first packet lands, in microseconds.
const START = 5_000_000;

const frame = (group: bigint, timestamp: number) => ({
	kind: "frame" as const,
	group,
	frame: { timestamp: Duration.micros(timestamp) },
});
const end = (group: bigint, timestamp: number) => ({ kind: "end" as const, group, end: Duration.micros(timestamp) });
const gap = { kind: "gap" as const };

// A track the publisher joined mid-stream: groups below the first frame's are still to come.
const mid = { isSkipped: () => false };
// A track whose publisher skipped every group below the first frame's, so it starts at that frame.
const start = { isSkipped: () => true };
const update = (terminal: Terminal, read: Parameters<Terminal["update"]>[0], track = mid) =>
	terminal.update(read, track);

test("warmup trims by timestamp across callback sizes, not ordinary groups or declared returns", () => {
	const terminal = new Terminal();
	terminal.clear(0, 80_000);
	update(terminal, frame(10n, 1_000_000));
	expect(terminal.span({ timestamp: 1_000_000, sampleRate: 48_000, numberOfFrames: 2_880 }).frames).toBe(0);
	update(terminal, frame(11n, 1_060_000));
	expect(terminal.span({ timestamp: 1_060_000, sampleRate: 48_000, numberOfFrames: 2_880 })).toEqual({
		timestamp: 1_080_000,
		frameOffset: 960,
		frames: 1_920,
	});
	update(terminal, frame(12n, 1_120_000));
	expect(terminal.span({ timestamp: 1_120_000, sampleRate: 48_000, numberOfFrames: 960 }).frames).toBe(960);
	update(terminal, end(13n, 1_140_000));
	update(terminal, frame(14n, 2_000_000));
	expect(terminal.span({ timestamp: 2_000_000, sampleRate: 48_000, numberOfFrames: 960 }).frames).toBe(960);
	update(terminal, gap);
	update(terminal, frame(16n, 3_000_000));
	expect(terminal.span({ timestamp: 3_000_000, sampleRate: 48_000, numberOfFrames: 960 }).frames).toBe(0);
});

test("an opening that owes no warmup leaves each later gap its own", () => {
	for (const first of [[], [gap]]) {
		const terminal = new Terminal();
		terminal.clear(0, 80_000, undefined, 0);
		for (const read of first) update(terminal, read);
		update(terminal, frame(10n, 1_000_000));
		expect(terminal.span({ timestamp: 1_000_000, sampleRate: 48_000, numberOfFrames: 960 }).frames).toBe(960);
		update(terminal, gap);
		update(terminal, frame(12n, 2_000_000));
		expect(terminal.span({ timestamp: 2_000_000, sampleRate: 48_000, numberOfFrames: 960 }).frames).toBe(0);
	}
});

test("Terminal trims a partial packet to the source endpoint", () => {
	const terminal = new Terminal();
	update(terminal, end(0n, 17_916));
	update(terminal, frame(0n, 0));
	expect(terminal.span({ timestamp: 0, sampleRate: 48_000, numberOfFrames: 960 }).frames).toBe(860);
});

test("Terminal maps Opus delay back before trimming terminal output", () => {
	const terminal = new Terminal();
	terminal.clear(312);
	update(terminal, frame(0n, 0));
	const body = terminal.span({ timestamp: 0, sampleRate: 48_000, numberOfFrames: 960 });
	expect(body).toEqual({ timestamp: 0, frameOffset: 312, frames: 648 });

	expect(update(terminal, end(1n, 20_000))).toBe(false);
	// The drain shares the end's group, so it continues the epoch.
	expect(update(terminal, frame(1n, 20_000))).toBe(false);
	const drain = terminal.span({ timestamp: 20_000, sampleRate: 48_000, numberOfFrames: 960 });
	expect(drain).toEqual({ timestamp: 13_500, frameOffset: 0, frames: 312 });
	expect(body.frames + drain.frames).toBe(960);
});

test("Terminal preserves samples before the source endpoint", () => {
	const terminal = new Terminal();
	update(terminal, end(0n, 20_000));
	update(terminal, frame(0n, 0));
	expect(terminal.span({ timestamp: 0, sampleRate: 48_000, numberOfFrames: 960 }).frames).toBe(960);
});

test("a gap before any frame ends no epoch", () => {
	const terminal = new Terminal();
	expect(update(terminal, gap)).toBe(false);
});

test("an endpoint after a gap trims its own group", () => {
	const terminal = new Terminal();
	terminal.clear(312);
	update(terminal, frame(0n, 0));
	expect(update(terminal, gap)).toBe(true);

	update(terminal, end(1n, 20_000));
	expect(terminal.end).toBe(20_000);
	update(terminal, frame(1n, 20_000));
	const span = terminal.span({ timestamp: 20_000, sampleRate: 48_000, numberOfFrames: 960 });
	expect(span).toEqual({ timestamp: 20_000, frameOffset: 312, frames: 0 });
});

test("a gap reapplies Opus pre-skip in the resumed epoch", () => {
	const terminal = new Terminal();
	terminal.clear(312);
	update(terminal, frame(0n, 0));
	expect(terminal.span({ timestamp: 0, sampleRate: 48_000, numberOfFrames: 960 }).frameOffset).toBe(312);

	expect(update(terminal, gap)).toBe(true);
	update(terminal, frame(1n, 1_000_000));
	const resumed = terminal.span({ timestamp: 1_000_000, sampleRate: 48_000, numberOfFrames: 960 });
	expect(resumed).toEqual({ timestamp: 1_000_000, frameOffset: 312, frames: 648 });
});

test("a catalog end outlives the endpoints and epochs before it", () => {
	const terminal = new Terminal();
	terminal.close(5_010_000);
	terminal.clear();
	update(terminal, frame(0n, 0));
	update(terminal, end(1n, 20_000));
	update(terminal, frame(2n, 5_000_000));
	expect(terminal.end).toBeUndefined();
	expect(terminal.span({ timestamp: 5_000_000, sampleRate: 48_000, numberOfFrames: 960 }).frames).toBe(480);
	expect(terminal.playable(Duration.micros(5_020_000), undefined)).toBe(false);
});

test("an endpoint does not trim media resumed in a later group", () => {
	const terminal = new Terminal();
	update(terminal, frame(0n, 0));
	// A discontinuity marker: its own group, ending the epoch at the live edge.
	expect(update(terminal, end(1n, 20_000))).toBe(false);
	// The next group comes from a fresh encoder.
	expect(update(terminal, frame(2n, 5_000_000))).toBe(true);
	expect(terminal.end).toBeUndefined();
	expect(terminal.span({ timestamp: 5_000_000, sampleRate: 48_000, numberOfFrames: 960 }).frames).toBe(960);
});

test("an end opening a later group starts a fresh codec epoch, reapplying Opus pre-skip", () => {
	const terminal = new Terminal();
	terminal.clear(312);
	update(terminal, frame(0n, 0));
	expect(update(terminal, end(0n, 20_000))).toBe(false);
	terminal.span({ timestamp: 0, sampleRate: 48_000, numberOfFrames: 960 });

	// A fresh encoder's sub-frame utterance: its group's end arrives ahead of its packets.
	expect(terminal.ends(end(1n, 1_010_000))).toBe(true);
	expect(update(terminal, end(1n, 1_010_000))).toBe(true);
	expect(terminal.end).toBe(1_010_000);
	expect(update(terminal, frame(1n, 1_000_000))).toBe(false);
	const resumed = terminal.span({ timestamp: 1_000_000 - 6_500, sampleRate: 48_000, numberOfFrames: 960 });
	expect(resumed).toEqual({ timestamp: 1_000_000, frameOffset: 312, frames: 480 });

	// A repeated end for the same group is no new encoder.
	expect(update(terminal, end(1n, 1_010_000))).toBe(false);
});

test("a hole preserves a declared endpoint until a later group starts a new timeline", () => {
	const terminal = new Terminal();
	update(terminal, frame(0n, 0));
	update(terminal, end(1n, 20_000));
	expect(update(terminal, gap)).toBe(true);
	expect(terminal.end).toBe(20_000);
	expect(update(terminal, frame(1n, 10_000))).toBe(false);
	expect(terminal.span({ timestamp: 10_000, sampleRate: 48_000, numberOfFrames: 960 }).frames).toBe(480);
	expect(update(terminal, frame(2n, 1_000_000))).toBe(true);
	expect(terminal.end).toBeUndefined();
});

const packet = (timestamp: number) => ({
	timestamp: Duration.micros(timestamp),
	payload: new Uint8Array([timestamp / 20_000]),
});
const opus = (timestamp: number) => ({ timestamp, sampleRate: 48_000, numberOfFrames: 960 });

test("packet eligibility matches the samples left after pre-skip, warmup and terminal trim", () => {
	for (const preSkip of [0, 312, 960, 1_200]) {
		for (const warmup of [0, 15_000, 20_000, 40_000]) {
			for (const stop of [0, 10_000, 20_000, 60_000]) {
				const terminal = new Terminal();
				terminal.clear(preSkip, warmup);
				update(terminal, end(0n, stop));
				for (const at of [0, 20_000, 40_000]) {
					const read = frame(0n, at);
					update(terminal, read);
					const playable = terminal.playable(read.frame.timestamp, Duration.millis(20));
					expect(playable).toBe(terminal.span(opus(at)).frames > 0);
				}
			}
		}
	}
});

test("a gap re-primes the decoder on the warmup before it, so the audio after it plays whole", () => {
	const terminal = new Terminal();
	terminal.clear(312, 80_000);
	for (let i = 0; i < 6; i++) {
		update(terminal, frame(0n, i * 20_000));
		terminal.decoded(packet(i * 20_000), Duration.micros(20_000));
	}
	expect(update(terminal, gap)).toBe(true);
	update(terminal, frame(2n, 1_000_000));

	// The newest 80 ms, back to back and ending where the frame after the gap starts.
	const preroll = terminal.preroll();
	expect(preroll.map((p) => p.timestamp)).toEqual([920_000, 940_000, 960_000, 980_000]);
	expect(preroll.map((p) => p.payload[0])).toEqual([2, 3, 4, 5]);
	expect(terminal.preroll()).toEqual([]);

	// The pre-roll's output takes the pre-skip and the warmup, and answers no frame.
	for (const { timestamp } of preroll) {
		expect(terminal.primes(opus(timestamp))).toBe(true);
		expect(terminal.span(opus(timestamp)).frames).toBe(0);
	}
	// An Opus packet decodes to the encoder's lookahead before its timestamp, so the frame after the gap
	// plays whole from a pre-skip early, as it would have with no gap.
	expect(terminal.primes(opus(1_000_000))).toBe(false);
	expect(terminal.span(opus(1_000_000))).toEqual({ timestamp: 993_500, frameOffset: 0, frames: 960 });
	expect(terminal.span(opus(1_020_000))).toEqual({ timestamp: 1_013_500, frameOffset: 0, frames: 960 });
});

// A reader can report a gap where nothing went missing, such as over keys a publisher never used.
test("a gap with nothing missing leaves no hole in Opus output", () => {
	const terminal = new Terminal();
	terminal.clear(312, 80_000);
	const ends: number[] = [];
	const starts: number[] = [];
	const play = (timestamp: number) => {
		if (terminal.primes(opus(timestamp))) return;
		const span = terminal.span(opus(timestamp));
		if (span.frames === 0) return;
		starts.push(span.timestamp);
		ends.push(span.timestamp + (span.frames * 1_000_000) / 48_000);
	};
	for (let i = 0; i < 10; i++) {
		update(terminal, frame(BigInt(i), i * 20_000));
		terminal.decoded(packet(i * 20_000), Duration.micros(20_000));
		play(i * 20_000);
	}
	expect(update(terminal, gap)).toBe(true);
	update(terminal, frame(10n, 200_000));
	for (const { timestamp } of terminal.preroll()) play(timestamp);
	play(200_000);
	// Output is back to back across the restart.
	expect(starts.at(-1)).toBe(ends.at(-2));
});

// A decoder that coalesces outputs can hand back the pre-roll and the frame after the gap together.
test("output reaching past the pre-roll holds the audio after the gap", () => {
	const terminal = new Terminal();
	terminal.clear(0, 80_000);
	for (let i = 0; i < 4; i++) {
		update(terminal, frame(0n, i * 20_000));
		terminal.decoded(packet(i * 20_000), Duration.micros(20_000));
	}
	update(terminal, gap);
	update(terminal, frame(1n, 1_000_000));
	expect(terminal.preroll()).toHaveLength(4);

	// 20 ms of pre-roll alone, then the other 60 ms of it with the frame after the gap.
	expect(terminal.primes(opus(920_000))).toBe(true);
	const coalesced = { timestamp: 940_000, sampleRate: 48_000, numberOfFrames: 4 * 960 };
	expect(terminal.primes(coalesced)).toBe(false);
	expect(terminal.span(coalesced)).toEqual({ timestamp: 1_000_000, frameOffset: 3 * 960, frames: 960 });
});

test("gaps closer than the warmup still play, the pre-roll carrying over the last one", () => {
	const terminal = new Terminal();
	terminal.clear(0, 80_000);
	for (let i = 0; i < 4; i++) {
		update(terminal, frame(0n, i * 20_000));
		terminal.decoded(packet(i * 20_000), Duration.micros(20_000));
	}
	for (const start of [1_000_000, 2_000_000]) {
		update(terminal, gap);
		update(terminal, frame(1n, start));
		expect(terminal.preroll().map((p) => p.timestamp)).toEqual([
			start - 80_000,
			start - 60_000,
			start - 40_000,
			start - 20_000,
		]);
		terminal.decoded(packet(start), Duration.micros(20_000));
		expect(terminal.span(opus(start)).frames).toBe(960);
	}
});

test("a short history trims only the warmup it leaves uncovered", () => {
	const terminal = new Terminal();
	terminal.clear(0, 80_000);
	update(terminal, frame(0n, 0));
	terminal.decoded(packet(0), Duration.micros(20_000));
	update(terminal, frame(0n, 20_000));
	// A frame of unknown duration cannot be restamped, so the pre-roll starts after it.
	terminal.decoded(packet(20_000), undefined);
	update(terminal, frame(0n, 40_000));
	terminal.decoded(packet(40_000), Duration.micros(20_000));
	update(terminal, gap);
	update(terminal, frame(1n, 1_000_000));
	expect(terminal.preroll().map((p) => p.timestamp)).toEqual([980_000]);
	const span = terminal.span({ timestamp: 1_000_000, sampleRate: 48_000, numberOfFrames: 4_800 });
	expect(span).toEqual({ timestamp: 1_060_000, frameOffset: 2_880, frames: 1_920 });
});

test("a fresh encoder after a declared end takes no pre-roll from the stopped one", () => {
	const terminal = new Terminal();
	terminal.clear(0, 80_000);
	update(terminal, frame(0n, 0));
	terminal.decoded(packet(0), Duration.micros(20_000));
	update(terminal, end(0n, 20_000));
	expect(update(terminal, frame(1n, 1_000_000))).toBe(true);
	update(terminal, gap);
	update(terminal, frame(2n, 2_000_000));
	expect(terminal.preroll()).toEqual([]);
	expect(terminal.span(opus(2_000_000)).frames).toBe(0);
});

test("a gap after a declared end reaches the fresh encoder's first frame unprimed", () => {
	const terminal = new Terminal();
	terminal.clear(0, 80_000);
	update(terminal, frame(0n, 0));
	terminal.decoded(packet(0), Duration.micros(20_000));
	update(terminal, end(1n, 20_000));
	// Before lite-07 the run the publisher skipped across the silence arrives as a drop.
	update(terminal, gap);
	expect(update(terminal, frame(2n, 1_000_000))).toBe(true);
	expect(terminal.preroll()).toEqual([]);
	expect(terminal.span(opus(1_000_000)).frames).toBe(960);
});

test("a join during a pause plays the fresh encoder's first frame whole, past a gap or not", () => {
	for (const gapped of [false, true]) {
		const terminal = new Terminal();
		terminal.clear(0, 80_000);
		update(terminal, end(1n, 20_000));
		if (gapped) update(terminal, gap);
		expect(update(terminal, frame(2n, 1_000_000))).toBe(true);
		expect(terminal.span(opus(1_000_000)).frames).toBe(960);
	}
});

test("decoding from the track's first packet trims no warmup, only the pre-skip", () => {
	const terminal = new Terminal();
	terminal.clear(312, 80_000);
	update(terminal, frame(0n, 0), start);
	expect(terminal.span(opus(0))).toEqual({ timestamp: 0, frameOffset: 312, frames: 648 });
	update(terminal, frame(0n, 20_000));
	expect(terminal.span(opus(20_000))).toEqual({ timestamp: 13_500, frameOffset: 0, frames: 960 });
});

test("a finished track shorter than the warmup still plays whole", () => {
	const terminal = new Terminal();
	terminal.clear(312, 80_000);
	update(terminal, frame(0n, 0), start);
	update(terminal, end(0n, 40_000));
	let played = 0;
	for (const timestamp of [0, 20_000]) {
		if (timestamp > 0) update(terminal, frame(0n, timestamp));
		played += terminal.span(opus(timestamp)).frames;
	}
	// Both packets, less the pre-skip the first one carries.
	expect(played).toBe(2 * 960 - 312);
});

test("a join mid-track, where groups below may still arrive, still trims the warmup", () => {
	const terminal = new Terminal();
	terminal.clear(312, 80_000);
	update(terminal, frame(0n, 0), mid);
	expect(terminal.span(opus(0)).frames).toBe(0);
});

test("a loss before the first packet arms the warmup for the frame after it", () => {
	const terminal = new Terminal();
	terminal.clear(312, 80_000);
	update(terminal, gap, start);
	update(terminal, frame(1n, 1_000_000), start);
	expect(terminal.span(opus(1_000_000)).frames).toBe(0);
});

test("only the first read can start the track", () => {
	const terminal = new Terminal();
	terminal.clear(312, 80_000);
	update(terminal, frame(0n, 0), start);
	update(terminal, gap, start);
	update(terminal, frame(5n, 1_000_000), start);
	expect(terminal.span(opus(1_000_000)).frames).toBe(0);
});

test("a skip arriving before any output is trimmed drops the first frame's warmup", () => {
	const terminal = new Terminal();
	terminal.clear(1_200, 80_000);
	let skipped = false;
	const late = { isSkipped: () => skipped };
	update(terminal, frame(5n, 0), late);
	expect(terminal.playable(Duration.ZERO, Duration.millis(20))).toBe(false);
	// The first output is all pre-skip, so the warmup has trimmed nothing yet.
	expect(terminal.span(opus(0))).toEqual({ timestamp: 0, frameOffset: 960, frames: 0 });
	skipped = true;
	update(terminal, frame(6n, 20_000), late);
	expect(terminal.playable(Duration.millis(20), Duration.millis(20))).toBe(true);
	expect(terminal.span(opus(20_000))).toEqual({ timestamp: 0, frameOffset: 240, frames: 720 });
});

test("a skip arriving once the warmup trimmed output leaves it standing", () => {
	const terminal = new Terminal();
	terminal.clear(312, 80_000);
	let skipped = false;
	const late = { isSkipped: () => skipped };
	update(terminal, frame(5n, 0), late);
	expect(terminal.span(opus(0)).frames).toBe(0);
	skipped = true;
	update(terminal, frame(6n, 20_000), late);
	expect(terminal.playable(Duration.millis(20), Duration.millis(20))).toBe(false);
	expect(terminal.span(opus(20_000)).frames).toBe(0);
});

test("a skip arriving after a gap leaves the warmup the gap armed", () => {
	const terminal = new Terminal();
	terminal.clear(312, 80_000);
	let skipped = false;
	const late = { isSkipped: () => skipped };
	update(terminal, frame(5n, 0), late);
	update(terminal, gap, late);
	update(terminal, frame(7n, 1_000_000), late);
	skipped = true;
	expect(terminal.span(opus(1_000_000)).frames).toBe(0);
});

// Read a published Opus track's first frame the way the decoder does, through a session, the
// container consumer and the subscriber's skips, and report how much of its decoded output plays.
// `before` subscribes before the encoder starts, whose first packets reach the publisher together
// and span the join's whole min, so the join lands exactly on the first group with nothing below
// it in its window. Otherwise the viewer joins two seconds in. `late` holds the skip of the groups
// below the first back until its frame is read.
async function firstPacket(before: boolean, late = false): Promise<DecodedSpan> {
	using _clock = manual();
	const gate = Promise.withResolvers<void>();
	const decode = SubscribeSkip.decode.bind(SubscribeSkip);
	using _hook = spyOn(SubscribeSkip, "decode").mockImplementation(async (reader, version) => {
		const skip = await decode(reader, version);
		if (late && skip.start === 0n) await gate.promise;
		return skip;
	});
	const pair = createMockTransportPair(ALPN_07);
	const origin = new Moq.Origin.Producer();
	const [client, server] = await Promise.all([
		connect({ url: URL, transport: pair.client }),
		accept({ transport: pair.server, url: URL, publish: origin.consume() }),
	]);
	const broadcast = origin.route(Moq.Path.from("live")).broadcast;
	const track = defined(
		broadcast.createTrack("audio", { timescale: Moq.Time.Timescale.MICRO, maxAge: Container.MAX_AGE }),
	);
	const config = Catalog.AudioConfigSchema.parse({
		codec: "opus",
		container: { kind: "legacy" },
		sampleRate: 48_000,
		numberOfChannels: 1,
		warmup: 80,
	});
	const format = new Container.Legacy.Format(config);
	const producer = new Container.Legacy.Producer(track, format);
	// 20 ms CELT packets from five seconds in, each its own group as `@moq/publish` sends them.
	const encode = (from: number, to: number) => {
		for (let n = from; n < to; n++) producer.encode(OPUS_20MS, Duration.micros(START + n * 20_000), true);
	};
	if (!before) encode(0, 100);

	const remote = wireOf(client).consume(Moq.Path.from("live"));
	const warmup = Duration.millis(config.warmup ?? 0);
	const delay = { min: Duration.millis(100).add(warmup), max: Duration.millis(500) };
	const read = remote.track("audio").subscribe(Container.subscription(delay));
	const consumer = new Container.Consumer(read, { format, delay, warmup });
	try {
		await waitFor(track.subscription, (subscription) => subscription !== undefined);
		// 180 ms past the first packet: the join's min, so it starts at the first.
		if (before) encode(0, 10);
		const first = await consumer.next();
		if (first?.kind !== "frame") throw new Error(`expected a frame first, read ${first?.kind}`);
		const terminal = new Terminal();
		terminal.clear(PRE_SKIP, warmup.asMicros());
		terminal.update(first, read);
		if (late) {
			expect(read.isSkipped(0n, first.group)).toBe(false);
			gate.resolve();
			await waitFor(
				() => read.isSkipped(0n, first.group),
				(skipped) => skipped,
			);
		}
		return terminal.span({ timestamp: first.frame.timestamp.asMicros(), sampleRate: 48_000, numberOfFrames: 960 });
	} finally {
		gate.resolve();
		consumer.close();
		read.close();
		remote.close();
		broadcast.close();
		client.abort();
		server.abort();
	}
}

// A viewer subscribed before the encoder starts reads its first packet, which owes only the Opus
// pre-skip, so the audio plays from its first sample. One joining mid-stream still trims the warmup
// its decoder converges over.
test("a viewer subscribed before the first packet plays it whole, a mid-stream join trims the warmup", async () => {
	onTestFinished(new Manual().install().close);
	expect(await firstPacket(true)).toEqual({ timestamp: START, frameOffset: PRE_SKIP, frames: 960 - PRE_SKIP });
	expect((await firstPacket(false)).frames).toBe(0);
});

test("a viewer whose first packet beats the initial skip still plays it whole", async () => {
	onTestFinished(new Manual().install().close);
	expect(await firstPacket(true, true)).toEqual({
		timestamp: START,
		frameOffset: PRE_SKIP,
		frames: 960 - PRE_SKIP,
	});
});
