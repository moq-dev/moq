import { afterEach, expect, mock, onTestFinished, spyOn, test } from "bun:test";
import { Duration, timeout } from "@moq/clock";
import { useManualClock } from "../clock.test-util.ts";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { Retry, retry, SessionCode, StreamCode, StreamError } from "../error.ts";
import { createMockTransportPair, frameText, textFrame } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Reader, Writer } from "../stream.ts";
import { Timescale, Timestamp } from "../time.ts";
import { wireOf } from "../wire.ts";
import { TrackAliases } from "./aliases.ts";
import { FetchOk } from "./fetch.ts";
import * as Ietf from "./index.ts";
import * as Message from "./message.ts";
import { PublishDone, PublishDoneStatus } from "./publish.ts";
import { Publisher } from "./publisher.ts";
import { SubscribeOk } from "./subscribe.ts";
import { Subscriber } from "./subscriber.ts";

const url = new URL("https://localhost:4443/test");

const manual = useManualClock();
afterEach(() => mock.restore());

test("IETF bidi handlers preserve a StreamError reset code", async () => {
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ transport: pair.server, url }),
	]);
	spyOn(console, "error").mockImplementation(() => {});
	onTestFinished(() => {
		client.abort();
		server.abort();
	});

	const raw = await pair.client.createBidirectionalStream();
	const reader = new Reader(raw.readable, undefined, Ietf.Version.DRAFT_18);
	const writer = new Writer(raw.writable, Ietf.Version.DRAFT_18);
	writer.reset(new StreamError(StreamCode.GoingAway, { message: "test reset" }));

	await expect(reader.done()).rejects.toMatchObject({ code: StreamCode.GoingAway });
});

test("a fatal IETF close aborts received tracks", async () => {
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client, publish: origin.consume() }),
		accept({ transport: pair.server, url }),
	]);
	spyOn(console, "error").mockImplementation(() => {});
	onTestFinished(() => {
		origin.close();
		client.abort();
		server.abort();
	});

	const broadcast = origin.route(Path.from("test")).broadcast;
	const serving = (async () => {
		const request = await wireOf(broadcast).requested();
		if (!request) throw new Error("expected subscription");
		request.accept({ timescale: Timescale.MILLI });
	})();

	const remote = wireOf(server).consume(Path.from("test"));
	const track = remote.track("video").subscribe().ordered();
	const reading = track.readFrame();
	await serving;
	await track.info();

	const raw = await pair.client.createBidirectionalStream();
	const writer = new Writer(raw.writable, Ietf.Version.DRAFT_18);
	await writer.u62(0xffffn);
	writer.close();

	await expect(reading).rejects.toMatchObject({
		name: "Session",
		code: SessionCode.ProtocolViolation,
		cause: { name: "ProtocolViolation" },
	});
	expect(retry(await track.closed)).toBe(Retry.Same);
	remote.close();
});

test("closing before a draft-18 joining FETCH head arrives releases the subscription", async () => {
	const clock = manual();
	const version = Ietf.Version.DRAFT_18;
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
	const answered = Promise.withResolvers<void>();
	const ended = Promise.withResolvers<void>();
	spyOn(Publisher.prototype, "runSubscribe").mockImplementation(async (msg, stream) => {
		const ok = new SubscribeOk({ trackAlias: msg.requestId, largest: { groupId: 1n, objectId: 0n } });
		await Message.write(stream.writer, SubscribeOk.id, ok, version);
		await answered.promise;
		const done = new PublishDone({ statusCode: PublishDoneStatus.TRACK_ENDED, reasonPhrase: "" });
		await Message.write(stream.writer, PublishDone.id, done, version);
		stream.writer.close();
		ended.resolve();
	});
	spyOn(Publisher.prototype, "runFetch").mockImplementation(async (_, stream) => {
		const ok = new FetchOk({ endOfTrack: true, endLocation: { group: 1n, object: 1n } });
		await Message.write(stream.writer, FetchOk.id, ok, version);
		stream.writer.close();
		answered.resolve();
	});
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ url, transport: pair.server }),
	]);
	const remote = wireOf(client).consume(Path.from("room"));
	const track = remote.track("video").subscribe().ordered();
	try {
		await track.info();
		await ended.promise;
		await clock.advance(Duration.ZERO);
		expect(track.closed.peek()).toBeUndefined();
		server.abort();
		await client.closed;
		await clock.advance(Duration.ZERO);
		expect(track.closed.peek()).toMatchObject({ name: "Session", code: SessionCode.Cancel });
	} finally {
		track.close();
		remote.close();
		client.abort();
		server.abort();
	}
});

