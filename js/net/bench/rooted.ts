/**
 * Time placing a grant beneath a root, over the root's length and the number of prefixes:
 * neither should multiply the other until the members are read out.
 */
import { Prefix, Prefixes } from "../src/prefix.ts";

// Median nanoseconds of one call, over batches long enough for the clock to resolve.
function time(run: () => unknown): number {
	let batch = 1;
	const measure = () => {
		const start = performance.now();
		for (let i = 0; i < batch; i++) run();
		return performance.now() - start;
	};
	while (measure() < 5) batch *= 2;
	const samples = Array.from({ length: 21 }, () => (measure() / batch) * 1e6);
	return samples.sort((a, b) => a - b)[10];
}

console.log("root_bytes,prefixes,rooted_ns,covers_ns,scope_ns,read_ns");
for (const bytes of [16, 256, 4000]) {
	for (const count of [1, 64, 4096]) {
		// Eight segments, whatever the length, so only the bytes vary.
		const root = Array(8)
			.fill("r".repeat(bytes / 8 - 1))
			.join("/");
		const members = Prefixes.parse(Array.from({ length: count }, (_, i) => `${String(i).padStart(5, "0")}/cam`));
		const parent = new Prefixes([Prefix.parse(root.slice(0, root.lastIndexOf("/")))]);
		if (members.size !== count || !parent.covers(members.rooted(root))) throw new Error("wrong grant");
		const row = [
			() => members.rooted(root),
			() => members.rooted(root).covers(members.rooted(root)),
			() => parent.intersect(members.rooted(root)).rebase(root),
			() => members.rooted(root).toJSON(),
		].map((run) => time(run).toFixed(0));
		console.log([bytes, count, ...row].join(","));
	}
}
