// Multi-group FETCH, and learning a track from FETCH_OK when its TRACK_STATUS is refused.
// Each draft encodes these its own way, so they are driven on every draft.
import { expect, onTestFinished, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Signal } from "@moq/signals";
import type { Grant } from "../auth.ts";
import { useManualClock } from "../clock.test-util.ts";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { ALPN_07 } from "../lite/version.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Reader, Stream, Writer } from "../stream.ts";
import { Timescale, Timestamp } from "../time.ts";
import type { Producer as TrackProducer } from "../track.ts";
import type { FetchState } from "../wire.ts";
import { wireOf } from "../wire.ts";
import { Fetch, FetchHeader, FetchOk, type FetchType } from "./fetch.ts";
import { selectFetch } from "./fetch_serve.ts";
import {
	decodeFetchObject,
	EndOfRange,
	FetchEndOfRange,
	FetchFrame,
	Frame,
	Group,
	objectDeltaBias,
	WHOLE_GROUP,
} from "./object.ts";
import { PublishDone, PublishDoneStatus } from "./publish.ts";
import { Publisher } from "./publisher.ts";
import { RequestError } from "./request.ts";
import { NativeSession } from "./session.ts";
import { Subscribe, SubscribeOk } from "./subscribe.ts";
import { Subscriber } from "./subscriber.ts";
import { TrackStatusOk, TrackStatusRequest } from "./track.ts";
import { ALPN, type IetfVersion, Version } from "./version.ts";

useManualClock();

const VERSIONS = [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23] as const;
const ALPNS: Record<IetfVersion, string> = {
	[Version.DRAFT_18]: ALPN.DRAFT_18,
	[Version.DRAFT_20]: ALPN.DRAFT_20,
	[Version.DRAFT_22]: ALPN.DRAFT_22,
	[Version.DRAFT_23]: ALPN.DRAFT_23,
};
const EVERY_DRAFT = VERSIONS.map((version) => [ALPNS[version], version] as const);

function liveFetchState(overrides: Partial<FetchState> = {}): FetchState {
	return {
		isLive: true,
		sourced: true,
		skippedBelow: () => 0n,
		keys: () => [],
		group: () => undefined,
		...overrides,
	};
}

/** A publisher serving the broadcast "test" over `version`. */
function fixture(version: IetfVersion) {
	const pair = createMockTransportPair(ALPNS[version]);
	const session = new NativeSession(pair.server, version, false);
	const origin = new OriginProducer();
	const pub = new Publisher({ quic: pair.server, session, publish: origin.consume(), requiresSolicitation: false });
	const { broadcast } = origin.route(Path.from("test"));
	const uni = pair.client.incomingUnidirectionalStreams.getReader() as ReadableStreamDefaultReader<
		ReadableStream<Uint8Array>
	>;
	return {
		pub,
		broadcast,
		uni,
		version,
		close: () => {
			uni.releaseLock();
			origin.close();
		},
	};
}

/** Take the next uni stream the publisher opens. */
async function nextUni(
	uni: ReadableStreamDefaultReader<ReadableStream<Uint8Array>>,
): Promise<ReadableStream<Uint8Array>> {
	const next = await uni.read();
	if (next.done) throw new Error("the session ended before the publisher opened a stream");
	return next.value;
}

/** Serve one FETCH, recording what the publisher answers on its request stream. */
function fetchRequest(fx: ReturnType<typeof fixture>, type: FetchType, groupOrder?: "descending") {
	const { version } = fx;
	let input!: ReadableStreamDefaultController<Uint8Array>;
	const written: number[] = [];
	const stream = new Stream({
		readable: new ReadableStream<Uint8Array>({
			start(c) {
				input = c;
			},
		}),
		writable: new WritableStream<Uint8Array>({
			write: (chunk) => {
				written.push(...chunk);
			},
		}),
		version,
	});
	return {
		task: fx.pub.runFetch(new Fetch({ requestId: 2n, type, groupOrder }), stream),
		wire: () => new Reader(undefined, Uint8Array.from(written), version),
		cancel: () => input.error(new Error("request cancelled")),
	};
}

/** The error code of the refusal on `wire`. */
async function refusalCode(wire: Reader, version: IetfVersion): Promise<number> {
	expect(await wire.u53()).toBe(RequestError.id);
	return (await RequestError.decode(wire, version)).errorCode;
}

// The explicit range as each draft asks it, `end` exclusive with Object 0 the whole group.
function rangeType(version: IetfVersion, start: [bigint, bigint], end: [bigint, bigint]): FetchType {
	const track = { trackNamespace: Path.from("test"), trackName: "video" };
	if (version === Version.DRAFT_18)
		return {
			kind: "standalone",
			...track,
			start: { group: start[0], object: start[1] },
			end: { group: end[0], object: end[1] },
		};
	return {
		kind: "filtered",
		...track,
		filter: {
			kind: "absolute",
			startGroup: start[0],
			startObject: start[1],
			endGroup: end[0],
			endObject: end[1] === 0n ? undefined : end[1] - 1n,
		},
	};
}

