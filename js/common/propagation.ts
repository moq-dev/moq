import { Duration, sleep } from "@moq/clock";

/** Waits between rechecks, 7 minutes in all: npm's CDN caches a package's metadata for 300 s (`max-age=300`), so a fresh publish can stay hidden that long. */
export const DELAYS: Duration[] = [5, 10, 15, 30, 60, 120, 180].map((s) => Duration.secs(s));

/**
 * Recheck each spec that is missing from the registry after each delay, and return those still missing once the delays run out.
 * `found` must throw on a registry failure, which is never retried.
 */
export async function settle(
	missing: string[],
	found: (spec: string) => boolean,
	delays: Duration[] = DELAYS,
): Promise<string[]> {
	let pending = missing;
	for (const delay of delays) {
		if (pending.length === 0) break;
		console.log(`⏳ Waiting ${delay.asSecs()}s for npm to serve ${pending.join(", ")}...`);
		await sleep(delay);
		pending = pending.filter((spec) => !found(spec));
	}
	return pending;
}
