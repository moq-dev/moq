import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { Producer as Broadcast } from "./broadcast.ts";
import { StreamCode, type StreamError } from "./error.ts";
import { randomHop } from "./hop.ts";
import * as Identity from "./identity.ts";
import { Publisher as IetfPublisher } from "./ietf/publisher.ts";
import { NativeSession } from "./ietf/session.ts";
import { Subscribe as IetfSubscribe } from "./ietf/subscribe.ts";
import { Version as IetfVersion } from "./ietf/version.ts";
import { Publisher as LitePublisher } from "./lite/publisher.ts";
import { Subscribe as LiteSubscribe } from "./lite/subscribe.ts";
import { Track } from "./lite/track.ts";
import { Version as LiteVersion } from "./lite/version.ts";
import { createMockTransportPair, SessionBroadcast } from "./mock.ts";
import { Producer } from "./origin.ts";
import * as Path from "./path.ts";
import { Stream } from "./stream.ts";
import { wireOf } from "./wire.ts";

// Let stream errors and the origin's deferred slot release finish this turn, without sleeping.
const settle = () => new Promise<void>((resolve) => setImmediate(resolve));
const path = Path.from("room/video");

test.each(["lite", "ietf", "track"] as const)("%s cancellation withdraws unanswered origin requests", async (kind) => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair();
	const origin = new Producer();
	const dynamic = origin.claim(Path.from("room"));
	const publisher =
		kind === "ietf"
			? new IetfPublisher({
					quic: pair.server,
					session: new NativeSession(pair.server, IetfVersion.DRAFT_22, false),
					publish: origin.consume(),
					requiresSolicitation: false,
				})
			: new LitePublisher(pair.server, LiteVersion.DRAFT_06, randomHop(), origin.consume());
	const tasks: Promise<void>[] = [];
	try {
		for (let i = 0; i < 32; i++) {
			const name = Path.from(`room/${i}`);
			let input!: ReadableStreamDefaultController<Uint8Array>;
			const stream = new Stream({
				version: kind === "ietf" ? IetfVersion.DRAFT_22 : LiteVersion.DRAFT_06,
				readable: new ReadableStream({
					start(c) {
						input = c;
					},
				}),
				writable: new WritableStream(),
			});
			const task =
				publisher instanceof IetfPublisher
					? publisher.runSubscribe(
							new IetfSubscribe({
								requestId: BigInt(i * 2),
								trackNamespace: name,
								trackName: "video",
								subscriberPriority: 0,
							}),
							stream,
						)
					: kind === "track"
						? publisher.runTrackInfo(new Track(name, "video"), stream)
						: publisher.runSubscribe(
								new LiteSubscribe({
									id: BigInt(i),
									broadcast: name,
									track: "video",
									priority: 0,
								}),
								stream,
							);
			let ended = false;
			tasks.push(
				task.finally(() => {
					ended = true;
				}),
			);
			input.error(new Error("request cancelled"));
			await settle();
			expect(ended).toBe(true);
		}
		// A new path is the only queued work: none of the cancelled paths reaches the handler.
		const local = origin.request(path);
		const requests = dynamic.requested();
		expect((await requests.next()).value?.path).toBe(path);
		local.close();
		await requests.return?.();
	} finally {
		origin.close();
		await Promise.allSettled(tasks);
		publisher.close();
		pair.client.close();
		pair.server.close();
	}
});

test("a cancelled lite subscribe leaves the held request unwanted", async () => {
	onTestFinished(new Manual().install().close);
	const pair = createMockTransportPair();
	const origin = new Producer();
	const claim = origin.claim(Path.from("room"));
	const requests = claim.requested();
	const publisher = new LitePublisher(pair.server, LiteVersion.DRAFT_06, randomHop(), origin.consume());
	let input!: ReadableStreamDefaultController<Uint8Array>;
	const stream = new Stream({
		version: LiteVersion.DRAFT_06,
		readable: new ReadableStream({
			start(c) {
				input = c;
			},
		}),
		writable: new WritableStream(),
	});
	const task = publisher.runSubscribe(
		new LiteSubscribe({ id: 0n, broadcast: path, track: "video", priority: 0 }),
		stream,
	);
	try {
		const held = (await requests.next()).value;
		if (!held) throw new Error("expected a pending request");
		let unwanted = false;
		void held.unwanted().then(() => {
			unwanted = true;
		});
		await settle();
		expect(unwanted).toBe(false);

		input.error(new Error("request cancelled"));
		await settle();
		expect(unwanted).toBe(true);
	} finally {
		origin.close();
		await task.catch(() => undefined);
		publisher.close();
		pair.client.close();
		pair.server.close();
	}
});

