// A track keeps its timedness end to end: no receive path fills in arrival time, a wire that
// can't declare a timeline, or drops its timestamps like lite-05/06, delivers frames scale-less,
// stamped with their group's key.
// Mirrors rs/moq-net/tests/integration/untimed.rs.

import { afterEach, beforeEach, expect, test } from "bun:test";
import type { Installed } from "@moq/clock";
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
import { Timescale, Timestamp } from "./time.ts";
import { wireOf } from "./wire.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

const url = new URL("https://localhost:4443/test");

/** A negotiated wire: the protocol to offer, and an explicit version list where no ALPN names one. */
interface Wire {
	name: string;
	protocol: string;
	versions?: string[];
	/** Whether a timed track arrives timed, with per-frame timestamps. */
	declares: boolean;
}

const WIRES: Wire[] = [
	{ name: "lite-01", protocol: "", versions: ["moq-lite-01"], declares: false },
	{ name: "lite-03", protocol: Lite.ALPN_03, declares: false },
	{ name: "lite-04", protocol: Lite.ALPN_04, declares: false },
	{ name: "lite-05", protocol: Lite.ALPN_05, declares: false },
	{ name: "lite-06", protocol: Lite.ALPN_06, declares: false },
	{ name: "lite-07", protocol: Lite.ALPN_07, declares: true },
	{ name: "ietf-18", protocol: Ietf.ALPN.DRAFT_18, declares: true },
	{ name: "ietf-20", protocol: Ietf.ALPN.DRAFT_20, declares: true },
	{ name: "ietf-22", protocol: Ietf.ALPN.DRAFT_22, declares: true },
	{ name: "ietf-23", protocol: Ietf.ALPN.DRAFT_23, declares: true },
];

/**
 * Serve one group of `timestamps` on a track with `timescale`, appended or, with `key`, created
 * there, and read it back over `wire`. The group starts at its first frame.
 */
async function roundTrip(wire: Wire, timescale: Timescale | undefined, timestamps: Timestamp[], key?: bigint) {
	const pair = createMockTransportPair(wire.protocol);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ transport: pair.server, url, versions: wire.versions, publish: origin.consume() }),
	]);

	const broadcastRoute = origin.route(Path.from("test"));
	const broadcast = broadcastRoute.broadcast;
	// Every request is answered, including the TRACK lookup lite-05+ makes before subscribing.
	const serving = (async () => {
		for (;;) {
			const request = await wireOf(broadcast).requested();
			if (!request) break;
			const track = request.accept({ timescale });
			const [first, ...rest] = timestamps.map((timestamp, i) => ({ payload: new Uint8Array([i]), timestamp }));
			const writer = key === undefined ? undefined : track.requests();
			const group = writer ? writer.createGroup(first) : track.appendGroup(first);
			writer?.close();
			for (const frame of rest) group.writeFrame(frame);
			group.finish();
		}
	})();

	const remote = wireOf(client).consume(Path.from("test"));
	const subscriber = remote.track("video").subscribe();
	const info = await subscriber.info();
	const group = await subscriber.ordered().nextGroup();
	const frames = [];
	for (let frame = await group?.readFrame(); frame; frame = await group?.readFrame()) frames.push(frame);

	broadcast.close();
	await serving;
	remote.close();
	client.abort();
	server.abort();
	return { info, frames };
}

/** Copy `input`'s video track into a broadcast this node produced, until `input` closes. */
async function republish(input: BroadcastConsumer): Promise<BroadcastProducer> {
	const subscription = input.track("video").subscribe();
	const copy = new BroadcastProducer();
	const video = defined(copy.createTrack("video", await subscription.info()));
	void (async () => {
		try {
			const groups = subscription.ordered();
			for (let group = await groups.nextGroup(); group; group = await groups.nextGroup()) {
				// The same group, so a scale-less frame's key still names it.
				const first = await group.readFrame();
				if (!first) continue;
				const out = video.appendGroup(first);
				for (let frame = await group.readFrame(); frame; frame = await group.readFrame()) out.writeFrame(frame);
				out.finish();
			}
			// Closing the broadcast does not end a track inserted into it.
			video.finish();
			video.close();
		} catch (err) {
			// An upstream abort goes downstream as an abort, never as a clean end.
			hooks.abortTrack(video, err instanceof Error ? err : new Error(String(err)));
		} finally {
			copy.close();
		}
	})();
	return copy;
}

