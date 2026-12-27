import assert from "node:assert/strict";
import { Duration } from "@moq/clock";
import { connect } from "../../js/net/src/connection/connect.ts";
import { Producer } from "../../js/net/src/origin.ts";
import * as Path from "../../js/net/src/path.ts";

// stdout carries the `ready` handshake to the Rust test, so library debug logs go to stderr.
console.debug = console.error;

const [address, version, mode] = process.argv.slice(2);
if (!address || !version || !["publish", "subscribe"].includes(mode))
	throw new Error("expected URL VERSION publish|subscribe");
const origin = new Producer();
// `null` is an explicit unlimited: an omitted max age is the zero authored default.
const ages = [null, Duration.millis(0), Duration.millis(30_000)];
if (mode === "publish") {
	const broadcastRoute = origin.route(Path.from("age"), { hidden: true });
	const broadcast = broadcastRoute.broadcast;
	for (const [i, maxAge] of ages.entries()) broadcast.createTrack(String(i), { maxAge });
	broadcastRoute.announce();
}
const session = await connect({
	url: new URL(address),
	versions: [version],
	publish: mode === "publish" ? origin.consume() : undefined,
	consume: mode === "subscribe" ? origin : undefined,
});
try {
	if (mode === "subscribe") {
		const announcements = origin.consume().announced();
		// `live` can come first while the relay has yet to learn the publisher's route.
		for (;;) {
			const event = await announcements.next();
			assert(event, "announcements closed");
			if (event.kind === "present" && event.prefix === "age") break;
		}
		const request = origin.consume().request(Path.from("age"));
		const broadcast = await request.broadcast();
		for (const [i, age] of ages.entries()) {
			const track = broadcast.track(String(i)).subscribe();
			// moq-transport never sends MAX_CACHE_DURATION (it would expire the newest group too),
			// so only lite carries the publisher's limit.
			const want = version.startsWith("moq-lite-") ? age?.asMillis() : undefined;
			assert.equal((await track.info()).maxAge?.asMillis(), want, `${version} track ${i}`);
			track.close();
		}
		request.close();
		announcements.close();
	} else {
		console.log("ready");
		for await (const _ of Bun.stdin.stream()) {
			/* parent closes stdin after assertions */
		}
	}
} finally {
	await session.close();
	origin.close();
}