test("teardown rejects missing aliases and keeps bindings for buffered groups", async () => {
	const aliases = new TrackAliases<string>();
	aliases.set(1n, "bound", { broadcast: "room", name: "video" });
	const pending = aliases.get(2n);
	const closed = new Error("session closed");
	aliases.close(closed);
	aliases.close(closed);
	await expect(pending).rejects.toBe(closed);
	await expect(aliases.get(3n)).rejects.toBe(closed);
	expect(await aliases.get(1n)).toBe("bound");
});

test("an IETF close ends the grace for an unknown stream count", async () => {
	const clock = manual();
	const version = Ietf.Version.DRAFT_18;
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
	const ended = Promise.withResolvers<void>();
	spyOn(Publisher.prototype, "runSubscribe").mockImplementation(async (msg, stream) => {
		await Message.write(stream.writer, SubscribeOk.id, new SubscribeOk({ trackAlias: msg.requestId }), version);
		const done = new PublishDone({ statusCode: PublishDoneStatus.TRACK_ENDED, reasonPhrase: "" });
		await Message.write(stream.writer, PublishDone.id, done, version);
		stream.writer.close();
		ended.resolve();
	});
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ url, transport: pair.server }),
	]);
	const remote = wireOf(client).consume(Path.from("room"));
	const track = remote.track("video").subscribe().ordered();
	try {
		await track.info();
		await ended.promise;
		await clock.advance(Duration.ZERO);
		expect(track.closed.peek()).toBeUndefined();
		server.abort();
		await client.closed;
		await clock.advance(Duration.ZERO);
		expect(track.closed.peek()).toBeNull();
	} finally {
		track.close();
		remote.close();
		client.abort();
		server.abort();
	}
});

test("a track ending without END_OF_TRACK ends its readers", async () => {
	const clock = manual();
	const version = Ietf.Version.DRAFT_18;
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
	spyOn(Publisher.prototype, "runSubscribe").mockImplementation(async (msg, stream) => {
		await Message.write(stream.writer, SubscribeOk.id, new SubscribeOk({ trackAlias: msg.requestId }), version);
		const done = new PublishDone({ statusCode: PublishDoneStatus.TRACK_ENDED, reasonPhrase: "" });
		await Message.write(stream.writer, PublishDone.id, done, version);
		stream.writer.close();
	});
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ url, transport: pair.server }),
	]);
	const remote = wireOf(client).consume(Path.from("room"));
	const track = remote.track("video").subscribe().ordered();
	try {
		// Past the grace for the stream count it never gave, with the session still open.
		expect(await clock.drive(timeout(Duration.secs(60), track.nextGroup()))).toBeUndefined();
	} finally {
		track.close();
		remote.close();
		client.abort();
		server.abort();
	}
});

