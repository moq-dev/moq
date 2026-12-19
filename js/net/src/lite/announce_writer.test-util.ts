import { defined } from "../defined.test-util.ts";
import type { MockTransport } from "../mock.ts";
import { DataType } from "./stream.ts";

// Reach the Announce Stream `quic` opens: `reset` resets it with `code`, 0 as a browser reports a closing
// session's, and `stop` fails its writes from then on with the error a peer's STOP_SENDING raises.
// `resetOnOpen` resets it right after its first write, before it carries any claim.
export function announceWriter(
	quic: MockTransport,
	{ resetOnOpen = false } = {},
): { reset(code?: number): void; stop(): void } {
	let announce: WritableStreamDefaultWriter<Uint8Array> | undefined;
	let stopped = false;
	const create = quic.createUnidirectionalStream.bind(quic);
	quic.createUnidirectionalStream = async (options) => {
		const stream = await create(options);
		const getWriter = stream.getWriter.bind(stream);
		stream.getWriter = () => {
			const writer = getWriter();
			const write = writer.write.bind(writer);
			let first = true;
			writer.write = (chunk) => {
				if (first && chunk?.[0] === DataType.Announce) {
					announce = writer;
					if (resetOnOpen) {
						first = false;
						const sent = write(chunk);
						void writer.abort(gone(0));
						return sent;
					}
				}
				first = false;
				if (stopped && writer === announce) {
					return Promise.reject(
						Object.assign(new Error("stopped"), { source: "stream", streamErrorCode: 0 }),
					);
				}
				return write(chunk);
			};
			return writer;
		};
		return stream;
	};
	return {
		reset: (code = 0) => void defined(announce).abort(gone(code)),
		stop: () => {
			stopped = true;
		},
	};
}

function gone(code: number): Error {
	return Object.assign(new Error("gone"), { source: "stream", streamErrorCode: code });
}
