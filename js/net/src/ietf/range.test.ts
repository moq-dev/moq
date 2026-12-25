import { afterEach, beforeEach, expect, onTestFinished, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { StreamCode, StreamError } from "../error.ts";
import { checkFlight } from "../flight.test-util.ts";
import { hooks } from "../internal.ts";
import { createMockTransportPair } from "../mock.ts";
import * as Path from "../path.ts";
import { Reader, Stream, Writer } from "../stream.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timescale } from "../time.ts";
import { type Subscription, Producer as TrackProducer } from "../track.ts";
import { Fetch, FetchOk } from "./fetch.ts";
import { EndOfRange, FetchEndOfRange, FetchFrame } from "./object.ts";
import { RangeFetch } from "./range.ts";
import { RequestError } from "./request.ts";
import { NativeSession } from "./session.ts";
import { Subscribe, SubscribeOk } from "./subscribe.ts";
import { Subscriber } from "./subscriber.ts";
import { TrackStatusOk, TrackStatusRequest } from "./track.ts";
import { ALPN, type IetfVersion, Version } from "./version.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

const VERSIONS = [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23] as const;
const ALPNS = {
	[Version.DRAFT_18]: ALPN.DRAFT_18,
	[Version.DRAFT_20]: ALPN.DRAFT_20,
	[Version.DRAFT_22]: ALPN.DRAFT_22,
	[Version.DRAFT_23]: ALPN.DRAFT_23,
};
const ranges = (start: bigint, end: bigint): Subscription =>
	withMax({
		ranges: [{ start: start, end: end - 1n }],
		delay: { max: null },
		order: "ascending",
	});

function fixture(version: IetfVersion) {
	const pair = createMockTransportPair(ALPNS[version]);
	const session = new NativeSession(pair.server, version, true);
	const subscriber = new Subscriber({ session });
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
	const status = async (largest: bigint | null = 5n, provided?: Stream, typed = false) => {
		const stream = provided ?? (await next());
		if (!typed) expect(await stream.reader.u53()).toBe(TrackStatusRequest.id);
		const request = await TrackStatusRequest.decode(stream.reader, version);
		expect([request.trackNamespace, request.trackName]).toEqual([Path.from("room"), "video"]);
		await stream.writer.u53(TrackStatusOk.id);
		await new TrackStatusOk({ largest: largest === null ? undefined : { groupId: largest, objectId: 2n } }).encode(
			stream.writer,
			version,
		);
		stream.writer.close();
	};
	const fetch = async (allowStatus = false) => {
		let stream = await next();
		let type = await stream.reader.u53();
		if (type === TrackStatusRequest.id && allowStatus) {
			await status(5n, stream, true);
			stream = await next();
			type = await stream.reader.u53();
		}
		expect(type).toBe(Fetch.id);
		return { stream, request: await Fetch.decode(stream.reader, version) };
	};
	// Draft-23 names the answer's end as its LARGEST_OBJECT, inclusive like draft-22's End Location.
	const answer = async (stream: Stream, group: bigint, object = 2n, ended = false) => {
		const end = { group, object: version === Version.DRAFT_18 ? object + 1n : object };
		await stream.writer.u53(FetchOk.idFor(version));
		await new FetchOk({
			endOfTrack: ended,
			endLocation: end,
			largest: version === Version.DRAFT_23 ? end : undefined,
		}).encode(stream.writer, version);
	};
	const data = async (id: bigint, groups: bigint[], objects = ["a", "", "c"], endGroup = true) => {
		const bytes = await Writer.collect(version, async (writer) => {
			await writer.u62(id);
			let previousGroup: bigint | undefined;
			for (const group of groups) {
				for (const [object, payload] of objects.entries())
					await new FetchFrame({
						payload: new TextEncoder().encode(`${payload && group}${payload}`),
						priority: 0,
					}).encode(
						writer,
						{
							group,
							object,
							first: previousGroup === undefined && object === 0,
							previousGroup: object === 0 ? previousGroup : undefined,
						},
						version,
					);
				previousGroup = group;
			}
			if (version === Version.DRAFT_23 && groups.length > 0 && endGroup)
				await writer.write(Uint8Array.of(0x80, 0x80));
		});
		return subscriber.handleFetch(new Reader(undefined, bytes, version));
	};
	return { subscriber, broadcast, next, status, fetch, answer, data, readers };
}

async function payloads(group: { readFrame(): Promise<{ payload: Uint8Array } | undefined> }) {
	const out: string[] = [];
	for (let frame = await group.readFrame(); frame; frame = await group.readFrame())
		out.push(new TextDecoder().decode(frame.payload));
	return out;
}

for (const version of VERSIONS) {
	test(`${version}: a one-group FETCH waits for FETCH_OK even when its stream overtakes it`, async () => {
		const fx = fixture(version);
		const pending = fx.broadcast.track("video").fetchGroup(1n);
		await fx.status(null);
		const { stream, request } = await fx.fetch();
		expect(request.groupOrder).toBe("ascending");
		expect(request.type).toEqual(
			version === Version.DRAFT_18
				? {
						kind: "standalone",
						trackNamespace: Path.from("room"),
						trackName: "video",
						start: { group: 1n, object: 0n },
						end: { group: 1n, object: 0n },
					}
				: {
						kind: "filtered",
						trackNamespace: Path.from("room"),
						trackName: "video",
						filter: {
							kind: "absolute",
							startGroup: 1n,
							startObject: 0n,
							endGroup: 1n,
							endObject: undefined,
						},
					},
		);
		const receiving = fx.data(request.requestId, [1n]);
		await fx.answer(stream, 1n);
		stream.writer.close();
		const group = await pending;
		fx.readers.push(group);
		expect(await payloads(group)).toEqual(["1a", "", "1c"]);
		await receiving;
	});

	test(`${version}: one standalone FETCH answers a past range, including a missing group`, async () => {
		const fx = fixture(version);
		const reader = fx.broadcast.track("video").subscribe(ranges(1n, 5n));
		fx.readers.push(reader);
		const ordered = reader.ordered();
		const read = ordered.nextGroup();
		await fx.status();
		const { stream, request } = await fx.fetch();
		await fx.answer(stream, 4n);
		await fx.data(request.requestId, [1n, 3n, 4n]);
		const first = await read;
		expect(first?.start).toBe(1n);
		if (!first) throw new Error("missing first group");
		expect(await payloads(first)).toEqual(["1a", "", "1c"]);
		first.close();
		for (const key of [3n, 4n]) {
			const group = await ordered.nextGroup();
			expect(group?.start).toBe(key);
			if (!group) throw new Error("missing group");
			expect(await payloads(group)).toEqual([`${key}a`, "", `${key}c`]);
			group.close();
		}
		expect(await ordered.nextGroup()).toBeUndefined();
		const overlapping = fx.broadcast.track("video").subscribe(ranges(0n, 5n));
		fx.readers.push(overlapping);
		const overlap = overlapping.ordered();
		const missing = overlap.nextGroup();
		const backfill = await fx.fetch();
		await fx.answer(backfill.stream, 0n);
		await fx.data(backfill.request.requestId, [0n]);
		const zero = await missing;
		expect(zero?.start).toBe(0n);
		zero?.close();
		for (const key of [1n, 3n, 4n]) {
			const group = await overlap.nextGroup();
			expect(group?.start).toBe(key);
			group?.close();
		}
		expect(await overlap.nextGroup()).toBeUndefined();
		overlapping.close();
		reader.update(ranges(5n, 6n));
		const more = ordered.nextGroup();
		const second = await fx.fetch();
		await fx.answer(second.stream, 5n);
		await fx.data(second.request.requestId, [5n]);
		const group = await more;
		expect(group?.start).toBe(5n);
		group?.close();
	});

	// FETCH_OK's End Location is the range covered on every draft, so a stream that FINs before the
	// group it bounds inside leaves that group refused, not nonexistent: objects past the bound may
	// still be written, so a later read asks for it again. Mirrors the Rust
	// `a_range_fetch_refuses_an_unreached_bounded_group`.
	test(`${version}: a FETCH that ends before its bounded group leaves it retryable`, async () => {
		const fx = fixture(version);
		const reader = fx.broadcast.track("video").subscribe(ranges(1n, 5n));
		fx.readers.push(reader);
		const read = reader.ordered().nextGroup();
		await fx.status();
		const { stream, request } = await fx.fetch();
		await fx.answer(stream, 4n);
		await fx.data(request.requestId, [1n], undefined, false);
		const first = await read;
		expect(first?.start).toBe(1n);
		first?.close();
		reader.close();

		const retry = fx.broadcast.track("video").fetchGroup(4n);
		const again = await fx.fetch(true);
		await fx.answer(again.stream, 4n);
		await fx.data(again.request.requestId, [4n]);
		expect(await payloads(await retry)).toEqual(["4a", "", "4c"]);
	});

	test(`${version}: a refusal fails its reader and a later reader can ask again`, async () => {
		const fx = fixture(version);
		const pending = fx.broadcast.track("video").fetchGroup(1n);
		const failed = pending.catch((error) => error);
		await fx.status();
		const { stream } = await fx.fetch();
		await stream.writer.u53(RequestError.id);
		await new RequestError({ errorCode: 0x10, reasonPhrase: "missing" }).encode(stream.writer, version);
		expect(await failed).toEqual(new Error("does_not_exist (code=16) missing"));
		const retry = fx.broadcast.track("video").fetchGroup(1n);
		const second = await fx.fetch(true);
		await fx.answer(second.stream, 1n);
		await fx.data(second.request.requestId, [1n]);
		const group = await retry;
		group.close();
	});

	test(`${version}: a request reset after FETCH_OK refuses the still-missing data stream`, async () => {
		const fx = fixture(version);
		const pending = fx.broadcast.track("video").fetchGroup(1n);
		const failed = pending.catch((error) => error);
		await fx.status();
		const { stream } = await fx.fetch();
		await fx.answer(stream, 1n);
		stream.abort(new StreamError(StreamCode.Cancel));
		expect(await failed).toBeInstanceOf(Error);
	});
	test(`${version}: abandoning a partial group stops its FETCH data stream`, async () => {
		const fx = fixture(version);
		const pending = fx.broadcast.track("video").fetchGroup(1n);
		await fx.status();
		const { stream, request } = await fx.fetch();
		await fx.answer(stream, 1n);
		const prefix = await Writer.collect(version, async (writer) => {
			await writer.u62(request.requestId);
			await new FetchFrame({ payload: new Uint8Array([42]), priority: 0 }).encode(
				writer,
				{ group: 1n, object: 0, first: true },
				version,
			);
		});
		const cancelled = Promise.withResolvers<unknown>();
		const readable = new ReadableStream<Uint8Array>({
			start(controller) {
				controller.enqueue(prefix);
			},
			cancel: cancelled.resolve,
		});
		const receiving = fx.subscriber.handleFetch(new Reader(readable, new Uint8Array(), version));
		const group = await pending;
		expect((await group.readFrame())?.payload).toEqual(new Uint8Array([42]));
		group.close();
		await cancelled.promise;
		await receiving;
	});

	test(`${version}: a FETCH stops once its last reader narrows past the group, unread`, async () => {
		const fx = fixture(version);
		const reader = fx.broadcast.track("video").subscribe(ranges(1n, 2n));
		fx.readers.push(reader);
		const pending = reader.ordered().nextGroup();
		await fx.status();
		const { stream, request } = await fx.fetch();
		await fx.answer(stream, 1n);
		const prefix = await Writer.collect(version, async (writer) => {
			await writer.u62(request.requestId);
			await new FetchFrame({ payload: new Uint8Array([42]), priority: 0 }).encode(
				writer,
				{ group: 1n, object: 0, first: true },
				version,
			);
		});
		const cancelled = Promise.withResolvers<unknown>();
		const readable = new ReadableStream<Uint8Array>({
			start(controller) {
				controller.enqueue(prefix);
			},
			cancel: cancelled.resolve,
		});
		// A second reader of the group buffers its own copy of it.
		const other = fx.broadcast.track("video").subscribe(ranges(1n, 2n));
		fx.readers.push(other);
		const receiving = fx.subscriber.handleFetch(new Reader(readable, new Uint8Array(), version));
		const group = await pending;
		expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([42]));
		group?.close();
		reader.close();
		// It never reads the group, and narrows past it: nobody will.
		other.update(ranges(2n, 2n));
		await cancelled.promise;
		await receiving;
	});

	test(`${version}: cancellation before FETCH_OK ends the outstanding request`, async () => {
		const fx = fixture(version);
		const controller = new AbortController();
		const pending = fx.broadcast
			.track("video")
			.fetchGroup(1n, { signal: controller.signal })
			.catch((error) => error);
		await fx.status();
		const { stream } = await fx.fetch();
		controller.abort(new Error("caller left"));
		expect(await pending).toBeInstanceOf(Error);
		await stream.reader.closed.catch(() => undefined);
	});

	test(`${version}: a FETCH object outside the accepted range fails the request`, async () => {
		const fx = fixture(version);
		const pending = fx.broadcast
			.track("video")
			.fetchGroup(1n)
			.catch((error) => error);
		await fx.status();
		const { stream, request } = await fx.fetch();
		await fx.answer(stream, 1n);
		await fx.data(request.requestId, [2n]);
		expect(await pending).toBeInstanceOf(Error);
	});
	test(`${version}: a refused live widening leaves history FETCHes and cached groups readable`, async () => {
		const fx = fixture(version);
		const history = fx.broadcast.track("video").subscribe(ranges(1n, 3n));
		fx.readers.push(history);
		const ordered = history.ordered();
		const first = ordered.nextGroup();
		await fx.status();
		const fetching = await fx.fetch();
		await fx.answer(fetching.stream, 2n);
		const live = fx.broadcast.track("video").subscribe(withMax({ ranges: [{ start: 6n }], delay: { max: null } }));
		fx.readers.push(live);
		const failed = live.recvGroup().catch((error) => error);
		const widening = await fx.next();
		expect(await widening.reader.u53()).toBe(Subscribe.id);
		await Subscribe.decode(widening.reader, version);
		await widening.writer.u53(RequestError.id);
		await new RequestError({ errorCode: 0x10, reasonPhrase: "finished" }).encode(widening.writer, version);
		expect(await failed).toBeInstanceOf(Error);
		await fx.data(fetching.request.requestId, [1n, 2n]);
		const group = await first;
		expect(group?.start).toBe(1n);
		if (!group) throw new Error("missing history group");
		expect(await payloads(group)).toEqual(["1a", "", "1c"]);
		group?.close();
		const second = await ordered.nextGroup();
		expect(second?.start).toBe(2n);
		if (!second) throw new Error("missing history group");
		expect(await payloads(second)).toEqual(["2a", "", "2c"]);
		second?.close();
		expect(await ordered.nextGroup()).toBeUndefined();
		const cached = await fx.broadcast.track("video").fetchGroup(1n);
		expect(await payloads(cached)).toEqual(["1a", "", "1c"]);
		cached.close();
	});

	test(`${version}: narrowing a widened read back to history ends its live SUBSCRIBE`, async () => {
		const fx = fixture(version);
		const history = fx.broadcast.track("video").subscribe(ranges(1n, 3n));
		fx.readers.push(history);
		const ordered = history.ordered();
		const first = ordered.nextGroup();
		await fx.status();
		const fetching = await fx.fetch();
		await fx.answer(fetching.stream, 2n);
		const live = fx.broadcast.track("video").subscribe(withMax({ ranges: [{ start: 6n }], delay: { max: null } }));
		const widening = await fx.next();
		expect(await widening.reader.u53()).toBe(Subscribe.id);
		await Subscribe.decode(widening.reader, version);
		await widening.writer.u53(SubscribeOk.id);
		await new SubscribeOk({ trackAlias: 7n }).encode(widening.writer, version);
		live.close();
		// The serve loop must stop and close the request rather than spin on its settled history wake.
		expect(await widening.reader.done()).toBe(true);
		await fx.data(fetching.request.requestId, [1n, 2n]);
		const group = await first;
		if (!group) throw new Error("missing history group");
		expect(await payloads(group)).toEqual(["1a", "", "1c"]);
		group.close();
		const second = await ordered.nextGroup();
		if (!second) throw new Error("missing history group");
		expect(await payloads(second)).toEqual(["2a", "", "2c"]);
		second.close();
		expect(await ordered.nextGroup()).toBeUndefined();
	});

	test(`${version}: a nonexistent trailing object range preserves the group's payloads`, async () => {
		const fx = fixture(version);
		const pending = fx.broadcast.track("video").fetchGroup(1n);
		await fx.status();
		const { stream, request } = await fx.fetch();
		if (version === Version.DRAFT_23) await answerRequested(stream);
		else await fx.answer(stream, 1n, 5n);
		const bytes = await Writer.collect(version, async (writer) => {
			await writer.u62(request.requestId);
			for (const [object, value] of [1, 2, 3].entries())
				await new FetchFrame({ payload: new Uint8Array([value]), priority: 0 }).encode(
					writer,
					{ group: 1n, object, first: object === 0 },
					version,
				);
			// Draft-23 encodes it against the prior object: the same group, and object 2 + 2 + 1.
			const at = version === Version.DRAFT_23 ? { group: 0n, object: 2n } : { group: 1n, object: 5n };
			await new FetchEndOfRange({ reason: EndOfRange.NonExistent, ...at }).encode(writer, version);
		});
		await fx.subscriber.handleFetch(new Reader(undefined, bytes, version));
		const group = await pending;
		for (const value of [1, 2, 3]) expect((await group.readFrame())?.payload).toEqual(new Uint8Array([value]));
		expect(await group.readFrame()).toBeUndefined();
		group.close();
	});

	// Timestamp Object IDs skip ticks. A stream may FIN after the last object below the
	// accepted end when it covers the requested group without a Largest Object cap.
	// Mirrors the Rust `a_group_fetch_stays_within_its_end_location`.
	test(`${version}: a FETCH that FINs before its End Location keeps what it sent`, async () => {
		const fx = fixture(version);
		const pending = fx.broadcast.track("video").fetchGroup(4n);
		await fx.status();
		const { stream, request } = await fx.fetch();
		if (version === Version.DRAFT_23) await answerRequested(stream);
		else await fx.answer(stream, 4n, 5n);
		await fx.data(request.requestId, [4n], ["a"], false);
		const group = await pending;
		expect(await payloads(group)).toEqual(["4a"]);
		group.close();
	});

	test(`${version}: an End of Range may name a 62-bit Object ID`, async () => {
		const fx = fixture(version);
		const reader = fx.broadcast.track("video").subscribe(ranges(1n, 3n));
		fx.readers.push(reader);
		const ordered = reader.ordered();
		const read = ordered.nextGroup();
		await fx.status();
		const { stream, request } = await fx.fetch();
		await fx.answer(stream, 2n);
		const frame = (payload: string) => new FetchFrame({ payload: new TextEncoder().encode(payload), priority: 0 });
		const bytes = await Writer.collect(version, async (writer) => {
			await writer.u62(request.requestId);
			await frame("1a").encode(writer, { group: 1n, object: 0, first: true }, version);
			// The rest of group 1, through the largest Object ID, does not exist.
			const object = (1n << 62n) - 1n;
			// Draft-23 encodes it against object 0: the same group, and object 0 + delta + 1.
			const at = version === Version.DRAFT_23 ? { group: 0n, object: object - 1n } : { group: 1n, object };
			await new FetchEndOfRange({ reason: EndOfRange.NonExistent, ...at }).encode(writer, version);
			for (const [object, payload] of ["2a", "2b", "2c"].entries())
				await frame(payload).encode(
					writer,
					// After an End of Range the next object states its priority, and its group as a delta.
					{ group: 2n, object, first: object === 0, previousGroup: object === 0 ? 1n : undefined },
					version,
				);
			if (version === Version.DRAFT_23) await writer.write(Uint8Array.of(0x80, 0x80));
		});
		await fx.subscriber.handleFetch(new Reader(undefined, bytes, version));
		const first = await read;
		if (!first) throw new Error("missing group 1");
		expect(await payloads(first)).toEqual(["1a"]);
		first.close();
		const second = await ordered.nextGroup();
		if (!second) throw new Error("missing group 2");
		expect(await payloads(second)).toEqual(["2a", "2b", "2c"]);
		second.close();
	});
}

