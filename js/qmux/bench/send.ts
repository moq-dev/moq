/**
 * Sweep stream sending over concurrent streams x payload size, through the public session API to a
 * socket that always has room. Reports the time per STREAM frame and the messages a thousand take: the
 * time must stay flat as streams multiply, and small frames must share messages.
 */
import * as Frame from "../src/frame.ts";
import { Session } from "../src/session.ts";
import type { WebSocketStreamCloseEvent } from "../src/web-socket-stream.ts";

const VERSION = "qmux-02";

async function measure(streams: number, payload: number): Promise<{ us: number; messages: number }> {
	let incoming!: ReadableStreamDefaultController<Uint8Array>;
	let messages = 0;
	const closed = Promise.withResolvers<WebSocketStreamCloseEvent>();
	const session = Session.accept(
		{
			url: "https://example.test/qmux-bench",
			opened: Promise.resolve({
				protocol: VERSION,
				extensions: "",
				readable: new ReadableStream<Uint8Array>({
					start: (controller) => {
						incoming = controller;
					},
				}),
				writable: new WritableStream<Uint8Array>({
					write: () => {
						messages++;
					},
				}),
			}),
			closed: closed.promise,
			close: () => closed.resolve({ closeCode: 1000, reason: "" }),
		},
		{ config: { idleTimeout: null } },
	);
	const unlimited = 1n << 60n;
	const params = {
		...Frame.RECOMMENDED_TRANSPORT_PARAMS,
		initialMaxData: unlimited,
		initialMaxStreamDataUni: unlimited,
		initialMaxStreamsUni: unlimited,
	};
	incoming.enqueue(Frame.encode({ type: "transport_parameters", params }, VERSION));
	await session.ready;
	const writers = await Promise.all(
		// Distinct priorities, as MoQ gives each group.
		Array.from({ length: streams }, async (_, i) =>
			(await session.createUnidirectionalStream({ sendOrder: (i * 7919) % streams })).getWriter(),
		),
	);
	const chunk = new Uint8Array(payload);
	const rounds = Math.max(1, Math.ceil(4096 / streams));
	const run = () =>
		Promise.all(
			writers.map(async (writer) => {
				for (let round = 0; round < rounds; round++) await writer.write(chunk);
			}),
		);
	await run(); // warm up
	messages = 0;
	const start = performance.now();
	await run();
	const elapsed = performance.now() - start;
	const frames = streams * rounds;
	const result = { us: (elapsed * 1000) / frames, messages: (messages * 1000) / frames };
	session.close();
	await closed.promise;
	return result;
}

console.log("streams,payload_bytes,us_per_frame,per_1000_frames_messages");
for (const streams of [1, 16, 256, 4096]) {
	for (const payload of [32, 1024, 16_000]) {
		const samples: Awaited<ReturnType<typeof measure>>[] = [];
		for (let run = 0; run < 7; run++) samples.push(await measure(streams, payload));
		samples.sort((a, b) => a.us - b.us);
		const { us, messages } = samples[3];
		console.log(`${streams},${payload},${us.toFixed(2)},${messages.toFixed(1)}`);
	}
}