test("last cancellation finishes the internal wait and discards a late consumer", async () => {
	const origin = new Producer();
	const dynamic = origin.claim(Path.from("room"));
	const requests = dynamic.requested();
	const hold = new AbortController();
	const wait = wireOf(origin.consume()).demand(path, undefined, hold.signal);
	let ended = false;
	const result = wait.catch(() => {
		ended = true;
	});
	const old = (await requests.next()).value;
	if (!old) throw new Error("expected a pending request");
	try {
		hold.abort();
		await settle();
		expect(ended).toBe(true);
		const next = origin.request(path);
		const fresh = (await requests.next()).value;
		if (!fresh) throw new Error("expected a pending request");
		expect(fresh).not.toBe(old);
		const source = new Broadcast();
		const keeper = source.consume();
		const late = source.consume();
		const close = spyOn(late, "close");
		old.serve(late);
		expect(close).toHaveBeenCalledTimes(1);
		close.mockRestore();
		expect(source.closed.peek()).toBeUndefined();
		fresh.serve(source);
		await settle();
		expect(next.active.peek()?.identity).toBe(dynamic.identity);
		next.close();
		keeper.close();
		source.close();
	} finally {
		origin.close();
		await result;
		await requests.return?.();
	}
});

test.each([true, false])(
	"shared local/remote demand is withdrawn whichever leaves last (local first: %s)",
	async (localFirst) => {
		const origin = new Producer();
		const dynamic = origin.claim(Path.from("room"));
		const requests = dynamic.requested();
		const hold = new AbortController();
		const wait = wireOf(origin.consume())
			.demand(path, undefined, hold.signal)
			.catch(() => {});
		const local = origin.request(path);
		const old = (await requests.next()).value;
		if (!old) throw new Error("expected a pending request");
		try {
			if (localFirst) {
				local.close();
				await settle();
				hold.abort();
			} else {
				hold.abort();
				await settle();
				local.close();
			}
			await settle();
			const late = new SessionBroadcast();
			old.serve(late);
			expect(late.closed.peek()).toBeNull();
			const next = origin.request(path);
			const fresh = (await requests.next()).value;
			if (!fresh) throw new Error("expected a pending request");
			expect(fresh).not.toBe(old);
			next.close();
		} finally {
			origin.close();
			await wait;
			await requests.return?.();
		}
	},
);

test.each([
	["peer", 1],
	["peer", 16],
	["local", 1],
	["local", 16],
] as const)("cancelling one waiter preserves a second %s requester across %i routes", async (other, routes) => {
	const origin = new Producer();
	const prefix = Path.from("room");
	const dynamics = Array.from({ length: routes }, (_, i) => origin.claim(prefix, { cost: BigInt(i) }));
	const hold = new AbortController();
	const wire = wireOf(origin.consume());
	const first = wire.demand(path, undefined, hold.signal).catch(() => undefined);
	// With competing routes, re-price the cancelled waiter's route so the survivor pends on another.
	const cancelled = dynamics[0];
	if (routes > 1) cancelled.setCost(BigInt(routes));
	const requests = dynamics[routes > 1 ? 1 : 0].requested();
	const second = other === "peer" ? wire.demand(path) : undefined;
	const local = other === "local" ? origin.request(path) : undefined;
	const request = (await requests.next()).value;
	if (!request) throw new Error("expected a pending request");
	const source = new Broadcast();
	try {
		hold.abort();
		await first;
		request.serve(source);
		await settle();
		if (other === "peer") expect((await second)?.closed).toBe(source.closed);
		else expect(local?.active.peek()?.identity).toBe(dynamics[routes > 1 ? 1 : 0].identity);
	} finally {
		local?.close();
		origin.close();
		source.close();
		await requests.return?.();
	}
});

