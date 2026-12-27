import { afterEach, expect, test } from "bun:test";
import { Duration, sleep, yieldNow } from "@moq/clock";
import { Session as Qmux } from "@moq/qmux";
import { Signal } from "@moq/signals";
import * as fc from "fast-check";
import { useManualClock } from "./clock.test-util.ts";
import { Attempt, History } from "./connection/diagnostics.ts";
import { StreamCode, StreamCredit } from "./error.ts";
import { Version } from "./lite/version.ts";
import { createMockTransportPair } from "./mock.ts";
import { lines, type OpenStream } from "./open.ts";
import { Writer } from "./stream.ts";
import { fakeTransport } from "./transport.test-util.ts";

const manual = useManualClock();

const version = Version.DRAFT_07;
const never = new Promise<void>(() => {});

// A qmux session pair over an in-memory socket, the server granting `maxStreams`.
function qmuxPair(maxStreams?: number): { client: WebTransport; server: WebTransport } {
	const socket = (readable: ReadableStream<Uint8Array>, writable: WritableStream<Uint8Array>) => {
		const closed = Promise.withResolvers<{ closeCode: number; reason: string }>();
		return {
			url: "",
			opened: Promise.resolve({ readable, writable, extensions: "", protocol: "qmux-01" }),
			closed: closed.promise,
			close: () => closed.resolve({ closeCode: 1000, reason: "" }),
		};
	};
	// Copied, since a sender may reuse its buffer once a write resolves.
	const pipe = () =>
		new TransformStream<Uint8Array, Uint8Array>({ transform: (chunk, c) => c.enqueue(chunk.slice()) });
	const up = pipe();
	const down = pipe();
	const config = { idleTimeout: null };
	const client = new Qmux(socket(down.readable, up.writable), { config });
	const server = Qmux.accept(socket(up.readable, down.writable), { config: { ...config, maxStreams } });
	return { client, server };
}

function openGroup(quic: WebTransport, sendOrder: number): Promise<Writer> {
	return Writer.tryOpen(quic, { version, sendOrder, cancel: never, group: true }) as Promise<Writer>;
}

function orders(quic: WebTransport): number[] {
	return lines(quic)
		.streams.list()
		.map((stream) => stream.sendOrder);
}

test("group streams are listed lowest send order first until they close or reset", async () => {
	const { client, server } = createMockTransportPair();
	const first = await openGroup(client, 1);
	const second = await openGroup(client, 3);
	await Writer.open(client, { version });
	const third = await openGroup(client, 2);
	expect(orders(client)).toEqual([1, 2, 3]);

	second.setPriority(0);
	expect(orders(client)).toEqual([0, 1, 2]);

	first.close();
	second.reset(new Error("cancel"));
	expect(orders(client)).toEqual([2]);
	third.close();
	expect(orders(client)).toEqual([]);
	client.close();
	server.close();
});

test("a qmux group stream reports what the peer has acknowledged", async () => {
	const { client, server } = qmuxPair();
	const stream = await openGroup(client, 0);
	const [listed] = lines(client).streams.list();
	expect(listed).toBe(stream);
	expect(await listed.acknowledged()).toBe(true);

	const write = stream.write(new Uint8Array(1024));
	expect(await listed.acknowledged()).toBe(false);
	await write;
	expect(await listed.acknowledged()).toBe(true);

	stream.reset(new Error("cancel"));
	expect(await stream.acknowledged()).toBe(false);
	client.close();
	server.close();
});

test("a WebTransport stream reports acknowledgements only where getStats() answers", async () => {
	const { client, server } = createMockTransportPair();
	const create = client.createUnidirectionalStream.bind(client);
	const open = async (stats: object) => {
		client.createUnidirectionalStream = async (options) => Object.assign(await create(options), stats) as never;
		const stream = await openGroup(client, 0);
		await stream.write(new Uint8Array(10));
		return stream;
	};

	// Chromium answers.
	let bytesAcknowledged = 9;
	const chromium = await open({ getStats: async () => ({ bytesAcknowledged }) });
	expect(await chromium.acknowledged()).toBe(false);
	bytesAcknowledged = 10;
	expect(await chromium.acknowledged()).toBe(true);

	// Firefox has the method, but rejects it.
	const firefox = await open({ getStats: () => Promise.reject(new Error("not supported")) });
	expect(await firefox.delivered()).toBeUndefined();
	expect(await firefox.acknowledged()).toBeUndefined();

	// Safari lacks it.
	const safari = await open({});
	expect(await safari.acknowledged()).toBeUndefined();
	client.close();
	server.close();
});

