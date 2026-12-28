/** Datagrams from a QMux session over the browser's `WebSocket`. @module */
import { Session, SessionError } from "../../../../../js/qmux/src/index.ts";

/** Dial `url`, send `count` one-byte datagrams back to back, then a stream that marks the end. */
export async function run(url: string, protocol: string, count: number, burst: boolean): Promise<void> {
	const session = new Session(url, {
		protocols: [protocol],
		versions: { [protocol]: "qmux-01" },
		requireProtocol: true,
	});
	await session.ready;
	const datagrams = session.datagrams.writable.getWriter();
	if (burst) await Promise.all(Array.from({ length: count }, (_, i) => datagrams.write(new Uint8Array([i]))));
	else for (let i = 0; i < count; i++) await datagrams.write(new Uint8Array([i]));
	const end = (await session.createUnidirectionalStream()).getWriter();
	await end.write(new Uint8Array([0]));
	await end.close();
}

/** Keep writing while the server has stopped reading. Observe the real socket
 * created by the URL constructor so this also exercises transport selection. */
export async function stall(url: string, reset: () => Promise<void>) {
	const mark = 64 * 1024;
	let socket: WebSocket | undefined;
	let sends = 0;
	const Native = WebSocket;
	globalThis.WebSocket = class extends Native {
		override send(data: Parameters<WebSocket["send"]>[0]) {
			socket = this;
			sends++;
			super.send(data);
		}
	};
	const session = new Session(url, { sendBufferSize: mark });
	globalThis.WebSocket = Native;
	await session.ready;
	const writer = (await session.createUnidirectionalStream()).getWriter();
	const upload = async () => {
		const chunk = new Uint8Array(mark);
		for (;;) await writer.write(chunk);
	};
	const writing = upload().catch((error: unknown) => error);
	// A single send can cross the mark even on an empty link. Wait for a
	// sustained backlog with no further sends across rendering frames.
	for (;;) {
		const before = sends;
		await new Promise(requestAnimationFrame);
		await new Promise(requestAnimationFrame);
		if (socket && socket.bufferedAmount > mark && before === sends) break;
	}
	const queued = socket.bufferedAmount;
	await reset();
	const failure = await session.closed.catch((error: unknown) => error);
	if (!(failure instanceof SessionError)) throw new Error("expected SessionError on reset");
	if (!((await writing) instanceof Error)) throw new Error("writer did not fail");
	return { queued, name: failure.name, source: failure.source };
}

/** The peer sends nothing between granting credit and receiving the urgent frame. */
export async function burst(url: string) {
	const socket = new WebSocket(url, "qmux-02");
	let peak = 0;
	const send = socket.send.bind(socket);
	socket.send = (data) => {
		send(data);
		peak = Math.max(peak, socket.bufferedAmount);
	};
	const session = new Session(socket, { sendBufferSize: 64 * 1024 });
	await session.ready;
	const bulk = (await session.createUnidirectionalStream()).getWriter();
	const urgent = (await session.createUnidirectionalStream({ sendOrder: 1 })).getWriter();
	const start = performance.now();
	await bulk.write(new Uint8Array(300_000));
	await urgent.write(new Uint8Array([42]));
	await session.closed;
	return { peak, elapsed: performance.now() - start, visibility: document.visibilityState };
}
