import type { WebSocketLike } from "../src/socket.ts";

/** An open socket with no send backlog. */
export class BenchSocket implements WebSocketLike {
	binaryType = "";
	readyState = 1;
	readonly protocol: string;
	readonly extensions = "";
	onopen: WebSocketLike["onopen"] = null;
	onmessage: WebSocketLike["onmessage"] = null;
	onerror: WebSocketLike["onerror"] = null;
	onclose: WebSocketLike["onclose"] = null;
	readonly send: (data: Uint8Array) => void;
	readonly closed = Promise.withResolvers<void>();

	constructor(protocol: string, send: (data: Uint8Array) => void) {
		this.protocol = protocol;
		this.send = send;
	}

	get bufferedAmount(): number {
		return 0;
	}

	receive(data: Uint8Array): void {
		this.onmessage?.({ data });
	}

	close(): void {
		this.readyState = 3;
		this.onclose?.({ code: 1000 });
		this.closed.resolve();
	}
}