test("an open refused for credit resets the lowest stream below it at once, one per waiting open", async () => {
	const { client, server } = qmuxPair(2);
	const history = new History();
	new Attempt(history, 1).attach(client);
	try {
		const low = await openGroup(client, 1);
		const mid = await openGroup(client, 2);
		await low.write(new Uint8Array(16));
		await mid.write(new Uint8Array(16));

		const below = Promise.withResolvers<void>();
		const pending = Writer.tryOpen(client, { version, sendOrder: 0, cancel: below.promise, group: true });
		await yieldNow();
		expect(orders(client)).toEqual([1, 2]);
		below.resolve();
		expect(await pending).toBeUndefined();

		const waiting = openGroup(client, 5);
		await yieldNow();
		expect(orders(client)).toEqual([2]);
		await expect(low.closed).rejects.toThrow("lagged");
		expect(history.snapshot()).toMatchObject([{ kind: "stream_reset", streamCode: StreamCode.TooFarBehind }]);

		// The reset's credit will reach this open instead, so the one still waiting is owed another.
		const higher = openGroup(client, 10);
		await yieldNow();
		expect(orders(client)).toEqual([]);

		// The peer is done with both reset streams, returning their credit.
		const incoming = server.incomingUnidirectionalStreams.getReader();
		for (let i = 0; i < 2; i++) {
			const { value } = await incoming.read();
			await value?.cancel();
		}
		expect((await higher).sendOrder).toBe(10);
		expect((await waiting).sendOrder).toBe(5);
	} finally {
		client.close();
		server.close();
	}
});

/**
 * A transport granting `credit` streams, answering each create `delay` after it is made, as
 * measured in Chrome 159 and Firefox 157: neither reads `waitUntilAvailable`, and without credit
 * Chrome refuses a create where Firefox leaves it pending. A "standard" one does as the option
 * says. A stream returns its credit only through `grant`.
 */
function browser(engine: "chrome" | "firefox" | "standard", credit: number) {
	const transport = { credit, delay: Duration.ZERO, creates: 0 };
	const pending: (() => void)[] = [];
	const closed = Promise.withResolvers<WebTransportCloseInfo>();
	let failure: Error | undefined;
	const create = async <T>(options: object | undefined, stream: () => T): Promise<T> => {
		transport.creates++;
		const waits =
			engine === "firefox" ||
			(engine === "standard" && (options as { waitUntilAvailable?: boolean })?.waitUntilAvailable);
		if (!transport.delay.isZero()) await sleep(transport.delay);
		if (failure) throw failure;
		if (transport.credit === 0) {
			if (!waits) throw new DOMException("Failed to create send stream.", "NetworkError");
			await new Promise<void>((resolve) => pending.push(resolve));
			if (failure) throw failure;
		}
		transport.credit--;
		return stream();
	};
	const quic = fakeTransport({
		closed: closed.promise,
		createUnidirectionalStream: (options) => create(options, () => new WritableStream()),
		createBidirectionalStream: (options) =>
			create(options, () => ({ readable: new ReadableStream(), writable: new WritableStream() })),
	});
	return Object.assign(transport, {
		quic,
		grant() {
			transport.credit++;
			pending.shift()?.();
		},
		close() {
			failure = new Error("session closed");
			for (const fail of pending.splice(0)) fail();
			closed.resolve({});
		},
	});
}

const userAgent = {
	chrome: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36",
	firefox: "Mozilla/5.0 (X11; Linux x86_64; rv:157.0) Gecko/20100101 Firefox/157.0",
};
const native = navigator.userAgent;
function pretend(agent: string) {
	Object.defineProperty(navigator, "userAgent", { value: agent, configurable: true });
}
afterEach(() => pretend(native));

test("a create slower than the round trip resets nothing in Chrome while credit remains", async () => {
	pretend(userAgent.chrome);
	const clock = manual();
	const transport = browser("chrome", 10);
	lines(transport.quic).probe = new Signal({ rtt: Duration.millis(2) });
	await openGroup(transport.quic, 1);
	transport.delay = Duration.secs(1);
	const high = openGroup(transport.quic, 2);
	await clock.advance(Duration.secs(1));
	expect((await high).sendOrder).toBe(2);
	expect(orders(transport.quic)).toEqual([1, 2]);
});

