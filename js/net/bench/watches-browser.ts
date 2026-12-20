/** Open a burst of watches over a fresh, connected pair. See the Rust session_watches benchmark. */
import { Duration, now, sleep, yieldNow } from "@moq/clock";
import { accept, connect } from "../src/connection/index.ts";
import { DataType } from "../src/lite/stream.ts";
import { ALPN_07 } from "../src/lite/version.ts";
import { createMockTransportPair, manual } from "../src/mock.ts";
import { Producer } from "../src/origin.ts";
import * as Path from "../src/path.ts";

export interface Case {
	sampleHeap: boolean;
	shape: "empty" | "live" | "parent";
	prefixes: number;
	readers: number;
	spacing: number;
}

async function measure(config: Case) {
	// Simulated time isolates round trips from local processing time.
	using clock = manual();
	return await clock.drive(burst(config));
}

// The benchmark launches Chromium with precise heap reporting and exposed GC.
function heap() {
	if (!globalThis.gc) throw new Error("launch Chromium with --js-flags=--expose-gc");
	globalThis.gc();
	return (performance as Performance & { memory: { usedJSHeapSize: number } }).memory.usedJSHeapSize;
}

async function burst({ shape, prefixes, readers, sampleHeap, spacing }: Case) {
	const url = new URL("https://localhost:4443/test");
	const paths = Array.from({ length: prefixes }, (_, i) =>
		Path.from(shape === "parent" && i === 0 ? "room" : `room/${i}`),
	);
	const origin = new Producer();
	if (shape === "live") for (const path of paths) origin.route(path);
	const discovery = new Producer();
	const pair = createMockTransportPair(ALPN_07, { latency: Duration.millis(20) });
	const outgoing = [pair.client.recordUniWrites(), pair.server.recordUniWrites()];
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client, consume: discovery }),
		accept({ url, transport: pair.server, versions: [ALPN_07], publish: origin.consume() }),
	]);
	await yieldNow();
	const baseline = sampleHeap ? heap() : 0;
	const start = now();
	const watches: ReturnType<typeof client.wireRoutes>[] = [];
	const pending: Promise<unknown>[] = [];
	const sync: number[] = [];
	const misses: number[] = [];
	const claims: number[] = [];
	try {
		await Promise.all(
			paths.map(async (path, index) => {
				if (spacing && index) await sleep(Duration.millis(index * spacing));
				const opened = now();
				const elapsed = () => now().since(opened).asMillis();
				const group = Array.from({ length: readers }, () => client.wireRoutes(path));
				watches.push(...group);
				const request = shape === "live" ? undefined : discovery.consume().request(path);
				const miss = async () => {
					if (!request) return;
					if (!(await request.closed)) throw new Error("missing lookup closed cleanly");
					misses[index] = elapsed();
				};
				await Promise.all([
					miss(),
					...group.map(async (watch, reader) => {
						const slot = index * readers + reader;
						if (shape === "live") {
							const event = await watch.next();
							if (event?.kind !== "start" || event.prefix !== path)
								throw new Error("missing initial claim");
							claims[slot] = elapsed();
							pending.push(watch.next());
						}
						if (!watch.synced.peek()) await watch.synced.changed();
						if (!watch.synced.peek() || watch.closed.peek() !== undefined)
							throw new Error("expected a synced watch");
						sync[slot] = elapsed();
					}),
				]);
				request?.close();
				if (spacing && index % 2 === 1) for (const watch of group) watch.close();
			}),
		);
		const ms = now().since(start).asMillis();
		const retained = sampleHeap ? heap() - baseline : 0;
		// The other streams carry setup, probes and other session traffic.
		const streams = outgoing.map((side) => {
			const writes = side.filter((stream) => stream.first === DataType.Announce);
			if (writes.length !== 1) throw new Error("expected one Announce Stream per direction");
			return writes[0].bytes;
		});
		return { ms, bytes: streams[0] + streams[1], streams: streams.length, retained, sync, claims, misses };
	} finally {
		for (const watch of watches) watch.close();
		client.abort();
		server.abort();
		discovery.close();
		origin.close();
		await Promise.all(pending);
		await yieldNow();
	}
}

console.debug = () => {};
declare global {
	/** The entry watches.ts drives, set once this page loads. */
	var measureWatches: typeof measure | undefined;
}
globalThis.measureWatches = measure;
