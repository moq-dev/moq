import { describe, expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { BacklogSink, SendScheduler, type SendSink } from "./scheduler.ts";

/** A sink that starts backpressured; `release()` admits exactly one write. */
class GatedSink implements SendSink {
	written: number[] = [];
	#gate: Promise<void>;
	#open!: () => void;
	#admits = 0;
	#onWrite?: () => void;

	constructor() {
		this.#gate = new Promise((resolve) => {
			this.#open = resolve;
		});
	}

	/** Record each written frame's first byte so tests can assert ordering. */
	onWrite(fn: () => void) {
		this.#onWrite = fn;
	}

	#failed = Promise.withResolvers<void>();
	readonly closed = this.#failed.promise;

	/** Fail the socket. */
	fail(err: Error) {
		this.#failed.reject(err);
	}

	async ready(): Promise<void> {
		while (this.#admits <= 0) {
			await this.#gate;
			this.#gate = new Promise((resolve) => {
				this.#open = resolve;
			});
		}
	}

	write(bytes: Uint8Array): void {
		this.#admits -= 1;
		this.written.push(bytes[0]);
		this.#onWrite?.();
	}

	/** Allow `n` more writes through. */
	release(n = 1): void {
		this.#admits += n;
		this.#open();
	}

	/** Synchronous backpressure probe: room iff there's an unused admit. */
	wantsMore(): boolean {
		return this.#admits > 0;
	}

	async flush(): Promise<void> {}
}

/** Yield to the event loop `n` times to let queued work run. */
async function tick(n = 1): Promise<void> {
	for (let i = 0; i < n; i++) {
		await yieldNow();
	}
}

/** Wait until `fn()` is true, throwing if it never becomes true within budget -
 *  so a scheduler regression fails the test instead of silently proceeding. */
async function until(fn: () => boolean, tries = 200): Promise<void> {
	for (let i = 0; i < tries && !fn(); i++) {
		await yieldNow();
	}
	if (!fn()) throw new Error("until: condition not met within timeout");
}

const frame = (tag: number) => new Uint8Array([tag]);

