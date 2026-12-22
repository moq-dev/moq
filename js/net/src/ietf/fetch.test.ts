import { expect, spyOn, test } from "bun:test";
import { useManualClock } from "../clock.test-util.ts";
import { defined } from "../defined.test-util.ts";
import { hooks } from "../internal.ts";
import { createMockTransportPair, settlesWithin } from "../mock.ts";
import { Producer as Origin } from "../origin.ts";
import * as Path from "../path.ts";
import { Reader, Stream, Writer } from "../stream.ts";
import { Timescale, Timestamp } from "../time.ts";
import { Connection } from "./connection.ts";
import { Fetch, FetchHeader, FetchOk, type FetchType, type Location } from "./fetch.ts";
import type * as Filter from "./filter.ts";
import { decodeFetchObject } from "./object.ts";
import { Parameters } from "./parameters.ts";
import { PublishDone, PublishDoneStatus } from "./publish.ts";
import { RequestError } from "./request.ts";
import { Subscribe, SubscribeOk, SubscribeUpdate } from "./subscribe.ts";
import { ALPN, type IetfVersion, Version } from "./version.ts";

const manual = useManualClock();

const D18 = Version.DRAFT_18;
const D22 = Version.DRAFT_22;

const FETCH_ID = 9n;

/**
 * The range `[start, end)` as each draft spells it: a standalone FETCH through draft-18, End
 * Object 0 for the whole End Group, and an inclusive LOCATION_FILTER from draft-20.
 */
function range(version: IetfVersion, start: Location, end: Location, trackName = "video"): FetchType {
	if (version === D18) return { kind: "standalone", trackNamespace: Path.from("room"), trackName, start, end };
	const endObject = end.object === 0n ? undefined : end.object - 1n;
	const filter: Filter.Filter = {
		kind: "absolute",
		startGroup: start.group,
		startObject: start.object,
		endGroup: end.group,
		endObject,
	};
	return filtered(filter, trackName);
}

function filtered(filter: Filter.Filter, trackName = "video"): FetchType {
	return { kind: "filtered", trackNamespace: Path.from("room"), trackName, filter };
}

function at(group: number, object: number): Location {
	return { group: BigInt(group), object: BigInt(object) };
}

test("FETCH and FETCH_OK round trip on every draft", async () => {
	const encode = async (msg: Fetch | FetchOk, version: IetfVersion) => {
		const chunks: Uint8Array[] = [];
		const writer = new Writer(
			new WritableStream({ write: (chunk) => void chunks.push(new Uint8Array(chunk)) }),
			version,
		);
		await msg.encode(writer, version);
		writer.close();
		await writer.closed;
		return new Reader(undefined, Uint8Array.from(chunks.flatMap((chunk) => [...chunk])), version);
	};
	const types: [IetfVersion, FetchType][] = [
		[D18, range(D18, at(1, 2), at(3, 0))],
		[D18, { kind: "relativeJoining", subscription: 4n, offset: 1n }],
		[D18, { kind: "absoluteJoining", subscription: 4n, group: 300n }],
		[D22, filtered({ kind: "nextObject" })],
		[D22, range(D22, at(1, 2), at(3, 5))],
	];
	for (const [version, type] of types) {
		const msg = new Fetch({
			requestId: FETCH_ID,
			type,
			subscriberPriority: 3,
			groupOrder: "descending",
		});
		const decoded = await Fetch.decode(await encode(msg, version), version);
		expect(decoded).toEqual(msg);

		const ok = new FetchOk({ endOfTrack: true, endLocation: at(5, 2), properties: { timescale: Timescale.MILLI } });
		expect(await FetchOk.decode(await encode(ok, version), version)).toEqual(ok);
	}
	// Draft-22 has no Fetch Type tag, so the tagged forms cannot be written there, nor the
	// filtered one before it.
	await expect(encode(new Fetch({ requestId: 1n, type: range(D18, at(0, 0), at(0, 0)) }), D22)).rejects.toThrow();
	await expect(encode(new Fetch({ requestId: 1n, type: filtered({ kind: "unfiltered" }) }), D18)).rejects.toThrow();
});