// Every entry of the next fetch stream, its deltas resolved to absolute Locations.
async function readFetch(fx: ReturnType<typeof fixture>, tail?: { group: bigint; object: bigint }): Promise<string[]> {
	const reader = new Reader(await nextUni(fx.uni), undefined, fx.version);
	expect(await reader.u53()).toBe(0x5);
	expect((await FetchHeader.decode(reader, fx.version)).requestId).toBe(2n);
	const entries: string[] = [];
	let group: bigint | undefined;
	let object = 0;
	for (;;) {
		const entry = await reader.decodeMaybe(decodeFetchObject);
		if (!entry) return entries;
		if (entry.kind === "endOfGroup") entries.push(entry.track ? "end of track" : `end ${group}`);
		else if (entry.kind === "endOfRange") {
			const at: bigint = fx.version === Version.DRAFT_23 ? (group ?? 0n) + entry.group : entry.group;
			expect(entry.object).toBe(at === tail?.group ? tail.object : WHOLE_GROUP);
			entries.push(`${entry.reason === EndOfRange.NonExistent ? "none" : "unknown"} ${at}`);
			group = at;
		} else {
			// Only an object with none before it to inherit from states the priority.
			const inherits = entries.findLast((prior) => !prior.startsWith("end"))?.includes("/") ?? false;
			expect(entry.priority === undefined).toBe(inherits);
			if (entry.group === undefined)
				object += entry.object === undefined ? 1 : entry.object + objectDeltaBias(fx.version);
			else {
				group = group === undefined ? entry.group : group + entry.group + 1n;
				object = defined(entry.object);
			}
			entries.push(`${group}/${object} ${new TextDecoder().decode(entry.payload)}`);
		}
	}
}

async function fetchOk(wire: Reader, version: IetfVersion): Promise<FetchOk> {
	expect(await wire.u53()).toBe(FetchOk.idFor(version));
	return FetchOk.decode(wire, version);
}

// Draft 23 alone marks where each group ends.
const ending = (version: IetfVersion, entries: string[]) =>
	version === Version.DRAFT_23 ? entries : entries.filter((entry) => !entry.startsWith("end"));

// Write group `key` whole, with one object per letter of `payloads`.
function writeAt(track: TrackProducer, key: bigint, payloads = "ab"): void {
	const [first, ...rest] = [...payloads].map((payload) => ({
		payload: new TextEncoder().encode(payload),
		timestamp: Timestamp.unscaled(key),
	}));
	const group = track.appendGroup(defined(first));
	for (const frame of rest) group.writeFrame(frame);
	group.finish();
}

test.each(EVERY_DRAFT)("%s: a range FETCH is served in ascending group order from the cache", async (_, version) => {
	const fx = fixture(version);
	try {
		const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
		for (const key of [2n, 3n, 7n]) writeAt(track, key, "abc");
		const request = fetchRequest(fx, rangeType(version, [1n, 1n], [7n, 2n]));
		expect(await readFetch(fx)).toEqual(
			ending(version, [
				"none 1",
				"2/0 a",
				"2/1 b",
				"2/2 c",
				"end 2",
				"3/0 a",
				"3/1 b",
				"3/2 c",
				"end 3",
				"none 6",
				"7/0 a",
				"7/1 b",
			]),
		);
		await request.task;
		const ok = await fetchOk(request.wire(), version);
		if (version !== Version.DRAFT_23)
			expect(ok.endLocation).toEqual({ group: 7n, object: version === Version.DRAFT_18 ? 2n : 1n });

		// The start's object skips only the first group's head, and the track's end bounds the range.
		track.finish();
		const rest = fetchRequest(fx, rangeType(version, [3n, 2n], [9n, 0n]));
		expect(await readFetch(fx)).toEqual([
			"3/2 c",
			...ending(version, ["end 3"]),
			"none 6",
			"7/0 a",
			"7/1 b",
			"7/2 c",
			...(version === Version.DRAFT_23 ? ["end of track"] : []),
		]);
		await rest.task;
		const ended = await fetchOk(rest.wire(), version);
		if (version !== Version.DRAFT_23) {
			expect(ended.endOfTrack).toBeTrue();
			expect(ended.endLocation).toEqual({ group: 7n, object: version === Version.DRAFT_18 ? 0n : 2n });
		}
	} finally {
		fx.close();
	}
});