test("closing waits for both buffered joining FETCH heads", async () => {
	const clock = manual();
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ url, transport: pair.server, publish: origin.consume() }),
	]);
	const broadcast = origin.route(Path.from("room")).broadcast;
	const remote = wireOf(client).consume(Path.from("room"));
	const buffered = Promise.withResolvers<void>();
	const first = Promise.withResolvers<void>();
	const second = Promise.withResolvers<void>();
	const handle = Subscriber.prototype.handleFetch;
	let received = 0;
	spyOn(Subscriber.prototype, "handleFetch").mockImplementation(async function (this: Subscriber, stream) {
		const bytes = await stream.readAll();
		const resume = ++received === 1 ? first : second;
		if (received === 2) buffered.resolve();
		await resume.promise;
		await handle.call(this, new Reader(undefined, bytes, Ietf.Version.DRAFT_18));
	});
	const tracks = ["audio", "video"].map((name) => {
		const producer = defined(broadcast.createTrack(name, { timescale: Timescale.MILLI }));
		producer.appendGroup(textFrame(name, Timestamp.fromMillis(0))).finish();
		return { name, producer, track: remote.track(name).subscribe().ordered() };
	});
	try {
		await buffered.promise;
		for (const { producer } of tracks) producer.finish();
		await clock.advance(Duration.ZERO);
		server.abort();
		await client.closed;
		await clock.advance(Duration.ZERO);
		first.resolve();
		await clock.advance(Duration.ZERO);
		second.resolve();
		for (const { name, track } of tracks) {
			expect(await track.readFrame().then(frameText)).toBe(name);
			expect(await track.readFrame()).toBeUndefined();
			expect(await track.closed).toBeNull();
		}
	} finally {
		first.resolve();
		second.resolve();
		for (const { producer, track } of tracks) {
			track.close();
			producer.close();
		}
		remote.close();
		client.abort();
		server.abort();
		broadcast.close();
		origin.close();
	}
});

test.each([false, true])("an IETF peer close drains an overtaken group (missing FETCH head: %p)", async (missing) => {
	const clock = manual();
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ url, transport: pair.server, publish: origin.consume() }),
	]);
	const broadcast = origin.route(Path.from("room")).broadcast;
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const answered = Promise.withResolvers<void>();
	if (missing) {
		producer.appendGroup(textFrame("head", Timestamp.fromMillis(0))).finish();
		spyOn(Publisher.prototype, "runFetch").mockImplementation(async (_, stream) => {
			const ok = new FetchOk({ endOfTrack: false, endLocation: { group: 0n, object: 1n } });
			await Message.write(stream.writer, FetchOk.id, ok, Ietf.Version.DRAFT_18);
			stream.writer.close();
			answered.resolve();
		});
	}
	const remote = wireOf(client).consume(Path.from("room"));
	const track = remote.track("video").subscribe().ordered();
	// As on QMux, the final stream's bytes and FIN are already here when the peer
	// closes. Hold the decoder until all reactions to that close have run.
	const buffered = Promise.withResolvers<void>();
	const resume = Promise.withResolvers<void>();
	const handle = Subscriber.prototype.handleGroup;
	spyOn(Subscriber.prototype, "handleGroup").mockImplementation(async function (this: Subscriber, group, stream) {
		const bytes = await stream.readAll();
		buffered.resolve();
		await resume.promise;
		await handle.call(this, group, new Reader(undefined, bytes, Ietf.Version.DRAFT_18));
	});
	try {
		await track.info();
		if (missing) await answered.promise;
		producer.appendGroup(textFrame("last", Timestamp.fromMillis(1))).finish();
		producer.finish();
		producer.close();
		await buffered.promise;
		// Let PUBLISH_DONE reach the subscriber ahead of the group.
		await clock.advance(Duration.ZERO);
		server.abort();
		await client.closed;
		await clock.advance(Duration.ZERO);
		expect(track.closed.peek()).toBeUndefined();
		resume.resolve();
		expect(await track.readFrame().then(frameText)).toBe("last");
		// The final group carries END_OF_TRACK even if the earlier head never arrived.
		expect(await track.readFrame()).toBeUndefined();
		expect(await track.closed).toBeNull();
	} finally {
		resume.resolve();
		track.close();
		remote.close();
		client.abort();
		server.abort();
		broadcast.close();
		origin.close();
	}
});
