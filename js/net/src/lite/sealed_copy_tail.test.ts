// A JS relay copy that a bounded lite-07 subscription ended never saw the track's tail, though the
// publisher declared its end: a viewer joining live starts at the track's final group, as on a relay
// holding nothing, not at the newest group the copy happens to hold. Mirrors
// rs/moq-net/tests/integration/sealed_copy_tail.rs.

import { expect, test } from "bun:test";
import { Duration, timeout } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import type { Consumer as BroadcastConsumer } from "../broadcast.ts";
import { useManualClock } from "../clock.test-util.ts";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { randomHop } from "../hop.ts";
import { hooks } from "../internal.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Stream, Writer } from "../stream.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timescale, Timestamp } from "../time.ts";
import type { Producer, Subscriber } from "../track.ts";
import { wireOf } from "../wire.ts";
import { StreamId } from "./stream.ts";
import {
	type Edge,
	encodeSubscribeResponse,
	Subscribe,
	SubscribeEnd,
	type SubscribeResponse,
	SubscribeSkip,
	SubscribeStart,
} from "./subscribe.ts";
import { Subscriber as LiteSubscriber } from "./subscriber.ts";
import { TrackInfo, Track as TrackMessage } from "./track.ts";
import { ALPN_07, Version } from "./version.ts";

const manual = useManualClock();

const version = Version.DRAFT_07;
const settle = async () => {
	for (let i = 0; i < 5; i++) await new Promise<void>((resolve) => setImmediate(resolve));
};

const url = new URL("https://localhost:4443/test");
const path = Path.from("room");
const enc = new TextEncoder();
const STALL = Duration.millis(10_000);
const SETTLE = Duration.millis(100);

/** The groups the relay's copy holds. */
const WARM = [0n, 1000n, 2000n];

/** A lite-07 session reading `path` from `origin`, with what it writes on each stream it opens. */
async function reading(origin: OriginProducer, latency = Duration.ZERO) {
	const pair = createMockTransportPair(ALPN_07, { latency });
	const [serve, read] = await Promise.all([
		accept({ transport: pair.server, url, publish: origin.consume() }),
		connect({ url, transport: pair.client }),
	]);
	const written = pair.client.recordBidiWrites();
	return {
		copy: wireOf(read).consume(path),
		/** How many SUBSCRIBE streams it opened. */
		subscribes: () => written.filter(({ first }) => first === StreamId.Subscribe).length,
		close() {
			read.abort();
			serve.abort();
		},
	};
}

/** An origin serving `copy` as a relay does. */
function relaying(copy: BroadcastConsumer) {
	const origin = new OriginProducer();
	const claim = origin.claim(path);
	void (async () => {
		for await (const request of claim.requested()) request.serve(copy.clone());
	})();
	return {
		origin,
		close() {
			claim.close();
			origin.close();
		},
	};
}

function append(track: Producer, key: bigint) {
	return track.appendGroup({ payload: enc.encode("x"), timestamp: Timestamp.fromMillis(Number(key)) });
}

/** A publisher holding `WARM`, and a relay whose only subscription is bounded below what comes next. */
async function sealed(clock: Manual, end: (track: Producer) => void) {
	const source = new OriginProducer();
	const broadcast = source.route(path).broadcast;
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	// The publisher lost the groups after 400. The copy records that drop, which keeps the session
	// serving it once its subscription ended.
	const requests = track.requests();
	requests.dropGroups(400n, 1000n);
	for (const key of WARM) {
		const group = hooks.createEmpty(track, key);
		group.writeFrame({ payload: enc.encode("x"), timestamp: Timestamp.fromMillis(Number(key)) });
		group.finishAt(key + (key === 0n ? 400n : 1000n));
	}
	end(track);
	track.finishAt({ group: 8001n, frame: 0 });
	const upstream = await reading(source);
	const bounded = upstream.copy.track("video").subscribe(
		withMax({
			delay: { max: null },
			order: "ascending",
			ranges: [
				{ start: 0n, end: 2500n },
				{ start: 9000n, end: 9500n },
			],
		}),
	);
	for (const key of WARM) {
		const group = defined(await clock.drive(timeout(STALL, bounded.recvGroup())));
		expect(group.start).toBe(key);
		group.close();
	}
	return {
		source,
		track,
		upstream,
		close() {
			bounded.close();
			requests.close();
			upstream.copy.close();
			upstream.close();
			broadcast.close();
			source.close();
		},
	};
}

