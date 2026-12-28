import { expect, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as cache from "./cache.ts";
import { defined } from "./defined.test-util.ts";
import { randomHop } from "./hop.ts";
import { Publisher as IetfPublisher } from "./ietf/publisher.ts";
import { NativeSession } from "./ietf/session.ts";
import { Subscribe as IetfSubscribe } from "./ietf/subscribe.ts";
import { ALPN, Version as Ietf } from "./ietf/version.ts";
import { hooks } from "./internal.ts";
import { Publisher as LitePublisher } from "./lite/publisher.ts";
import { decodeSubscribeResponse, Subscribe as LiteSubscribe } from "./lite/subscribe.ts";
import { ALPN_05, ALPN_07, Version as Lite } from "./lite/version.ts";
import { createMockTransportPair } from "./mock.ts";
import { Producer as Origin } from "./origin.ts";
import * as Path from "./path.ts";
import { Stream, Writer } from "./stream.ts";
import { withMax } from "./subscription.test-util.ts";
import { Timescale, Timestamp } from "./time.ts";
import { Producer as TrackProducer } from "./track.ts";

const protocols = [
	{ kind: "lite", version: Lite.DRAFT_05, alpn: ALPN_05 },
	{ kind: "lite", version: Lite.DRAFT_07, alpn: ALPN_07 },
	{ kind: "ietf", version: Ietf.DRAFT_18, alpn: ALPN.DRAFT_18 },
	{ kind: "ietf", version: Ietf.DRAFT_22, alpn: ALPN.DRAFT_22 },
] as const;

for (const protocol of protocols) {
	test.each(["expires", "is evicted"] as const)(
		`${protocol.alpn}: a parked group open ends when its group %s`,
		async (mode) => {
			const clock = new Manual();
			const installed = clock.install();
			const pair = createMockTransportPair(protocol.alpn);
			const origin = new Origin();
			const broadcastRoute = origin.route(Path.from("parked"));
			const broadcast = broadcastRoute.broadcast;
			const budget = mode === "expires" ? 100 : 60_000;
			// No publisher limit, so the cache eviction rather than a stale verdict ends a long budget.
			// moq-transport carries no subscriber budget, so there the publisher's own limit expires it.
			const maxAge = protocol.kind === "ietf" && mode === "expires" ? Duration.millis(budget) : null;
			const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge }));
			const write = (key: bigint) => {
				const group = hooks.createEmpty(track, key);
				group.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.fromMillis(Number(key)) });
				group.finish();
			};

			write(0n);

			const parked = Promise.withResolvers<void>();
			const slot = Promise.withResolvers<void>();
			let writes = 0;
			let resets = 0;
			const late = new WritableStream<Uint8Array>({
				write: () => {
					writes++;
				},
				abort: () => {
					resets++;
				},
			});
			const opening = spyOn(pair.server, "createUnidirectionalStream").mockImplementationOnce(async () => {
				parked.resolve();
				await slot.promise;
				return late;
			});
			const tryOpen = Writer.tryOpen;
			let ended = false;
			const trying = spyOn(Writer, "tryOpen").mockImplementationOnce(async (...args) => {
				try {
					return await tryOpen(...args);
				} finally {
					ended = true;
				}
			});
			const client = await Stream.open(pair.client, { version: protocol.version });
			const server = await Stream.accept(pair.server, protocol.version);
			if (!server) throw new Error("missing subscribe stream");
			let running: Promise<void>;
			let close = () => {};
			if (protocol.kind === "lite") {
				const publisher = new LitePublisher(pair.server, protocol.version, randomHop(), origin.consume());
				close = () => publisher.close();
				running = publisher.runSubscribe(
					new LiteSubscribe({
						id: 0n,
						broadcast: Path.from("parked"),
						track: "video",
						priority: 0,
						// Lite-07 carries the budget on a live join reaching back to the oldest group, and
						// earlier lite one subscription-wide max age.
						...(protocol.version === Lite.DRAFT_07
							? { ranges: [{ start: { live: { latest: false, max: budget } } }] }
							: { maxDelay: budget }),
					}),
					server,
				);
			} else {
				const publisher = new IetfPublisher({
					quic: pair.server,
					session: new NativeSession(pair.server, protocol.version, true),
					publish: origin.consume(),
					requiresSolicitation: false,
				});
				running = publisher.runSubscribe(
					new IetfSubscribe({
						requestId: 0n,
						trackNamespace: Path.from("parked"),
						trackName: "video",
						subscriberPriority: 0,
					}),
					server,
				);
			}
			try {
				await parked.promise;
				expect(ended).toBe(false);
				write(1n);
				if (mode === "expires") {
					await clock.advance(Duration.millis(budget - 1));
					expect(ended).toBe(false);
					await clock.advance(Duration.millis(1));
				} else await clock.advance(Duration.millis(45_000));
				expect(ended).toBe(true);
				if (protocol.kind === "lite") {
					for (;;) {
						const response = await decodeSubscribeResponse(client.reader, protocol.version);
						const given = "drop" in response ? response.drop : "old" in response ? response.old : undefined;
						if (given?.start !== 0n) continue;
						// Lite-07 names an expiry under the reader's budget stale, and a group too far
						// behind dropped; earlier versions drop either.
						const stale = protocol.version === Lite.DRAFT_07 && mode === "expires";
						expect(Object.keys(response)).toEqual([stale ? "old" : "drop"]);
						break;
					}
				}
				// The transport cannot cancel createUnidirectionalStream. A late slot is kept for
				// the next open, never used to transmit the obsolete group's header or frames.
				slot.resolve();
				await clock.advance(Duration.ZERO);
				expect(writes).toBe(0);
				expect(resets).toBe(0);
			} finally {
				slot.resolve();
				close();
				client.close();
				broadcast.close();
				origin.close();
				await running;
				opening.mockRestore();
				trying.mockRestore();
				installed.close();
			}
		},
	);
}

