/** Accept a QMux session from `Bun.serve`. @module */
import type { WebSocketLike } from "@moq/qmux";
import type { ServerWebSocket } from "bun";

/** Forward Bun's server callbacks to the event handlers owned by Session. */
export class BunSocket implements WebSocketLike {
	binaryType = "arraybuffer";
	readyState = 0;
	readonly protocol: string;
	readonly url: string;
	readonly extensions = "";
	onopen: WebSocketLike["onopen"] = null;
	onmessage: WebSocketLike["onmessage"] = null;
	onerror: WebSocketLike["onerror"] = null;
	onclose: WebSocketLike["onclose"] = null;
	#socket?: ServerWebSocket<BunSocket>;

	constructor(protocol: string, url = "") {
		this.url = url;
		this.protocol = protocol;
	}

	get bufferedAmount(): number {
		return this.#socket?.getBufferedAmount() ?? 0;
	}

	attach(socket: ServerWebSocket<BunSocket>): void {
		this.#socket = socket;
		this.readyState = 1;
		this.onopen?.({});
	}

	send(bytes: Uint8Array<ArrayBuffer>): void {
		if (!this.#socket?.send(bytes)) throw new Error("Bun dropped a WebSocket message");
	}

	close(code?: number, reason?: string): void {
		this.readyState = 2;
		this.#socket?.close(code, reason);
	}

	finish(code: number, reason: string): void {
		this.readyState = 3;
		this.onclose?.({ code, reason });
	}
}