/** Join `remote` live under `max`. */
function live(remote: BroadcastConsumer, max: Duration | null): Subscriber {
	return remote.track("video").subscribe({ ranges: [{ start: { live: { min: null, max } }, order: "ascending" }] });
}

/** The groups a viewer joining `remote` live under `max` reads to the end, with the largest it was told of. */
async function join(clock: Manual, remote: BroadcastConsumer, max: Duration | null) {
	const reader = live(remote, max);
	const got: bigint[] = [];
	try {
		for (;;) {
			const group = await clock.drive(timeout(STALL, reader.recvGroup()));
			// Which of two groups lands first is the transport's.
			if (!group)
				return { groups: got.sort((a, b) => Number(a - b)), largest: hooks.peekLargest(reader).largest?.group };
			while (await clock.drive(timeout(STALL, group.readFrame())));
			got.push(group.start);
			group.close();
		}
	} finally {
		reader.close();
	}
}

// The final group ends at 8001, whether it starts just below that or well before.
for (const last of [8000n, 7000n]) {
	for (const max of [Duration.ZERO, Duration.millis(1_000), Duration.millis(5_500), null]) {
		test(`sealed copy: a live join within ${max?.asMillis() ?? "any"} ms starts at the final group ${last}`, async () => {
			const clock = manual();
			const copy = await sealed(clock, (track) => append(track, last).finishAt(8001n));
			await clock.advance(SETTLE);
			// What a relay holding nothing answers.
			const cold = await reading(copy.source);
			const relay = relaying(copy.upstream.copy);
			const edge = await reading(relay.origin);
			try {
				const expected = await join(clock, cold.copy, max);
				expect(expected.groups.at(-1)).toBe(last);
				expect(expected.largest).toBe(last);
				// Through a second relay holding nothing, then beside the copy itself.
				expect(await join(clock, edge.copy, max)).toEqual(expected);
				expect(await join(clock, copy.upstream.copy, max)).toEqual(expected);
			} finally {
				for (const closing of [cold, edge, relay, copy]) closing.close();
			}
		});
	}
}

// The publisher skipped everything past the copy's newest group: that group is the final one.
test("sealed copy: a live join starts at the held group before a skipped tail", async () => {
	const clock = manual();
	const copy = await sealed(clock, (track) => hooks.skipTrackGroups(track, 3000n, 8001n));
	try {
		expect((await join(clock, copy.upstream.copy, Duration.ZERO)).groups).toEqual([2000n]);
	} finally {
		copy.close();
	}
});

// The final group ends short of the track's end, and upstream lost what follows it, so its answer names
// no group but reports the largest.
test("sealed copy: a live join reads a final group short of the end", async () => {
	const clock = manual();
	const copy = await sealed(clock, (track) => append(track, 7000n).finishAt(7500n));
	try {
		copy.track.close();
		expect(await join(clock, copy.upstream.copy, Duration.ZERO)).toEqual({ groups: [7000n], largest: 7000n });
	} finally {
		copy.close();
	}
});

// The relay's only subscription asked past the track's end, so its copy learned the end and the final
// group's key but holds no group. A viewer joining live still reads that group, or ends where the
// publisher skipped it, whenever it joins: before the answer, after it, and once the subscription is over.
for (const skipped of [false, true]) {
	for (const max of [Duration.ZERO, null]) {
		test(`empty copy: a live join within ${max?.asMillis() ?? "any"} ms ${skipped ? "ends at a skipped tail" : "reads the final group"}`, async () => {
			const clock = manual();
			for (const delay of [0, 15, 21, 25, 35, 45, 200]) {
				const source = new OriginProducer();
				const broadcast = source.route(path).broadcast;
				const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
				if (skipped) hooks.skipTrackGroups(track, 0n, 8001n);
				else append(track, 0n).finishAt(8001n);
				if (skipped) track.finishAt({ group: 8001n, frame: 0 });
				else track.finish();
				const relay = await clock.drive(reading(source, Duration.millis(10)));
				const past = relay.copy.track("video").subscribe({ ranges: [{ start: 9000n, end: 9500n }] });
				try {
					const ended = past.recvGroup();
					await clock.advance(Duration.millis(delay));
					const { groups } = await join(clock, relay.copy, max);
					expect([delay, groups]).toEqual([delay, skipped ? [] : [0n]]);
					expect(await clock.drive(timeout(STALL, ended))).toBeUndefined();
				} finally {
					past.close();
					relay.close();
					broadcast.close();
					source.close();
				}
			}
		});
	}
}

