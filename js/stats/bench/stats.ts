import assert from "node:assert/strict";
import { Snapshot } from "@moq/json";
import { Broadcast, Time } from "@moq/net";
import { Consumer, prefixTrack } from "../src/index.ts";

console.log("broadcasts,burst,us_per_burst");
for (const broadcasts of [64, 512, 4096]) {
	for (const burst of [1, 4, 16]) {
		const source = new Broadcast.Producer();
		const track = source.createTrack(prefixTrack("live"));
		assert(track);
		const writer = new Snapshot.Producer<unknown>({ track });
		const broadcast = source.consume();
		const reader = new Consumer(broadcast).prefix("live");
		try {
			const children = Array.from(
				{ length: broadcasts },
				(_, i) => [`cam-${i}`, { publisher: { bytes: i + 1 } }] as const,
			);
			let tick = 0;
			function update() {
				writer.update(
					{ "": { children: Object.fromEntries(children) } },
					Time.Timestamp.unscaled(BigInt(tick++)),
				);
			}
			update();
			await reader.next();
			let elapsed = 0;
			const rounds = 4;
			for (let round = 0; round < rounds; round++) {
				// A slow reader collapses a burst into its latest cumulative frame.
				for (let i = 0; i < burst; i++) {
					const index = round * burst + i;
					children[index] = [`cam-${index}`, { publisher: { bytes: index + 2 } }];
					update();
				}
				const start = performance.now();
				const frame = await reader.next();
				elapsed += performance.now() - start;
				const paths = frame?.[""].children;
				assert(paths);
				assert.equal(Object.keys(paths).length, broadcasts);
				let total = 0;
				for (let i = 0; i < broadcasts; i++) {
					const bytes: number = paths[`cam-${i}`].publisher.bytes;
					assert.equal(bytes, i + 1 + Number(i < tick - 1));
					total += bytes;
				}
				assert.equal(total, (broadcasts * (broadcasts + 1)) / 2 + tick - 1);
			}
			console.log([broadcasts, burst, (elapsed * 1000) / rounds].join(","));
		} finally {
			reader.close();
			writer.finish();
			broadcast.close();
			source.close();
		}
	}
}
