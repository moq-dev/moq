import { Duration, Elapsed, timeout } from "@moq/clock";
import { CloseCode, LinkError, violation } from "./error.ts";
import { Decoder, messageLength, varintSize } from "./wire.ts";

/** How long a peer has to send its SETUP, and to read what a control stream holds for it. */
const PATIENCE = Duration.secs(10);

/** Reads the messages a stream begins with, and hands over whatever follows them. */
export class Reader {
	#stream: ReadableStreamDefaultReader<Uint8Array>;
	#buf: Uint8Array;

	constructor(stream: ReadableStream<Uint8Array>, buffered: Uint8Array = new Uint8Array()) {
		this.#stream = stream.getReader();
		this.#buf = buffered;
	}

	/** Hold at least `len` bytes, or say that the stream finished before them. */
	async #fill(len: number): Promise<boolean> {
		if (this.#buf.length >= len) return true;
		const chunks = [this.#buf];
		let have = this.#buf.length;
		while (have < len) {
			const { value, done } = await this.#stream.read();
			if (done) break;
			chunks.push(value);
			have += value.length;
		}
		this.#buf = concat(chunks);
		return have >= len;
	}

	#take(len: number): Uint8Array {
		const head = this.#buf.subarray(0, len);
		this.#buf = this.#buf.subarray(len);
		return head;
	}

	/** The next varint, or undefined once the stream finished before one. */
	async varint(): Promise<bigint | undefined> {
		if (!(await this.#fill(1))) return undefined;
		const size = varintSize(this.#buf[0]);
		if (!(await this.#fill(size))) throw violation("a stream ended inside a message");
		return new Decoder(this.#take(size)).varint();
	}

	/** The next `len` bytes. */
	async bytes(len: number): Promise<Decoder> {
		if (!(await this.#fill(len))) throw violation("a stream ended inside a message");
		return new Decoder(this.#take(len));
	}

	async #body(length: bigint | undefined): Promise<Decoder> {
		if (length === undefined) throw violation("a stream ended inside a message");
		return this.bytes(messageLength(length));
	}

	/** The next message without a type, or undefined once the stream finished. */
	async message(): Promise<Decoder | undefined> {
		const length = await this.varint();
		return length === undefined ? undefined : this.#body(length);
	}

	/** The next message behind its type, or undefined once the stream finished. */
	async typed(): Promise<{ type: bigint; body: Decoder } | undefined> {
		const type = await this.varint();
		return type === undefined ? undefined : { type, body: await this.#body(await this.varint()) };
	}

	/** The next bytes of whatever follows the messages, or undefined once the stream finished. */
	async chunk(): Promise<Uint8Array | undefined> {
		if (this.#buf.length > 0) return this.#take(this.#buf.length);
		return (await this.#stream.read()).value;
	}

	/** What was read past the messages, and the stream to read on from. */
	release(): Uint8Array {
		this.#stream.releaseLock();
		return this.#buf;
	}

	/** Ask the peer to stop. */
	cancel(reason: Error): void {
		// It fails only on a stream that already ended.
		this.#stream.cancel(reason).catch(() => {});
	}
}

/** Fail with a timeout of the link once the peer leaves `operation` waiting too long. */
export async function patiently<T>(operation: Promise<T>, what: string): Promise<T> {
	try {
		return await timeout(PATIENCE, operation);
	} catch (err) {
		if (err instanceof Elapsed) throw new LinkError(CloseCode.ControlMessageTimeout, what);
		throw err;
	}
}

/** `chunks` in one buffer. */
export function concat(chunks: readonly Uint8Array[]): Uint8Array<ArrayBuffer> {
	const out = new Uint8Array(chunks.reduce((len, chunk) => len + chunk.length, 0));
	let at = 0;
	for (const chunk of chunks) {
		out.set(chunk, at);
		at += chunk.length;
	}
	return out;
}
