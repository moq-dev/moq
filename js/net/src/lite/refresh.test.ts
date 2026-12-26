import { expect, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { accept } from "../connection/accept.ts";
import { connect } from "../connection/connect.ts";
import { defined } from "../defined.test-util.ts";
import { hooks } from "../internal.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer } from "../origin.ts";
import * as Path from "../path.ts";
import { everyRange } from "../subscription.test-util.ts";
import { Timestamp } from "../time.ts";
import { SubscribeStart, SubscribeUpdate } from "./subscribe.ts";
import { ALPN_06, ALPN_07 } from "./version.ts";

test.each([ALPN_06, ALPN_07])("refresh joins reach a browser publisher on %s", async (alpn) => {
	const clock = new Manual();
	const installed = clock.install();
	const source = new Producer();
	const b = new Producer();
	const broadcastRoute = source.route(Path.from("room"));
	const broadcast = broadcastRoute.broadcast;
	const producer = defined(broadcast.createTrack("data", { refresh: { ratio: 1 } }));
	const asked = hooks.demandAsked(producer.demand());
	const pair = createMockTransportPair(alpn);
	const url = new URL("https://localhost/refresh");
	const updates: bigint[] = [];
	const encode = SubscribeUpdate.prototype.encode;
	const spy = spyOn(SubscribeUpdate.prototype, "encode").mockImplementation(function (
		this: SubscribeUpdate,
		writer,
		version,
	) {
		if (this.wantedGroup !== undefined) updates.push(this.wantedGroup);
		return encode.call(this, writer, version);
	});
	const peers: { abort(): void }[] = [];
	try {
		peers.push(
			...(await Promise.all([
				connect({ url, transport: pair.client, consume: b }),
				accept({ url, transport: pair.server, publish: source.consume() }),
			])),
		);
		const announcements = b.wireRoutes();
		while ((await announcements.next())?.kind !== "start") {}
		const request = b.request(Path.from("room"));
		const remote = (await request.broadcast()).track("data");
		expect((await remote.info()).refresh).toEqual({ ratio: alpn === ALPN_07 ? 1 : null, interval: null });
		const baseline = remote.subscribe();
		const group = hooks.appendNext(producer);
		group.writeFrame({ payload: new Uint8Array(3), timestamp: Timestamp.unscaled(group.start) });
		group.writeFrame({ payload: new Uint8Array(3), timestamp: Timestamp.unscaled(group.start) });
		const received = await baseline.recvGroup();
		if (!received) throw new Error("group missing");
		expect((await received.readFrame())?.payload.length).toBe(3);
		expect((await received.readFrame())?.payload.length).toBe(3);
		const joins = [remote.subscribe()];
		await clock.advance(Duration.nanos(0));
		expect(asked.peek()).toBeUndefined();
		updates.length = 0;
		group.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.unscaled(group.start) });
		expect((await received.readFrame())?.payload.length).toBe(1);
		for (let i = 0; i < 8; i++) joins.push(remote.subscribe());
		await clock.advance(Duration.nanos(0));
		if (alpn === ALPN_07) {
			while (asked.peek() !== 1n) await asked.changed();
		}
		expect(asked.peek()).toBe(alpn === ALPN_07 ? 1n : undefined);
		// Concurrent local joins coalesce into one upstream update.
		expect(updates).toEqual(alpn === ALPN_07 ? [1n] : []);
		// A parameter change restates the wanted group rather than clearing it.
		joins.push(remote.subscribe(everyRange({}, { priority: 9 })));
		await clock.advance(Duration.nanos(0));
		expect(updates).toEqual(alpn === ALPN_07 ? [1n, 1n] : []);
		for (const join of joins) join.close();
		received.close();
		baseline.close();
		group.finish();
	} finally {
		spy.mockRestore();
		for (const origin of [b, source]) origin.close();
		for (const peer of peers) peer.abort();
		await clock.advance(Duration.nanos(0));
		installed.close();
	}
});