test("an already cancelled signal never enqueues or subscribes to abort", async () => {
	const origin = new Producer();
	const dynamic = origin.claim(Path.from("room"));
	const requests = dynamic.requested();
	const hold = new AbortController();
	hold.abort();
	const listen = spyOn(hold.signal, "addEventListener");
	try {
		await expect(wireOf(origin.consume()).demand(path, undefined, hold.signal)).rejects.toThrow();
		expect(listen).not.toHaveBeenCalled();
		const next = origin.request(Path.from("room/live"));
		expect((await requests.next()).value?.path).toBe(Path.from("room/live"));
		next.close();
	} finally {
		listen.mockRestore();
		origin.close();
		await requests.return?.();
	}
});

test.each(["accept", "reject", "cancel"] as const)(
	"%s releases the abort listener without closing a shared producer",
	async (action) => {
		const origin = new Producer();
		const dynamic = origin.claim(Path.from("room"));
		const requests = dynamic.requested();
		const source = new Broadcast();
		const keeper = source.consume();
		const hold = new AbortController();
		const remove = spyOn(hold.signal, "removeEventListener");
		const wait = wireOf(origin.consume())
			.demand(path, undefined, hold.signal)
			.catch(() => undefined);
		const request = (await requests.next()).value;
		if (!request) throw new Error("expected a pending request");
		try {
			if (action === "accept") request.serve(source);
			if (action === "reject") request.reject(new Error("denied"));
			if (action === "cancel") hold.abort();
			const result = await wait;
			expect(remove).toHaveBeenCalledTimes(1);
			hold.abort();
			if (action === "accept") {
				expect(result?.closed).toBe(source.closed);
				request.serve(source);
				request.reject(new Error("late"));
			} else request.serve(source);
			expect(source.closed.peek()).toBeUndefined();
		} finally {
			remove.mockRestore();
			origin.close();
			keeper.close();
			source.close();
			await requests.return?.();
		}
	},
);

test("a pending local request changing routes withdraws the old route's work", async () => {
	const origin = new Producer();
	const first = origin.claim(Path.from("room"), { cost: 5n });
	const a = first.requested();
	const local = origin.request(path);
	const old = (await a.next()).value;
	if (!old) throw new Error("expected a pending request");
	const second = origin.claim(Path.from("room"), { cost: 1n });
	const b = second.requested();
	const fresh = (await b.next()).value;
	if (!fresh) throw new Error("expected a pending request");
	const source = new Broadcast();
	const keeper = source.consume();
	const late = source.consume();
	const close = spyOn(late, "close");
	try {
		old.serve(late);
		expect(close).toHaveBeenCalledTimes(1);
		fresh.serve(source);
		await settle();
		expect(local.active.peek()?.identity).toBe(second.identity);
	} finally {
		close.mockRestore();
		local.close();
		origin.close();
		keeper.close();
		source.close();
		await a.return?.();
		await b.return?.();
	}
});

test.each(["pending", "accept", "reject", "close"] as const)(
	"wire demand follows a higher epoch when the old handler races it (%s)",
	async (result) => {
		const origin = new Producer();
		const prefix = Path.from("room");
		const id = Identity.random();
		const old = origin.claim(prefix, { identity: { id, epoch: 1n } });
		const pending = wireOf(origin.consume())
			.demand(path, id)
			.catch(() => undefined);
		const request = (await old.requested().next()).value;
		const newer = origin.claim(prefix, { identity: { id, epoch: 2n } });
		const stale = new Broadcast();
		const live = new Broadcast();
		try {
			if (result === "accept") request.serve(stale);
			if (result === "reject") request.reject(new Error("obsolete"));
			if (result === "close") old.close();
			(await newer.requested().next()).value.serve(live);
			expect((await pending)?.closed).toBe(live.closed);
			if (result === "pending") await request.unwanted();
		} finally {
			origin.close();
			stale.close();
			live.close();
		}
	},
);

test("a newly published local broadcast takes over pending wire demand", async () => {
	const origin = new Producer();
	const claim = origin.claim(Path.from("room"));
	const pending = wireOf(origin.consume()).demand(path);
	const request = (await claim.requested().next()).value;
	const local = origin.route(path);
	expect((await pending)?.closed).toBe(local.broadcast.closed);
	await request.unwanted();
	local.close();
	origin.close();
});

