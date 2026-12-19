/**
 * Time a route change beside a claim filed at each of N exact paths, read by scoped readers:
 * incremental projection keeps it flat in N. Then time opening a cold listing over N disjoint
 * exact siblings, each holding a filing of one covering claim: each row looks up its own member,
 * so the listing stays linear in N.
 */
import { yieldNow } from "@moq/clock";
import { Producer } from "../src/origin.ts";
import * as Path from "../src/path.ts";
import { wireOf } from "../src/wire.ts";

const READERS = 18;
const CHANGES = 20;
console.log("exact,readers,where,ms_per_change");
for (const exact of [0, 2000, 20000]) {
	for (const where of ["elsewhere", "room"]) {
		const origin = new Producer();
		const paths = [Path.from("room"), ...Array.from({ length: exact }, (_, i) => Path.from(`room/p${i}`))];
		const handle = exact ? origin.scopeExact(Path.empty(), paths) : origin;
		const claim = handle.claim(Path.from("room"));
		const readers = Array.from({ length: READERS }, (_, i) =>
			wireOf(origin.scope(i % 2 ? Path.from("room") : Path.empty(), Path.Prefixes.all()).consume()),
		);
		const read = () => {
			for (const reader of readers) reader.advertised.peek();
		};
		read();
		await yieldNow();
		// Warm up.
		for (let i = 0; i < 2; i++) {
			origin.claim(Path.from(where === "room" ? "room" : "other")).close();
			read();
		}
		const start = performance.now();
		for (let i = 0; i < CHANGES; i++) {
			const other = origin.claim(Path.from(where === "room" ? "room" : `other/${i}`));
			read();
			other.close();
			read();
		}
		const ms = (performance.now() - start) / (2 * CHANGES);
		console.log(`${exact},${READERS},${where},${ms.toFixed(3)}`);
		claim.close();
		origin.close();
	}
}

console.log("siblings,cold_listing_ms");
for (const siblings of [2000, 20000]) {
	const origin = new Producer();
	const paths = Array.from({ length: siblings }, (_, i) => Path.from(`room/p${i}`));
	const handle = origin.scopeExact(Path.empty(), paths);
	const claim = handle.claim(Path.from("room"));
	const start = performance.now();
	// The first route arrives once the listing has worked out every row.
	const routes = handle.consume().routes();
	if (!(await routes.next())) throw new Error("the listing ended empty");
	console.log(`${siblings},${(performance.now() - start).toFixed(3)}`);
	routes.close();
	claim.close();
	origin.close();
}