const drafts = [
	[D18, ALPN.DRAFT_18],
	[Version.DRAFT_20, ALPN.DRAFT_20],
	[D22, ALPN.DRAFT_22],
	[Version.DRAFT_23, ALPN.DRAFT_23],
] as const;
const relative = { kind: "relative", groups: 1n } as const;
const implicit = [relative, { kind: "absolute", startGroup: 0n, startObject: 0n }, { kind: "unfiltered" }] as const;

function frame(value: number, time = value) {
	return { payload: Uint8Array.of(value), timestamp: Timestamp.fromMillis(time) };
}

// Raw peer, so a joining FETCH can cross its subscription or follow PUBLISH_DONE.
async function serve(version: IetfVersion, alpn: string, trackName = "video") {
	const pair = createMockTransportPair(alpn);
	const origin = new Origin();
	const control = await Stream.open(pair.server, { version });
	const connection = new Connection({
		url: new URL("https://example.com"),
		quic: pair.server,
		control,
		version,
		client: false,
		publish: origin.consume(),
		solicit: true,
	});
	const track = defined(
		origin.route(Path.from("room")).broadcast.createTrack(trackName, { timescale: Timescale.MILLI, maxAge: null }),
	);
	const uni = pair.client.incomingUnidirectionalStreams.getReader();
	let id = 2n;
	async function request(type: FetchType, propertiesWanted = true) {
		const requestId = id;
		id += 2n;
		const stream = await Stream.open(pair.client, { version });
		await stream.writer.u53(Fetch.id);
		await new Fetch({ requestId, type, propertiesWanted }).encode(stream.writer, version);
		stream.writer.close(); // A relay can FIN immediately after forwarding the request.
		return { requestId, reader: stream.reader };
	}
	return {
		track,
		uni,
		async fetch(type: FetchType, propertiesWanted = true) {
			const { requestId, reader } = await request(type, propertiesWanted);
			expect(await reader.u53()).toBe(FetchOk.idFor(version));
			const ok = await FetchOk.decode(reader, version);
			const data = new Reader(defined((await uni.read()).value), undefined, version);
			expect(await data.u53()).toBe(FetchHeader.type);
			expect((await FetchHeader.decode(data, version)).requestId).toBe(requestId);
			const objects = [];
			while (!(await data.done())) objects.push(await data.decode(decodeFetchObject));
			expect(await reader.done()).toBe(true);
			return { ok, objects };
		},
		async refused(type: FetchType) {
			const { reader } = await request(type);
			expect(await reader.u53()).toBe(RequestError.id);
			return (await RequestError.decode(reader, version)).errorCode;
		},
		async subscribe(forward = true) {
			const stream = await Stream.open(pair.client, { version });
			await stream.writer.u53(Subscribe.id);
			await new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("room"),
				trackName,
				subscriberPriority: 0,
				filter: { kind: "nextObject" },
				forward,
			}).encode(stream.writer, version);
			expect(await stream.reader.u53()).toBe(SubscribeOk.id);
			const ok = await SubscribeOk.decode(stream.reader, version);
			return { stream, ok };
		},
		[Symbol.dispose]() {
			uni.releaseLock();
			connection.abort();
			origin.close();
		},
	};
}