// A peer's request misses for good only beneath the broadcast it asked: with no route covering the
// path, or another identity serving it, the peer resolves the path anew. Mirrors the Rust
// `a_peer_miss_is_not_found_only_beneath_its_own_broadcast`.
test("a wire miss is NotFound only beneath its own broadcast", async () => {
	const origin = new Producer();
	const nested = Path.from("cam.hang/transcode.hang");
	const miss = (at: Path.Valid, identity?: Identity.Valid) =>
		wireOf(origin.consume())
			.demand(at, identity)
			.then(
				() => undefined,
				(err) => (err as StreamError).code,
			);
	expect(await miss(nested)).toBe(StreamCode.Unroutable);
	const source = origin.route(Path.from("cam.hang"));
	expect(await miss(nested)).toBe(StreamCode.NotFound);
	expect(await miss(nested, source.identity)).toBe(StreamCode.NotFound);
	expect(await miss(nested, Identity.random())).toBe(StreamCode.Unroutable);
	expect(await miss(Path.from("other.hang"))).toBe(StreamCode.Unroutable);
	const taken = origin.route(nested);
	expect(await miss(nested)).toBeUndefined();
	expect(await miss(nested, source.identity)).toBe(StreamCode.Unroutable);
	taken.close();
	expect(await miss(nested, source.identity)).toBe(StreamCode.NotFound);

	// A received route serves no peer, but one nearer the path is what the peer should ask.
	const received = wireOf(origin).receive(nested, { cost: 1n, identity: Identity.random() });
	expect(await miss(nested, source.identity)).toBe(StreamCode.Unroutable);
	received.close();
	const sibling = wireOf(origin).receive(Path.from("cam.hang"), { cost: 1n, identity: Identity.random() });
	expect(await miss(nested, source.identity)).toBe(StreamCode.NotFound);
	sibling.close();

	// The exact limit is local: the peer is told a claim on everything beneath the broadcast.
	const exact = origin.scopeExact(Path.empty(), [Path.from("mic.hang")]).route(Path.from("mic.hang"));
	expect(await miss(Path.from("mic.hang/a"), exact.identity)).toBe(StreamCode.NotFound);
	expect(await miss(Path.from("mic.hang/a"))).toBe(StreamCode.NotFound);
	origin.close();
});

test("an unpinned wire request released by a job waits for a new subscription", async () => {
	const origin = new Producer();
	const claim = origin.claim(Path.from("room"));
	const pending = wireOf(origin.consume())
		.demand(path)
		.catch((err: unknown) => err);
	const job = (await claim.requested().next()).value.route();
	expect(await pending).toMatchObject({ code: StreamCode.Unroutable });
	job.close();
	origin.close();
});

test.each(["claim", "origin"])("wire demand preserves the %s close error without a replacement", async (which) => {
	const origin = new Producer();
	const claim = origin.claim(Path.from("room"));
	const pending = wireOf(origin.consume()).demand(path);
	await claim.requested().next();
	if (which === "claim") {
		claim.close();
		await expect(pending).rejects.toMatchObject({ code: StreamCode.Unroutable });
	} else {
		const abort = new Error("origin aborted");
		origin.close(abort);
		await expect(pending).rejects.toBe(abort);
	}
	origin.close();
});

test("cancelling an old identity waiter does not decrement a new identity's demand", async () => {
	const origin = new Producer();
	const identity = Identity.random();
	const dynamic = origin.claim(Path.from("room"), { identity: { id: identity, epoch: 0n } });
	const requests = dynamic.requested();
	const wire = wireOf(origin.consume());
	const hold = new AbortController();
	const before = wire.demand(path, identity, hold.signal).catch(() => undefined);
	const old = (await requests.next()).value;
	if (!old) throw new Error("expected old request");
	const next = Identity.random();
	wireOf(dynamic).update({ identity: next });
	const after = wire.demand(path, next);
	hold.abort();
	await before;
	const fresh = (await requests.next()).value;
	if (!fresh) throw new Error("expected new request");
	const source = new Broadcast();
	try {
		old.reject(new Error("obsolete"));
		fresh.serve(source);
		expect((await after)?.closed).toBe(source.closed);
	} finally {
		origin.close();
		source.close();
		await requests.return?.();
	}
});

