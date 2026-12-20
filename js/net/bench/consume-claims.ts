/**
 * Sweep claims announced at one path and consumes cached at or beneath it, as a relay peer
 * announces a pool to a session that already consumes from it: the time for the consume cache to
 * take every claim, re-checking each cached consume's pick as it goes.
 */
import { Producer } from "../src/broadcast.ts";
import { BroadcastCache } from "../src/consume.ts";
import { WireRoute } from "../src/hop.ts";
import * as Identity from "../src/identity.ts";
import * as Path from "../src/path.ts";

console.log("claims,cached,settle_ms");
const path = Path.from("pool");
for (const claims of [256, 1024, 4096])
	for (const cached of [1, 8]) {
		const cache = new BroadcastCache();
		const sources = Array.from({ length: cached }, (_, i) => {
			const at = i === 0 ? path : Path.join(path, Path.from(`${i}`));
			const source = new Producer();
			cache.insert(at, cache.pinned(at, Identity.parse("held")), source.consume());
			return source;
		});
		const start = performance.now();
		for (let i = 0; i < claims; i++) {
			const route = { ...WireRoute.default, identity: Identity.parse(`job-${i}`), claimed: true };
			cache.announce(path, {}, route);
		}
		console.log(`${claims},${cached},${(performance.now() - start).toFixed(2)}`);
		for (const source of sources) source.close();
	}
