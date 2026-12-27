import { expect, onTestFinished, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { SessionCode, SessionError, StreamCredit } from "./error.ts";
import { toHop } from "./hop.ts";
import { NativeSession } from "./ietf/session.ts";
import { Subscriber as IetfSubscriber } from "./ietf/subscriber.ts";
import { Version as Ietf } from "./ietf/version.ts";
import { StreamId } from "./lite/stream.ts";
import { Subscriber as LiteSubscriber } from "./lite/subscriber.ts";
import { Version as Lite } from "./lite/version.ts";
import * as Path from "./path.ts";
import { createOptions, fakeTransport } from "./transport.test-util.ts";

// A transport whose creates wait for stream credit until `release`, or open at once.
function limited(mode: "queue" | "open") {
	const slot = Promise.withResolvers<void>();
	const created = Promise.withResolvers<void>();
	const aborted = Promise.withResolvers<unknown>();
	const writing = Promise.withResolvers<void>();
	const written: Uint8Array[] = [];
	const options: unknown[] = [];
	const stream = () => ({
		readable: new ReadableStream<Uint8Array>(),
		writable: new WritableStream<Uint8Array>({
			abort: aborted.resolve,
			write: (bytes) => {
				written.push(new Uint8Array(bytes));
				writing.resolve();
			},
		}),
	});
	const quic = fakeTransport({
		closed: new Promise(() => {}),
		createBidirectionalStream: (opts: unknown) => {
			options.push(createOptions(opts));
			created.resolve();
			return mode === "open" ? Promise.resolve(stream()) : slot.promise.then(stream);
		},
	});
	return {
		quic,
		created: created.promise,
		aborted: aborted.promise,
		writing: writing.promise,
		written,
		options,
		release: () => slot.resolve(),
	};
}

const HOUR = Duration.millis(3_600_000);

// A publisher may hold its answer, so a request waits until its caller leaves, as in Rust.
// Cancellation resets opened streams and gives up queued opens without spending their credit.
// A lite-07 subscription waits on credit only while it returns.
for (const protocol of ["lite", "ietf"] as const) {
	for (const mode of ["queue", "open"] as const) {
		if (protocol === "lite" && mode === "queue") continue;
		test(`${protocol}: ${mode} subscribe waits until its subscriber leaves`, async () => {
			const clock = new Manual();
			const installed = clock.install();
			const transport = limited(mode);
			const subscriber =
				protocol === "lite"
					? new LiteSubscriber(transport.quic, Lite.DRAFT_07, toHop(1n))
					: new IetfSubscriber({ session: new NativeSession(transport.quic, Ietf.DRAFT_18, true) });
			const broadcast = subscriber.consume(Path.from("room"));
			const track = broadcast.track("video").subscribe();
			try {
				await transport.created;
				await clock.advance(Duration.ZERO);
				await clock.advance(HOUR);
				expect(track.closed.peek()).toBeUndefined();
				track.close();
				if (mode === "queue") {
					transport.release();
					await clock.advance(Duration.ZERO);
					expect(transport.written).toEqual([]);
				} else {
					await transport.aborted;
				}
				// A lite subscription opens its SUBSCRIBE alongside its TRACK.
				const opened = protocol === "lite" ? 2 : 1;
				expect(transport.options).toEqual(
					Array.from({ length: opened }, () => ({ waitUntilAvailable: false })),
				);
			} finally {
				track.close();
				broadcast.close();
				if (subscriber instanceof LiteSubscriber) subscriber.close();
				installed.close();
			}
		});
	}
}

for (const protocol of ["lite", "ietf"] as const) {
	test(`${protocol}: an unanswered track info waits until its caller leaves`, async () => {
		const clock = new Manual();
		const installed = clock.install();
		const transport = limited("open");
		const subscriber =
			protocol === "lite"
				? new LiteSubscriber(transport.quic, Lite.DRAFT_07, toHop(1n))
				: new IetfSubscriber({ session: new NativeSession(transport.quic, Ietf.DRAFT_18, true) });
		const broadcast = subscriber.consume(Path.from("room"));
		const cancel = new AbortController();
		let failure: unknown;
		const info = broadcast
			.track("video")
			.info({ signal: cancel.signal })
			.catch((err: unknown) => {
				failure = err;
			});
		try {
			await transport.created;
			await clock.advance(HOUR);
			expect(failure).toBeUndefined();
			const left = new Error("left");
			cancel.abort(left);
			await info;
			expect(failure).toBe(left);
			await transport.aborted;
		} finally {
			broadcast.close();
			if (subscriber instanceof LiteSubscriber) subscriber.close();
			installed.close();
		}
	});
}

for (const operation of ["info", "fetch"] as const) {
	for (const mode of ["queue", "open"] as const) {
		test(`lite standalone ${operation}: ${mode} waits until its caller leaves`, async () => {
			const clock = new Manual();
			const installed = clock.install();
			const transport = limited(mode);
			const subscriber = new LiteSubscriber(transport.quic, Lite.DRAFT_07, toHop(1n));
			const cancel = new AbortController();
			let failure: unknown;
			const request = (
				operation === "info"
					? subscriber.resolveTrackInfo(Path.from("room"), "video", undefined, cancel.signal)
					: subscriber.fetchGroup(Path.from("room"), "video", 0n, { signal: cancel.signal })
			).catch((err: unknown) => {
				failure = err;
			});
			try {
				await transport.created;
				await clock.advance(Duration.ZERO);
				await clock.advance(HOUR);
				expect(failure).toBeUndefined();
				const left = new Error("left");
				cancel.abort(left);
				await request;
				expect(failure).toBe(left);
				// Credit granted once the caller has left can't send the request.
				await clock.advance(Duration.ZERO);
				if (mode === "queue") {
					transport.release();
					await clock.advance(Duration.ZERO);
					expect(transport.written).toEqual([]);
				} else {
					await transport.aborted;
				}
				// A fetch opens its FETCH stream alongside the TRACK stream.
				const opened = transport.options as { sendOrder?: number; waitUntilAvailable: boolean }[];
				expect(opened).toHaveLength(operation === "info" ? 1 : 2);
				for (const open of opened) expect(open.waitUntilAvailable).toBe(false);
			} finally {
				subscriber.close();
				installed.close();
			}
		});
	}
}

for (const protocol of ["lite", "ietf"] as const) {
	for (const mode of ["queue", "open"] as const) {
		test(`${protocol} discovery: ${mode} waits for credit and has no deadline`, async () => {
			const clock = new Manual();
			const installed = clock.install();
			const transport = limited(mode);
			// Lite-06 asks on a bidirectional stream of its own; lite-07 asks on its Announce Stream.
			const subscriber =
				protocol === "lite"
					? new LiteSubscriber(transport.quic, Lite.DRAFT_06, toHop(1n))
					: new IetfSubscriber({ session: new NativeSession(transport.quic, Ietf.DRAFT_18, true) });
			const announced = subscriber.wireRoutes();
			try {
				await transport.created;
				await clock.advance(Duration.ZERO);
				await clock.advance(Duration.millis(30_000));
				expect(announced.closed.peek()).toBeUndefined();
				if (mode === "queue") {
					expect(transport.written).toEqual([]);
					transport.release();
					await clock.advance(Duration.ZERO);
					expect(transport.written).not.toEqual([]);
				}
				expect(transport.options).toEqual([{ waitUntilAvailable: false }]);
			} finally {
				announced.close();
				if (subscriber instanceof LiteSubscriber) subscriber.close();
				installed.close();
			}
		});
	}
}

for (const protocol of ["lite", "ietf"] as const) {
	test(`${protocol}: credit granted as the subscriber leaves cannot send a late request`, async () => {
		const clock = new Manual();
		const installed = clock.install();
		const transport = limited("queue");
		const subscriber =
			protocol === "lite"
				? new LiteSubscriber(transport.quic, Lite.DRAFT_07, toHop(1n))
				: new IetfSubscriber({ session: new NativeSession(transport.quic, Ietf.DRAFT_18, true) });
		const broadcast = subscriber.consume(Path.from("room"));
		const track = broadcast.track("video").subscribe();
		try {
			await transport.created;
			track.close();
			transport.release();
			await clock.advance(Duration.ZERO);
			expect(transport.written).toEqual([]);
			const next = broadcast.track("next").subscribe();
			await transport.writing;
			next.close();
		} finally {
			track.close();
			broadcast.close();
			if (subscriber instanceof LiteSubscriber) subscriber.close();
			installed.close();
		}
	});
}

for (const protocol of ["lite", "ietf"] as const) {
	test(`${protocol}: a create the closed session fails reports the session`, async () => {
		onTestFinished(new Manual().install().close);
		const quic = fakeTransport({
			closed: Promise.resolve({ closeCode: SessionCode.Unauthorized, reason: "bye" }),
			createBidirectionalStream: () =>
				Promise.reject(
					Object.assign(new Error("session closed"), { source: "session", streamErrorCode: null }),
				),
		});
		const subscriber =
			protocol === "lite"
				? new LiteSubscriber(quic, Lite.DRAFT_07, toHop(1n))
				: new IetfSubscriber({ quic, session: new NativeSession(quic, Ietf.DRAFT_18, true) });
		const broadcast = subscriber.consume(Path.from("room"));
		const track = broadcast.track("video").subscribe();
		try {
			const failure = await track.closed;
			expect(failure).toBeInstanceOf(SessionError);
			expect((failure as SessionError).code).toBe(SessionCode.Unauthorized);
		} finally {
			track.close();
			broadcast.close();
			if (subscriber instanceof LiteSubscriber) subscriber.close();
		}
	});
}

// A lite-07 subscription's TRACK stays open until its SUBSCRIBE answers, so credit that never
// returns could hold both for good: the subscription fails once its line admits nothing for five
// seconds, leaving the streams admitted after it unused.
test("lite-07: a subscription fails once stream credit stops returning", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const transport = limited("queue");
	const subscriber = new LiteSubscriber(transport.quic, Lite.DRAFT_07, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const track = broadcast.track("video").subscribe();
	try {
		await transport.created;
		await clock.advance(Duration.millis(4_999));
		expect(track.closed.peek()).toBeUndefined();
		await clock.advance(Duration.millis(1));
		expect(await track.closed).toBeInstanceOf(StreamCredit);
		transport.release();
		await clock.advance(Duration.ZERO);
		expect(transport.written).toEqual([]);
		expect(transport.options).toEqual([{ waitUntilAvailable: false }, { waitUntilAvailable: false }]);
	} finally {
		track.close();
		broadcast.close();
		subscriber.close();
		installed.close();
	}
});

// Setups started together queue each SUBSCRIBE right behind its own TRACK, so the TRACK that takes
// the last stream, held until its SUBSCRIBE answers, leaves that SUBSCRIBE next in line rather than
// another setup's TRACK.
test("lite-07: concurrent setups queue each SUBSCRIBE behind its own TRACK", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const admits: (() => void)[] = [];
	const kinds: number[] = [];
	const stream = () => {
		let first = true;
		return {
			readable: new ReadableStream<Uint8Array>(),
			writable: new WritableStream<Uint8Array>({
				write: (bytes) => {
					if (first) kinds.push(bytes[0]);
					first = false;
				},
			}),
		};
	};
	const quic = fakeTransport({
		closed: new Promise(() => {}),
		createBidirectionalStream: () => new Promise((resolve) => admits.push(() => resolve(stream()))),
	});
	const subscriber = new LiteSubscriber(quic, Lite.DRAFT_07, toHop(1n));
	const broadcast = subscriber.consume(Path.from("room"));
	const tracks = ["a", "b", "c"].map((name) => broadcast.track(name).subscribe());
	try {
		await clock.advance(Duration.ZERO);
		// One stream at a time, each to the next open in line.
		for (let i = 0; i < 6; i++) {
			admits.shift()?.();
			await clock.advance(Duration.ZERO);
		}
		const pair = [StreamId.Track, StreamId.Subscribe];
		expect(kinds).toEqual([...pair, ...pair, ...pair]);
	} finally {
		for (const track of tracks) track.close();
		broadcast.close();
		subscriber.close();
		installed.close();
	}
});
