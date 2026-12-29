import { Duration } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import * as Moq from "@moq/net";
import { accept, connect } from "../../net/src/connection/index.ts";
import { ALPN_07 } from "../../net/src/lite/index.ts";
import { createMockTransportPair } from "../../net/src/mock.ts";
import { lines } from "../../net/src/open.ts";
import { wireOf } from "../../net/src/wire.ts";

const url = new URL("https://localhost:4443/test");
const path = Moq.Path.from("room");

/**
 * How a reader reaches the track: off its session directly, through its own origin, or with a relay
 * between the two. A reset is of the stream the relay sends, or the one it receives.
 */
export type Via = "session" | "origin" | "relay" | "relay upstream";

/** A reader as {@link lossy} drives it. */
export interface Reader<T> {
	next(): Promise<T | undefined>;
	close(): void;
}

/** Read a track across mock sessions whose open group streams can be reset. */
export async function lossy<R extends Reader<T>, T>(
	clock: Manual,
	{ via, info, open }: { via: Via; info?: Moq.Track.InfoInit; open: (track: Moq.Track.Consumer) => R },
) {
	const source = new Moq.Origin.Producer();
	const viewer = new Moq.Origin.Producer();
	const track = source.route(path).broadcast.createTrack("state", {
		timescale: Moq.Time.Timescale.MILLI,
		refresh: { ratio: 8 },
		...info,
	});
	if (!track) throw new Error("no track");

	const last = createMockTransportPair(ALPN_07);
	const links = [last];
	const sessions: { abort(): void }[] = [];
	let serving = source;
	if (via.startsWith("relay")) {
		const first = createMockTransportPair(ALPN_07);
		links.unshift(first);
		const [ingest, publisher] = await Promise.all([
			connect({ url, transport: first.client }),
			accept({ url, transport: first.server, publish: source.consume() }),
		]);
		sessions.push(ingest, publisher);
		serving = new Moq.Origin.Producer();
		const claim = serving.claim(path);
		void (async () => {
			for await (const request of claim.requested()) request.serve(wireOf(ingest).consume(request.path));
		})();
	}
	const [client, server] = await Promise.all([
		connect({ url, transport: last.client, consume: viewer }),
		accept({ url, transport: last.server, publish: serving.consume() }),
	]);
	sessions.push(client, server);
	const broadcast = via === "session" ? wireOf(client).consume(path) : await viewer.request(path).broadcast();
	const reader = open(broadcast.track("state"));

	const seen: T[] = [];
	let ended = false;
	const reading = (async () => {
		for (let value = await reader.next(); value !== undefined; value = await reader.next()) seen.push(value);
		ended = true;
	})();
	await clock.advance(Duration.ZERO);

	const link = links[via === "relay upstream" ? 0 : links.length - 1].server;
	let resets = 0;
	return {
		track,
		reader,
		seen,
		ended: () => ended,
		resets: () => resets,
		/** Reset every open group stream, as an open short of stream credit does to the lowest. */
		lose() {
			for (const stream of lines(link).streams.list()) {
				stream.preempt();
				resets++;
			}
		},
		async close() {
			reader.close();
			await reading;
			for (const session of sessions) session.abort();
		},
	};
}