for (const ietf of [undefined, Version.DRAFT_18]) {
	test(`live metadata alone does not turn its pending data into a cache miss (${ietf ?? "lite"})`, async () => {
		const producer = new TrackProducer("video", { ietf });
		hooks.receiveTrack(producer);
		hooks.reportedGroup(producer, 5n);
		const requests = producer.requests();
		const reader = producer.subscribe(ranges(5n, 6n));
		const reading = reader.recvGroup();
		const missing = requests.requestedFill();
		requests.close();
		expect(await missing).toBeUndefined();
		reader.close();
		expect(await reading).toBeUndefined();
		hooks.releaseTrack(producer);
	});
}

// Object 0 names the whole group (draft-18 section 10.13), even short of the last one asked for.
// Mirrors the Rust `a_draft18_answer_ending_at_a_whole_group_covers_it`.
test("draft-18: an End Location at Object 0 covers its whole group", async () => {
	const version = Version.DRAFT_18;
	for (const end of [1n, 2n, 3n]) {
		const fx = fixture(version);
		const reader = fx.broadcast.track("video").subscribe(ranges(1n, 4n));
		fx.readers.push(reader);
		const ordered = reader.ordered();
		const read = ordered.nextGroup();
		await fx.status();
		const { stream, request } = await fx.fetch();
		await stream.writer.u53(FetchOk.idFor(version));
		await new FetchOk({ endOfTrack: false, endLocation: { group: end, object: 0n } }).encode(
			stream.writer,
			version,
		);
		const keys = [1n, 2n, 3n].filter((key) => key <= end);
		await fx.data(request.requestId, keys);
		for (const key of keys) {
			const group = key === 1n ? await read : await ordered.nextGroup();
			if (!group) throw new Error(`missing group ${key}`);
			expect(group.start).toBe(key);
			expect(await payloads(group)).toEqual([`${key}a`, "", `${key}c`]);
			group.close();
		}
		// The groups past it are given up, so the bounded read ends.
		expect(await ordered.nextGroup()).toBeUndefined();
	}
});

