import { expect, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Producer as BroadcastProducer } from "./broadcast.ts";
import { defined } from "./defined.test-util.ts";
import { ProtocolViolation, SessionCode, StreamCode } from "./error.ts";
import { hooks } from "./internal.ts";
import { Connection } from "./lite/connection.ts";
import { DataType } from "./lite/stream.ts";
import { ALPN_06, Version } from "./lite/version.ts";
import { createMockTransportPair, frameText, textFrame } from "./mock.ts";
import { Producer as OriginProducer } from "./origin.ts";
import * as Path from "./path.ts";
import { Writer } from "./stream.ts";
import { Timescale, Timestamp } from "./time.ts";
import { Producer as TrackProducer } from "./track.ts";
import { wireOf } from "./wire.ts";

for (const release of [false, true]) {
	test(`${release ? "releasing" : "closing"} a track preserves finished groups and aborts its unfinished tail`, async () => {
		const producer = new TrackProducer("video", { timescale: Timescale.MILLI });
		const complete = hooks.appendNext(producer);
		complete.writeFrame(textFrame("complete", Timestamp.fromMillis(0)));
		complete.finish();
		const tail = hooks.appendNext(producer);
		tail.writeFrame(textFrame("prefix", Timestamp.fromMillis(1)));
		const finished = complete.consume();
		const unfinished = tail.consume();
		producer.finish();
		try {
			if (release) hooks.releaseTrack(producer);
			else producer.close();
			expect(await finished.readFrame().then(frameText)).toBe("complete");
			expect(await finished.readFrame()).toBeUndefined();
			expect(await unfinished.readFrame().then(frameText)).toBe("prefix");
			await expect(unfinished.readFrame()).rejects.toMatchObject({ code: StreamCode.Cancel });
		} finally {
			finished.close();
			unfinished.close();
			producer.close();
		}
	});
}

test("dropping a createTrack ends held groups and the track reader", async () => {
	for (const replace of [false, true]) {
		const clock = new Manual();
		const installed = clock.install();
		const origin = new OriginProducer();
		const route = origin.route(Path.from("room"));
		const following = origin.follow(Path.from("room"));
		let replacement: TrackProducer | undefined;
		try {
			const old = defined(route.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
			await yieldNow();
			const consumer = following.active.peek();
			if (!consumer) throw new Error("expected followed broadcast");
			const reader = consumer.track("video").subscribe().ordered();
			await yieldNow();
			old.appendGroup(textFrame("old", Timestamp.fromMillis(1000)));
			const group = await reader.nextGroup();
			if (!group) throw new Error("expected open group");
			expect(await group.readFrame().then(frameText)).toBe("old");
			const frame = group.readFrame().then(
				() => undefined,
				(error: unknown) => error as Error,
			);
			const next = reader.nextGroup().then(
				() => undefined,
				(error: unknown) => error as Error,
			);
			old.close();
			await clock.advance(Duration.ZERO);
			await yieldNow();
			if (replace) {
				replacement = defined(route.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
				replacement.appendGroup(textFrame("new", Timestamp.fromMillis(2000))).finish();
			}
			const error = old.closed.peek();
			if (!(error instanceof Error)) throw new Error("expected dropped track error");
			expect(await frame).toBe(error);
			expect(await next).toBe(error);
			reader.close();
		} finally {
			following.close();
			replacement?.close();
			route.broadcast.close();
			origin.close();
			installed.close();
		}
	}
});

test("an unanswered track request is refused with the dropped producer's error", async () => {
	const broadcast = new BroadcastProducer();
	const requested = wireOf(broadcast).requested();
	const track = broadcast.track("absent").subscribe();
	await requested;
	const info = track.info();
	broadcast.close();
	try {
		await expect(info).rejects.toMatchObject({ code: StreamCode.Internal });
		expect(await track.closed).toMatchObject({ code: StreamCode.Internal });
	} finally {
		track.close();
	}
});

test("a lite protocol violation reaches the subscribed track and its open group", async () => {
	const pair = createMockTransportPair(ALPN_06);
	const origin = new OriginProducer();
	const publication = origin.route(Path.from("room"));
	const producer = defined(publication.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	hooks.appendNext(producer).writeFrame(textFrame("prefix"));
	const url = new URL("https://example.com");
	const client = new Connection({ url, quic: pair.client, version: Version.DRAFT_06 });
	const server = new Connection({
		url,
		quic: pair.server,
		version: Version.DRAFT_06,
		publish: origin.consume(),
		client: false,
	});
	const broadcast = wireOf(client).consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	const group = await track.recvGroup();
	try {
		expect(await group?.readFrame().then(frameText)).toBe("prefix");
		const duplicate = await Writer.open(pair.server, { version: Version.DRAFT_06 });
		await duplicate.u53(DataType.Setup);
		expect((await pair.client.closed).closeCode).toBe(SessionCode.ProtocolViolation);
		expect(await track.closed).toBeInstanceOf(ProtocolViolation);
		await expect(group?.readFrame()).rejects.toBeInstanceOf(ProtocolViolation);
	} finally {
		group?.close();
		track.close();
		broadcast.close();
		client.abort();
		server.abort();
		publication.broadcast.close();
		origin.close();
	}
});
