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

// Chromium's cellular-step readings after the 2 Mbps to 500 kbps cut. Each tuple is the elapsed
// milliseconds, estimate in kbps, RTT in milliseconds, newly acknowledged bytes, and bytes owed.
const DROP = [
	[100, 2109, 84, 23356, 31673],
	[102, 2109, 84, 23607, 29429],
	[99, 2109, 101, 20942, 36072],
	[100, 2109, 122, 24192, 40205],
	[102, 2109, 127, 23348, 33639],
	[101, 2110, 158, 24238, 47244],
	[100, 2110, 152, 22848, 42798],
	[100, 2110, 188, 20528, 42204],
	[100, 2110, 182, 23588, 36633],
	[101, 2109, 157, 24589, 25867],
	[100, 2110, 148, 16415, 63323],
	[101, 2110, 163, 7296, 62788],
	[100, 2110, 212, 5885, 120050],
	[102, 2110, 242, 4864, 126264],
	[100, 2110, 283, 4864, 129241],
	[101, 2110, 390, 5746, 128382],
	[100, 2110, 472, 393, 86345],
	[101, 2110, 494, 358, 90859],
	[100, 2110, 506, 1219, 99269],
	[101, 2110, 503, 463, 102736],
	[100, 2110, 504, 219, 102921],
	[103, 2110, 514, 115, 106838],
	[101, 2110, 513, 1522, 105791],
	[99, 2110, 519, 2436, 103727],
	[100, 2110, 518, 301, 103918],
	[102, 2110, 515, 490, 108891],
	[98, 2110, 516, 303, 108987],
	[100, 2110, 513, 195, 109188],
	[100, 2110, 513, 2758, 106865],
	[102, 2110, 487, 943, 106405],
	[99, 2110, 491, 153, 106712],
	[101, 1477, 433, 5025, 102092],
	[100, 1477, 395, 7291, 95195],
	[100, 1477, 366, 39338, 63718],
	[105, 1477, 361, 21226, 49471],
	[98, 1477, 343, 8506, 48732],
	[100, 1477, 328, 4868, 50517],
	[100, 1477, 313, 8280, 48596],
	[100, 1477, 306, 2499, 42762],
	[103, 1477, 300, 7203, 43343],
	[107, 1477, 294, 6046, 44150],
	[96, 1477, 288, 4861, 47688],
	[105, 1477, 282, 7274, 43334],
	[96, 1477, 280, 4843, 42185],
	[100, 1477, 283, 4839, 40991],
	[100, 1477, 285, 7280, 37147],
	[102, 1477, 284, 6063, 33871],
	[100, 1477, 280, 4842, 31964],
	[100, 1477, 279, 4846, 24333],
	[101, 1477, 283, 7275, 20426],
	[100, 1477, 284, 4853, 18871],
	[100, 1477, 286, 7273, 17818],
	[101, 1477, 287, 4853, 15329],
	[100, 1477, 287, 6745, 11384],
	[100, 1477, 244, 6529, 6119],
	[101, 1477, 195, 4679, 5386],
	[100, 1477, 147, 4111, 3382],
	[100, 1477, 67, 4447, 6313],
	[100, 1477, 79, 6313, 6498],
	[100, 1477, 96, 4237, 7245],
	[101, 1477, 113, 5709, 8337],
	[100, 2110, 124, 5962, 6797],
	[100, 2110, 137, 4783, 8078],
];

test("a reset clears the traced page backlog before a 500 kbps link could send it", async () => {
	const egress = new Egress();
	const stream = new Fake(0, 0);
	egress.add(stream);
	let delivered = 0;
	for (const [, , , acknowledged, outstanding] of DROP) {
		delivered += acknowledged;
		stream.written = delivered + outstanding;
		stream.out = delivered;
		await egress.read();
	}
	const before = await egress.read();
	if (!before) throw new Error("expected transport counters");
	expect(before.outstanding).toBe(8_078);
	const slowLinkMs = (before.outstanding * 8 * 1000) / 500_000;
	expect(slowLinkMs).toBeGreaterThan(100);
	stream.out = delivered;
	egress.drop(stream);
	await yieldNow();
	expect(await egress.read()).toEqual({ delivered, outstanding: 0 });
});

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
	// Most of the group is still in the page, while the prefix has crossed the congestion window.
	const stream = new Fake(100_000, 20_000);
	egress.add(stream);
	expect(await egress.read()).toEqual({ delivered: 20_000, outstanding: 80_000 });
	stream.out = 30_000;
	egress.drop(stream);
	await yieldNow();
	expect(await egress.read()).toEqual({ delivered: 30_000, outstanding: 0 });
});

test("a transport that cannot tell reads as unknown rather than as an empty queue", async () => {
	const egress = new Egress();
	egress.add(new Fake(10, undefined));
	expect(await egress.read()).toBeUndefined();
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