// A joiner's refresh goes upstream only once its live join is answered, so the fresh group can't
// overtake that answer and supersede the cached group the joiner reads first.
test("a joiner's refresh waits for its join's SUBSCRIBE_START", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const source = new Producer();
	const b = new Producer();
	const producer = defined(source.route(Path.from("room")).broadcast.createTrack("data", { refresh: { ratio: 1 } }));
	const asked = hooks.demandAsked(producer.demand());
	const pair = createMockTransportPair(ALPN_07);
	const url = new URL("https://localhost/refresh");
	const events: ("join" | "start" | "refresh" | "join+refresh")[] = [];
	const encode = SubscribeUpdate.prototype.encode;
	const updates = spyOn(SubscribeUpdate.prototype, "encode").mockImplementation(function (
		this: SubscribeUpdate,
		writer,
		version,
	) {
		const join = (this.ranges ?? []).some((range) => range.start?.live !== undefined);
		const refresh = this.wantedGroup !== undefined && !events.some((event) => event.endsWith("refresh"));
		if (join || refresh) events.push(join && refresh ? "join+refresh" : join ? "join" : "refresh");
		return encode.call(this, writer, version);
	});
	const decode = SubscribeStart.decode;
	const starts = spyOn(SubscribeStart, "decode").mockImplementation(async (reader, version) => {
		const start = await decode.call(SubscribeStart, reader, version);
		events.push("start");
		return start;
	});
	const peers: { abort(): void }[] = [];
	try {
		peers.push(
			...(await Promise.all([
				connect({ url, transport: pair.client, consume: b }),
				accept({ url, transport: pair.server, publish: source.consume() }),
			])),
		);
		const announcements = b.routes();
		while ((await announcements.next())?.kind !== "start") {}
		const remote = (await b.request(Path.from("room")).broadcast()).track("data");
		const baseline = remote.subscribe();
		const group = hooks.appendNext(producer);
		group.writeFrame({ payload: new Uint8Array(3), timestamp: Timestamp.unscaled(group.start) });
		group.writeFrame({ payload: new Uint8Array(3), timestamp: Timestamp.unscaled(group.start) });
		const received = defined(await baseline.recvGroup());
		await received.readFrame();
		await received.readFrame();
		group.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.unscaled(group.start) });
		await received.readFrame();
		await clock.advance(Duration.nanos(0));
		events.length = 0;

		// The deltas outweigh the snapshot, so the joiner asks for a fresh group. Its max age reaches
		// further back than what the copy asked for, so its join is asked upstream too.
		const join = remote.subscribe({ ranges: [{ start: { live: { min: null, max: Duration.secs(1) } } }] });
		while (asked.peek() !== 1n) await asked.changed();
		const refresh = events.indexOf("refresh");
		expect(events).not.toContain("join+refresh");
		expect(refresh).toBeGreaterThan(events.lastIndexOf("start", refresh));
		expect(events.lastIndexOf("start", refresh)).toBeGreaterThan(events.indexOf("join"));
		join.close();
		received.close();
		baseline.close();
		group.finish();
	} finally {
		updates.mockRestore();
		starts.mockRestore();
		for (const origin of [b, source]) origin.close();
		for (const peer of peers) peer.abort();
		await clock.advance(Duration.nanos(0));
		installed.close();
	}
});

// A reader behind a lite hop: its refresh waits out the interval at its own copy, resolves once the
// session sends the request, and the publisher hears it.
test("a refresh resolves once the session sends it upstream", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const source = new Producer();
	const b = new Producer();
	const producer = defined(
		source.route(Path.from("room")).broadcast.createTrack("data", {
			refresh: { interval: Duration.secs(5) },
		}),
	);
	const asked = hooks.demandAsked(producer.demand());
	const pair = createMockTransportPair(ALPN_07);
	const url = new URL("https://localhost/refresh");
	const peers: { abort(): void }[] = [];
	try {
		peers.push(
			...(await Promise.all([
				connect({ url, transport: pair.client, consume: b }),
				accept({ url, transport: pair.server, publish: source.consume() }),
			])),
		);
		const announcements = b.wireRoutes();
		while ((await announcements.next())?.kind !== "start") {}
		const remote = (await b.request(Path.from("room")).broadcast()).track("data");
		const reader = remote.subscribe();
		const group = hooks.appendNext(producer);
		group.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.unscaled(group.start) });
		group.finish();
		const received = await reader.recvGroup();
		if (!received) throw new Error("group missing");

		let sent = false;
		const refresh = reader.refresh().then(() => {
			sent = true;
		});
		await clock.advance(Duration.secs(4));
		expect(sent).toBe(false);
		expect(asked.peek()).toBeUndefined();
		await clock.advance(Duration.secs(1));
		await refresh;
		while (asked.peek() !== 1n) await asked.changed();

		received.close();
		reader.close();
	} finally {
		for (const origin of [b, source]) origin.close();
		for (const peer of peers) peer.abort();
		await clock.advance(Duration.nanos(0));
		installed.close();
	}
});