for (const protocol of protocols) {
	test(`${protocol.alpn}: a blocked group write ends when eviction takes what it has yet to read`, async () => {
		const clock = new Manual();
		const installed = clock.install();
		const pair = createMockTransportPair(protocol.alpn);
		const origin = new Origin();
		const broadcastRoute = origin.route(Path.from("parked"));
		const broadcast = broadcastRoute.broadcast;
		// No publisher limit, so the eviction rather than a stale verdict gives the group up: lite-07
		// closes the stream of a group gone stale instead of resetting it.
		const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		const write = (key: bigint, frames: number) => {
			const group = hooks.createEmpty(track, key);
			for (let frame = 0; frame < frames; frame++) {
				group.writeFrame({
					payload: new Uint8Array([frame]),
					timestamp: Timestamp.fromMillis(Number(key)),
				});
			}
			group.finish();
		};

		// Two frames, so the second is still unread while the stream's first write waits on credit.
		write(0n, 2);

		const blocked = Promise.withResolvers<void>();
		const credit = Promise.withResolvers<void>();
		let writes = 0;
		let resets = 0;
		const stalled = new WritableStream<Uint8Array>({
			write: async () => {
				writes++;
				blocked.resolve();
				await credit.promise;
			},
			abort: () => {
				resets++;
			},
		});
		const opening = spyOn(pair.server, "createUnidirectionalStream").mockImplementationOnce(async () => stalled);
		const client = await Stream.open(pair.client, { version: protocol.version });
		const server = await Stream.accept(pair.server, protocol.version);
		if (!server) throw new Error("missing subscribe stream");
		// A budget past the eviction, so only the eviction can give the group up.
		const budget = 60_000;
		let running: Promise<void>;
		let close = () => {};
		if (protocol.kind === "lite") {
			const publisher = new LitePublisher(pair.server, protocol.version, randomHop(), origin.consume());
			close = () => publisher.close();
			running = publisher.runSubscribe(
				new LiteSubscribe({
					id: 0n,
					broadcast: Path.from("parked"),
					track: "video",
					priority: 0,
					maxDelay: budget,
				}),
				server,
			);
		} else {
			const publisher = new IetfPublisher({
				quic: pair.server,
				session: new NativeSession(pair.server, protocol.version, true),
				publish: origin.consume(),
				requiresSolicitation: false,
			});
			running = publisher.runSubscribe(
				new IetfSubscribe({
					requestId: 0n,
					trackNamespace: Path.from("parked"),
					trackName: "video",
					subscriberPriority: 0,
				}),
				server,
			);
		}
		try {
			await blocked.promise;
			write(1n, 1);
			await clock.advance(Duration.millis(45_000));
			// The write already handed to the stream finishes, and the stream is reset after it.
			credit.resolve();
			await clock.advance(Duration.ZERO);
			expect(writes).toBe(1);
			expect(resets).toBe(1);
		} finally {
			credit.resolve();
			close();
			client.close();
			broadcast.close();
			origin.close();
			await running;
			opening.mockRestore();
			installed.close();
		}
	});
}

test("forgetting a shadowed departure expires parked readers at the earlier successor deadline", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const budget = Duration.millis(1900);
	const pool = new cache.Pool({ expiry: Duration.secs(1) });
	const producer = new TrackProducer("test", { maxAge: budget });
	hooks.poolTrack(producer, pool);
	const subscriber = producer.subscribe(withMax({ delay: { max: budget } }));
	const write = (key: bigint) => {
		hooks.createGroup(producer, { payload: new Uint8Array([1]), timestamp: Timestamp.unscaled(key) }).finish();
	};
	try {
		write(162n);
		await clock.advance(Duration.millis(300));
		write(90n);
		await clock.advance(Duration.millis(200));
		write(18n);
		await clock.advance(Duration.millis(400));
		write(72n);

		// At 1.5 s only 90 has gone. Both 72 and a missing key above it expire at 2.2 s.
		await clock.advance(Duration.millis(600));
		pool.sweep();
		expect(hooks.cachedKeys(subscriber, 0n, 163n)).not.toContain(90n);
		const expired = new Set<bigint>();
		const waits = [72n, 73n].map((key) => {
			const stale = defined(hooks.staleAt(subscriber, key).stale);
			expect(stale.peek()).toBe(false);
			return stale.changed(() => expired.add(key));
		});
		try {
			// Losing 18 gives the shared wait a fresh verdict to reuse on the next sweep.
			await clock.advance(Duration.millis(100));
			pool.sweep();
			await clock.advance(Duration.millis(400));
			expect(expired.size).toBe(0);

			// At 2 s evicting 72 joins the gaps. Departure 18 displaces 90, exposing 162,
			// whose deadline (1.9 s) already passed.
			pool.sweep();
			await clock.advance(Duration.ZERO);
			expect(hooks.cachedKeys(subscriber, 0n, 163n)).toEqual([162n]);
			expect(expired).toEqual(new Set([72n, 73n]));
		} finally {
			for (const dispose of waits) dispose();
		}
	} finally {
		subscriber.close();
		producer.close();
		installed.close();
	}
});
