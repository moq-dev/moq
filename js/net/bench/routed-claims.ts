/**
 * Sweep identities claimed at one path and readers of each identity's claim on one lite-07 session,
 * and best-only readers at distinct children. Time through the final claim reaching every reader.
 */
import { yieldNow } from "@moq/clock";
import { toHop } from "../src/hop.ts";
import * as Identity from "../src/identity.ts";
import { ownClaim } from "../src/lite/announce.ts";
import { Subscriber } from "../src/lite/subscriber.ts";
import { Version } from "../src/lite/version.ts";
import * as Path from "../src/path.ts";
import { fakeTransport } from "../src/transport.test-util.ts";

console.debug = () => {};
console.log("mode,identities,readers,settle_ms");
const path = Path.from("pool");
for (const claims of [true, false])
	for (const identities of [1, 64, 256, 1024])
		for (const readers of [1, 8, 32]) {
			// The session writes its ANNOUNCE_REQUEST and reads nothing back: the bench answers it below.
			const quic = fakeTransport({
				close: () => {},
				createUnidirectionalStream: async () => new WritableStream<Uint8Array>(),
				createBidirectionalStream: () => new Promise<never>(() => {}),
			});
			const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n));
			// Request the shared filing so one claim at pool feeds all the measured child readers.
			const parent = claims ? undefined : subscriber.wireRoutes(path);
			const streams = Array.from({ length: readers }, (_, i) =>
				claims
					? subscriber.wireRoutes(Path.empty(), { claims })
					: subscriber.wireRoutes(Path.from(`pool/${i}`), { covering: true }),
			);
			for (let i = 0; i < 8; i++) await yieldNow();
			await subscriber.announce({ status: "ok" });
			// On each child the last claim must win, whatever the spread hash.
			const last = Identity.parse(`job-${identities - 1}`);
			const start = performance.now();
			for (let i = 0; i < identities; i++)
				await subscriber.announce({
					status: "start",
					suffix: path,
					identity: Identity.parse(`job-${i}`),
					claim: { ...ownClaim(0n), cost: claims || i === identities - 1 ? 0n : 1n },
				});
			await Promise.all(
				streams.map(async (stream) => {
					for (let seen = 0; seen < identities; ) {
						const event = await stream.next();
						if (!event) throw new Error("the route stream closed");
						if (!claims && event.route.identity === last) break;
						if (claims && event.kind === "start") seen++;
					}
				}),
			);
			console.log(
				`${claims ? "claims" : "best"},${identities},${readers},${(performance.now() - start).toFixed(2)}`,
			);
			for (const stream of streams) stream.close();
			parent?.close();
			subscriber.close();
		}
