/**
 * Sweep what a lite-07 SUBSCRIBE_UPDATE costs the publisher as the subscription's ranges grow.
 *
 * One subscription holds `ranges` one-group ranges on a track with no group yet, so nothing is
 * served. Each update retires the `edited` oldest ranges and adds as many past the newest, so the
 * union moves with every edit; `steer` moves only the priority, and `retune` retunes one range's
 * priority in place, cycling through them, so the union holds two policies. A cost that grows with the live ranges rather than the
 * edit shows up as a slope over `ranges`. Mirrors the Rust `publisher_update` bench.
 *
 * Run with `just js bench publisher-update`.
 */
import { randomHop } from "../src/hop.ts";
import { Publisher } from "../src/lite/publisher.ts";
import { Subscribe, SubscribeUpdate, type WireRange } from "../src/lite/subscribe.ts";
import { ALPN_07, Version } from "../src/lite/version.ts";
import { createMockTransportPair } from "../src/mock.ts";
import { Producer as OriginProducer } from "../src/origin.ts";
import * as Path from "../src/path.ts";
import { Stream } from "../src/stream.ts";
import { Timescale } from "../src/time.ts";

/** Live ranges in the subscription; 8192 one-group ranges overflow a 64 KiB SUBSCRIBE_UPDATE. */
const LIVE = [16, 1024, 4096];
/** Ranges each update retires, and adds. */
const EDITED = [1, 16];
/** Updates timed per run, beyond the run with none that measures teardown. */
const UPDATES = 1024;
const REPS = 7;

// One group per range, cycling over twice the live ranges so every key fits the SUBSCRIBE's varints.
// `retune` leaves a gap after each, so the union holds every range apart rather than one run.
const range = (ranges: number, index: bigint, edited: Edit): WireRange => {
	const group = edited === "retune" ? 2n * index : index % BigInt(2 * ranges);
	return { start: { time: group }, end: { time: group } };
};

type Edit = number | "steer" | "retune";

// Serve one subscription of `ranges` ranges, send it `updates` updates, and time the whole run.
async function run(ranges: number, edited: Edit, updates: number): Promise<number> {
	const origin = new OriginProducer();
	const broadcast = origin.route(Path.from("bench")).broadcast;
	const track = broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null });
	if (!track) throw new Error("the track already exists");
	const pair = createMockTransportPair(ALPN_07);
	const publisher = new Publisher(pair.server, Version.DRAFT_07, randomHop(), origin.consume());
	const client = await Stream.open(pair.client, { version: Version.DRAFT_07 });
	const server = await Stream.accept(pair.server, Version.DRAFT_07);
	if (!server) throw new Error("missing subscribe stream");
	const serving = publisher.runSubscribe(
		new Subscribe({
			id: 0n,
			broadcast: Path.from("bench"),
			track: "video",
			priority: 0,
			maxDelay: 3_600_000,
			order: "ascending",
			ranges: Array.from({ length: ranges }, (_, index) => range(ranges, BigInt(index), edited)),
		}),
		server,
	);
	// Timed once the subscription is served and parked, so only the updates and teardown count.
	await new Promise((resolve) => setTimeout(resolve, 100));
	const start = performance.now();
	// The Range IDs of the oldest live range and the next one added, and of the next range's group.
	let oldest = 0n;
	let next = BigInt(ranges);
	for (let step = 0; step < updates; step++) {
		let update: SubscribeUpdate;
		if (edited === "steer")
			update = new SubscribeUpdate({
				priority: step % 2,
				order: "ascending",
				maxDelay: 3_600_000,
				remove: [],
				ranges: [],
			});
		else if (edited === "retune")
			// Each pass over the ranges moves every one to the other priority.
			update = new SubscribeUpdate({
				priority: 0,
				order: "ascending",
				maxDelay: 3_600_000,
				remove: [],
				ranges: [],
				retune: [
					[
						BigInt(step % ranges),
						{ priority: (Math.floor(step / ranges) + 1) % 2, order: "descending", max: null },
					],
				],
			});
		else {
			update = new SubscribeUpdate({
				priority: 0,
				order: "ascending",
				maxDelay: 3_600_000,
				remove: Array.from({ length: edited }, (_, index) => oldest + BigInt(index)),
				ranges: Array.from({ length: edited }, (_, index) => range(ranges, next + BigInt(index), edited)),
			});
			oldest += BigInt(edited);
			next += BigInt(edited);
		}
		await update.encode(client.writer, Version.DRAFT_07);
	}
	// A lite-07 FIN asks for what the ranges name, which never arrives, so end the track too:
	// the publisher takes every update it decoded before the FIN, then closes cleanly. The run
	// with no updates pays the same end, so it cancels out.
	client.writer.close();
	track.finish();
	await serving;
	const elapsed = performance.now() - start;
	publisher.close();
	client.close();
	pair.client.close();
	pair.server.close();
	broadcast.close();
	origin.close();
	return elapsed;
}

const debug = console.debug;
console.debug = () => {};
try {
	console.log("ranges,edit,update_us");
	for (const ranges of LIVE) {
		for (const edited of [...EDITED, "steer", "retune"] as Edit[]) {
			// The fastest of each, since a shared host only ever adds time.
			let base = Number.POSITIVE_INFINITY;
			let timed = Number.POSITIVE_INFINITY;
			for (let rep = 0; rep < REPS; rep++) {
				base = Math.min(base, await run(ranges, edited, 0));
				timed = Math.min(timed, await run(ranges, edited, UPDATES));
			}
			const label = typeof edited === "number" ? `edit${edited}` : edited;
			console.log(`${ranges},${label},${(((timed - base) * 1000) / UPDATES).toFixed(1)}`);
		}
	}
} finally {
	console.debug = debug;
}