test("a create slower than the round trip resets nothing in Firefox until 100 ms", async () => {
	pretend(userAgent.firefox);
	const clock = manual();
	const transport = browser("firefox", 10);
	lines(transport.quic).probe = new Signal({ rtt: Duration.millis(2) });
	const low = await openGroup(transport.quic, 1);
	transport.delay = Duration.millis(99);
	const high = openGroup(transport.quic, 2);
	await clock.advance(Duration.millis(99));
	expect((await high).sendOrder).toBe(2);
	expect(orders(transport.quic)).toEqual([1, 2]);

	// Out of credit, the create is still pending then.
	transport.credit = 0;
	transport.delay = Duration.ZERO;
	const waiting = openGroup(transport.quic, 3);
	await clock.advance(Duration.millis(99));
	expect(orders(transport.quic)).toEqual([1, 2]);
	await clock.advance(Duration.millis(1));
	expect(orders(transport.quic)).toEqual([2]);
	await expect(low.closed).rejects.toThrow("lagged");
	transport.grant();
	expect((await waiting).sendOrder).toBe(3);
});

test("a browser that refuses for credit makes room at once, then is asked until it returns", async () => {
	pretend(userAgent.chrome);
	const clock = manual();
	const transport = browser("chrome", 2);
	const low = await openGroup(transport.quic, 1);
	await openGroup(transport.quic, 2);

	const high = openGroup(transport.quic, 5);
	const higher = openGroup(transport.quic, 6);
	await clock.advance(Duration.ZERO);
	expect(orders(transport.quic)).toEqual([]);
	await expect(low.closed).rejects.toThrow("lagged");

	// Asked at 10, 30, 70, 150 and 250 ms: one create at a time however many wait.
	transport.creates = 0;
	await clock.advance(Duration.millis(250));
	expect(transport.creates).toBe(5);
	transport.grant();
	await clock.advance(Duration.millis(100));
	expect((await higher).sendOrder).toBe(6);
	// Credit returned, so the line asks for the other soon after it is refused again.
	transport.grant();
	await clock.advance(Duration.millis(10));
	expect((await high).sendOrder).toBe(5);

	// With nobody waiting, nothing is asked.
	transport.creates = 0;
	await clock.advance(Duration.secs(10));
	expect(transport.creates).toBe(0);
});

test("opens joining a line without credit do not lengthen its pause", async () => {
	pretend(userAgent.chrome);
	const clock = manual();
	const transport = browser("chrome", 1);
	await openGroup(transport.quic, 1);
	const high = openGroup(transport.quic, 5);
	const failed = [];
	for (let i = 0; i < 5; i++) {
		await clock.advance(Duration.millis(2));
		failed.push(openGroup(transport.quic, 0).catch(() => undefined));
	}
	await clock.advance(Duration.ZERO);
	transport.grant();
	await clock.advance(Duration.millis(10));
	expect((await high).sendOrder).toBe(5);
	transport.close();
	await clock.advance(Duration.secs(1));
	await Promise.all(failed);
});

test("an open that joins after credit returned takes it rather than reset a stream", async () => {
	pretend(userAgent.chrome);
	const clock = manual();
	const transport = browser("chrome", 1);
	await openGroup(transport.quic, 3);
	const cancel = Promise.withResolvers<void>();
	const below = Writer.tryOpen(transport.quic, { version, sendOrder: 1, cancel: cancel.promise, group: true });
	await clock.advance(Duration.millis(200));
	transport.grant();
	expect((await openGroup(transport.quic, 5)).sendOrder).toBe(5);
	expect(orders(transport.quic)).toEqual([3, 5]);
	cancel.resolve();
	expect(await below).toBeUndefined();
	// The abandoned wait leaves no timer asking.
	transport.creates = 0;
	await clock.advance(Duration.secs(1));
	expect(transport.creates).toBe(0);
	transport.grant();
	expect((await openGroup(transport.quic, 1)).sendOrder).toBe(1);
});

test("every open waiting for credit fails once the session closes, and so does a later one", async () => {
	pretend(userAgent.chrome);
	const clock = manual();
	const transport = browser("chrome", 0);
	const opens = [1, 2, 3].map((order) => openGroup(transport.quic, order));
	const failed = Promise.allSettled(opens);
	await clock.advance(Duration.millis(5));
	transport.close();
	for (const open of await failed) expect(open).toMatchObject({ reason: { message: "session closed" } });
	await expect(openGroup(transport.quic, 4)).rejects.toThrow("session closed");
});