test.each(EVERY_DRAFT)(
	"%s: a live range FETCH refuses an end past the live edge before finding the last group",
	async (_, version) => {
		const fx = fixture(version);
		try {
			const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
			for (const key of [2n, 3n, 7n]) writeAt(track, key, "a");

			const request = fetchRequest(fx, rangeType(version, [2n, 0n], [1_000_000_000n, 0n]));
			await request.task;
			expect(await refusalCode(request.wire(), version)).toBe(0x3);
		} finally {
			fx.close();
		}
	},
);

test.each(EVERY_DRAFT)("%s: a range FETCH fills the groups the cache lacks", async (_, version) => {
	const fx = fixture(version);
	try {
		const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
		using requests = track.requests();
		const stored = (key: bigint) => {
			const frame = { payload: new TextEncoder().encode("s"), timestamp: Timestamp.unscaled(key) };
			requests.createGroup(frame).finish();
		};
		for (const key of [2n, 9n]) stored(key);
		const serve = (async () => {
			for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) {
				for (const key of [1n, 4n]) {
					if (!fill.isWanted(key)) continue;
					const group = defined(fill.accept(key));
					group.writeFrame({ payload: new TextEncoder().encode("f"), timestamp: Timestamp.unscaled(key) });
					group.finish();
				}
				requests.skipGroups(5n, 9n);
				fill.close();
			}
		})();
		const request = fetchRequest(fx, rangeType(version, [1n, 0n], [6n, 0n]));
		expect(await readFetch(fx)).toEqual(
			ending(version, [
				"1/0 f",
				"end 1",
				"2/0 s",
				"end 2",
				"unknown 3",
				"4/0 f",
				"end 4",
				...(version === Version.DRAFT_23 ? ["none 6"] : []),
			]),
		);
		await request.task;
		const ok = await fetchOk(request.wire(), version);
		// Draft 18 names the end asked for, whose keys past the last group were never produced.
		if (version === Version.DRAFT_18) expect(ok.endLocation).toEqual({ group: 6n, object: 0n });
		else if (version !== Version.DRAFT_23) expect(ok.endLocation).toEqual({ group: 4n, object: 0n });
		requests.close();
		await serve;
	} finally {
		fx.close();
	}
});

test.each(EVERY_DRAFT)("%s: a live range FETCH with no known edge is refused before filling", async (_, version) => {
	const fx = fixture(version);
	try {
		// A live sourced track with no cached, latest, or reported group cannot bound the peer's end.
		const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
		using requests = track.requests();
		const request = fetchRequest(fx, rangeType(version, [1n, 0n], [6n, 0n]));
		await request.task;
		expect(await refusalCode(request.wire(), version)).toBe(0x3);
		expect(await Promise.race([requests.requestedFill(), yieldNow().then(() => undefined)])).toBeUndefined();
	} finally {
		fx.close();
	}
});

test("a reported live group bounds an explicit FETCH without a cached edge", () => {
	const range = {
		kind: "explicit" as const,
		start: { group: 1n, object: 0n },
		end: { group: 4n, object: 0n },
	};
	expect(selectFetch(range, liveFetchState({ reported: { group: 4n, frame: 0 } }))).toEqual(range);
});

test.each(EVERY_DRAFT)("%s: a single-group FETCH reaches an empty sourced track", async (_, version) => {
	const fx = fixture(version);
	try {
		const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
		using requests = track.requests();
		const request = fetchRequest(fx, rangeType(version, [4n, 0n], [4n, 0n]));
		const fill = defined(await requests.requestedFill());
		const group = defined(fill.accept(4n));
		group.writeFrame({ payload: new TextEncoder().encode("f"), timestamp: Timestamp.unscaled(4n) });
		group.finish();
		fill.close();
		expect(await readFetch(fx)).toEqual(ending(version, ["4/0 f", "end 4"]));
		await request.task;
	} finally {
		fx.close();
	}
});

// The whole path: a reader's miss of several groups goes out as one FETCH, whose gaps it passes over.
test.each(EVERY_DRAFT)("%s: a JavaScript reader reads a range FETCH with gaps", async (alpn, _version) => {
	const pair = createMockTransportPair(alpn);
	const url = new URL("https://localhost:4443/test");
	const origin = new OriginProducer();
	const { broadcast } = origin.route(Path.from("room"));
	const track = defined(broadcast.createTrack("video", { maxAge: null, timescale: Timescale.MILLI }));
	for (const key of [1000n, 2000n, 5000n, 9000n]) {
		const at = (ms: number) => ({
			payload: new TextEncoder().encode(`${ms}`),
			timestamp: Timestamp.fromMillis(Number(key) + ms),
		});
		const group = track.appendGroup(at(0));
		group.writeFrame(at(40));
		group.finish();
	}
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ url, transport: pair.server, publish: origin.consume() }),
	]);
	const consumed = wireOf(client).consume(Path.from("room"));
	try {
		const reader = consumed
			.track("video")
			.subscribe({ ranges: [{ start: 1000n, end: 5000n, order: "ascending" }] });
		const ordered = reader.ordered();
		const read: string[] = [];
		for (let group = await ordered.nextGroup(); group; group = await ordered.nextGroup()) {
			for (let frame = await group.readFrame(); frame; frame = await group.readFrame())
				read.push(`${group.start}+${new TextDecoder().decode(frame.payload)}`);
			group.close();
		}
		expect(read).toEqual(["1000+0", "1000+40", "2000+0", "2000+40", "5000+0", "5000+40"]);
		reader.close();
	} finally {
		consumed.close();
		client.close();
		server.close();
	}
});