for (const [version, alpn] of drafts) {
	const draft23 = version === Version.DRAFT_23;
	test(`${alpn}: pass-through FETCH replays the finished latest catalog snapshot`, async () => {
		using fx = await serve(version, alpn, "catalog.json");
		fx.track.appendGroup(frame(42, 0)).finish();
		const forms = [
			range(version, at(0, 0), at(0, 0), "catalog.json"),
			range(version, at(0, 0), at(0, 1), "catalog.json"),
		];
		if (version !== D18) forms.push(...implicit.map((filter) => filtered(filter, "catalog.json")));
		for (const type of forms) {
			const { ok, objects } = await fx.fetch(type);
			expect(ok.endOfTrack).toBeFalse();
			expect(ok.properties.timescale).toBe(Timescale.MILLI);
			expect(objects).toHaveLength(draft23 ? 2 : 1);
			expect(objects[0]).toMatchObject({ kind: "object", group: 0n, object: 0, payload: Uint8Array.of(42) });
			if (draft23) {
				expect(ok.largest).toEqual(at(0, 0));
				expect(objects[1]).toEqual({ kind: "endOfGroup", track: false });
			}
		}
		fx.track.finish();
		const { ok, objects } = await fx.fetch(forms[0]);
		if (draft23) expect(objects[1]).toEqual({ kind: "endOfGroup", track: true });
		else expect(ok.endOfTrack).toBeTrue();
	});

	test(`${alpn}: only implicit Largest caps live FETCH, explicit bounds never widen`, async () => {
		using fx = await serve(version, alpn);
		const live = fx.track.appendGroup(frame(0));
		for (const i of [1, 2, 3]) live.writeFrame(frame(i));
		const absolute = (start: number, end: number) => range(version, at(0, start), at(0, end));
		for (const end of [0, 5]) expect(await fx.refused(absolute(0, end))).toBe(0x3);
		expect(await fx.refused(absolute(4, 5))).toBe(0x11);
		expect(await fx.refused(range(version, at(1, 0), at(1, 0)))).toBe(0x10);
		expect(await fx.refused(range(version, at(0, 0), at(1, 0)))).toBe(0x3);
		const bounded = await fx.fetch(absolute(0, 3), false);
		expect(bounded.objects).toHaveLength(3);
		expect(bounded.ok.largest).toBeUndefined();
		if (!draft23) expect(bounded.ok.endLocation).toEqual(at(0, version === D18 ? 3 : 2));
		if (version !== D18) {
			expect(bounded.ok.properties.timescale).toBeUndefined();
			for (const filter of implicit) {
				const { ok, objects } = await fx.fetch(filtered(filter));
				expect(ok.endOfTrack).toBeFalse();
				expect(draft23 ? ok.largest : ok.endLocation).toEqual(at(0, 3));
				expect(objects).toHaveLength(4);
				expect(objects[3]).toMatchObject({ kind: "object", payload: Uint8Array.of(3) });
			}
		}
		live.finish();
		fx.track.finish();
		const part = await fx.fetch(absolute(1, 3));
		expect(part.objects).toHaveLength(2);
		expect(part.objects[0]).toMatchObject({ kind: "object", object: 1, payload: Uint8Array.of(1) });
		expect(part.ok.endOfTrack).toBeFalse();
	});

	test(`${alpn}: whole history waits for an older group and serves on-demand misses`, async () => {
		using clock = manual();
		using fx = await serve(version, alpn);
		const older = fx.track.appendGroup(frame(0));
		hooks.createEmpty(fx.track, 3n).writeFrame(frame(3));
		const response = fx.fetch(range(version, at(0, 0), at(0, 0)));
		expect(await settlesWithin(response, clock)).toBeFalse();
		older.writeFrame(frame(1));
		older.finish();
		expect((await response).objects[1]).toMatchObject({ payload: Uint8Array.of(1) });
		using requests = fx.track.requests();
		const pending = fx.fetch(range(version, at(2, 0), at(2, 0)));
		const fill = defined(await requests.requestedFill());
		expect([fill.start, fill.end]).toEqual([2n, 3n]);
		const group = defined(fill.accept(2n));
		group.writeFrame(frame(2));
		group.finish();
		fill.close();
		expect((await pending).objects[0]).toMatchObject({ group: 2n, payload: Uint8Array.of(2) });
	});
}