/** A draft-23 answer with no LARGEST_OBJECT, which covers the whole requested range. */
async function answerRequested(stream: Stream) {
	const version = Version.DRAFT_23;
	await stream.writer.u53(FetchOk.idFor(version));
	await new FetchOk({ endOfTrack: false, endLocation: { group: 0n, object: 0n } }).encode(stream.writer, version);
}

/** Group 1's objects "a" and "b" on a draft-23 fetch stream, then `tail`. */
async function groupThen(requestId: bigint, tail: number[]) {
	const version = Version.DRAFT_23;
	return Writer.collect(version, async (writer) => {
		await writer.u62(requestId);
		for (const [object, payload] of ["a", "b"].entries())
			await new FetchFrame({ payload: new TextEncoder().encode(payload), priority: 0 }).encode(
				writer,
				{ group: 1n, object, first: object === 0 },
				version,
			);
		await writer.write(Uint8Array.from(tail));
	});
}

test("draft-23: a whole-group FETCH at Largest Object requires an end marker", async () => {
	for (const marker of [undefined, 0x80, 0x81]) {
		const fx = fixture(Version.DRAFT_23);
		const pending = fx.broadcast.track("video").fetchGroup(1n);
		await fx.status();
		const { stream, request } = await fx.fetch();
		await fx.answer(stream, 1n, 1n);
		stream.writer.close();
		const bytes = await groupThen(request.requestId, marker === undefined ? [] : [0x80, marker]);
		await fx.subscriber.handleFetch(new Reader(undefined, bytes, Version.DRAFT_23));
		const group = await pending;
		fx.readers.push(group);
		if (marker !== undefined) {
			expect(await payloads(group)).toEqual(["a", "b"]);
			continue;
		}
		await expect(payloads(group)).rejects.toBeInstanceOf(StreamError);
		group.close();
		const retry = fx.broadcast.track("video").fetchGroup(1n);
		const next = await fx.fetch(true);
		await fx.answer(next.stream, 1n, 1n);
		next.stream.writer.close();
		const whole = await groupThen(next.request.requestId, [0x80, 0x80]);
		await fx.subscriber.handleFetch(new Reader(undefined, whole, Version.DRAFT_23));
		const complete = await retry;
		fx.readers.push(complete);
		expect(await payloads(complete)).toEqual(["a", "b"]);
	}
});