test.each(EVERY_DRAFT)("%s: a range FETCH that cannot be answered whole is refused", async (_, version) => {
	const fx = fixture(version);
	try {
		const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
		for (const key of [1n, 2n, 3n]) writeAt(track, key);
		const refused = async (type: FetchType, code: number, groupOrder?: "descending") => {
			const request = fetchRequest(fx, type, groupOrder);
			await request.task;
			expect(await refusalCode(request.wire(), version)).toBe(code);
		};
		await refused(rangeType(version, [1n, 0n], [3n, 0n]), 0x3, "descending");
		// Past the live edge.
		await refused(rangeType(version, [1n, 0n], [4n, 0n]), 0x3);
		await refused(rangeType(version, [3n, 0n], [1n, 0n]), 0x11);
		// A group lost for good leaves a hole nothing here can fill.
		const lost = track.requests();
		lost.dropGroups(4n, 5n);
		writeAt(track, 5n);
		lost.close();
		await refused(rangeType(version, [3n, 0n], [5n, 0n]), 0x3);
		// A handler does not change that the range's end is lost, so where it ends is unknown.
		using _requests = track.requests();
		await refused(rangeType(version, [3n, 0n], [4n, 0n]), 0x10);
		if (version === Version.DRAFT_18) return;
		const at = { trackNamespace: Path.from("test"), trackName: "video" };
		await refused({ kind: "filtered", ...at, filter: { kind: "relative", groups: 2n } }, 0x3);
	} finally {
		fx.close();
	}
});

test.each(EVERY_DRAFT.filter(([, version]) => version !== Version.DRAFT_18))(
	"%s: a filterless FETCH reads the track through Largest Object",
	async (_, version) => {
		const fx = fixture(version);
		try {
			const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
			writeAt(track, 0n);
			track.appendGroup({ payload: new TextEncoder().encode("l"), timestamp: Timestamp.unscaled(3n) });
			const request = fetchRequest(fx, {
				kind: "filtered",
				trackNamespace: Path.from("test"),
				trackName: "video",
				filter: { kind: "unfiltered" },
			});
			expect(await readFetch(fx)).toEqual(ending(version, ["0/0 a", "0/1 b", "end 0", "none 2", "3/0 l"]));
			await request.task;
			const ok = await fetchOk(request.wire(), version);
			expect(ok.endLocation).toEqual({ group: 3n, object: 0n });
		} finally {
			fx.close();
		}
	},
);

test("cancelling a range FETCH stops reading the groups below its last", async () => {
	const fx = fixture(Version.DRAFT_23);
	try {
		const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
		const open = track.appendGroup({ payload: Uint8Array.of(1), timestamp: Timestamp.unscaled(0n) });
		writeAt(track, 1n);
		const request = fetchRequest(fx, rangeType(fx.version, [0n, 0n], [1n, 0n]));
		// The stream opens and waits on the group still arriving.
		const { wanted } = open.demand();
		while (!wanted.peek()) await wanted.changed();
		await nextUni(fx.uni);
		request.cancel();
		await request.task;
		expect(open.demand().wanted.peek()).toBeFalse();
		expect(track.demand().wanted.peek()).toBeFalse();
	} finally {
		fx.close();
	}
});

test("losing the last group of a range FETCH stops it while a lower group is still open", async () => {
	const fx = fixture(Version.DRAFT_23);
	try {
		const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
		const open = track.appendGroup({ payload: Uint8Array.of(1), timestamp: Timestamp.unscaled(0n) });
		const last = track.appendGroup({ payload: Uint8Array.of(1), timestamp: Timestamp.unscaled(1n) });
		const request = fetchRequest(fx, rangeType(fx.version, [0n, 0n], [1n, 1n]));
		const { wanted } = open.demand();
		while (!wanted.peek()) await wanted.changed();
		await nextUni(fx.uni);
		last.abort();
		await request.task;
		expect(open.demand().wanted.peek()).toBeFalse();
	} finally {
		fx.close();
	}
});

