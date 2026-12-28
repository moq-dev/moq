/**
 * Sweep WebSocket uploads over link rate x send buffer size.
 * The socket drains `bufferedAmount` at the link rate, as one behind a bloated uplink does.
 * Measure a 300 KB transfer, throughput under sustained load and how long an urgent frame
 * submitted mid-upload waits behind bytes already committed to the socket.
 */
import * as Frame from "../src/frame.ts";
import { Session } from "../src/session.ts";
import type { WebSocketLike } from "../src/socket.ts";

const VERSION = "qmux-02";
const URGENT = 0xee;

/** An open socket whose sends leave in order at `rate` bytes per millisecond. */
class Link implements WebSocketLike {
	binaryType = "";
	readyState = 1;
	readonly protocol = VERSION;
	readonly extensions = "";
	onopen: WebSocketLike["onopen"] = null;
	onmessage: WebSocketLike["onmessage"] = null;
	onerror: WebSocketLike["onerror"] = null;
	onclose: WebSocketLike["onclose"] = null;

	readonly rate: number;
	sent = 0;
	/** When everything sent so far will have left. */
	idleAt = 0;
	/** When the urgent frame will have left. */
	urgentAt = 0;

	constructor(rate: number) {
		this.rate = rate;
	}

	get bufferedAmount(): number {
		return Math.max(0, (this.idleAt - performance.now()) * this.rate);
	}

	send(data: string | ArrayBufferLike | ArrayBufferView): void {
		const bytes = data as Uint8Array;
		this.sent += bytes.byteLength;
		this.idleAt = Math.max(this.idleAt, performance.now()) + bytes.byteLength / this.rate;
		for (const frame of Frame.decodeRecord(bytes)) {
			if (frame.type === "stream" && frame.data[0] === URGENT) this.urgentAt = this.idleAt;
		}
	}

	close(): void {
		this.readyState = 3;
		this.onclose?.({ code: 1000 });
	}
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

async function measure(
	mbps: number,
	sendBufferSize: number,
): Promise<{ speed: number; latency: number; frame: number }> {
	const link = new Link((mbps * 1e6) / 8 / 1000);
	const session = Session.accept(link, { sendBufferSize, config: { idleTimeout: null } });
	const unlimited = 1n << 60n;
	const params = {
		...Frame.RECOMMENDED_TRANSPORT_PARAMS,
		initialMaxData: unlimited,
		initialMaxStreamDataUni: unlimited,
	};
	link.onmessage?.({ data: Frame.encode({ type: "transport_parameters", params }, VERSION) });
	await session.ready;
	const bulk = (await session.createUnidirectionalStream({ sendOrder: 0 })).getWriter();
	const urgent = (await session.createUnidirectionalStream({ sendOrder: 1 })).getWriter();

	// Measure completion at the far end of the link, including the last queued record.
	const sentAt = performance.now();
	await bulk.write(new Uint8Array(300_000));
	const frame = link.idleAt - sentAt;
	await sleep(link.idleAt - performance.now());

	let running = true;
	const upload = (async () => {
		const chunk = new Uint8Array(1 << 20);
		while (running) await bulk.write(chunk);
	})().catch(() => {});
	await sleep(100);
	const start = performance.now();
	const before = link.sent - link.bufferedAmount;
	const latencies: number[] = [];
	for (let i = 0; i < 15; i++) {
		await sleep(23); // off the socket poll interval
		const at = performance.now();
		await urgent.write(new Uint8Array(1200).fill(URGENT));
		latencies.push(link.urgentAt - at);
	}
	const left = link.sent - link.bufferedAmount - before;
	const speed = left / 1024 / 1024 / ((performance.now() - start) / 1000);
	running = false;
	session.close();
	link.close();
	await upload;
	latencies.sort((a, b) => a - b);
	return { speed, latency: latencies[7], frame };
}

console.log("link_mbps,send_buffer_kib,mib_per_s,urgent_latency_ms,frame_300kb_ms");
for (const mbps of [2, 10, 25, 50, 100, 400]) {
	for (const kib of [16, 64, 256, 1024]) {
		const { speed, latency, frame } = await measure(mbps, kib * 1024);
		console.log(`${mbps},${kib},${speed.toFixed(2)},${latency.toFixed(1)},${frame.toFixed(1)}`);
	}
}
process.exit(0);
