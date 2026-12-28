import type { WebSocketLike } from "@moq/qmux";

export class StubSocket implements WebSocketLike {
	binaryType = "";
	bufferedAmount = 0;
	readyState = 0;
	protocol: string;
	extensions = "";
	onopen: WebSocketLike["onopen"] = null;
	onmessage: WebSocketLike["onmessage"] = null;
	onerror: WebSocketLike["onerror"] = null;
	onclose: WebSocketLike["onclose"] = null;

	constructor(protocol = "qmux-01") {
		this.protocol = protocol;
	}

	open(): void {
		if (this.readyState !== 0) return;
		this.readyState = 1;
		this.onopen?.({});
	}

	send(_data: Uint8Array): void {}

	close(): void {
		this.readyState = 3;
		this.onclose?.({ code: 1000 });
	}
}

/** Two ends of an ordered WebSocket. A sender may reuse its buffer after send(). */
export function socketPair(protocol = "qmux-01") {
	const client = new StubSocket(protocol);
	const server = new StubSocket(protocol);
	const send = (to: StubSocket) => (bytes: Uint8Array) => {
		const data = bytes.slice();
		queueMicrotask(() => to.onmessage?.({ data }));
	};
	client.send = send(server);
	server.send = send(client);
	const close = () => {
		for (const socket of [server, client]) {
			if (socket.readyState === 3) continue;
			socket.readyState = 3;
			queueMicrotask(() => socket.onclose?.({ code: 1000 }));
		}
	};
	server.close = client.close = close;
	queueMicrotask(() => {
		server.open();
		client.open();
	});
	return { client, server };
}