/** A subscriber reading the broadcast "room", with the peer's side under test control. */
function reading(version: IetfVersion, grant?: Signal<Grant | undefined>) {
	const pair = createMockTransportPair(ALPNS[version]);
	const session = new NativeSession(pair.server, version, true);
	const subscriber = new Subscriber({ session, grant });
	const broadcast = subscriber.consume(Path.from("room"));
	const incoming = pair.client.incomingBidirectionalStreams.getReader();
	const readers: { close(): void }[] = [];
	onTestFinished(() => {
		for (const reader of readers) reader.close();
		broadcast.close();
		session.close();
		incoming.releaseLock();
	});
	const next = async () => {
		const stream = await incoming.read();
		if (stream.done) throw new Error("missing request");
		return new Stream({ ...stream.value, version });
	};
	const refuseStatus = async () => {
		const stream = await next();
		expect(await stream.reader.u53()).toBe(TrackStatusRequest.id);
		await TrackStatusRequest.decode(stream.reader, version);
		return async () => {
			await stream.writer.u53(RequestError.id);
			await new RequestError({ errorCode: 0x3, reasonPhrase: "no status" }).encode(stream.writer, version);
		};
	};
	const fetch = async () => {
		const stream = await next();
		expect(await stream.reader.u53()).toBe(Fetch.id);
		return { stream, request: await Fetch.decode(stream.reader, version) };
	};
	let closed = false;
	void pair.server.closed.then(() => {
		closed = true;
	});
	return { subscriber, broadcast, refuseStatus, fetch, readers, next, closed: () => closed };
}

for (const version of VERSIONS) {
	test(`${version}: a refused TRACK_STATUS learns the track from FETCH_OK`, async () => {
		const fx = reading(version);
		const pending = fx.broadcast.track("video").fetchGroup(1000n);
		const refuse = await fx.refuseStatus();
		// Out before the status is answered.
		const { stream, request } = await fx.fetch();
		await refuse();
		await stream.writer.u53(FetchOk.idFor(version));
		await new FetchOk({
			endOfTrack: false,
			endLocation: { group: 1000n, object: version === Version.DRAFT_18 ? 41n : 40n },
			largest: version === Version.DRAFT_23 ? { group: 1000n, object: 40n } : undefined,
			properties: { timescale: Timescale.MILLI },
		}).encode(stream.writer, version);
		const bytes = await Writer.collect(version, async (writer) => {
			await writer.u62(request.requestId);
			for (const [object, previousObject] of [[0], [40, 0]])
				await new FetchFrame({ payload: Uint8Array.of(object), priority: 0 }).encode(
					writer,
					{ group: 1000n, object, first: previousObject === undefined, previousObject },
					version,
				);
			if (version === Version.DRAFT_23) await writer.write(Uint8Array.of(0x80, 0x80));
		});
		const receiving = fx.subscriber.handleFetch(new Reader(undefined, bytes, version));
		const group = await pending;
		fx.readers.push(group);
		const times: number[] = [];
		for (let frame = await group.readFrame(); frame; frame = await group.readFrame())
			times.push(frame.timestamp.value);
		expect(times).toEqual([1000, 1040]);
		await receiving;
		expect((await fx.broadcast.track("video").info()).timescale).toBe(Timescale.MILLI);
	});

	test(`${version}: a timed GROUP_FIN applies its gap on a nonzero first Object ID`, async () => {
		const fx = reading(version);
		const reader = fx.broadcast.track("video").subscribe({ ranges: [{ start: 1000n, end: 1000n }] });
		fx.readers.push(reader);
		const read = reader.recvGroup();
		const status = await fx.next();
		expect(await status.reader.u53()).toBe(TrackStatusRequest.id);
		await TrackStatusRequest.decode(status.reader, version);
		await status.writer.u53(TrackStatusOk.id);
		await new TrackStatusOk({
			largest: { groupId: 2000n, objectId: 0n },
			properties: { timescale: Timescale.MILLI },
		}).encode(status.writer, version);
		const { stream, request } = await fx.fetch();
		await stream.writer.u53(FetchOk.idFor(version));
		await new FetchOk({
			endOfTrack: false,
			endLocation: { group: 1000n, object: version === Version.DRAFT_18 ? 41n : 40n },
		}).encode(stream.writer, version);
		const bytes = await Writer.collect(version, async (writer) => {
			await writer.u62(request.requestId);
			await new FetchFrame({ groupFin: true, groupGap: 1n, priority: 0 }).encode(
				writer,
				{ group: 1000n, object: 40, first: true },
				version,
			);
			if (version === Version.DRAFT_23) await writer.write(Uint8Array.of(0x80, 0x80));
		});
		await fx.subscriber.handleFetch(new Reader(undefined, bytes, version));
		const group = defined(await read);
		expect(group.start).toBe(1000n);
		expect(await group.readFrame()).toBeUndefined();
		group.close();
		expect(reader.isSkipped(999n, 1000n)).toBeTrue();
		expect(fx.closed()).toBeFalse();
	});

	test(`${version}: a refused TRACK_STATUS fails the read only once every FETCH is refused`, async () => {
		const fx = reading(version);
		const video = fx.broadcast.track("video");
		const failed = [video.fetchGroup(1n), video.fetchGroup(9n)].map((read) => read.catch((error) => error));
		const info = video.info().catch((error) => error);
		const refuse = await fx.refuseStatus();
		await refuse();
		// Refuse before the fill pump dequeues its first request, exercising the microtask race.
		const fetches = [await fx.fetch(), await fx.fetch()];
		for (const [i, { stream }] of fetches.entries()) {
			await stream.writer.u53(RequestError.id);
			await new RequestError({ errorCode: 0x10, reasonPhrase: "missing" }).encode(stream.writer, version);
			expect(await failed[i]).toEqual(new Error("does_not_exist (code=16) missing"));
		}
		expect((await info).message).toContain("no status");
	});

	test(`${version}: a refused TRACK_STATUS fails a bounded subscription, which asks no FETCH until then`, async () => {
		const fx = reading(version);
		const reader = fx.broadcast.track("video").subscribe({ ranges: [{ start: 1n, end: 4n, order: "ascending" }] });
		fx.readers.push(reader);
		const read = reader.recvGroup().catch((error) => error);
		const refuse = await fx.refuseStatus();
		await refuse();
		expect((await read).message).toContain("no status");
	});
}