// Draft-23 has no End Of Track in the answer: the fetch stream follows the track's last object
// with End of Track, which ends the track as FETCH_OK's flag did. End of Group says nothing of it.
test("draft-23: an End of Track on the fetch stream ends the track", async () => {
	for (const track of [false, true]) {
		const fx = fixture(Version.DRAFT_23);
		const reader = fx.broadcast.track("video").subscribe(ranges(1n, 2n));
		fx.readers.push(reader);
		const read = reader.ordered().nextGroup();
		await fx.status();
		const { stream, request } = await fx.fetch();
		await answerRequested(stream);
		const bytes = await groupThen(request.requestId, [0x80, track ? 0x81 : 0x80]);
		await fx.subscriber.handleFetch(new Reader(undefined, bytes, Version.DRAFT_23));
		const group = await read;
		if (!group) throw new Error("missing group");
		expect(await payloads(group)).toEqual(["a", "b"]);
		expect(hooks.subscriberEnd(reader)).toEqual(track ? { group: 2n, frame: 0 } : undefined);
	}
});

// Past an End of Group the prior Object ID is 2^64-1, so only an object naming another group
// follows. The violation fails the stream, but End of Group already finished its group whole.
test("draft-23: a stream failing after an End of Group keeps the finished group", async () => {
	const fx = fixture(Version.DRAFT_23);
	const pending = fx.broadcast.track("video").fetchGroup(1n);
	await fx.status();
	const { stream, request } = await fx.fetch();
	await answerRequested(stream);
	// End of Group, then an object that inherits group 1: flags 0, an empty payload.
	const bytes = await groupThen(request.requestId, [0x80, 0x80, 0x00, 0x00]);
	await fx.subscriber.handleFetch(new Reader(undefined, bytes, Version.DRAFT_23));
	expect(await payloads(await pending)).toEqual(["a", "b"]);
});

