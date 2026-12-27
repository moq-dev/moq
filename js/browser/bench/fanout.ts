// Run with just js video-fanout-bench. Measure distribution and queue eviction separately
// from WebCodecs by counting owned handles for a burst of paced pictures per decoder.
import { Effect } from "@moq/signals";
import { Distributor } from "../src/video/fanout.ts";

console.log("decoders,readers_per_decoder,pictures,clones,elapsed_ms");
for (const decoders of [1, 4, 16]) {
	for (const readers of [0, 1, 4, 16]) {
		const scope = new Effect();
		let clones = 0;
		let released = 0;
		const sources = Array.from({ length: decoders }, () => {
			const source = new Distributor<number>(undefined, {
				clone: (picture) => {
					clones++;
					return picture;
				},
				release: () => released++,
			});
			for (let i = 0; i < readers; i++) source.subscribe(scope, 1);
			return source;
		});
		const pictures = 10000;
		const start = performance.now();
		for (let i = 0; i < pictures; i++) {
			for (const source of sources) source.publish(i);
		}
		const elapsed = performance.now() - start;
		scope.close();
		for (const source of sources) source.close();
		if (clones !== pictures * decoders * readers || released !== clones) throw new Error("unbalanced handles");
		console.log([decoders, readers, pictures, clones, elapsed.toFixed(2)].join(","));
	}
}
