// Viewers joining live at every point of a group, on a link that takes time to carry one:
// https://github.com/moq-dev/moq/issues/13269. Pairs `rs/moq-net-tests`'s `live_join`.

import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import * as Net from "@moq/net";
import { accept } from "../../../net/src/connection/accept.ts";
import { connect } from "../../../net/src/connection/connect.ts";
import { fixture } from "../../../net/src/fixture.test-util.ts";
import * as Lite from "../../../net/src/lite/index.ts";
import { type Bottleneck, createMockTransportPair } from "../../../net/src/mock.ts";
import { Consumer, type Delay, subscription } from "./consumer.ts";
import { Format, Producer } from "./legacy.ts";

const FRAME = 1000 / 30;
/** Frames in each two-second group, and the bytes of each. */
const GOP = 60;
const SIZE = 1000;
/** Bytes per second of media. */
const RATE = 30 * SIZE;
/** One way through a relay, a 60 ms round trip a hop. */
const LATENCY = Duration.millis(60);
const URL_ = new URL("https://localhost:4443/");

/** Frames between joins, 100 ms apart. */
const STEP = 3;
/** Tests the joins split over, each viewer having a link of its own, so none nears the time limit on a busy host. */
const SPLIT = 2;

/** One viewer joining every `SPLIT` steps over a group, from step `offset`: the frames each was handed, by how far in it joined. */
async function sweep(
	delay: Delay,
	bottleneck: Bottleneck,
	seconds: number,
	offset: number,
): Promise<[number, number[]][]> {
	const { scope, clock, during } = fixture();
	const origin = scope.adopt(new Net.Origin.Producer(), (origin) => origin.close());
	const route = origin.route(Net.Path.from("live"));
	const track = route.broadcast.createTrack("video", {
		timescale: Net.Time.Timescale.MICRO,
		maxAge: Duration.secs(10),
	});
	if (!track) throw new Error("no track");
	const media = new Producer(track, new Format("video"));
	const payload = new Uint8Array(SIZE).fill(1);

	const joins: [number, number[]][] = [];
	const join = async (joined: number) => {
		const read: number[] = [];
		joins.push([joined, read]);
		const pair = createMockTransportPair(Lite.ALPN_07, { latency: LATENCY, bottleneck });
		const viewer = scope.adopt(new Net.Origin.Producer(), (viewer) => viewer.close());
		scope.defer(() => {
			pair.client.close();
			pair.server.close();
		});
		await during(
			Promise.all([
				connect({ url: URL_, transport: pair.client, consume: viewer }),
				accept({ url: URL_, transport: pair.server, publish: origin.consume() }),
			]),
		);
		const request = viewer.consume().request(Net.Path.from("live"));
		while (!request.active.peek()) await during(request.active.changed());
		const broadcast = request.active.peek();
		if (!broadcast) throw new Error("offline");
		const sub = broadcast.track("video").subscribe(subscription(delay));
		const consumer = scope.adopt(new Consumer(sub, { format: new Format("video"), delay }), (consumer) =>
			consumer.close(),
		);
		for (;;) {
			const next = await during(consumer.next());
			if (!next) return;
			if (next.kind === "frame") read.push(Math.round(next.frame.timestamp.asMillis() / FRAME));
		}
	};

	const from = 4 * GOP;
	for (let index = 0; index < from + GOP + seconds * 30; index++) {
		const since = index - from;
		if (since >= 0 && since < GOP && since % (SPLIT * STEP) === offset * STEP) void join((since / STEP) * 100);
		media.encode(payload, Duration.micros(Math.round(index * FRAME * 1000)), index % GOP === 0);
		await clock.advance(
			Duration.micros(Math.round((index + 1) * FRAME * 1000)).sub(
				Duration.micros(Math.round(index * FRAME * 1000)),
			),
		);
	}
	return joins;
}

for (const max of [500, 5000]) {
	for (let offset = 0; offset < SPLIT; offset++) {
		test(`every max-only join within ${max} ms plays whole groups (${offset + 1}/${SPLIT})`, async () => {
			// Quick enough to carry the group joined on before that expires.
			const link = { rate: 6 * RATE, queue: Duration.millis(100) };
			const warnings = spyOn(console, "warn").mockImplementation(() => {});
			onTestFinished(() => void warnings.mockRestore());
			const joins = await sweep({ max: Duration.millis(max) }, link, 3, offset);
			expect(joins.length).toBe(GOP / STEP / SPLIT);
			for (const [joined, read] of joins) {
				const [first] = read;
				expect({ joined, whole: first % GOP === 0, read }).toEqual({
					joined,
					whole: true,
					read: Array.from({ length: read.length }, (_, i) => first + i),
				});
				expect(read.length).toBeGreaterThan(GOP);
			}
		});
	}
}