test.each(VERSIONS)(
	"%p: standalone FETCH decodes sparse moq-timestamp Object IDs with TIMESTAMP_TIE and GROUP_FIN",
	async (version) => {
		const fx = fixture(version);
		const pending = fx.broadcast.track("video").fetchGroup(1000n);
		// Answer TRACK_STATUS with ID_TIMESCALE (MILLI).
		const statusStream = await fx.next();
		expect(await statusStream.reader.u53()).toBe(TrackStatusRequest.id);
		await TrackStatusRequest.decode(statusStream.reader, version);
		await statusStream.writer.u53(TrackStatusOk.id);
		await new TrackStatusOk({
			largest: { groupId: 1000n, objectId: 35n },
			properties: { timescale: Timescale.MILLI },
		}).encode(statusStream.writer, version);
		statusStream.writer.close();

		const { stream, request } = await fx.fetch();
		await stream.writer.u53(FetchOk.idFor(version));
		await new FetchOk({
			endOfTrack: false,
			// Draft-18's End Location is exclusive, later drafts' inclusive.
			endLocation: { group: 1000n, object: version === Version.DRAFT_18 ? 36n : 35n },
			largest: { group: 1000n, object: 35n },
			properties: { timescale: Timescale.MILLI },
		}).encode(stream.writer, version);

		// Sparse Object IDs: 0 (dts 1000), 33 (dts 1033), 34 with tie=1 (dts 1033).
		const bytes = await Writer.collect(version, async (writer) => {
			await writer.u62(request.requestId);
			await new FetchFrame({ payload: new TextEncoder().encode("f0"), priority: 0 }).encode(
				writer,
				{ group: 1000n, object: 0, first: true },
				version,
			);
			await new FetchFrame({ payload: new TextEncoder().encode("f1"), priority: 0 }).encode(
				writer,
				{ group: 1000n, object: 33, first: false, previousObject: 0 },
				version,
			);
			await new FetchFrame({ payload: new TextEncoder().encode("f2"), priority: 0, tie: 1n }).encode(
				writer,
				{ group: 1000n, object: 34, first: false, previousObject: 33 },
				version,
			);
			await new FetchFrame({ priority: 0, groupFin: true, tie: 1n }).encode(
				writer,
				{ group: 1000n, object: 35, first: false, previousObject: 34 },
				version,
			);
			if (version === Version.DRAFT_23) await writer.write(Uint8Array.of(0x80, 0x80));
		});
		await fx.subscriber.handleFetch(new Reader(undefined, bytes, version));

		const group = await pending;
		const got: { text: string; ms: number }[] = [];
		for (;;) {
			const frame = await group.readFrame();
			if (!frame) break;
			got.push({ text: new TextDecoder().decode(frame.payload), ms: frame.timestamp.as(Timescale.MILLI) });
		}
		expect(group.end).toBe(1034n);
		expect(got).toEqual([
			{ text: "f0", ms: 1000 },
			{ text: "f1", ms: 1033 },
			{ text: "f2", ms: 1033 },
		]);
	},
);

