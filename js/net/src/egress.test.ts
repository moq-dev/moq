import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Egress, egressOf } from "./egress.ts";
import { ALPN_06, Version } from "./lite/version.ts";
import { createMockTransportPair, manual } from "./mock.ts";
import { Stream, Writer } from "./stream.ts";

/** A stream whose peer acknowledged `out` of what was `written` to it. */
class Fake {
	reads = 0;
	written: number;
	out: number | undefined;
	constructor(written: number, out: number | undefined) {
		this.written = written;
		this.out = out;
	}
	async delivered() {
		this.reads++;
		return this.out;
	}
}

test("sums what every open stream delivered and still owes", async () => {
	const egress = new Egress();
	const video = new Fake(1_000, 400);
	const audio = new Fake(50, 50);
	egress.add(video);
	egress.add(audio);
	expect(await egress.read()).toEqual({ delivered: 450, outstanding: 600 });

	video.out = 900;
	expect(await egress.read()).toEqual({ delivered: 950, outstanding: 100 });
});

test("a stream with nothing new costs no call into the transport", async () => {
	const egress = new Egress();
	const stream = new Fake(50, 50);
	egress.add(stream);
	await egress.read();
	await egress.read();
	expect(stream.reads).toBe(1);

	stream.written = 80;
	expect(await egress.read()).toEqual({ delivered: 50, outstanding: 30 });
});

test("a finished stream delivered everything, even between two readings", async () => {
	const egress = new Egress();
	const stream = new Fake(500, 0);
	egress.add(stream);
	egress.finish(stream);
	expect(await egress.read()).toEqual({ delivered: 500, outstanding: 0 });
	expect(stream.reads).toBe(0);
});

test("a reset stream keeps what it delivered and owes nothing", async () => {
	const egress = new Egress();
	const stream = new Fake(1_000, 300);
	egress.add(stream);
	expect(await egress.read()).toEqual({ delivered: 300, outstanding: 700 });
	stream.out = 450;
	egress.drop(stream);
	await yieldNow();
	expect(await egress.read()).toEqual({ delivered: 450, outstanding: 0 });
});

test("a transport that cannot tell reads as unknown rather than as an empty queue", async () => {
	const egress = new Egress();
	egress.add(new Fake(10, undefined));
	expect(await egress.read()).toBeUndefined();

	const refuses = new Egress();
	// Firefox has the method, but rejects it.
	refuses.add({ written: 10, delivered: () => Promise.reject(new Error("not supported")) });
	expect(await refuses.read()).toBeUndefined();
});

test("a session's groups are counted until they are delivered", async () => {
	const { client } = createMockTransportPair(ALPN_06);
	let acknowledged = 0;
	const create = client.createUnidirectionalStream.bind(client);
	client.createUnidirectionalStream = async (options) =>
		Object.assign(await create(options), { getStats: async () => ({ bytesAcknowledged: acknowledged }) }) as never;
	const never = new Promise<never>(() => {});
	const open = () =>
		Writer.tryOpen(client, { version: Version.DRAFT_06, cancel: never, group: true }) as Promise<Writer>;

	const group = await open();
	await group.write(new Uint8Array(100));
	acknowledged = 40;
	expect(await egressOf(client).read()).toEqual({ delivered: 40, outstanding: 60 });

	group.close();
	await group.closed;
	expect(await egressOf(client).read()).toEqual({ delivered: 100, outstanding: 0 });

	const late = await open();
	await late.write(new Uint8Array(100));
	acknowledged = 10;
	late.reset(new Error("too old"));
	await yieldNow();
	expect(await egressOf(client).read()).toEqual({ delivered: 110, outstanding: 0 });
	client.close();
});

test("a fetch answered on the peer's stream counts too", async () => {
	using _clock = manual();
	const writable = Object.assign(new WritableStream(), { getStats: async () => ({ bytesAcknowledged: 30 }) });
	const quic = {
		incomingBidirectionalStreams: new ReadableStream({
			start: (controller) => controller.enqueue({ readable: new ReadableStream(), writable }),
		}),
	} as never;
	const fetch = await Stream.accept(quic, Version.DRAFT_06);
	await fetch?.writer.write(new Uint8Array(100));
	expect(await egressOf(quic).read()).toEqual({ delivered: 30, outstanding: 70 });
});