describe("SendScheduler", () => {
	test("control frames preempt stream data", async () => {
		const sink = new GatedSink();
		const sched = new SendScheduler(sink);

		sched.setSendOrder(1n, 0);
		void sched.enqueueStream(1n, frame(10));
		void sched.enqueueStream(2n, frame(20));
		sched.enqueueControl(frame(99));

		await tick(5); // let everything queue
		sink.release(3);
		await until(() => sink.written.length === 3);

		expect(sink.written[0]).toBe(99); // control first
	});

	test("higher sendOrder is sent first", async () => {
		const sink = new GatedSink();
		const sched = new SendScheduler(sink);

		sched.setSendOrder(1n, 5);
		sched.setSendOrder(2n, 1);
		sched.setSendOrder(3n, 9);
		void sched.enqueueStream(1n, frame(5));
		void sched.enqueueStream(2n, frame(1));
		void sched.enqueueStream(3n, frame(9));

		await tick(5);
		sink.release(3);
		await until(() => sink.written.length === 3);

		expect(sink.written).toEqual([9, 5, 1]);
	});

	test("round-robin among equal sendOrder", async () => {
		const sink = new GatedSink();
		const sched = new SendScheduler(sink);
		sched.setSendOrder(1n, 0);
		sched.setSendOrder(2n, 0);

		// Each stream re-arms after its frame is written, like a real writer task.
		let aLeft = 3;
		let bLeft = 3;
		const armA = () => {
			if (aLeft-- > 0) void sched.enqueueStream(1n, frame(0xa)).then(armA);
		};
		const armB = () => {
			if (bLeft-- > 0) void sched.enqueueStream(2n, frame(0xb)).then(armB);
		};
		armA();
		armB();

		await tick(5);
		sink.release(6);
		await until(() => sink.written.length === 6);

		// Strict alternation A,B,A,B,A,B (0xa, 0xb).
		expect(sink.written).toEqual([0xa, 0xb, 0xa, 0xb, 0xa, 0xb]);
	});

	test("promoting a stream mid-backlog lets it jump ahead", async () => {
		const sink = new GatedSink();
		const sched = new SendScheduler(sink);
		sched.setSendOrder(1n, 0);
		sched.setSendOrder(2n, 0);
		void sched.enqueueStream(1n, frame(1));
		void sched.enqueueStream(2n, frame(2));

		await tick(5);
		sched.setSendOrder(2n, 100); // promote stream 2 while both are queued
		sink.release(2);
		await until(() => sink.written.length === 2);

		expect(sink.written).toEqual([2, 1]);
	});

	test("control is not starved by a stream flood", async () => {
		const sink = new GatedSink();
		const sched = new SendScheduler(sink);
		sched.setSendOrder(1n, 0);

		let left = 50;
		const arm = () => {
			if (left-- > 0) void sched.enqueueStream(1n, frame(1)).then(arm);
		};
		arm();
		await tick(5);

		sink.release(5); // drain a few stream frames
		await until(() => sink.written.length === 5);
		sched.enqueueControl(frame(99)); // control arrives mid-flood
		sink.release(1);
		await until(() => sink.written.length === 6);

		expect(sink.written[5]).toBe(99); // served on the very next write
	});

	test("datagrams are sent after control but ahead of stream data", async () => {
		const sink = new GatedSink();
		const sched = new SendScheduler(sink);

		// Give the transport room first, so the datagram is admitted (a datagram
		// enqueued under backpressure would be dropped - see the next test).
		sink.release(3);
		sched.setSendOrder(1n, 0);
		void sched.enqueueStream(1n, frame(10));
		sched.enqueueDatagram(frame(50));
		sched.enqueueControl(frame(99));

		await until(() => sink.written.length === 3);
		expect(sink.written).toEqual([99, 50, 10]); // control, then datagram, then stream
	});

	test("a datagram enqueued under transport backpressure is dropped", async () => {
		const sink = new GatedSink();
		const sched = new SendScheduler(sink);

		// Sink is gated (no room): the datagram is shed on enqueue...
		sched.enqueueDatagram(frame(50));
		// ...but a control frame still queues (lossless) and flushes once released.
		sched.enqueueControl(frame(99));

		sink.release(5);
		await until(() => sink.written.length === 1);
		await tick(3); // give any wrongly-queued datagram a chance to appear
		expect(sink.written).toEqual([99]); // datagram dropped, control sent
	});

	test("datagrams are dropped once the lane is full even with room", async () => {
		const sink = new GatedSink();
		const sched = new SendScheduler(sink);

		// Plenty of room, so wantsMore() stays true across the synchronous burst;
		// the lane cap (DATAGRAM_QUEUE_LIMIT = 1024) is what sheds the excess.
		sink.release(2000);
		for (let i = 0; i < 1030; i++) sched.enqueueDatagram(frame(1));

		await until(() => sink.written.length === 1024, 500);
		await tick(3);
		expect(sink.written.length).toBe(1024);
	});

	test("dropStream discards queued data and rejects its promise", async () => {
		const sink = new GatedSink();
		const sched = new SendScheduler(sink);
		sched.setSendOrder(1n, 0);

		const p = sched.enqueueStream(1n, frame(1));
		const rejected = p.then(
			() => "resolved",
			() => "rejected",
		);
		sched.dropStream(1n, new Error("reset"));
		sink.release(5);
		await tick(10);

		expect(await rejected).toBe("rejected");
		expect(sink.written).toEqual([]); // nothing written
	});

	test("close drops everything queued and resolves once the final frame is written", async () => {
		const sink = new GatedSink();
		const sched = new SendScheduler(sink);
		sched.setSendOrder(1n, 0);

		const p = sched.enqueueStream(1n, frame(1));
		const settled = p.then(
			() => "resolved",
			() => "rejected",
		);
		sched.enqueueControl(frame(98));
		let flushed = false;
		const closed = sched.close(new Error("closing"), frame(99)).then(() => {
			flushed = true;
		});

		await tick(5);
		expect(flushed).toBe(false); // the sink hasn't taken it yet

		sink.release(5);
		await closed;

		expect(await settled).toBe("rejected");
		expect(sink.written).toEqual([99]); // only the final frame
	});

	test("a failed socket rejects queued streams and tears the scheduler down", async () => {
		const sink = new GatedSink();
		let failed: Error | undefined;
		const sched = new SendScheduler(sink, {
			onFail: (err) => {
				failed = err;
			},
		});
		const queued = sched.enqueueStream(1n, frame(1)).then(
			() => "resolved",
			(e) => `rejected:${e.message}`,
		);
		sink.fail(new Error("boom"));

		expect(await queued).toBe("rejected:boom");
		await expect(sched.enqueueStream(2n, frame(2))).rejects.toThrow("boom");
		expect(failed?.message).toBe("boom");
		expect(sink.written).toEqual([]);
	});

	test("enqueueStream rejects a duplicate frame for the same stream", async () => {
		const sink = new GatedSink();
		const sched = new SendScheduler(sink);
		sched.setSendOrder(1n, 0);

		const first = sched.enqueueStream(1n, frame(1));
		// Second enqueue for the same stream before the first is serviced.
		await expect(sched.enqueueStream(1n, frame(2))).rejects.toThrow("already has a queued frame");

		// The original frame is untouched and still delivers.
		sink.release(1);
		await first;
		expect(sink.written).toEqual([1]);
	});

	test("onActivity fires once per write, after it drains", async () => {
		const sink = new GatedSink();
		let activity = 0;
		const sched = new SendScheduler(sink, { onActivity: () => activity++ });
		sched.setSendOrder(1n, 0);
		void sched.enqueueStream(1n, frame(1));
		sched.enqueueControl(frame(99));

		await tick(5);
		sink.release(2);
		await until(() => sink.written.length === 2);
		await tick(5);
		// The second write has yet to drain.
		expect(activity).toBe(1);
		sink.release(1);
		await until(() => activity === 2);
	});
});