test.each(["accept", "reject"] as const)(
	"cancellation racing %s releases only the cancelled waiter",
	async (answer) => {
		const origin = new Producer();
		const dynamic = origin.claim(Path.from("room"));
		const requests = dynamic.requested();
		const wire = wireOf(origin.consume());
		const hold = new AbortController();
		const cancelled = new Error("cancelled");
		const first = wire.demand(path, undefined, hold.signal).catch((error: unknown) => error);
		const second = wire.demand(path).catch((error: unknown) => error);
		const request = (await requests.next()).value;
		if (!request) throw new Error("expected request");
		const source = new Broadcast();
		const denied = new Error("denied");
		try {
			hold.abort(cancelled);
			if (answer === "accept") request.serve(source);
			else request.reject(denied);
			expect(await first).toBe(cancelled);
			const result = await second;
			if (answer === "accept") expect((result as { closed: unknown }).closed).toBe(source.closed);
			else expect(result).toBe(denied);
		} finally {
			origin.close();
			source.close();
			await requests.return?.();
		}
	},
);

test("queued cancellation preserves order, replacement identity, and empty-queue wakeup", async () => {
	const origin = new Producer();
	const dynamic = origin.claim(Path.from("room"));
	const requests = dynamic.requested();
	const wire = wireOf(origin.consume());
	const holds = Array.from({ length: 4 }, () => new AbortController());
	const waits = holds.map((hold, i) => wire.demand(Path.from(`room/${i}`), undefined, hold.signal).catch(() => {}));
	try {
		expect((await requests.next()).value?.path).toBe(Path.from("room/0"));
		// Remove queued entries while the iterator is suspended, then reuse one path.
		holds[1].abort();
		holds[3].abort();
		waits.push(wire.demand(Path.from("room/1")).catch(() => {}));
		expect((await requests.next()).value?.path).toBe(Path.from("room/2"));
		expect((await requests.next()).value?.path).toBe(Path.from("room/1"));
		const waiting = requests.next();
		waits.push(wire.demand(Path.from("room/new")).catch(() => {}));
		expect((await waiting).value?.path).toBe(Path.from("room/new"));
	} finally {
		origin.close();
		await Promise.all(waits);
		await requests.return?.();
	}
});

test("reset clears queued work while a handler is suspended and admits the new identity", async () => {
	const origin = new Producer();
	const identity = Identity.random();
	const dynamic = origin.claim(Path.from("room"), { identity: { id: identity, epoch: 0n } });
	const requests = dynamic.requested();
	const wire = wireOf(origin.consume());
	const waits = [path, Path.from("room/obsolete")].map((name) => wire.demand(name, identity).catch(() => {}));
	try {
		const old = (await requests.next()).value;
		expect(old?.path).toBe(path);
		const next = Identity.random();
		wireOf(dynamic).update({ identity: next });
		waits.push(wire.demand(path, next).catch(() => {}));
		const fresh = (await requests.next()).value;
		expect(fresh?.path).toBe(path);
		expect(fresh).not.toBe(old);
		old?.reject(new Error("obsolete"));
		fresh?.reject(new Error("new identity refused"));
	} finally {
		origin.close();
		await Promise.all(waits);
		await requests.return?.();
	}
});

test("concurrent handlers consume queued requests once across empty batches", async () => {
	const origin = new Producer();
	const dynamic = origin.claim(Path.from("room"));
	const handlers = [dynamic.requested(), dynamic.requested()];
	const wire = wireOf(origin.consume());
	const waits: Promise<unknown>[] = [];
	try {
		for (let batch = 0; batch < 2; batch++) {
			const waiting = handlers.map((handler) => handler.next());
			const paths = [0, 1].map((i) => Path.from(`room/${batch}/${i}`));
			for (const name of paths) waits.push(wire.demand(name).catch(() => {}));
			const requests = await Promise.all(waiting);
			expect(requests.map((request) => request.value?.path).sort()).toEqual(paths);
			for (const request of requests) request.value?.reject(new Error("refused"));
		}
	} finally {
		origin.close();
		await Promise.all(waits);
		for (const handler of handlers) await handler.return?.();
	}
});
