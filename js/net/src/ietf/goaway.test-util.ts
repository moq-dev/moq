import type { Duration } from "@moq/clock";
import type { MockTransport } from "../mock.ts";
import { Writer } from "../stream.ts";
import { GoAway } from "./goaway.ts";
import { Version } from "./version.ts";

/** Bytes of one GOAWAY, framed the way the setup stream carries it. */
async function encode(timeout?: Duration): Promise<Uint8Array> {
	const chunks: Uint8Array[] = [];
	const writable = new WritableStream<Uint8Array>({
		write(chunk) {
			chunks.push(Uint8Array.from(chunk));
		},
	});
	const writer = new Writer(writable, Version.DRAFT_22);
	await writer.u53(GoAway.id);
	const message = new GoAway({ newSessionUri: "", timeout: BigInt(timeout?.asMillis() ?? 0) });
	await message.encode(writer, Version.DRAFT_22);
	const size = chunks.reduce((sum, chunk) => sum + chunk.byteLength, 0);
	const bytes = new Uint8Array(size);
	let offset = 0;
	for (const chunk of chunks) {
		bytes.set(chunk, offset);
		offset += chunk.byteLength;
	}
	return bytes;
}

/**
 * The setup uni of `transport`, a draft-22 server end, is locked inside its connection. Wrap the
 * first one, so the returned function can send a GOAWAY after SETUP without taking the writer's
 * lock.
 */
export function captureGoaway(transport: MockTransport): (timeout?: Duration) => Promise<void> {
	const original = transport.createUnidirectionalStream.bind(transport);
	let write: ((bytes: Uint8Array) => Promise<void>) | undefined;
	let captured = false;
	transport.createUnidirectionalStream = async (options) => {
		const writable = await original(options);
		if (captured) return writable;
		captured = true;
		const writer = writable.getWriter();
		write = (bytes) => writer.write(bytes);
		return new WritableStream<Uint8Array>({
			write: (chunk) => writer.write(chunk),
			close: () => writer.close(),
			abort: (reason) => writer.abort(reason),
		});
	};
	return async (timeout) => {
		if (!write) throw new Error("setup stream was not opened");
		await write(await encode(timeout));
	};
}
