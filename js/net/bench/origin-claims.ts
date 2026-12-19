/** Time a burst of received lite-07 claims through settlement at each kind of origin reader. */
import { yieldNow } from "@moq/clock";
import { Producer as Broadcast } from "../src/broadcast.ts";
import * as Identity from "../src/identity.ts";
import { type Claim, Producer } from "../src/origin.ts";
import * as Path from "../src/path.ts";
import { wireOf } from "../src/wire.ts";

const pool = Path.from("pool");
const winner = Identity.parse("winner");

// Serve every distinct child the winning claim was asked for, once each.
async function answer(claim: Claim, paths: Path.Valid[], broadcast: Broadcast) {
	const pending = new Set(paths);
	for await (const request of claim.requested()) {
		if (!pending.delete(request.path)) throw new Error("unexpected request");
		request.serve(broadcast.consume());
		if (!pending.size) return;
	}
	throw new Error("missing request");
}

console.log("mode,claims,readers,settle_ms,errors");
for (const mode of ["routes", "announced", "covering", "pending", "resolved"]) {
	for (const claims of [32, 128, 512]) {
		for (const readers of [1, 8, 32]) {
			const origin = new Producer();
			const wire = wireOf(origin);
			const paths = Array.from({ length: readers }, (_, i) => Path.from(`pool/${i}`));
			const consuming = mode === "pending" || mode === "resolved";
			const broadcast = new Broadcast();
			// Keep one winner for active consumers so every arrival exercises the same open slots.
			const held = consuming ? wire.receive(pool, { identity: winner, claimed: true }) : undefined;
			const requests = held ? paths.flatMap((path) => [origin.request(path), origin.follow(path)]) : [];
			const streams = held
				? []
				: paths.map((path) => {
						if (mode === "covering")
							return origin.scope(path, Path.Prefixes.all()).wireRoutes(undefined, { covering: true });
						return mode === "routes" ? origin.wireRoutes() : origin.announced();
					});
			if (held && mode === "resolved") await answer(held, paths, broadcast);
			await yieldNow();

			const start = performance.now();
			for (let i = 0; i < claims; i++) {
				wire.receive(pool, {
					identity: !held && i === claims - 1 ? winner : Identity.parse(`job-${i}`),
					claimed: true,
					cost: BigInt(claims - i),
				});
				// Let listings and followers process this arrival before the next one.
				await yieldNow();
			}
			for (const stream of streams) {
				const event = await stream.next();
				if (event?.route.identity !== winner || event.prefix !== (mode === "covering" ? Path.empty() : pool))
					throw new Error("wrong listing");
			}
			const elapsed = performance.now() - start;
			if (held && mode === "pending") {
				if (requests.some((request) => request.active.peek())) throw new Error("unexpected answer");
				await answer(held, paths, broadcast);
				await yieldNow();
			}
			if (requests.some((request) => request.active.peek()?.identity !== winner)) throw new Error("wrong answer");
			console.log(`${mode},${claims},${readers},${elapsed.toFixed(2)},0`);
			for (const reader of [...streams, ...requests]) reader.close();
			origin.close();
			broadcast.close();
		}
	}
}