test("a forwarded untimed track stays untimed", async () => {
	// The publisher's hop (lite-04) can't declare a timeline, and the forwarding node must
	// not claim one on its moq-transport hop either.
	const upstream = createMockTransportPair(Lite.ALPN_04);
	const downstream = createMockTransportPair(Ietf.ALPN.DRAFT_22);
	const source = new OriginProducer();
	const relay = new OriginProducer();
	const [publisher, ingest, serve, subscriber] = await Promise.all([
		connect({ url, transport: upstream.client, publish: source.consume() }),
		accept({ transport: upstream.server, url }),
		accept({ transport: downstream.server, url, publish: relay.consume() }),
		connect({ url, transport: downstream.client }),
	]);

	const broadcastRoute = source.route(Path.from("test"));
	const broadcast = broadcastRoute.broadcast;
	const serving = (async () => {
		for (;;) {
			const request = await wireOf(broadcast).requested();
			if (!request) break;
			const group = hooks.appendNext(request.accept({ timescale: Timescale.MICRO }));
			group.writeFrame({ payload: new Uint8Array([7]), timestamp: Timestamp.fromMicros(1_234) });
			group.finish();
		}
	})();

	// Serve the downstream session from the upstream one through a copy the forwarding
	// node produces.
	const dynamic = relay.claim(Path.from("test"));
	const inputs: BroadcastConsumer[] = [];
	const forwarding = (async () => {
		for await (const request of dynamic.requested()) {
			const input = wireOf(ingest).consume(request.path);
			inputs.push(input);
			request.serve(await republish(input));
		}
	})();

	const remote = wireOf(subscriber).consume(Path.from("test"));
	const track = remote.track("video").subscribe();
	expect((await track.info()).timescale).toBeNull();
	const frame = await (await track.ordered().nextGroup())?.readFrame();
	expect(frame?.payload).toEqual(new Uint8Array([7]));
	expect(frame?.timestamp).toEqual(Timestamp.unscaled(0n));

	broadcast.close();
	await serving;
	remote.close();
	for (const input of inputs) input.close();
	dynamic.close();
	await forwarding;
	for (const session of [publisher, ingest, serve, subscriber]) session.abort();
});

for (const wire of WIRES) {
	test(`${wire.name}: an untimed track arrives untimed`, async () => {
		// The track's first group is 0, which each scale-less frame's key names.
		const key = Timestamp.unscaled(0n);
		const { info, frames } = await roundTrip(wire, undefined, [key, key]);
		expect(frames.map((frame) => frame.payload[0])).toEqual([0, 1]);
		expect(info.timescale).toBeNull();
		for (const frame of frames) expect(frame.timestamp.scale).toBeUndefined();
	});

	// Lite-07 stamps each scale-less frame with its group's start as a bare number, which the
	// subscriber checks against the GROUP, so a start past 0 tells it apart from no stamp, or a
	// clock, at all. Lite-05/06 drop the stamp, and the receiver supplies the same key.
	if (wire.name === "lite-07" || wire.name === "lite-05" || wire.name === "lite-06") {
		test(`${wire.name}: an untimed group past 0 arrives stamped with its start`, async () => {
			const key = Timestamp.unscaled(9n);
			const { frames } = await roundTrip(wire, undefined, [key, key], 9n);
			expect(frames.map((frame) => frame.payload[0])).toEqual([0, 1]);
			for (const frame of frames) expect(frame.timestamp).toEqual(key);
		});
	}

	test(`${wire.name}: a timed track keeps its timestamps only where the wire delivers them`, async () => {
		const { info, frames } = await roundTrip(wire, Timescale.MICRO, [
			Timestamp.fromMicros(1_000),
			Timestamp.fromMicros(1_234),
		]);
		expect(frames.map((frame) => frame.payload[0])).toEqual([0, 1]);

		if (wire.declares) {
			expect(info.timescale).toBe(Timescale.MICRO);
			expect(frames.map((frame) => frame.timestamp?.asMicros())).toEqual([1_000, 1_234]);
		} else {
			// No trusted units on the wire, and no arrival time made up in their place: each frame
			// carries only its group's key.
			expect(info.timescale).toBeNull();
			for (const frame of frames) expect(frame.timestamp).toEqual(Timestamp.unscaled(1_000n));
		}
	});
}
