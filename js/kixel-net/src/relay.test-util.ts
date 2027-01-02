// The far end of a link, scripted message by message over an in-memory QMux session.
import { Session, type WebSocketLike } from "@moq/qmux";
import { over } from "./connect.ts";
import { EVERYTHING, type Grant } from "./grant.ts";
import { concat, Reader } from "./io.ts";
import type { LinkOptions } from "./link.ts";
import { Encoder, encodeAuthReply, encodeRoute, type Route, StreamType } from "./wire.ts";

class Socket implements WebSocketLike {
	binaryType = "";
	bufferedAmount = 0;
	readyState = 0;
	extensions = "";
	onopen: WebSocketLike["onopen"] = null;
	onmessage: WebSocketLike["onmessage"] = null;
	onerror: WebSocketLike["onerror"] = null;
	onclose: WebSocketLike["onclose"] = null;
	peer?: Socket;
	readonly protocol: string;

	constructor(protocol: string) {
		this.protocol = protocol;
	}

	open(): void {
		this.readyState = 1;
		this.onopen?.({});
	}

	send(bytes: Uint8Array): void {
		const data = bytes.slice();
		queueMicrotask(() => this.peer?.onmessage?.({ data }));
	}

	close(): void {
		for (const socket of [this, this.peer]) {
			if (!socket || socket.readyState === 3) continue;
			socket.readyState = 3;
			queueMicrotask(() => socket.onclose?.({ code: 1000 }));
		}
	}
}

/** Let everything in memory run its course: nothing in it waits on time. */
export async function settle(): Promise<void> {
	for (let turn = 0; turn < 30; turn++) await new Promise((resolve) => setImmediate(resolve));
}

/** A stream the client opened, read up to its type. */
export interface Taken {
	readonly reader: Reader;
	/** The raw read half, once `reader` released it. */
	readonly readable: ReadableStream<Uint8Array>;
	/** The answers, on a bidirectional stream. */
	readonly writer?: WritableStreamDefaultWriter<Uint8Array>;
}

export const varints = (...values: number[]) => {
	const out = new Encoder();
	for (const value of values) out.varint(value);
	return out.finish();
};

/** A SETUP of raw parameters, each a varint unless it is bytes. */
export function setup(params: [number, number[] | Uint8Array][]): Uint8Array {
	const body = new Encoder().varint(params.length);
	for (const [id, value] of params) body.varint(id).blob(Array.isArray(value) ? varints(...value) : value);
	return concat([varints(StreamType.Setup), new Encoder().blob(body.finish()).finish()]);
}

/** What a relay's SETUP says unless a test has its own. */
const SETUP = setup([
	[1, [77]],
	[6, [0x10, 0x11, 0x20, 0x30]],
	[7, [2]],
	[8, new TextEncoder().encode("relay/1")],
]);

export class Relay {
	readonly session: Session;
	readonly #taken = new Map<number, Taken[]>();
	readonly #waiting = new Map<number, ((taken: Taken) => void)[]>();

	constructor(session: Session) {
		this.session = session;
		void this.#take(session.incomingUnidirectionalStreams, (readable) => ({ readable }));
		void this.#take(session.incomingBidirectionalStreams, (stream) => stream);
	}

	async #take<T>(
		streams: ReadableStream<T>,
		halves: (stream: T) => { readable: ReadableStream<Uint8Array>; writable?: WritableStream<Uint8Array> },
	): Promise<void> {
		const reader = streams.getReader();
		for (let next = await ended(reader.read()); next?.value; next = await ended(reader.read())) {
			const { readable, writable } = halves(next.value);
			const taken: Taken = { reader: new Reader(readable), readable, writer: writable?.getWriter() };
			const type = await ended(taken.reader.varint());
			if (type === undefined) continue;
			const waiter = this.#waiting.get(Number(type))?.shift();
			if (waiter) waiter(taken);
			else this.#taken.set(Number(type), [...(this.#taken.get(Number(type)) ?? []), taken]);
		}
	}

	/** The next stream of `type` the client opened. */
	async stream(type: number): Promise<Taken> {
		const taken = this.#taken.get(type)?.shift();
		if (taken) return taken;
		return new Promise((resolve) => this.#waiting.set(type, [...(this.#waiting.get(type) ?? []), resolve]));
	}

	/** Open a unidirectional stream that starts with `bytes`. */
	async uni(bytes: Uint8Array, finish = false): Promise<WritableStreamDefaultWriter<Uint8Array>> {
		const writer = (await this.session.createUnidirectionalStream()).getWriter();
		await writer.write(bytes);
		if (finish) await writer.close();
		return writer;
	}

	/** Open a bidirectional stream that starts with `bytes`. */
	async bi(bytes: Uint8Array): Promise<Taken & { writer: WritableStreamDefaultWriter<Uint8Array> }> {
		const { readable, writable } = await this.session.createBidirectionalStream();
		const writer = writable.getWriter();
		await writer.write(bytes);
		return { writer, readable, reader: new Reader(readable) };
	}

	/** Answer the client's own credential. */
	async grant(grant: Partial<Grant> = EVERYTHING): Promise<Taken> {
		const auth = await this.stream(StreamType.Auth);
		await auth.reader.message();
		await auth.writer?.write(encodeAuthReply({ grant: { ...NOTHING, ...grant } }));
		return auth;
	}

	/** Open the Route Stream of `service`. */
	async routes(service: number, ...routes: Route[]): Promise<(route: Route) => Promise<void>> {
		const writer = await this.uni(concat([varints(StreamType.Route, service, 0), ...routes.map(encodeRoute)]));
		return (route) => writer.write(encodeRoute(route));
	}
}

export const NOTHING: Grant = { publish: [], subscribe: [], dial: [], accept: [], push: [], listen: [] };

/** The result of a read, or undefined once its stream was reset. */
export function ended<T>(read: Promise<T>): Promise<T | undefined> {
	return read.catch(() => undefined);
}

/** The code a stream was reset with, or undefined if it was not. */
export function reset(read: Promise<unknown>): Promise<number | undefined> {
	return read.then(
		() => undefined,
		(err) => err.streamErrorCode,
	);
}

/** Link to a scripted relay, whose SETUP is `sent` at once unless that is false. */
export async function linked(options: LinkOptions = {}, sent: Uint8Array | false = SETUP, qmux = "qmux-02") {
	const protocol = `${qmux}.kixel-00-wip`;
	const [near, far] = [new Socket(protocol), new Socket(protocol)];
	[near.peer, far.peer] = [far, near];
	queueMicrotask(() => {
		far.open();
		near.open();
	});
	const [client, server] = [new Session(near), Session.accept(far)];
	const relay = new Relay(server);
	const link = await over(client, options);
	await server.ready;
	if (sent) await relay.uni(sent, true);
	return { link, relay, client };
}
