import { expect, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { Reader, Writer } from "../stream.ts";
import { framed } from "./message.test-util.ts";
import { SubscribeOk } from "./subscribe.ts";
import { type IetfVersion, Version } from "./version.ts";

async function bytes(version: IetfVersion, encode: (writer: Writer) => Promise<void>) {
	const chunks: Uint8Array[] = [];
	const writer = new Writer(
		new WritableStream<Uint8Array>({
			write: (chunk) => {
				chunks.push(chunk.slice());
			},
		}),
		version,
	);
	await encode(writer);
	writer.close();
	await writer.closed;
	return new Uint8Array(chunks.flatMap((chunk) => [...chunk]));
}

for (const version of Object.values(Version)) {
	test(`MAX_CACHE_DURATION is optional on ${version}`, async () => {
		onTestFinished(new Manual().install().close);
		for (const maxCacheDuration of [undefined, 0n, 30_000n]) {
			const ok = new SubscribeOk({ trackAlias: 0n, properties: { maxCacheDuration } });
			const encoded = await bytes(version, (writer) => ok.encode(writer, version));
			const decoded = await SubscribeOk.decode(new Reader(undefined, encoded, version), version);
			expect(decoded.properties.maxCacheDuration).toBe(maxCacheDuration);
		}
	});

	test(`MAX_CACHE_DURATION decodes from the right field on ${version}`, async () => {
		onTestFinished(new Manual().install().close);
		for (const age of [0n, 30_000n]) {
			const payload = await bytes(version, async (writer) => {
				for (const field of [0, 0, 4]) await writer.u53(field);
				await writer.u62(age);
			});
			const decoded = await SubscribeOk.decode(new Reader(undefined, framed(payload, version), version), version);
			expect(decoded.properties.maxCacheDuration).toBe(age);
		}
	});
}