// Whatever order opens, cancels, returning credit and time come in, a reset follows only a
// transport with no credit, and every open still waiting gets a stream once credit returns.
test.each(["chrome", "standard"] as const)(
	"random opens on a %s transport reset only without credit",
	async (engine) => {
		pretend(userAgent.chrome);
		const step = fc.oneof(
			{ weight: 3, arbitrary: fc.record({ kind: fc.constant("open" as const), rank: fc.nat(9) }) },
			fc.record({ kind: fc.constant("cancel" as const), index: fc.nat(9) }),
			fc.record({ kind: fc.constant("grant" as const) }),
			fc.record({ kind: fc.constant("finish" as const) }),
			fc.record({ kind: fc.constant("wait" as const), ms: fc.nat(200) }),
		);
		const plan = fc.record({ credit: fc.nat(3), steps: fc.array(step, { minLength: 10, maxLength: 60 }) });
		await fc.assert(
			fc.asyncProperty(plan, async ({ credit, steps }) => {
				const clock = manual();
				const transport = browser(engine, credit);
				const { uni, streams } = lines(transport.quic);
				const live: OpenStream[] = [];
				const waiting: { cancel: AbortController; done: Promise<unknown> }[] = [];
				let needless = 0;
				// Streams the publisher or a reset ended, whose credit has yet to return.
				let ended = 0;
				const open = (rank: number) => {
					const cancel = new AbortController();
					const entry = {
						cancel,
						done: uni.open(rank, cancel.signal).then((stream) => {
							waiting.splice(waiting.indexOf(entry), 1);
							if (!stream) return;
							const group = {
								sendOrder: rank,
								acknowledged: async () => undefined,
								preempt: () => {
									if (transport.credit > 0) needless++;
									end(group);
								},
							};
							live.push(group);
							streams.add(group);
						}),
					};
					waiting.push(entry);
				};
				const end = (group: OpenStream) => {
					live.splice(live.indexOf(group), 1);
					streams.delete(group);
					ended++;
				};
				for (const step of steps) {
					if (step.kind === "open") open(step.rank);
					else if (step.kind === "cancel") waiting[step.index]?.cancel.abort();
					else if (step.kind === "finish" && live.length > 0) end(live[0]);
					else if (step.kind === "grant" && ended > 0) {
						ended--;
						transport.grant();
					}
					await clock.advance(Duration.millis(step.kind === "wait" ? step.ms : 0));
				}
				expect(needless).toBe(0);
				const left = waiting.map((entry) => entry.done);
				for (let i = 0; i < left.length; i++) {
					transport.grant();
					await clock.advance(Duration.millis(100));
				}
				expect(waiting).toHaveLength(0);
				await Promise.all(left);
				transport.creates = 0;
				await clock.advance(Duration.secs(1));
				expect(transport.creates).toBe(0);
				transport.close();
			}),
			{ numRuns: 500 },
		);
	},
);

test("a bidirectional open refused for credit waits for it, or gives up at a stall", async () => {
	pretend(userAgent.chrome);
	const clock = manual();
	const transport = browser("chrome", 0);
	const { bi } = lines(transport.quic);
	const cancel = new AbortController();
	const open = bi.open(0, cancel.signal, true);
	await clock.advance(Duration.secs(4));
	transport.grant();
	await clock.advance(Duration.millis(100));
	expect(await open).toBeDefined();
	const stalled = bi.open(0, cancel.signal, true).catch((err: unknown) => err);
	await clock.advance(Duration.secs(5));
	expect(await stalled).toBeInstanceOf(StreamCredit);
});

// A transport whose bidirectional creates wait until `grant` admits the oldest.
function granted(): { quic: WebTransport; grant: () => void } {
	const waiting: (() => void)[] = [];
	const stream = () => ({ readable: new ReadableStream(), writable: new WritableStream() });
	const quic = fakeTransport({
		closed: new Promise(() => {}),
		createBidirectionalStream: () => new Promise((resolve) => waiting.push(() => resolve(stream()))),
	});
	return { quic, grant: () => waiting.shift()?.() };
}