test.each(EVERY_DRAFT)("%s: only a covered, skipped FETCH tail gets a marker", async (_, version) => {
	const fx = fixture(version);
	try {
		const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
		for (const key of [2n, 7n, 10n]) writeAt(track, key, "x");
		// Descending deltas cannot mark higher keys after group 7.
		const descending = fetchRequest(fx, rangeType(version, [7n, 0n], [9n, 0n]), "descending");
		expect(await readFetch(fx)).toEqual(ending(version, ["7/0 x", "end 7"]));
		await descending.task;
		for (const start of [2n, 7n]) {
			for (const end of [0n, 6n]) {
				const request = fetchRequest(fx, rangeType(version, [start, 0n], [9n, end]));
				const prefix = start === 2n ? ["2/0 x", "end 2", "none 6"] : [];
				const marker = version === Version.DRAFT_23 || (version === Version.DRAFT_18 && start === 2n);
				expect(await readFetch(fx, { group: 9n, object: end === 0n ? WHOLE_GROUP : end - 1n })).toEqual(
					ending(version, [...prefix, "7/0 x", "end 7", ...(marker ? ["none 9"] : [])]),
				);
				await request.task;
				const ok = await fetchOk(request.wire(), version);
				if (version === Version.DRAFT_23) expect(ok.largest).toBeUndefined();
				else if (version === Version.DRAFT_18) expect(ok.endLocation).toEqual({ group: 9n, object: end });
				else expect(ok.endLocation).toEqual({ group: 7n, object: 0n });
			}
		}
	} finally {
		fx.close();
	}
});

test.each(EVERY_DRAFT)("%s: a sparse FETCH waits for the outstanding group", async (_, version) => {
	const fx = fixture(version);
	try {
		const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
		using requests = track.requests();
		// Bound the live request without declaring any keys below the edge skipped.
		requests.createGroup({ payload: Uint8Array.of(1), timestamp: Timestamp.unscaled(60_800n) }).finish();
		const request = fetchRequest(fx, rangeType(version, [60_600n, 0n], [60_799n, 0n]));
		const fill = defined(await requests.requestedFill());
		const write = (key: bigint) => {
			const group = defined(fill.accept(key));
			group.writeFrame({ payload: new TextEncoder().encode("x"), timestamp: Timestamp.unscaled(key) });
			group.finish();
		};
		write(60_600n);
		requests.skipGroups(60_601n, 60_700n);
		requests.skipGroups(60_701n, 60_800n);
		await yieldNow();
		expect(await request.wire().done()).toBeTrue();
		expect(fill.isWanted(60_700n)).toBeTrue();
		write(60_700n);
		fill.close();
		const entries = ["60600/0 x", "end 60600", "none 60699", "60700/0 x", "end 60700"];
		if (version === Version.DRAFT_18 || version === Version.DRAFT_23) entries.push("none 60799");
		expect(await readFetch(fx)).toEqual(ending(version, entries));
		await request.task;
	} finally {
		fx.close();
	}
});