const joining: FetchType = { kind: "relativeJoining", subscription: 0n, offset: 0n };
test.each(["fetch", "close"] as const)("draft-18: retain a head past PUBLISH_DONE until %s", async (action) => {
	using clock = manual();
	using fx = await serve(D18, ALPN.DRAFT_18, "catalog.json");
	fx.track.appendGroup(frame(42, 0)).finish();
	// Finished groups have no producer demand. Observe the lifetime of their detached readers.
	const released: Promise<void>[] = [];
	const cached = hooks.cachedGroup;
	const readers = spyOn(hooks, "cachedGroup").mockImplementation((...args) => {
		const group = cached(...args);
		if (group) released.push(hooks.groupReleased(group));
		return group;
	});
	try {
		const { stream, ok } = await fx.subscribe();
		expect(ok.largest).toEqual({ groupId: 0n, objectId: 0n });
		fx.track.finish();
		expect(await stream.reader.u53()).toBe(PublishDone.id);
		const done = await PublishDone.decode(stream.reader, D18);
		expect(done.statusCode).toBe(PublishDoneStatus.TRACK_ENDED);
		for (let i = 0n; i < done.streamCount; i++)
			await new Response(defined((await fx.uni.read()).value)).arrayBuffer();
		fx.track.close();
		await stream.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 4n, parameters: new Parameters() }).encode(stream.writer, D18);
		const freed = Promise.all(released);
		expect(await settlesWithin(freed, clock)).toBeFalse();
		if (action === "fetch") {
			const answer = await fx.fetch(joining);
			expect(answer.ok.endLocation).toEqual(at(0, 1));
			expect(answer.objects).toHaveLength(1);
			expect(answer.objects[0]).toMatchObject({ payload: Uint8Array.of(42) });
			expect(await settlesWithin(freed, clock)).toBeTrue();
		}
		stream.writer.close();
		expect(await stream.reader.done()).toBeTrue();
		expect(await settlesWithin(freed, clock)).toBeTrue();
	} finally {
		readers.mockRestore();
	}
});

test("draft-18: a joining FETCH can arrive before a paused SUBSCRIBE", async () => {
	using fx = await serve(D18, ALPN.DRAFT_18);
	fx.track.appendGroup(frame(0)).finish();
	const response = fx.refused(joining);
	const { stream } = await fx.subscribe(false);
	expect(await response).toBe(0x11);
	stream.close();
});

test("draft-23: an empty finished group has no preceding object to mark", async () => {
	using fx = await serve(Version.DRAFT_23, ALPN.DRAFT_23);
	hooks.createEmpty(fx.track, 0n).finish();
	expect((await fx.fetch(range(Version.DRAFT_23, at(0, 0), at(0, 0)))).objects).toEqual([]);
});

test("draft-23: sparse timed FETCH starts at the first matching Object ID and preserves ties", async () => {
	using fx = await serve(Version.DRAFT_23, ALPN.DRAFT_23);
	const group = fx.track.appendGroup(frame(0));
	group.writeFrame(frame(1, 40));
	group.writeFrame(frame(2, 40));
	const { ok, objects } = await fx.fetch(filtered({ kind: "absolute", startGroup: 0n, startObject: 41n }), false);
	expect(ok.largest).toEqual(at(0, 41));
	expect(objects).toHaveLength(1);
	expect(objects[0]).toMatchObject({ kind: "object", object: 41, tie: 1n, payload: Uint8Array.of(2) });
	expect(fx.track.demand().wanted.peek()).toBeFalse();
});

test("draft-23: FETCH caps before GROUP_FIN and can select just the marker", async () => {
	using fx = await serve(Version.DRAFT_23, ALPN.DRAFT_23);
	fx.track.appendGroup(frame(0)).finishAt(40n);
	const prefix = await fx.fetch(range(Version.DRAFT_23, at(0, 0), at(0, 1)));
	expect(prefix.objects).toHaveLength(1);
	const tail = await fx.fetch(range(Version.DRAFT_23, at(0, 40), at(0, 41)));
	expect(tail.ok.endLocation).toEqual(at(0, 40));
	expect(tail.ok.largest).toEqual(at(0, 40));
	expect(tail.objects[0]).toMatchObject({ object: 40, groupFin: true });
});

test("draft-23: GROUP_FIN is the sole object of a timed empty group", async () => {
	using fx = await serve(Version.DRAFT_23, ALPN.DRAFT_23);
	hooks.createEmpty(fx.track, 0n).finishAt(40n);
	const tail = await fx.fetch(filtered({ kind: "absolute", startGroup: 0n, startObject: 40n }));
	expect(tail.ok.largest).toEqual(at(0, 40));
	expect(tail.objects[0]).toMatchObject({ object: 40, groupFin: true });
});
