/** Sweep quiet live edges and frame size for a write that puts its session past the live-edge budget. Mirrors the Rust `edges` bench. */
import * as cache from "../src/cache.ts";
import { hooks } from "../src/internal.ts";
import { Timestamp } from "../src/time.ts";
import { Producer } from "../src/track.ts";

const quietCounts = [1, 32, 1024, 8192];
const frameSizes = [1024, 64 * 1024];
const writes = 2_000;
const reps = 7;
// A write reclaims from the front of the session's order, so its cost must not grow with the
// edges it leaves alone. The sweep spans 8192x, so a scan lands well past this loose margin.
const maxSlope = 5;

function run(quiet: number, size: number): number {
	const pool = new cache.Pool();
	const frame = 256 + size;
	const edges = new cache.Edges((quiet + 3) * frame);
	const payload = new Uint8Array(size);
	const track = (name: string) => {
		const producer = new Producer(name, { maxAge: null });
		hooks.poolTrack(producer, pool, edges);
		return producer;
	};
	const idle = Array.from({ length: quiet }, (_, index) => {
		const producer = track(`${index}`);
		const group = hooks.appendNext(producer);
		group.writeFrame({ payload, timestamp: Timestamp.unscaled(group.start) });
		return producer;
	});
	const busy = track("busy");
	const reader = busy.subscribe();
	const group = hooks.appendNext(busy);
	const reading = reader.tryRecvGroup();
	const start = performance.now();
	for (let i = 0; i < writes; i++) {
		group.writeFrame({ payload, timestamp: Timestamp.unscaled(group.start) });
		if (!reading?.tryReadFrame()) throw new Error("a reader that kept up lost a frame");
	}
	const elapsed = performance.now() - start;
	if (edges.used < quiet * frame) throw new Error("an unread edge paid before taken frames");
	for (const producer of [...idle, busy]) producer.close();
	return (elapsed * 1e6) / writes;
}

console.log("frame_bytes,quiet_edges,ns_per_write");
for (const size of frameSizes) {
	let baseline: number | undefined;
	for (const quiet of quietCounts) {
		run(quiet, size);
		const samples = Array.from({ length: reps }, () => run(quiet, size)).sort((a, b) => a - b);
		const ns = samples[reps >> 1];
		console.log(`${size},${quiet},${ns.toFixed(0)}`);
		baseline ??= ns;
		if (ns > baseline * maxSlope)
			throw new Error(
				`${quiet} quiet edges cost ${ns.toFixed(0)} ns a write, over ${maxSlope}x ${baseline.toFixed(0)}`,
			);
	}
}