test("draft-18 keeps dense history readable by moq-net 0.22.6", async () => {
	const fx = fixture(Version.DRAFT_18);
	try {
		const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
		const keys = Array.from({ length: 8 }, (_, i) => BigInt(i));
		for (const key of [...keys, 10n]) writeAt(track, key, "x");
		const request = fetchRequest(fx, rangeType(fx.version, [0n, 0n], [9n, 0n]));
		expect(await readFetch(fx)).toEqual(keys.map((key) => `${key}/0 x`));
		await request.task;
		expect((await fetchOk(request.wire(), fx.version)).endLocation).toEqual({ group: 9n, object: 0n });
	} finally {
		fx.close();
	}
});

for (const version of [Version.DRAFT_20, Version.DRAFT_22] as const) {
	for (const [name, end, reason, last = 3n] of [
		["whole", WHOLE_GROUP, EndOfRange.NonExistent],
		["truncated", WHOLE_GROUP, EndOfRange.NonExistent, 2n],
		["partial", 5n, EndOfRange.NonExistent],
		["large finite", 1n << 53n, EndOfRange.NonExistent],
		["unknown", WHOLE_GROUP, EndOfRange.Unknown],
		["EOF", WHOLE_GROUP, undefined],
	] as const) {
		test(`${version}: ${name} FETCH coverage proves only explicit whole-group skips`, async () => {
			const fx = reading(version);
			const reader = fx.broadcast
				.track("video")
				.subscribe({ ranges: [{ start: 0n, end: 3n, order: "ascending" }] });
			fx.readers.push(reader);
			const read = reader.recvGroup().catch((error) => error);
			const status = await fx.next();
			expect(await status.reader.u53()).toBe(TrackStatusRequest.id);
			await TrackStatusRequest.decode(status.reader, version);
			await status.writer.u53(TrackStatusOk.id);
			await new TrackStatusOk({
				largest: { groupId: 10n, objectId: 0n },
				properties: { timescale: Timescale.MILLI },
			}).encode(status.writer, version);
			const { stream, request } = await fx.fetch();
			await stream.writer.u53(FetchOk.idFor(version));
			await new FetchOk({ endOfTrack: false, endLocation: { group: last, object: end } }).encode(
				stream.writer,
				version,
			);
			const bytes = await Writer.collect(version, async (writer) => {
				await writer.u62(request.requestId);
				if (reason !== undefined)
					await new FetchEndOfRange({ reason, group: last, object: end }).encode(writer, version);
			});
			await fx.subscriber.handleFetch(new Reader(undefined, bytes, version));
			await read;
			expect(reader.isSkipped(0n, last)).toBe(reason === EndOfRange.NonExistent);
			expect(reader.isSkipped(last, last + 1n)).toBe(reason === EndOfRange.NonExistent && end === WHOLE_GROUP);
			if (last === 2n) expect(reader.isSkipped(3n, 4n)).toBeFalse();
			expect(fx.closed()).toBeFalse();
		});
	}
}

test.each(["complete", "revoke"])("TRACK_ENDED leaves a pending history FETCH to %s", async (action) => {
	const version = Version.DRAFT_22;
	const grant = new Signal<Grant | undefined>(undefined);
	const fx = reading(version, grant);
	const reader = fx.broadcast.track("video").subscribe({ ranges: [{ start: 0n, order: "ascending" }] });
	fx.readers.push(reader);
	const latest = reader.recvGroup();
	const live = await fx.next();
	expect(await live.reader.u53()).toBe(Subscribe.id);
	await Subscribe.decode(live.reader, version);
	await live.writer.u53(SubscribeOk.id);
	await new SubscribeOk({ trackAlias: 1n, largest: { groupId: 1n, objectId: 0n } }).encode(live.writer, version);

	const header = new Group({
		trackAlias: 1n,
		groupId: 1n,
		subGroupId: 0n,
		publisherPriority: 0,
		flags: {
			hasExtensions: false,
			hasSubgroup: false,
			hasSubgroupObject: false,
			hasEnd: false,
			hasPriority: true,
			firstObject: true,
		},
	});
	const head = await Writer.collect(version, async (writer) => {
		await new Frame({ payload: Uint8Array.of(1) }).encode(writer, header.flags, version);
		await new Frame().encode(writer, header.flags, version);
	});
	await fx.subscriber.handleGroup(header, new Reader(undefined, head, version));
	const group = defined(await latest);
	expect(group.start).toBe(1n);
	group.close();

	// Wait for the FETCH to go out, then finish the live stream before answering it.
	const history = reader.recvGroup();
	const { stream, request } = await fx.fetch();
	await live.writer.u53(PublishDone.id);
	await new PublishDone({ statusCode: PublishDoneStatus.TRACK_ENDED, streamCount: 1n, reasonPhrase: "" }).encode(
		live.writer,
		version,
	);
	expect(await live.reader.done()).toBeTrue();
	expect(reader.closed.peek()).toBeUndefined();
	if (action === "revoke") {
		grant.set({ publish: new Path.Prefixes(), subscribe: new Path.Prefixes() });
		await expect(history).rejects.toThrow("unauthorized");
	} else {
		await stream.writer.u53(FetchOk.idFor(version));
		await new FetchOk({ endOfTrack: false, endLocation: { group: 0n, object: 0n } }).encode(stream.writer, version);
		const bytes = await Writer.collect(version, async (writer) => {
			await writer.u62(request.requestId);
			await new FetchFrame({ payload: Uint8Array.of(0), priority: 0 }).encode(
				writer,
				{ group: 0n, object: 0, first: true },
				version,
			);
		});
		await fx.subscriber.handleFetch(new Reader(undefined, bytes, version));
		const first = defined(await history);
		expect(first.start).toBe(0n);
		first.close();
		expect(await reader.recvGroup()).toBeUndefined();
		expect(await reader.closed).toBeNull();
	}
	expect(fx.closed()).toBeFalse();
});

