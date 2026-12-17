/** Replay a buffered lite-07 listing through the session, forwarding and a fresh origin. */
import { yieldNow } from "@moq/clock";
import { forwardAnnounced } from "../src/connection/forward.ts";
import * as Identity from "../src/identity.ts";
import { type AnnounceBroadcast, encodeAnnounceBroadcast, ownClaim } from "../src/lite/announce.ts";
import { Connection } from "../src/lite/connection.ts";
import { DataType } from "../src/lite/stream.ts";
import { ALPN_07, Version } from "../src/lite/version.ts";
import { createMockTransportPair } from "../src/mock.ts";
import { Producer } from "../src/origin.ts";
import * as Path from "../src/path.ts";
import { Writer } from "../src/stream.ts";

const version = Version.DRAFT_07;

export async function prepare(count: number, live: AnnounceBroadcast[] = []) {
	const bytes = await Writer.collect(version, async (w) => {
		await encodeAnnounceBroadcast(w, { status: "ok" }, version);
		for (let i = 0; i < count; i++) {
			await encodeAnnounceBroadcast(
				w,
				{
					status: "start",
					suffix: Path.from(`room/${i}`),
					identity: Identity.parse(`source-${i}`),
					claim: ownClaim(0n),
				},
				version,
			);
		}
		await encodeAnnounceBroadcast(w, { status: "synced", prefix: 0n }, version);
		for (const message of live) await encodeAnnounceBroadcast(w, message, version);
	});
	const pair = createMockTransportPair(ALPN_07);
	const origin = new Producer();
	const connection = new Connection({ url: new URL("https://relay.example/"), quic: pair.client, version, cost: 1n });
	forwardAnnounced(connection, origin);
	const listing = origin.announced();
	const writer = await Writer.open(pair.server, { version });
	await writer.u53(DataType.Announce);
	await yieldNow();
	return {
		listing,
		async run() {
			const start = performance.now();
			await writer.write(bytes);
			for (let i = 0; i < count; i++) {
				const event = await listing.next();
				if (event?.kind !== "present" || event.prefix !== `room/${i}` || listing.synced.peek())
					throw new Error(`bad listing at ${i}`);
			}
			const pending = listing.next().then((event) => {
				if (!listing.synced.peek()) throw new Error("live event before sync");
				return event;
			});
			if (!listing.synced.peek()) await listing.synced.changed();
			if (!listing.synced.peek() || listing.closed.peek() !== undefined) throw new Error("not synced");
			const ms = performance.now() - start;
			return { ms, count, pending };
		},
		close() {
			listing.close();
			connection.abort();
			origin.close();
		},
	};
}