// Once the copy holds the final group, later joins are placed without asking upstream.
test("sealed copy: a recovered tail places later joins", async () => {
	const clock = manual();
	const copy = await sealed(clock, (track) => append(track, 7000n).finishAt(8001n));
	try {
		const before = copy.upstream.subscribes();
		for (let i = 0; i < 4; i++) {
			expect((await join(clock, copy.upstream.copy, Duration.ZERO)).groups).toEqual([7000n]);
			expect(copy.upstream.subscribes()).toBe(before + 1);
		}
	} finally {
		copy.close();
	}
});

// Upstream going away while the copy asks it for the tail ends the join rather than leaving it waiting.
test("sealed copy: a live join ends with its unreachable upstream", async () => {
	const clock = manual();
	const copy = await sealed(clock, (track) => append(track, 8000n).finishAt(8001n));
	try {
		const reader = live(copy.upstream.copy, Duration.ZERO);
		const next = reader.recvGroup();
		copy.upstream.close();
		expect(await clock.drive(timeout(STALL, next))).toBeUndefined();
		reader.close();
	} finally {
		copy.close();
	}
});

// The upstream knew no edge as it answered the bounded subscription: the copy learns the largest from
// its answer about the tail, though that names no group.
test("sealed copy: the upstream's answer about the tail reports the largest", async () => {
	const pair = createMockTransportPair(ALPN_07);
	const subscriber = new LiteSubscriber(pair.client, version, randomHop());
	const copy = subscriber.consume(path);
	const asked: { ranges: Subscribe["ranges"]; respond: (...responses: SubscribeResponse[]) => Promise<void> }[] = [];
	const accept = async (stream: Stream) => {
		if ((await stream.reader.u53()) === StreamId.Track) {
			await TrackMessage.decode(stream.reader, version);
			await new TrackInfo({ maxAge: 60_000, timescale: Timescale.MILLI }).encode(stream.writer, version);
			stream.close();
			return;
		}
		const { ranges } = await Subscribe.decode(stream.reader, version);
		const respond = async (...responses: SubscribeResponse[]) =>
			stream.writer.write(
				await Writer.collect(version, async (w) => {
					for (const response of responses) await encodeSubscribeResponse(w, response, version);
				}),
			);
		asked.push({ ranges, respond });
	};
	void (async () => {
		for (
			let stream = await Stream.accept(pair.server, version);
			stream;
			stream = await Stream.accept(pair.server, version)
		)
			void accept(stream).catch(() => {});
	})().catch(() => {});
	const start = (id: bigint, start: bigint | undefined, largest: Edge) => ({
		start: new SubscribeStart({ id, start, largest }),
	});

	const bounded = copy.track("video").subscribe(
		withMax({
			delay: { max: null },
			ranges: [
				{ start: 0n, end: 2n },
				{ start: 9n, end: 9n },
			],
		}),
	);
	try {
		await settle();
		await asked[0].respond(start(0n, 0n, "unknown"), start(1n, undefined, "unknown"));
		await asked[0].respond({ skip: new SubscribeSkip({ start: 0n, end: 3n }) }, { end: new SubscribeEnd(8n) });
		await settle();
		const reader = live(copy, Duration.ZERO);
		void reader.recvGroup().catch(() => {});
		await settle();
		expect(asked).toHaveLength(2);
		await asked[1].respond(start(0n, undefined, { position: { group: 5n, frame: 0 }, ended: true }));
		await settle();
		expect(hooks.peekLargest(reader).largest?.group).toBe(5n);
		reader.close();
	} finally {
		bounded.close();
		copy.close();
		subscriber.close();
	}
});