async function twoHops(alpn: string, count: number) {
	const url = new URL("https://localhost:4443/test");
	const path = Path.from("room");
	const hop = async (source: OriginProducer) => {
		const pair = createMockTransportPair(alpn);
		const [client, server] = await Promise.all([
			connect({ url, transport: pair.client }),
			accept({ url, transport: pair.server, publish: source.consume() }),
		]);
		const copy = wireOf(client).consume(path);
		onTestFinished(() => {
			copy.close();
			client.close();
			server.close();
		});
		return copy;
	};
	const origin = new OriginProducer();
	const relay = new OriginProducer();
	const { broadcast } = origin.route(path);
	const track = defined(broadcast.createTrack("video", { maxAge: null, timescale: Timescale.MILLI }));
	const starts = Array.from({ length: count }, (_, i) => 60_000 + 200 * i);
	const frame = (ms: number) => ({ timestamp: Timestamp.fromMillis(ms), payload: Uint8Array.of(1) });
	for (const start of starts) {
		const group = track.appendGroup(frame(start));
		group.writeFrame(frame(start + 40));
		group.finishAt(BigInt(start + 200));
	}
	track.finish();
	const copy = await hop(origin);
	const claim = relay.claim(path);
	onTestFinished(() => {
		claim.close();
		relay.close();
		origin.close();
	});
	void (async () => {
		for await (const req of claim.requested()) req.serve(copy.clone());
	})();
	return { copy, starts, watch: () => hop(relay) };
}

test.each(EVERY_DRAFT)("%s: a cold relay serves the head of a latest-only join", async (alpn) => {
	const { watch } = await twoHops(alpn, 5);
	const viewer = await watch();
	const reader = viewer.track("video").subscribe({ ranges: [{ start: { live: { min: null } } }] });
	onTestFinished(() => reader.close());
	const group = defined(await reader.recvGroup());
	expect(group.start).toBe(60_800n);
	expect((await group.readFrame())?.timestamp.value).toBe(60_800);
	expect((await group.readFrame())?.timestamp.value).toBe(60_840);
	expect(await group.readFrame()).toBeUndefined();
	group.close();
	expect(await reader.recvGroup()).toBeUndefined();
});

for (const alpn of [ALPN_07, ALPN.DRAFT_18, ALPN.DRAFT_22, ALPN.DRAFT_23]) {
	test.each([5, 200])(`${alpn}: sparse history crosses two hops (%i groups)`, async (count) => {
		const { copy, starts, watch } = await twoHops(alpn, count);
		if (alpn === ALPN.DRAFT_22) {
			const warm = copy.track("video").subscribe({ ranges: [{ start: { live: { min: null } } }] });
			const last = BigInt(defined(starts.at(-1)));
			const head = defined(await warm.recvGroup());
			expect(head.start).toBe(last);
			head.close();
			expect(await warm.recvGroup()).toBeUndefined();
			expect(warm.isSkipped(last - 199n, last)).toBeTrue();
			warm.close();
		}
		const viewer = await watch();
		const reader = viewer.track("video").subscribe({ ranges: [{ order: "ascending" }] });
		onTestFinished(() => reader.close());
		const ordered = reader.ordered();
		for (const start of starts) {
			const item = defined(await ordered.nextItem());
			if (item.kind !== "group") throw new Error(`gap before ${start}`, { cause: item });
			expect(item.group.start).toBe(BigInt(start));
			for (const ms of [start, start + 40]) expect((await item.group.readFrame())?.timestamp.value).toBe(ms);
			expect(await item.group.readFrame()).toBeUndefined();
			item.group.close();
		}
		expect(await ordered.nextItem()).toBeUndefined();
	});
}
