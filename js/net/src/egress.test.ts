import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Budget } from "./connection/budget.ts";
import { CUT, readings, SWELL } from "./connection/drop.test-util.ts";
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

/** Every budget the trace leaves, and the ticks it was cut at for a backlog, which `reset` drops as a session does. */
async function replay(reset: boolean) {
	const egress = new Egress();
	const budget = new Budget();
	const rates: number[] = [];
	const cuts: number[] = [];
	let group = new Fake(0, 0);
	egress.add(group);
	// A replacement group is acknowledged as fast as the link took bytes, so it never owes any.
	let abandoned = false;
	for (const [tick, { at, estimate, rtt, egress: owed, acknowledged }] of readings.entries()) {
		group.out = (group.out ?? 0) + acknowledged;
		group.written = group.out + (abandoned ? 0 : owed.outstanding);
		const before = budget.cuts;
		rates.push(budget.next({ at, estimate, rtt, egress: await egress.read() }));
		if (budget.cuts === before) continue;
		cuts.push(tick);
		if (!reset) continue;
		egress.drop(group);
		await yieldNow();
		abandoned = true;
		group = new Fake(0, 0);
		egress.add(group);
	}
	return { rates, cuts };
}

test("a traced uplink drop stalls at the least while its backlog stands", async () => {
	const { rates, cuts } = await replay(false);
	expect(cuts[0]).toBe(CUT);
	expect(cuts.length).toBeGreaterThan(1);
	expect(rates.slice(20, 57)).toEqual(new Array(37).fill(64_000));
});

test("resetting the backlog at the first cut of a traced uplink drop recovers under the new link rate", async () => {
	const { rates, cuts } = await replay(true);
	// The round trip alone lowered the budget first, which says nothing of what is queued here.
	expect(rates[SWELL]).toBeLessThan(rates[SWELL - 1]);
	expect(cuts).toEqual([CUT]);
	expect(rates[CUT + 1]).toBeCloseTo(387_000, -4);
	expect(Math.min(...rates.slice(CUT + 1))).toBe(rates[CUT + 1]);
	expect(rates[CUT + 1]).toBeLessThan(500_000);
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
