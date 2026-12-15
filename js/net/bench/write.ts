/** Run with bun js/net/bench/write.ts. Compare identical group streams on a counting sink. */
import { Group } from "../src/lite/group.ts";
import { frameHeader } from "../src/lite/publisher.ts";
import { DataType } from "../src/lite/stream.ts";
import { Version } from "../src/lite/version.ts";
import { concat, Writer } from "../src/stream.ts";

const version = Version.DRAFT_06;
const group = new Group({ subscribe: 1n, key: 42n });
const frames = 50;

const modes = ["split", "policy", "copy"] as const;

async function run(size: number, mode: (typeof modes)[number], groups: number) {
	const payload = new Uint8Array(size).fill(42);
	const header = frameHeader(version, 1n, undefined, size, false, false);
	let writes = 0;
	let bytes = 0;
	const writer = new Writer(
		new WritableStream<Uint8Array>({
			write(chunk) {
				writes++;
				bytes += chunk.length;
			},
		}),
		version,
	);
	const start = performance.now();
	for (let i = 0; i < groups; i++) {
		if (mode !== "split") await group.encodeStream(writer, version);
		else {
			await writer.u53(DataType.Group);
			await group.encode(writer, version);
		}
		for (let j = 0; j < frames; j++) {
			if (mode === "policy") await writer.frame(header, payload);
			else if (mode === "copy") await writer.write(concat([header, payload]));
			else {
				await writer.write(header);
				await writer.write(payload);
			}
		}
	}
	const elapsed = performance.now() - start;
	writer.close();
	await writer.closed;
	if (bytes !== groups * (5 + frames * (header.length + size))) throw new Error("wrong stream length");
	return { writes: writes / groups, micros: (elapsed * 1000) / groups };
}

for (const size of [160, 512, 1024, 2048, 4096, 8192, 16384, 65536]) {
	for (let trial = 0; trial <= 5; trial++) {
		for (const mode of trial % 2 ? modes.toReversed() : modes) {
			const result = await run(size, mode, trial ? 200 : 50);
			if (trial) console.log({ size, mode, trial, ...result, errors: 0 });
		}
	}
}