test("a refused range leaves adjacent single-group requests to go out separately", async () => {
	const version = Version.DRAFT_23;
	const fx = fixture(version);
	const track = fx.broadcast.track("video");
	const wide = track.subscribe(ranges(1n, 5n));
	fx.readers.push(wide);
	const first = wide.ordered().nextGroup();
	await fx.status();
	const range = await fx.fetch();
	expect(range.request.type).toMatchObject({ filter: { startGroup: 1n, endGroup: 4n } });

	const fetched = track.fetchGroup(1n);
	const second = track.fetchGroup(2n);
	await range.stream.writer.u53(RequestError.id);
	await new RequestError({ errorCode: 0x03, reasonPhrase: "single groups only" }).encode(
		range.stream.writer,
		version,
	);
	for (const key of [1n, 2n]) {
		const { stream, request } = await fx.fetch();
		expect(request.type).toMatchObject({ filter: { startGroup: key, endGroup: key } });
		await fx.answer(stream, key);
		await fx.data(request.requestId, [key]);
		stream.writer.close();
	}
	const groups = await Promise.all([fetched, second]);
	fx.readers.push(...groups);
	expect(await payloads(groups[0])).toEqual(["1a", "", "1c"]);
	expect(await payloads(groups[1])).toEqual(["2a", "", "2c"]);
	const shared = await first;
	expect(shared?.start).toBe(1n);
	shared?.close();
});

test("FETCH resumes at the rider's frame even when Object IDs skip ticks", async () => {
	const version = Version.DRAFT_23;
	await checkFlight(async (fill, track) => {
		const fetch = new RangeFetch({
			fill,
			track,
			first: 2n,
			last: 2n,
			version,
			timescale: Timescale.MILLI,
			requireGroupEnd: false,
		});
		const bytes = await Writer.collect(version, async (writer) => {
			for (let i = 0; i < 5; i++) {
				const payload = new TextEncoder().encode(`c${i}`);
				await new FetchFrame({ payload, priority: 0, tie: BigInt(i * 3) }).encode(
					writer,
					{ group: 2n, first: i === 0, object: i * 3, previousObject: (i - 1) * 3 },
					version,
				);
			}
		});
		await fetch.receive(new Reader(undefined, bytes, version));
	}, Timescale.MILLI);
});