/** The first byte of each frame, in records of three-byte frames. */
class RecordSink extends GatedSink {
	records: Uint8Array[] = [];
	override write(bytes: Uint8Array): void {
		super.write(bytes);
		this.records.push(bytes);
	}
	get tags(): number[][] {
		return this.records.map((bytes) => Array.from(bytes).filter((_, i) => i % 3 === 0));
	}
}

describe("record batching", () => {
	const small = (tag: number) => new Uint8Array([tag, tag, tag]);

	test("everything queued shares one record, in priority order", async () => {
		const sink = new RecordSink();
		const updates = [small(3), small(4)];
		let activity = 0;
		const sched = new SendScheduler(sink, {
			maxRecordSize: () => 100,
			pending: () => updates.shift(),
			onActivity: () => activity++,
		});
		sink.release(1); // room for a datagram
		sched.setSendOrder(1n, 1);
		sched.setSendOrder(2n, 9);
		const low = sched.enqueueStream(1n, small(8));
		const high = sched.enqueueStream(2n, small(7));
		sched.enqueueDatagram(small(6));
		sched.replaceControl("ping", small(5));
		sched.notify();
		sched.enqueueControl(small(1));
		sched.enqueueControl(small(2));

		await Promise.all([low, high]);
		expect(sink.tags).toEqual([[1, 2, 3, 4, 5, 6, 7, 8]]);
		sink.release(1);
		await tick(5);
		expect(activity).toBe(1);
	});

	test("a record stops at the first frame that doesn't fit, rather than let a lower one pass it", async () => {
		const sink = new RecordSink();
		const sched = new SendScheduler(sink, { maxRecordSize: () => 8 });
		sched.setSendOrder(1n, 3);
		sched.setSendOrder(2n, 2);
		sched.setSendOrder(3n, 1);
		void sched.enqueueStream(1n, small(1));
		void sched.enqueueStream(2n, new Uint8Array(9).fill(2)); // over the limit, so alone
		void sched.enqueueStream(3n, small(3));
		await tick(5);
		sink.release(3);
		await until(() => sink.records.length === 3);
		expect(sink.records.map((r) => r.byteLength)).toEqual([3, 9, 3]);
		expect(sink.tags.map((t) => t[0])).toEqual([1, 2, 3]);
	});

	test("window updates are only taken once there is room to send them", async () => {
		const sink = new RecordSink();
		const updates = [small(9)];
		const sched = new SendScheduler(sink, { maxRecordSize: () => 19, pending: () => updates.shift() });
		sched.enqueueControl(small(1));
		sched.notify();
		await tick(5);
		sink.release(1);
		await until(() => sink.records.length === 1);
		expect(updates.length).toBe(1);
		sink.release(1);
		await until(() => sink.records.length === 2);
		expect(sink.tags).toEqual([[1], [9]]);
	});

	test("a stream dropped before its record is written is left out, and the rest still send", async () => {
		const sink = new RecordSink();
		const sched = new SendScheduler(sink, { maxRecordSize: () => 100 });
		const dropped = sched.enqueueStream(1n, small(1)).then(
			() => "resolved",
			() => "rejected",
		);
		const kept = sched.enqueueStream(2n, small(2));
		await tick(5);
		sched.dropStream(1n, new Error("reset"));
		sink.release(1);
		await kept;
		expect(await dropped).toBe("rejected");
		expect(sink.tags).toEqual([[2]]);
	});

	test("a record a slow sink still holds is never overwritten by later frames", async () => {
		const held: { bytes: Uint8Array; resolve: () => void }[] = [];
		const writable = new WritableStream<Uint8Array>({
			write: (bytes) => new Promise<void>((resolve) => held.push({ bytes, resolve })),
		});
		const sched = new SendScheduler(new BacklogSink(writable, 1 << 20), { maxRecordSize: () => 100 });
		const seen: number[] = [];
		for (let round = 0; round < 4; round++) {
			// Each resolves once the backlog has room, long before its bytes reach the socket.
			await Promise.all([1, 2, 3].map((id) => sched.enqueueStream(BigInt(id), small(round * 3 + id))));
		}
		while (seen.length < 12) {
			await until(() => held.length > 0);
			const { bytes, resolve } = held.shift() as (typeof held)[number];
			for (let i = 0; i < bytes.byteLength; i += 3) {
				expect(bytes.subarray(i, i + 3)).toEqual(small(bytes[i]));
				seen.push(bytes[i]);
			}
			resolve();
		}
		expect(seen).toEqual([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
	});
});

/** A writable that counts writes like the native `WebSocketStream`, completing each only on `complete()`. */
function heldWritable() {
	const written: number[] = [];
	const held: { resolve: () => void; reject: (err: Error) => void }[] = [];
	const writable = new WritableStream<Uint8Array>({
		write: (chunk) =>
			new Promise<void>((resolve, reject) => {
				written.push(chunk.byteLength);
				held.push({ resolve, reject });
			}),
	});
	return { writable, written, held };
}

describe("BacklogSink", () => {
	test("only bytes past the mark are backpressure, not a write in flight", async () => {
		const { writable, held } = heldWritable();
		const sink = new BacklogSink(writable, 100);

		sink.write(new Uint8Array(60));
		expect(sink.wantsMore()).toBe(true);
		// Handed over at once, queued in the writable behind the first.
		sink.write(new Uint8Array(60));
		expect(sink.wantsMore()).toBe(false);

		let accepted = false;
		void sink.ready().then(() => {
			accepted = true;
		});
		await tick(3);
		expect(accepted).toBe(false);
		held.shift()?.resolve();
		await until(() => accepted);
		expect(sink.wantsMore()).toBe(true);
	});

	test("raising the mark makes room", async () => {
		const { writable } = heldWritable();
		const sink = new BacklogSink(writable, 10);
		let accepted = false;
		sink.write(new Uint8Array(20));
		void sink.ready().then(() => {
			accepted = true;
		});
		await tick(3);
		expect(accepted).toBe(false);
		sink.setHighWaterMark(20);
		await until(() => accepted);
	});

	test("a failed write fails ready and flush", async () => {
		const { writable, held } = heldWritable();
		const sink = new BacklogSink(writable, 100);
		sink.write(new Uint8Array(1));
		await until(() => held.length === 1);
		const flushed = sink.flush();
		held.shift()?.reject(new Error("socket gone"));
		await expect(flushed).rejects.toThrow("socket gone");
		expect(sink.wantsMore()).toBe(false);
		await expect(sink.ready()).rejects.toThrow("socket gone");
	});

	test("close resolves only once the close frame's write completes", async () => {
		const { writable, written, held } = heldWritable();
		const sched = new SendScheduler(new BacklogSink(writable, 100));
		let done = false;
		void sched.close(new Error("closed"), frame(9)).then(() => {
			done = true;
		});
		await until(() => written.length === 1);
		await tick(3);
		expect(done).toBe(false);
		held.shift()?.resolve();
		await until(() => done);
	});
});
