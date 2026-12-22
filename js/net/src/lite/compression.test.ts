import { expect, onTestFinished, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { accept } from "../connection/accept.ts";
import { connect } from "../connection/connect.ts";
import { defined } from "../defined.test-util.ts";
import { hooks } from "../internal.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer } from "../origin.ts";
import * as Path from "../path.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timestamp } from "../time.ts";
import { ALPN_06, ALPN_07 } from "./version.ts";

for (const downstream of [ALPN_06, ALPN_07]) {
	test(`compressed publishing on ${downstream}, FETCH and independent datagrams`, async () => {
		const clock = new Manual();
		const installed = clock.install();
		const source = new Producer();
		const destination = new Producer();
		const broadcastRoute = source.route(Path.from("compressed"), { hidden: true });
		const broadcast = broadcastRoute.broadcast;
		const datagrams = defined(broadcast.createDatagrams("data"));
		const track = defined(broadcast.createTrack("data", { compression: "deflate" }));
		broadcastRoute.announce();
		const peers: { abort(): void }[] = [];
		async function link(publish: Producer, consume: Producer, alpn: string) {
			const pair = createMockTransportPair(alpn);
			const url = new URL("https://localhost/compressed");
			peers.push(
				...(await Promise.all([
					connect({ url, transport: pair.client, consume }),
					accept({ url, transport: pair.server, publish: publish.consume() }),
				])),
			);
			const announcements = consume.wireRoutes();
			try {
				while ((await announcements.next())?.kind !== "start") {}
			} finally {
				announcements.close();
			}
		}
		try {
			await link(source, destination, downstream);
			const request = destination.request(Path.from("compressed"));
			const active = await request.broadcast();
			const remote = active.track("data");
			expect((await remote.info()).compression).toBe(downstream === ALPN_07 ? "deflate" : "none");
			const reader = remote.subscribe(withMax({ delay: { max: Duration.millis(1000) } }));
			const group = hooks.appendNext(track);
			const payloads = [new Uint8Array(4096).fill(7), new Uint8Array(), new Uint8Array(4096).fill(7)];
			for (const payload of payloads) group.writeFrame({ payload, timestamp: Timestamp.unscaled(group.start) });
			group.finish();
			const received = await reader.recvGroup();
			if (!received) throw new Error("missing group");
			expect(received.start).toBe(0n);
			for (const payload of payloads) expect((await received.readFrame())?.payload).toEqual(payload);
			expect(await received.readFrame()).toBeUndefined();
			const fetched = await remote.fetchGroup(0n);
			for (const payload of payloads) expect((await fetched.readFrame())?.payload).toEqual(payload);
			expect(await fetched.readFrame()).toBeUndefined();
			// Datagram payloads stay plain beside the compressed stream track.
			const unreliable = active.datagrams("data");
			await unreliable.info();
			while (datagrams.priority.peek() === undefined) await datagrams.priority.changed();
			for (const [i, payload] of [new Uint8Array(100).fill(4), new Uint8Array(100).fill(8)].entries()) {
				datagrams.write({ timestamp: Timestamp.unscaled(i), payload: payload });
				expect((await unreliable.recv())?.payload).toEqual(payload);
			}
			unreliable.close();
			reader.close();
			fetched.close();
			received?.close();
			request.close();
		} finally {
			for (const origin of [source, destination]) origin.close();
			for (const peer of peers) peer.abort();
			await clock.advance(Duration.ZERO);
			installed.close();
		}
	});
}

/** `payload` as a DEFLATE slice of non-final stored blocks of `block` bytes, as an encoder that cannot shrink it emits. */
function stored(payload: Uint8Array, block: number): Uint8Array {
	const blocks = Math.ceil(payload.length / block);
	const out = new Uint8Array(payload.length + 5 * blocks);
	let at = 0;
	for (let start = 0; start < payload.length; start += block) {
		const len = Math.min(block, payload.length - start);
		out.set([0, len & 0xff, len >> 8, ~len & 0xff, (~len >> 8) & 0xff], at);
		out.set(payload.subarray(start, start + len), at + 5);
		at += 5 + len;
	}
	return out;
}

// A frame at the plain cap that DEFLATE cannot shrink is a slice past the cap, which a peer still
// takes: lite-07 forwards the slice as received, and lite-06 gets it inflated. The slice is built
// from stored blocks, as zlib emits for noise, since deflating 32 MiB here would take seconds.
test("a compressed frame at the cap whose slice passes it crosses lite-06 and lite-07", async () => {
	onTestFinished(new Manual().install().close);
	const MAX = 32 * 1024 * 1024;
	const plain = new Uint8Array(MAX);
	plain.set(Uint8Array.from({ length: 251 }, (_, index) => index));
	for (let length = 251; length < plain.length; length *= 2) {
		plain.copyWithin(length, 0, length);
	}
	// zlib's stored blocks at its default memory level: 16 KiB each.
	const slice = stored(plain, 16 * 1024);
	expect(slice.length).toBeGreaterThan(MAX);
	for (const downstream of [ALPN_06, ALPN_07]) {
		const source = new Producer();
		const destination = new Producer();
		const route = source.route(Path.from("compressed"), { hidden: true });
		const track = defined(route.broadcast.createTrack("data", { compression: "deflate" }));
		route.announce();
		const pair = createMockTransportPair(downstream);
		const url = new URL("https://localhost/compressed");
		const peers = await Promise.all([
			connect({ url, transport: pair.client, consume: destination }),
			accept({ url, transport: pair.server, publish: source.consume() }),
		]);
		try {
			const active = await destination.request(Path.from("compressed")).broadcast();
			const reader = active.track("data").subscribe();
			const group = hooks.appendNext(track);
			hooks.writeGroupFrame(group, { payload: slice, timestamp: Timestamp.unscaled(group.start) }, MAX);
			group.finish();
			const received = defined(await reader.recvGroup());
			const frame = defined(await received.readFrame());
			expect(frame.payload.length).toBe(MAX);
			expect(Buffer.compare(frame.payload, plain)).toBe(0);
			expect(await received.readFrame()).toBeUndefined();
			received.close();
			reader.close();
		} finally {
			for (const origin of [source, destination]) origin.close();
			for (const peer of peers) peer.abort();
		}
	}
});
