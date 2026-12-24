/**
 * Sweep separate SUBSCRIBE_DROPs inside a waiting reader's range, over readers: how long until every
 * dropped group is recovered, and how many recovery subscriptions that takes.
 *
 * Args: the drop counts to sweep, comma-separated.
 */

import { alternating, DropBurst, settle } from "../src/lite/drop_burst.test-util.ts";

const counts = (process.argv[2] ?? "64,250,500,1000,4096").split(",").map(Number);
console.debug = () => {};

/** Drop `count` groups on `readers` tracks, `perWrite` at once, refusing each recovery in turn. */
async function run(count: number, readers: number, perWrite: number) {
	const dropped = alternating(count);
	const bursts = Array.from({ length: readers }, () => new DropBurst(BigInt(2 * count + 1)));
	await settle();
	// Every reader waits before the first drop.
	for (const burst of bursts) void burst.reader.recvGroup().catch(() => {});
	await settle();
	const start = performance.now();
	await Promise.all(
		bursts.map(async (burst) => {
			let left = count;
			const done = Promise.withResolvers<void>();
			burst.onRecovery = async (recovery) => {
				await recovery.drop();
				recovery.finish();
				left -= recovery.runs.length;
				if (left <= 0) done.resolve();
			};
			for (let i = 0; i < count; i += perWrite) await burst.drop(dropped.slice(i, i + perWrite));
			await burst.end();
			await done.promise;
		}),
	);
	const elapsed = performance.now() - start;
	const opened = Math.max(...bursts.map((burst) => burst.recoveries.length));
	const peak = Math.max(...bursts.map((burst) => burst.peak));
	for (const burst of bursts) burst.close();
	return { elapsed, opened, peak };
}

console.log("drops,readers,drops_per_write,elapsed_ms,recovery_subscriptions,peak_recoveries");
for (const count of counts)
	for (const [readers, perWrite] of [
		[1, count],
		[4, count],
		[1, 16],
	]) {
		const { elapsed, opened, peak } = await run(count, readers, perWrite);
		console.log(`${count},${readers},${perWrite},${elapsed.toFixed(1)},${opened},${peak}`);
	}
process.exit(0);
