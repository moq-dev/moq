import { expect, test } from "bun:test";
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
import { ALPN_06, ALPN_07_WIP } from "./version.ts";

for (const downstream of [ALPN_06, ALPN_07_WIP]) {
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
			const announcements = consume.routes();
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
			expect((await remote.info()).compression).toBe(downstream === ALPN_07_WIP ? "deflate" : "none");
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
