// A player joining live at every point of a group, on a link that takes time to carry one:
// https://github.com/moq-dev/moq/issues/13269. Pairs `@moq/hang`'s `container/live-join`.

import { expect, mock, test } from "bun:test";
import { Duration, sleep } from "@moq/clock";
import { Origin } from "@moq/net";
import { accept } from "../../net/src/connection/accept.ts";
import { connect } from "../../net/src/connection/connect.ts";
import * as Lite from "../../net/src/lite/index.ts";
import { type Bottleneck, createMockTransportPair, manual } from "../../net/src/mock.ts";
import { browser } from "./playback.test-util.ts";
import { FRAME, GOP, NAME, record, watch } from "./recording.test-util.ts";

// Skip only the Vite URL loader. The node runs the actual processor.
mock.module("./audio/render-worklet.ts?worklet", () => ({ default: async () => "blob:render" }));
const { Player } = await import("./player.ts");

const SIZE = 1000;
/** Bytes per second of video. */
const RATE = (SIZE * 1000) / FRAME;
const URL_ = new URL("https://localhost:4443/");

const HISTORY = 2 * GOP;
const OBSERVE = 1600;

/** The pictures a player joining `joined` ms into a group shows over `duration` ms. */
async function play(joined: number, delay: Duration, bottleneck: Bottleneck, duration: number) {
	using clock = manual();
	using device = browser(undefined);
	const origin = new Origin.Producer();
	const recording = record(origin, { size: SIZE, audioGroup: 20 });
	recording.session(0, 0);
	const start = HISTORY + joined;
	let written = 0;
	const write = (to: number) => {
		recording.write(written, to);
		written = to;
	};
	for (let at = FRAME; at <= start; at += FRAME) {
		write(at);
		await clock.advance(Duration.millis(FRAME));
	}
	// The media goes on while the player watches.
	let live = true;
	const publishing = (async () => {
		while (live) {
			await sleep(Duration.millis(FRAME));
			write(written + FRAME);
		}
	})();

	// Both ways through a relay, a 60 ms round trip a hop.
	const pair = createMockTransportPair(Lite.ALPN_07, { latency: Duration.millis(60), bottleneck });
	const viewer = new Origin.Producer();
	const sessions = Promise.all([
		connect({ url: URL_, transport: pair.client, consume: viewer }),
		accept({ url: URL_, transport: pair.server, publish: origin.consume() }),
	]);
	const player = new Player({
		origin: viewer,
		name: NAME,
		delay,
		video: { canvas: device.canvas, visible: "always", backend: "2d" },
		audio: {},
	});
	try {
		const { pictures } = await watch(clock, device, duration);
		return pictures.map(({ timestamp }) => timestamp);
	} finally {
		live = false;
		player.close();
		const ended = (await sessions).map((session) => session.close());
		await clock.advance(Duration.millis(FRAME));
		await Promise.all([publishing, ...ended]);
		viewer.close();
		recording.close();
		origin.close();
		await clock.advance(Duration.ZERO);
	}
}

for (const delay of [200, 500]) {
	// Boundary join phases across a GOP: keyframe start, within delay, past delay, and just before the next keyframe.
	for (const joined of [0, 200, 500, 900]) {
		test(`a join ${joined} ms into a group, ${delay} ms back, plays on without a jump`, async () => {
			// Quick enough to carry the joined group whole before it expires.
			const link = { rate: 6 * RATE, queue: Duration.millis(100) };
			const shown = await play(joined, Duration.millis(delay), link, OBSERVE);
			const jumps = shown.flatMap((at, i) => (i > 0 && at !== shown[i - 1] + FRAME ? [[shown[i - 1], at]] : []));
			expect(jumps).toEqual([]);
			// It keeps up with the live edge, which moved on by the observation window.
			expect(shown.at(-1)).toBeGreaterThan(HISTORY + joined + OBSERVE - delay - 200);
		});
	}
}
