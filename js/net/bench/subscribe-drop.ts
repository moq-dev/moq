/** Sweep failed group sends over independent publishers and subscribers. */

import { defined } from "../src/defined.test-util.ts";
import { randomHop } from "../src/hop.ts";
import { hooks } from "../src/internal.ts";
import { Publisher } from "../src/lite/publisher.ts";
import { decodeSubscribeResponseMaybe, Subscribe } from "../src/lite/subscribe.ts";
import { ALPN_07, Version } from "../src/lite/version.ts";
import { createMockTransportPair, textFrame } from "../src/mock.ts";
import { Producer as OriginProducer } from "../src/origin.ts";
import * as Path from "../src/path.ts";
import { Stream, Writer } from "../src/stream.ts";
import { Timescale, Timestamp } from "../src/time.ts";

// Every group fails to open, so each one is dropped.
Writer.tryOpen = async () => {
	throw new Error("session closed");
};

const groups = 128;
const counts = [1, 4, 16];
const reps = 3;
const debug = console.debug;
console.debug = () => {};
try {
	console.log("publishers,subscribers,groups,drop_us");
	for (const publishers of counts) {
		for (const subscribers of counts) {
			const times: number[] = [];
			for (let rep = 0; rep < reps; rep++) {
				const origins = Array.from({ length: publishers }, () => {
					const origin = new OriginProducer();
					const broadcastRoute = origin.route(Path.from("bench"));
					const broadcast = broadcastRoute.broadcast;
					const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
					for (let sequence = 0n; sequence < BigInt(groups); sequence++) {
						const group = hooks.createEmpty(track, sequence);
						// A timed group holds frames from its start up to the next group's.
						group.writeFrame(textFrame("frame", Timestamp.fromMillis(Number(sequence))));
						group.finish();
					}
					track.finish();
					track.close();
					return { origin, broadcast };
				});
				// Include connection setup, excluding group creation and cache preparation.
				const start = performance.now();
				await Promise.all(
					origins.flatMap(({ origin }) =>
						Array.from({ length: subscribers }, async () => {
							const pair = createMockTransportPair(ALPN_07);
							const publisher = new Publisher(
								pair.server,
								Version.DRAFT_07,
								randomHop(),
								origin.consume(),
							);
							const client = await Stream.open(pair.client, { version: Version.DRAFT_07 });
							const server = await Stream.accept(pair.server, Version.DRAFT_07);
							if (!server) throw new Error("missing subscribe stream");
							const serving = publisher.runSubscribe(
								new Subscribe({
									id: 0n,
									broadcast: Path.from("bench"),
									track: "video",
									priority: 0,
									maxDelay: 30_000,
									startGroup: 0n,
								}),
								server,
							);
							try {
								// Lite-07 keeps the Subscribe Stream open past SUBSCRIBE_END, so stop once every
								// group is accounted for rather than waiting for its end.
								let dropped = 0;
								while (dropped < groups) {
									const response = await decodeSubscribeResponseMaybe(
										client.reader,
										Version.DRAFT_07,
									);
									if (!response) break;
									if ("drop" in response) dropped += Number(response.drop.end - response.drop.start);
								}
								if (dropped !== groups) throw new Error(`dropped ${dropped}, expected ${groups}`);
								client.writer.close();
								await serving;
							} finally {
								publisher.close();
								client.close();
								pair.client.close();
								pair.server.close();
							}
						}),
					),
				);
				times.push(((performance.now() - start) * 1000) / (publishers * subscribers * groups));
				for (const { origin, broadcast } of origins) {
					broadcast.close();
					origin.close();
				}
			}
			times.sort((a, b) => a - b);
			console.log(`${publishers},${subscribers},${groups},${times[Math.floor(reps / 2)].toFixed(2)}`);
		}
	}
} finally {
	console.debug = debug;
}
