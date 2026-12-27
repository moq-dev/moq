import { spyOn } from "bun:test";
import { defined } from "../defined.test-util.ts";
import type { Producer } from "../group.ts";
import { hooks } from "../internal.ts";
import type { Writer } from "../stream.ts";
import { Group } from "./group.ts";

// Stall only the first stream of this key after its GROUP header. Observe its receiving
// producer without attaching a reader, so the test can see real demand and cancellation.
export function holdFirstFrame(key: bigint) {
	const pause = Promise.withResolvers<void>();
	let stream: Writer | undefined;
	const copies: Producer[] = [];
	const encode = Group.prototype.encodeStream;
	const send = spyOn(Group.prototype, "encodeStream").mockImplementation(async function (
		this: Group,
		writer,
		version,
	) {
		await encode.call(this, writer, version);
		if (this.key !== key || stream) return;
		stream = writer;
		await pause.promise;
	});
	const receive = hooks.receiveGroup;
	const recv = spyOn(hooks, "receiveGroup").mockImplementation((track, header) => {
		const group = receive(track, header);
		if (header.start === key) copies.push(group);
		return group;
	});
	return {
		copies,
		get stream() {
			return defined(stream);
		},
		release: pause.resolve,
		[Symbol.dispose]() {
			send.mockRestore();
			recv.mockRestore();
			pause.resolve();
		},
	};
}
