// Group IDs past 2^53 decode, survive a JS forwarding node, and encode again on every wire
// version that can carry them, as a third-party moq-transport publisher's or a fine timescale's start
// ticks may be. Their groups carry no frames: a frame's timestamp holds a scale-less key only
// through `Number.MAX_SAFE_INTEGER`, so JS refuses one past it.

import { expect, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { type Consumer as BroadcastConsumer, Producer as BroadcastProducer } from "./broadcast.ts";
import { accept, connect } from "./connection/index.ts";
import { defined } from "./defined.test-util.ts";
import * as Ietf from "./ietf/index.ts";
import { hooks } from "./internal.ts";
import * as Lite from "./lite/index.ts";
import { createMockTransportPair } from "./mock.ts";
import { Producer as OriginProducer } from "./origin.ts";
import * as Path from "./path.ts";
import { withMax } from "./subscription.test-util.ts";
import { wireOf } from "./wire.ts";

// The first group ID a `number` cannot hold, and the largest a QUIC varint carries.
const PAST_SAFE = 2n ** 53n + 1n;
const MAX_QUIC = 2n ** 62n - 1n;

const url = new URL("https://localhost:4443/test");

/** A negotiated wire: the protocol to offer, an explicit version list where no ALPN names one. */
interface Wire {
	name: string;
	protocol: string;
	versions?: string[];
}

const WIRES: Wire[] = [
	{ name: "lite-01", protocol: "", versions: ["moq-lite-01"] },
	{ name: "lite-02", protocol: "", versions: ["moq-lite-02"] },
	{ name: "lite-03", protocol: Lite.ALPN_03 },
	{ name: "lite-04", protocol: Lite.ALPN_04 },
	{ name: "lite-05", protocol: Lite.ALPN_05 },
	{ name: "lite-06", protocol: Lite.ALPN_06 },
	{ name: "lite-07", protocol: Lite.ALPN_07 },
	{ name: "ietf-18", protocol: Ietf.ALPN.DRAFT_18 },
	{ name: "ietf-20", protocol: Ietf.ALPN.DRAFT_20 },
	{ name: "ietf-22", protocol: Ietf.ALPN.DRAFT_22 },
];

/**
 * Copy `input`'s video track into a broadcast this node produced, keeping every group's
 * ID, as a relay does. A JS origin refuses to serve a broadcast a session delivered.
 */
async function forward(input: BroadcastConsumer): Promise<BroadcastProducer> {
	const subscription = input.track("video").subscribe(withMax({ delay: { max: null } }));
	const copy = new BroadcastProducer();
	const video = defined(copy.createTrack("video", await subscription.info()));
	void (async () => {
		for (let group = await subscription.recvGroup(); group; group = await subscription.recvGroup()) {
			const out = hooks.createEmpty(video, group.start);
			for (let frame = await group.readFrame(); frame; frame = await group.readFrame()) out.writeFrame(frame);
			out.finish();
		}
	})().catch((err: unknown) => hooks.abortTrack(video, err instanceof Error ? err : new Error(String(err))));
	return copy;
}

for (const wire of WIRES) {
	test(`${wire.name}: group IDs past 2^53 cross a JS relay hop`, async () => {
		onTestFinished(new Manual().install().close);
		const upstream = createMockTransportPair(wire.protocol);
		const downstream = createMockTransportPair(wire.protocol);
		const source = new OriginProducer();
		const relay = new OriginProducer();
		const [publisher, ingest, serve, viewer] = await Promise.all([
			connect({ url, transport: upstream.client, publish: source.consume() }),
			accept({ transport: upstream.server, url, versions: wire.versions }),
			accept({ transport: downstream.server, url, versions: wire.versions, publish: relay.consume() }),
			connect({ url, transport: downstream.client }),
		]);

		const path = Path.from("big");
		const publication = source.route(path);
		const track = defined(publication.broadcast.createTrack("video"));

		const dynamic = relay.claim(path);
		const inputs: BroadcastConsumer[] = [];
		const forwarding = (async () => {
			for await (const request of dynamic.requested()) {
				const input = wireOf(ingest).consume(request.path);
				inputs.push(input);
				request.serve(await forward(input));
			}
		})();

		const remote = wireOf(viewer).consume(path);
		const reader = remote.track("video").subscribe(withMax({ delay: { max: null } }));
		// Publish once the viewer's subscription reached the publisher through the relay, so
		// every group rides it live rather than racing it.
		const demand = track.demand();
		while (!demand.wanted.peek()) await demand.wanted.changed();

		for (const key of [PAST_SAFE, MAX_QUIC]) {
			hooks.createEmpty(track, key).finish();
			const received = await reader.recvGroup();
			expect(received?.start).toBe(key);
			expect(await received?.readFrame()).toBeUndefined();
			received?.close();
		}

		reader.close();
		remote.close();
		publication.broadcast.close();
		for (const input of inputs) input.close();
		dynamic.close();
		await forwarding;
		for (const session of [publisher, ingest, serve, viewer]) session.abort();
	});
}

test("a group sequence that is not a non-negative bigint is refused where a caller passes one", async () => {
	onTestFinished(new Manual().install().close);
	const track = defined(new BroadcastProducer().createTrack("video"));
	// A plain JS caller can still pass a number, which would otherwise mix with bigints later.
	expect(() => hooks.createEmpty(track, 1 as unknown as bigint)).toThrow(TypeError);
	expect(() => hooks.createEmpty(track, -1n)).toThrow(RangeError);
	expect(hooks.createEmpty(track, MAX_QUIC).start).toBe(MAX_QUIC);
	const consumer = new BroadcastProducer().consume().track("video");
	await expect(consumer.fetchGroup(1 as unknown as bigint)).rejects.toThrow(TypeError);
});
