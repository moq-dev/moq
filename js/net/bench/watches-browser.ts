/** Open a burst of watches over a fresh, connected pair. See the Rust session_watches benchmark. */
import { Duration, now, yieldNow } from "@moq/clock";
import { accept, connect } from "../src/connection/index.ts";
import { DataType } from "../src/lite/stream.ts";
import { ALPN_07 } from "../src/lite/version.ts";
import { createMockTransportPair, manual } from "../src/mock.ts";
import { Producer } from "../src/origin.ts";
import * as Path from "../src/path.ts";

export interface Case {
	simulate?: boolean;
	shape: "empty" | "live" | "parent";
	prefixes: number;
	readers: number;
}

async function measure(config: Case) {
	if (!config.simulate) return burst(config);
	// Simulated time isolates round trips from local processing time.
	using clock = manual();
	return await clock.drive(burst(config));
}

async function burst({ shape, prefixes, readers, simulate }: Case) {
	const url = new URL("https://localhost:4443/test");
	const paths = Array.from({ length: prefixes }, (_, i) =>
		Path.from(shape === "parent" && i === 0 ? "room" : `room/${i}`),
	);
	const origin = new Producer();
	if (shape === "live") for (const path of paths) origin.route(path);
	const pair = createMockTransportPair(ALPN_07, simulate ? { latency: Duration.millis(20) } : undefined);
	const outgoing = [pair.client.recordUniWrites(), pair.server.recordUniWrites()];
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ url, transport: pair.server, versions: [ALPN_07], publish: origin.consume() }),
	]);
	await yieldNow();
	const start = now();
	const watches = paths.flatMap((path) => Array.from({ length: readers }, () => client.routes(path)));
	const pending = [];
	try {
		if (shape === "live") {
			for (const [i, watch] of watches.entries()) {
				const event = await watch.next();
				if (event?.kind !== "start" || event.prefix !== paths[Math.floor(i / readers)])
					throw new Error("missing initial claim");
				// Asking for the next event acknowledges the one just read.
				pending.push(watch.next());
			}
		}
		await Promise.all(watches.map((watch) => watch.synced.peek() || watch.synced.changed()));
		const ms = now().since(start).asMillis();
		if (watches.some((watch) => !watch.synced.peek() || watch.closed.peek() !== undefined))
			throw new Error("expected every watch to be live and synced");
		// The other streams carry setup, probes and other session traffic.
		const streams = outgoing.map((side) => {
			const writes = side.filter((stream) => stream.first === DataType.Announce);
			if (writes.length !== 1) throw new Error("expected one Announce Stream per direction");
			return writes[0].bytes;
		});
		return { ms, bytes: streams[0] + streams[1] };
	} finally {
		for (const watch of watches) watch.close();
		client.abort();
		server.abort();
		origin.close();
		await Promise.all(pending);
		await yieldNow();
	}
}

console.debug = () => {};
Object.assign(globalThis, { measure });
export type Measure = typeof measure;