test("an open watching for a stall waits while credit returns, and fails once it stops", async () => {
	const clock = manual();
	const { quic, grant } = granted();
	const cancel = new AbortController();
	const bi = lines(quic).bi;
	try {
		const ahead = bi.open(0, cancel.signal);
		let failure: unknown;
		const watching = bi.open(0, cancel.signal, true).catch((err: unknown) => {
			failure = err;
		});
		const plain = bi.open(0, cancel.signal);
		// Credit returning every four seconds keeps it waiting past five.
		await clock.advance(Duration.millis(4_000));
		grant();
		expect(await ahead).toBeDefined();
		await clock.advance(Duration.millis(4_000));
		expect(failure).toBeUndefined();
		// Five seconds after it saw that stream admitted, it gives up and leaves the line.
		await clock.advance(Duration.millis(2_000));
		await watching;
		expect(failure).toBeInstanceOf(StreamCredit);
		grant();
		expect(await plain).toBeDefined();
	} finally {
		cancel.abort();
	}
});

// The transport refuses every create, then holds the one asked to wait, or refuses only the first.
test.each(["held", "asking"] as const)(
	"closing the session fails every waiting open while a create is %s for good",
	async (state) => {
		const clock = manual();
		const closed = Promise.withResolvers<WebTransportCloseInfo>();
		const refusing = () => {
			let creates = 0;
			return (options?: object): Promise<never> => {
				const wait = (options as { waitUntilAvailable: boolean }).waitUntilAvailable;
				if (wait || (state === "asking" && creates++ > 0)) return new Promise(() => {});
				return Promise.reject(new DOMException("no credit", "NetworkError"));
			};
		};
		const quic = fakeTransport({
			closed: closed.promise,
			createUnidirectionalStream: refusing(),
			createBidirectionalStream: refusing(),
		});
		const { uni, bi } = lines(quic);
		const settled = Promise.allSettled(
			[uni, bi].flatMap((line) => [
				line.open(1),
				line.open(2, new AbortController().signal),
				line.open(3, never),
			]),
		);
		await clock.advance(Duration.ZERO);
		closed.resolve({ closeCode: 7, reason: "gone" });
		// Shaped as the transport's own failure, so the session's close code is read from the session.
		const failure = { source: "session", cause: { closeCode: 7 } };
		for (const open of await settled) expect(open).toMatchObject({ reason: failure });
		for (const line of [uni, bi]) await expect(line.open(4)).rejects.toMatchObject(failure);
	},
);

// Cancelled opens hold at most one of the peer's streams, which the next open takes, and none once
// the session closes, even one the transport admits after that.
test("cancelled opens keep one stream for the next open and reset the rest", async () => {
	const closed = Promise.withResolvers<WebTransportCloseInfo>();
	const admit: (() => void)[] = [];
	const reset: unknown[] = [];
	function hold<T>(stream: () => T): Promise<T> {
		return new Promise((resolve) => admit.push(() => resolve(stream())));
	}
	const writable = () => new WritableStream<Uint8Array>({ abort: (err) => void reset.push(err) });
	const quic = fakeTransport({
		closed: closed.promise,
		createUnidirectionalStream: () => hold(writable),
		createBidirectionalStream: () =>
			hold(() => ({
				readable: new ReadableStream({ cancel: (err) => void reset.push(err) }),
				writable: writable(),
			})),
	});
	const { uni, bi } = lines(quic);
	const abandon = async (line: typeof uni | typeof bi, count: number) => {
		const cancel = new AbortController();
		const opens = Array.from({ length: count }, () => line.open(0, cancel.signal));
		cancel.abort();
		for (const open of opens) expect(await open).toBeUndefined();
	};
	const settle = async (count: number) => {
		expect(admit).toHaveLength(count);
		for (const next of admit.splice(0)) next();
		await yieldNow();
	};
	const resets = (count: number) =>
		expect(reset.splice(0)).toEqual(
			Array.from({ length: count }, () => expect.objectContaining({ streamErrorCode: StreamCode.Cancel })),
		);
	for (const [line, halves] of [
		[uni, 1],
		[bi, 2],
	] as const) {
		await abandon(line, 3);
		await settle(3);
		resets(2 * halves);
		expect(await line.open(0)).toBeDefined();
		expect(admit).toHaveLength(0);

		await abandon(line, 1);
		await settle(1);
		resets(0);
	}
	// Both spares go with the session, as does a stream still on its way.
	const late = uni.open(0);
	expect(await late).toBeDefined();
	await abandon(uni, 1);
	closed.resolve({});
	await yieldNow();
	resets(2);
	await settle(1);
	resets(1);
});
