/** Time a whole burst between polls, including insertion and every resulting gap. */
import { Producer } from "../src/broadcast.ts";
import { defined } from "../src/defined.test-util.ts";
import { hooks } from "../src/internal.ts";
import { Front } from "../src/resume.ts";
import { Timestamp } from "../src/time.ts";

function measure(count: number, resumed: boolean) {
	const source = new Producer();
	const track = defined(source.createTrack("seq", { maxAge: null }));
	const front = resumed ? new Front() : undefined;
	front?.serve(source.consume());
	const consumer = front?.consumer ?? source.consume();
	const sub = consumer.track("seq").subscribe({ ranges: [{}] });
	const ordered = resumed ? sub.ordered() : undefined;
	function group(key: bigint) {
		const group = hooks.createEmpty(track, key);
		group.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.unscaled(key) });
		group.finish();
	}
	group(0n);
	defined(ordered ? ordered.tryNextGroup() : sub.tryRecvGroup()).close();
	if (!ordered && hooks.tryDrop(sub)) throw new Error("unexpected initial drop");
	const start = performance.now();
	for (let i = 1n; i <= count; i++) {
		hooks.dropTrackGroups(track, i, i + 1n, { reason: i % 2n ? "drop" : "old" });
	}
	const next = BigInt(count) + 1n;
	if (ordered) group(next);
	for (let i = 1n; i <= count; i++) {
		const gap = ordered ? ordered.tryNextItem() : hooks.tryDrop(sub);
		if (!gap || gap.kind === "group" || gap.start !== i || gap.end !== i + 1n) throw new Error(`missing gap ${i}`);
	}
	if (ordered) {
		const last = defined(ordered.tryNextItem());
		if (last.kind !== "group" || last.group.start !== next) throw new Error("missing final group");
		last.group.close();
	} else {
		if (hooks.tryDrop(sub)) throw new Error("extra drop");
	}
	const elapsed = performance.now() - start;
	if (ordered) ordered.close();
	else sub.close();
	consumer.close();
	source.close();
	return elapsed;
}

const max = Number(process.env.DROP_DRAIN_MAX ?? 16384);
console.log("runs,plain_ms,ordered_front_ms");
for (const n of [16, 64, 256, 1024, 4096, 16384]) {
	if (n > max) break;
	console.log(`${n},${measure(n, false).toFixed(2)},${measure(n, true).toFixed(2)}`);
}
