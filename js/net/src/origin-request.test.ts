import { expect, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { Producer as BroadcastProducer } from "./broadcast";
import { defined } from "./defined.test-util.ts";
import { StreamCode, StreamError } from "./error";
import { toHop, WireRoute } from "./hop";
import * as Identity from "./identity.ts";
import { frameText, manual } from "./mock.ts";
import { type Claim, type Following, Producer, type Requesting, type Route } from "./origin";
import * as Path from "./path";
import { readsFrom } from "./resume.test-util";
import { Timestamp } from "./time.ts";
import { wireOf } from "./wire";

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

test("a follower moves through restart, end and a later start", async () => {
	const origin = new Producer();
	const path = Path.from("room/audio");
	const firstRoute = origin.route(path);
	const first = firstRoute.broadcast;
	const request: Following = origin.follow(path);
	expect(request.active.peek()?.identity).toBe(firstRoute.identity);
	const secondRoute = origin.route(path);
	const second = secondRoute.broadcast;
	await settle();
	expect(request.active.peek()?.identity).toBe(secondRoute.identity);
	second.close();
	await settle();
	expect(request.active.peek()).toBeUndefined();
	expect(request.closed.peek()).toBeUndefined();
	const thirdRoute = origin.route(path);
	const third = thirdRoute.broadcast;
	await settle();
	expect(request.active.peek()?.identity).toBe(thirdRoute.identity);
	request.close();
	third.close();
	first.close();
	origin.close();
});

test("an identity-pinned follower refuses another identity", async () => {
	const origin = new Producer();
	const path = Path.from("room/audio");
	const identity = Identity.random();
	const firstRoute = origin.route(path, { identity: { id: identity, epoch: 0n } });
	const first = firstRoute.broadcast;
	const request = origin.follow(path, { identity });
	const secondRoute = origin.route(path, { identity: { id: Identity.random(), epoch: 0n } });
	const second = secondRoute.broadcast;
	await settle();
	expect(request.active.peek()?.identity).not.toBe(secondRoute.identity);
	request.close();
	first.close();
	second.close();
	origin.close();
});

test("a follower changes its handle on an in-place identity restart", async () => {
	const origin = new Producer();
	const path = Path.from("room/audio");
	const before = Identity.random();
	const broadcastRoute = origin.route(path, { identity: { id: before, epoch: 0n } });
	const broadcast = broadcastRoute.broadcast;
	const request = origin.follow(path);
	const old = request.active.peek();
	const after = Identity.random();
	// A session's in-place restart: the route's identity changes under it.
	wireOf(broadcastRoute).update({ identity: after });
	await settle();
	expect(request.active.peek()?.identity).toBe(after);
	expect(request.active.peek()).not.toBe(old);
	request.close();
	broadcast.close();
	origin.close();
});

test("a closed follower never acquires another publisher", async () => {
	const origin = new Producer();
	const path = Path.from("room/audio");
	const request = origin.follow(path);
	request.close();
	const broadcastRoute = origin.route(path);
	const broadcast = broadcastRoute.broadcast;
	await settle();
	expect(request.active.peek()).toBeUndefined();
	expect(request.closed.peek()).toBeNull();
	broadcast.close();
	origin.close();
});

test.each(["request", "follow"] as const)("%s refuses scope violations before registering", (method) => {
	const origin = new Producer();
	const scoped = origin.scope(Path.empty(), new Path.Prefixes([Path.Prefix.parse(Path.from("pool/job/cam"))]));
	expect(() => scoped[method](Path.from("pool/job"))).toThrow();
	expect(wireOf(origin).requests.peek()?.size).toBe(0);
	origin.close();
});

test("unrelated routes never notify followers", async () => {
	const origin = new Producer();
	const requests = Array.from({ length: 32 }, (_, i) => origin.follow(Path.from(`room/${i}`)));
	await settle();
	let changes = 0;
	const stops = requests.map((request) => request.active.subscribe(() => changes++));
	const otherRoute = origin.route(Path.from("unrelated"));
	const other = otherRoute.broadcast;
	await settle();
	otherRoute.setCost(5n);
	await settle();
	other.close();
	await settle();
	expect(changes).toBe(0);
	for (const stop of stops) stop();
	for (const request of requests) request.close();
	origin.close();
});

test("an origin closing settles pending followers", async () => {
	const origin = new Producer();
	const request = origin.follow(Path.from("absent"));
	origin.close();
	await settle();
	expect(request.closed.peek()).toBeNull();
	expect(request.active.peek()).toBeUndefined();
	request.close();
});

test("only a request can use a session without discovery", async () => {
	const origin = new Producer();
	const wire = wireOf(origin);
	const detach = wire.attach(false);
	const path = Path.from("blind");
	const followed = origin.follow(path);
	expect(wire.requests.peek()?.has(path)).toBeFalsy();
	const requested: Requesting = origin.request(path);
	const slot = defined(wire.requests.peek()?.get(path));
	expect(wire.blind(slot)).toBe(true);
	// Only the plain handle takes the blind answer.
	const source = new BroadcastProducer();
	const withdraw = wire.answer(path, source.consume());
	await settle();
	expect(requested.active.peek()?.closed).toBe(source.closed);
	expect(followed.active.peek()).toBeUndefined();
	const joined = origin.follow(path);
	await settle();
	expect(joined.active.peek()).toBeUndefined();
	joined.close();
	requested.close();
	await settle();
	expect(wire.blind(slot)).toBe(false);
	followed.close();
	withdraw?.();
	source.close();
	detach();
	origin.close();
});

test("followers track the serving prefix, ignoring descendants and re-prices", async () => {
	const origin = new Producer();
	const source = new BroadcastProducer();
	const keeper = source.consume();
	const prefix = origin.claim(Path.from("pool"));
	const serving = (async () => {
		for await (const request of prefix.requested()) request.serve(source.consume());
	})();
	const request = origin.follow(Path.from("pool/job"));
	await settle();
	expect(request.active.peek()?.identity).toBe(prefix.identity);
	const belowRoute = origin.route(Path.from("pool/job/thumb"));
	const below = belowRoute.broadcast;
	await settle();
	expect(request.active.peek()?.identity).toBe(prefix.identity);
	const exactRoute = origin.route(Path.from("pool/job"));
	const exact = exactRoute.broadcast;
	await settle();
	expect(request.active.peek()?.identity).toBe(exactRoute.identity);
	prefix.setCost(5n);
	await settle();
	expect(request.active.peek()?.identity).toBe(exactRoute.identity);
	exact.close();
	await settle();
	expect(request.active.peek()?.identity).toBe(prefix.identity);
	prefix.close();
	await settle();
	expect(request.active.peek()).toBeUndefined();
	expect(request.closed.peek()).toBeUndefined();
	request.close();
	below.close();
	keeper.close();
	source.close();
	origin.close();
	await serving;
});

test("a follower ignores a covering route whose scope excludes its path", async () => {
	const origin = new Producer();
	const scoped = origin.scope(Path.empty(), Path.Prefixes.parse(["room/alice/chat"]));
	const prefix = scoped.claim(Path.from("room/alice"));
	const exactRoute = origin.route(Path.from("room/alice"), { cost: 5n });
	const exact = exactRoute.broadcast;
	const request = origin.follow(Path.from("room/alice"));
	expect(request.active.peek()?.identity).toBe(exactRoute.identity);
	exact.close();
	await settle();
	expect(request.active.peek()).toBeUndefined();
	request.close();
	prefix.close();
	origin.close();
});

test("a follower tracks a route replaced by an identical one", async () => {
	const origin = new Producer();
	const path = Path.from("room");
	const serve = (source: BroadcastProducer) => {
		const route = origin.claim(path);
		void (async () => {
			for await (const request of route.requested()) request.serve(source.consume());
		})();
		return route;
	};
	const firstSource = new BroadcastProducer();
	const first = serve(firstSource);
	const request = origin.follow(path);
	await settle();
	expect(request.active.peek()?.identity).toBe(first.identity);

	// Same (default) route metadata: only the identity each claim minted differs.
	const secondSource = new BroadcastProducer();
	const second = serve(secondSource);
	await settle();
	first.close();
	await settle();
	expect(request.active.peek()?.identity).toBe(second.identity);

	request.close();
	second.close();
	firstSource.close();
	secondSource.close();
	origin.close();
});

test("an origin closing settles a follower a served route resolved", async () => {
	const origin = new Producer();
	const path = Path.from("room");
	const source = new BroadcastProducer();
	const route = origin.claim(path);
	void (async () => {
		for await (const request of route.requested()) request.serve(source.consume());
	})();
	const request = origin.follow(path);
	await settle();
	expect(request.active.peek()).toBeDefined();
	const abort = new Error("shutdown");
	origin.close(abort);
	await settle();
	expect(request.closed.peek()).toBe(abort);
	expect(request.active.peek()).toBeUndefined();
	request.close();
	source.close();
});

test("a follower keeps a refusal that lands with a re-price", async () => {
	const origin = new Producer();
	const path = Path.from("room");
	const route = origin.claim(path);
	const requested = route.requested();
	const request = origin.follow(path);
	const pending = (await requested.next()).value;
	if (!pending) throw new Error("expected a request");

	// Both land in one turn: the watch notification must not retry the refused request.
	route.setCost(5n);
	const denied = new Error("denied");
	pending.reject(denied);
	await settle();
	expect(request.closed.peek()).toBe(denied);

	let asked = false;
	void requested.next().then(() => {
		asked = true;
	});
	await settle();
	expect(asked).toBe(false);
	request.close();
	route.close();
	origin.close();
});

for (const received of [false, true]) {
	test(`a request owns discovery through both local and received routes (received: ${received})`, async () => {
		const origin = new Producer();
		const path = Path.from("room");
		const events: string[] = [];
		const stop = wireOf(origin).interests((prefix, wanted) => events.push(`${prefix} ${wanted}`));
		const source = new BroadcastProducer();
		const route = received ? wireOf(origin).receive(path, WireRoute.default) : origin.claim(path);
		void (async () => {
			for await (const request of route.requested()) request.serve(source.consume());
		})();

		const request = origin.request(path);
		await settle();
		expect(request.active.peek()).toBeDefined();
		// Every request owns discovery, independent of the route that currently serves it.
		expect(events).toEqual(["room true"]);

		request.close();
		await settle();
		expect(events).toEqual(["room true", "room false"]);
		stop();
		route.close();
		source.close();
		origin.close();
	});
}

test("a hidden job route is hidden until announced under its own identity", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const claim = origin.claim(Path.from("room"));
	const requests = claim.requested();
	const request = origin.request(path);
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const job = pending.route({ hidden: true });
	job.broadcast.createTrack("video");
	await settle();
	expect(request.active.peek()).toBeUndefined();
	job.announce();
	await settle();
	expect(request.active.peek()?.identity).toBe(job.identity);
	request.close();
	job.close();
	claim.close();
	origin.close();
});

test("a visible job route answers its waiting requesters at once", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const claim = origin.claim(Path.from("room"));
	const requests = claim.requested();
	const first = origin.request(path);
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const shared = origin.request(path);
	const routing = claim.identity;
	const job = pending.route();
	expect(job.announced).toBe(true);
	expect(job.identity).not.toBe(routing);
	await settle();
	for (const request of [first, shared]) expect(request.active.peek()?.identity).toBe(job.identity);
	// The request is answered: routing it again is refused.
	expect(() => pending.route()).toThrow("request is closed");

	// Ending the job withdraws only its path: the claim keeps answering later requests, under its
	// own identity.
	job.close();
	expect(claim.identity).toBe(routing);
	await settle();
	const later = origin.request(path);
	const next = (await requests.next()).value;
	if (!next) throw new Error("expected another request");
	const again = next.route({ identity: { id: Identity.parse("stable"), epoch: 2n } });
	await settle();
	expect(again.identity).toBe(Identity.parse("stable"));
	expect(later.active.peek()?.identity).toBe(again.identity);
	for (const request of [first, shared, later]) request.close();
	again.close();
	claim.close();
	origin.close();
});

test("a hidden job route's broadcast cannot announce itself", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const claim = origin.claim(Path.from("room"));
	const requests = claim.requested();
	const request = origin.request(path);
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const job = pending.route({ hidden: true });
	expect(job.broadcast).not.toHaveProperty("announce");
	expect(job.broadcast).not.toHaveProperty("route");
	await settle();
	expect(request.active.peek()).toBeUndefined();
	job.announce();
	await settle();
	expect(request.active.peek()?.identity).toBe(job.identity);
	request.close();
	job.close();
	claim.close();
	origin.close();
});

test("an application serves held content without an exact route", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Producer();
	const claim = origin.claim(Path.from("room"));
	const requests = claim.requested();
	const request = origin.request(Path.from("room/alice"));
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const source = new BroadcastProducer();
	defined(source.createTrack("data")).writeFrame({
		payload: new TextEncoder().encode("held"),
		timestamp: Timestamp.unscaled(0n),
	});
	pending.serve(source.consume());
	await settle();
	const reader = request.active.peek()?.track("data").subscribe().ordered();
	expect(await reader?.readFrame().then(frameText)).toBe("held");
	expect(wireOf(origin.consume()).advertised.peek()?.has(Path.from("room/alice"))).toBe(false);
	reader?.close();
	request.close();
	claim.close();
	source.close();
	origin.close();
});

for (const withdraw of ["withdraw", "replace"] as const) {
	test(`a job's route is not cached after ${withdraw}`, async () => {
		const origin = new Producer();
		const claim = origin.claim(Path.from("room"));
		const requests = claim.requested();
		const path = Path.from("room/alice");
		const first = origin.request(path);
		const pending = (await requests.next()).value;
		if (!pending) throw new Error("expected a request");
		const job = pending.route();
		await settle();
		const held = first.active.peek()?.clone();
		if (withdraw === "withdraw") job.withdraw();
		else origin.route(path, { hidden: true }).broadcast.close();
		const next = origin.request(path);
		await settle();
		expect(next.active.peek()).toBeUndefined();
		const fresh = (await requests.next()).value;
		if (!fresh) throw new Error("expected another request");
		fresh.reject(new Error("no replacement"));
		held?.close();
		next.close();
		first.close();
		job.close();
		claim.close();
		origin.close();
	});
}

test("closing a hidden job route refuses the request and closes its broadcast", async () => {
	const origin = new Producer();
	const claim = origin.claim(Path.from("room"));
	const requests = claim.requested();
	const request = origin.request(Path.from("room/alice"));
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const job = pending.route({ hidden: true });
	job.close();
	job.close();
	job[Symbol.dispose]();
	await settle();
	expect(request.closed.peek()).toBeInstanceOf(Error);
	expect(job.broadcast.closed.peek()).toBeDefined();
	claim.close();
	origin.close();
});

// A job at its claim's own prefix ranks in the claim's tier, where cost comes first, so it may
// never cost more than the claim: the claim would keep winning the path and ask for another job.
// Creating a pricier one refuses its requesters, and neither may be re-priced past the other. A
// job beneath a broader claim is more specific and costs what it likes. Mirrors the Rust
// `a_job_never_costs_more_than_its_claim_at_the_claims_path`.
test("a job never costs more than its claim at the claim's prefix", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const claim = origin.claim(path, { cost: 5n });
	const requests = claim.requested();
	const next = async () => {
		const request = (await requests.next()).value;
		if (!request) throw new Error("expected a request");
		return request;
	};

	for (const hidden of [false, true]) {
		const refused = origin.request(path);
		const request = await next();
		expect(() => request.route({ cost: 6n, hidden })).toThrow("unroutable");
		await settle();
		expect(refused.closed.peek()).toBeInstanceOf(StreamError);
		expect(() => request.reject(new Error("again"))).not.toThrow();
		refused.close();
	}

	const reader = origin.request(path);
	const job = (await next()).route({ cost: 5n });
	await settle();
	expect(reader.active.peek()?.identity).toBe(job.identity);
	expect(() => job.setCost(6n)).toThrow("unroutable");
	// Typed as either handle, so the overload for a route's advertisement applies.
	const advertised: Route | Claim = job;
	expect(wireOf(advertised).info?.cost).toBe(5n);
	expect(() => claim.setCost(4n)).toThrow("unroutable");
	expect(wireOf(claim).info?.cost).toBe(5n);

	// Hidden, the job keeps a price for its next announce, which checks it again.
	job.withdraw();
	claim.setCost(4n);
	expect(() => job.setCost(6n)).toThrow("unroutable");
	job.setCost(4n);
	job.announce();
	// So does a hidden claim, and a job priced up meanwhile keeps it from announcing.
	claim.withdraw();
	expect(() => claim.setCost(3n)).toThrow("unroutable");
	job.setCost(6n);
	claim.setAuth(undefined);
	expect(() => claim.announce()).toThrow("unroutable");
	expect(claim.announced).toBe(false);
	claim.setCost(6n);
	claim.announce();

	// Under a broader claim, the job is more specific and wins whatever it costs.
	const broad = origin.claim(Path.from("room"));
	const broadRequests = broad.requested();
	const bobReader = origin.request(Path.from("room/bob"));
	const bobRequest = (await broadRequests.next()).value;
	if (!bobRequest) throw new Error("expected a request");
	const bob = bobRequest.route({ cost: 9n });
	await settle();
	expect(bobReader.active.peek()?.identity).toBe(bob.identity);
	bob.setCost(10n);

	for (const handle of [reader, bobReader, job, bob, claim, broad]) handle.close();
	origin.close();
});

test("a job route for an abandoned claim is never announced", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const claim = origin.claim(Path.from("room"));
	const requests = claim.requested();
	const request = origin.request(path);
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const job = pending.route({ hidden: true });
	claim.close();
	expect(() => job.announce()).toThrow("unroutable");
	expect(job.announced).toBe(false);
	expect(job.broadcast.closed.peek()).toBeDefined();
	const announced = origin.follow(path);
	await settle();
	expect(announced.active.peek()).toBeUndefined();
	announced.close();
	request.close();
	origin.close();
});

for (const cleanup of ["close", "dispose", "broadcast"] as const) {
	test(`a hidden job route's ${cleanup} releases shared requesters and admits a new request`, async () => {
		const origin = new Producer();
		const path = Path.from("room/alice");
		const claim = origin.claim(Path.from("room"));
		const requests = claim.requested();
		const first = origin.request(path);
		const pending = (await requests.next()).value;
		if (!pending) throw new Error("expected a request");
		const job = pending.route({ hidden: true });
		const shared = origin.request(path);
		if (cleanup === "close") job.close();
		else if (cleanup === "dispose") job[Symbol.dispose]();
		else job.broadcast.close();
		// Requested in the same turn, so the release cannot wait on a reactive notification.
		const later = origin.request(path);
		await settle();
		job.close();
		job[Symbol.dispose]();

		for (const request of [first, shared]) {
			expect(request.closed.peek()).toBeInstanceOf(StreamError);
			expect((request.closed.peek() as StreamError).code).toBe(StreamCode.Unroutable);
		}
		expect(later.closed.peek()).toBeUndefined();
		expect(() => job.announce()).toThrow("broadcast is closed");
		const next = (await requests.next()).value;
		if (!next) throw new Error("expected another request");
		expect(next).not.toBe(pending);
		next.reject(new Error("done"));
		await settle();
		expect(later.closed.peek()).toBeInstanceOf(Error);
		claim.close();
		origin.close();
	});
}

test("a throwing handler disposes its job route and leaves the claim answerable", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const claim = origin.claim(Path.from("room"));
	const failed = (async () => {
		for await (const request of claim.requested()) {
			using job = request.route({ hidden: true });
			defined(job.broadcast.createTrack("video"));
			throw new Error("handler failed");
		}
	})();
	const first = origin.request(path);
	await expect(failed).rejects.toThrow("handler failed");
	await settle();
	expect((first.closed.peek() as StreamError).code).toBe(StreamCode.Unroutable);
	const requests = claim.requested();
	const later = origin.request(path);
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected another request");
	{
		using job = pending.route({ hidden: true });
		job.close();
	}
	await settle();
	expect((later.closed.peek() as StreamError).code).toBe(StreamCode.Unroutable);
	claim.close();
	origin.close();
});

test("announcing a job route again keeps it answering under one identity", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Producer();
	const path = Path.from("room/alice");
	const claim = origin.claim(Path.from("room"));
	const requests = claim.requested();
	const request = origin.request(path);
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const job = pending.route({ hidden: true });
	job.broadcast
		.createTrack("data")
		.writeFrame({ payload: new TextEncoder().encode("published"), timestamp: Timestamp.unscaled(0n) });
	job.announce();
	job.announce();
	await settle();
	expect(job.broadcast.closed.peek()).toBeUndefined();
	expect(request.active.peek()?.identity).toBe(job.identity);
	const reader = request.active.peek()?.track("data").subscribe().ordered();
	expect(await reader?.readFrame().then(frameText)).toBe("published");
	reader?.close();
	request.close();
	job.close();
	claim.close();
	origin.close();
});

for (const cleanup of ["close", "dispose", "broadcast", "announce"] as const) {
	test(`an old job route's ${cleanup} cannot refuse the next request for its path`, async () => {
		onTestFinished(new Manual().install().close);
		const origin = new Producer();
		const path = Path.from("room/alice");
		const claim = origin.claim(Path.from("room"));
		const requests = claim.requested();
		const first = origin.request(path);
		const pending = (await requests.next()).value;
		if (!pending) throw new Error("expected a request");
		const old = pending.route({ hidden: true });
		first.close();
		await settle();
		const later = origin.request(path);
		const next = (await requests.next()).value;
		if (!next) throw new Error("expected another request");
		if (cleanup === "close") old.close();
		else if (cleanup === "dispose") old[Symbol.dispose]();
		else if (cleanup === "broadcast") old.broadcast.close();
		else expect(() => old.announce()).toThrow("unroutable");
		await settle();
		expect(later.closed.peek()).toBeUndefined();
		using job = next.route({ hidden: true });
		job.broadcast
			.createTrack("data")
			.writeFrame({ payload: new TextEncoder().encode(cleanup), timestamp: Timestamp.unscaled(0n) });
		job.announce();
		await settle();
		expect(later.active.peek()?.identity).toBe(job.identity);
		const reader = later.active.peek()?.track("data").subscribe().ordered();
		expect(await reader?.readFrame().then(frameText)).toBe(cleanup);
		reader?.close();
		old.close();
		later.close();
		claim.close();
		origin.close();
	});
}

test("a forwarded request cannot be routed by setting a publisher property", async () => {
	const origin = new Producer();
	const route = wireOf(origin).receive(Path.from("room"));
	const requests = route.requested();
	const request = origin.request(Path.from("room/alice"));
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	Object.assign(pending, { publisher: origin });
	expect(() => pending.route()).toThrow("unroutable");
	pending.reject(new Error("refused"));
	request.close();
	route.close();
	origin.close();
});

test("an identity-pinned follower resumes when its identity returns after a gap", async () => {
	const origin = new Producer();
	const path = Path.from("room/audio");
	const identity = Identity.random();
	const source = new BroadcastProducer();
	const keeper = source.consume();
	const serve = (identity: Identity.Valid, broadcast: BroadcastProducer) => {
		const route = origin.claim(path, { identity: { id: identity, epoch: 0n } });
		void (async () => {
			for await (const request of route.requested()) request.serve(broadcast.consume());
		})();
		return route;
	};
	const first = serve(identity, source);
	const request = origin.follow(path, { identity });
	await settle();
	expect(request.active.peek()?.identity).toBe(identity);
	first.close();
	await settle();
	expect(request.active.peek()).toBeUndefined();
	expect(request.closed.peek()).toBeUndefined();
	const otherSource = new BroadcastProducer();
	const other = serve(Identity.random(), otherSource);
	await settle();
	expect(request.active.peek()).toBeUndefined();
	other.close();
	await settle();
	expect(request.closed.peek()).toBeUndefined();
	const back = serve(identity, source);
	await settle();
	expect(request.active.peek()?.identity).toBe(identity);
	request.close();
	back.close();
	keeper.close();
	source.close();
	otherSource.close();
	origin.close();
});

test("a request owns its scoped discovery until closed", async () => {
	const origin = new Producer();
	const wire = wireOf(origin);
	const detach = wire.attach(true);
	const path = Path.from("room/audio");
	const interests: string[] = [];
	let synced: (() => void) | undefined;
	const stop = wire.interests((prefix, wanted) => {
		interests.push(`${prefix} ${wanted}`);
		if (wanted) synced = wire.snapshot(prefix);
	});
	const request = origin.request(path);
	expect(interests).toEqual(["room/audio true"]);
	synced?.();
	expect(request.closed.peek()).toBeUndefined();
	request.close();
	expect(interests).toEqual(["room/audio true", "room/audio false"]);
	stop();
	detach();
	origin.close();
});

test("a follower keeps its scoped discovery across identities until closed", async () => {
	const origin = new Producer();
	const wire = wireOf(origin);
	const detach = wire.attach(true);
	const path = Path.from("room/audio");
	const interests: string[] = [];
	let synced: (() => void) | undefined;
	const stop = wire.interests((prefix, wanted) => {
		interests.push(`${prefix} ${wanted}`);
		if (wanted) synced = wire.snapshot(prefix);
	});
	const follower = origin.follow(path);
	expect(interests).toEqual(["room/audio true"]);
	synced?.();
	await settle();
	expect(follower.closed.peek()).toBeUndefined();
	const publication = origin.route(path);
	await settle();
	expect(follower.active.peek()?.identity).toBe(publication.identity);
	publication.broadcast.close();
	await settle();
	// The identity ending keeps the follower and its discovery open for the next one.
	expect(follower.active.peek()).toBeUndefined();
	expect(follower.closed.peek()).toBeUndefined();
	expect(interests).toEqual(["room/audio true"]);
	follower.close();
	expect(interests).toEqual(["room/audio true", "room/audio false"]);
	stop();
	detach();
	origin.close();
});

test("a pending request fails Unroutable once its discovery syncs without a route", async () => {
	const origin = new Producer();
	const wire = wireOf(origin);
	const detach = wire.attach(true);
	const initialSets: (() => void)[] = [];
	const stop = wire.interests((prefix, wanted) => {
		if (wanted) initialSets.push(wire.snapshot(prefix));
	});
	const missing = origin.request(Path.from("room/missing"));
	const found = origin.request(Path.from("room/found"));
	const pinned = origin.request(Path.from("room/pinned"), { identity: Identity.random() });
	const follower = origin.follow(Path.from("room/followed"));
	// The initial set reports these before it lands, and nothing at all for the rest.
	const route = wire.receive(Path.from("room/found"));
	const other = wire.receive(Path.from("room/pinned"), { identity: Identity.random() });
	await settle();
	for (const request of [missing, found, pinned, follower]) expect(request.closed.peek()).toBeUndefined();

	for (const synced of initialSets) synced();
	await settle();
	for (const request of [missing, pinned]) {
		const err = request.closed.peek();
		expect(err).toBeInstanceOf(StreamError);
		expect((err as StreamError).code).toBe(StreamCode.Unroutable);
	}
	expect(found.closed.peek()).toBeUndefined();
	expect(follower.closed.peek()).toBeUndefined();

	for (const request of [missing, found, pinned, follower]) request.close();
	route.close();
	other.close();
	stop();
	detach();
	origin.close();
});

test("awaiting a request's broadcast for a missing path rejects Unroutable", async () => {
	const origin = new Producer();
	const wire = wireOf(origin);
	const detach = wire.attach(true);
	const initialSets: (() => void)[] = [];
	const stop = wire.interests((prefix, wanted) => {
		if (wanted) initialSets.push(wire.snapshot(prefix));
	});
	const request = origin.request(Path.from("room/missing"));
	const answer = request.broadcast();
	await settle();
	for (const synced of initialSets) synced();
	await expect(answer).rejects.toMatchObject({ code: StreamCode.Unroutable });
	expect(await request.closed).toBeInstanceOf(StreamError);

	request.close();
	stop();
	detach();
	origin.close();
});

test("awaiting a request's broadcast resolves, now or once routed", async () => {
	const origin = new Producer();
	const routed = origin.route(Path.from("room/now"));
	const now = origin.request(Path.from("room/now"));
	expect((await now.broadcast()).identity).toBe(routed.identity);
	expect(await now.broadcast()).toBe(now.active.peek() as NonNullable<ReturnType<typeof now.active.peek>>);

	const later = origin.request(Path.from("room/later"));
	let resolved = false;
	const answer = later.broadcast().then((broadcast) => {
		resolved = true;
		return broadcast;
	});
	await settle();
	expect(resolved).toBe(false);
	const route = origin.route(Path.from("room/later"));
	expect((await answer).identity).toBe(route.identity);

	for (const handle of [now, later, routed, route]) handle.close();
	origin.close();
});

test("closing a pending request rejects its await with a cancellation", async () => {
	const origin = new Producer();
	const request = origin.request(Path.from("room/missing"));
	const answer = request.broadcast();
	await settle();
	request.close();
	await expect(answer).rejects.toMatchObject({ code: StreamCode.Cancel });
	expect(await request.closed).toBeNull();

	// Closing the origin ends a pending request, with its abort or cleanly, and a resolved one.
	const pending = origin.request(Path.from("room/pending"));
	const aborted = new Producer();
	const blocked = aborted.request(Path.from("room/pending"));
	const route = aborted.route(Path.from("room/served"));
	const served = aborted.request(Path.from("room/served"));
	await served.broadcast();
	const pendingAnswer = pending.broadcast();
	const blockedAnswer = blocked.broadcast();
	await settle();
	const abort = new StreamError(StreamCode.Internal, { message: "shutdown" });
	aborted.close(abort);
	await expect(blockedAnswer).rejects.toBe(abort);
	expect(served.closed.peek()).toBe(abort);
	route.close();

	// A closed origin answers a new request at once, the same way.
	origin.close();
	await expect(pendingAnswer).rejects.toMatchObject({ code: StreamCode.Cancel });
	expect(await pending.closed).toBeNull();
	await expect(origin.request(Path.from("room/late")).broadcast()).rejects.toMatchObject({
		code: StreamCode.Cancel,
	});
});

// A handle that is not a thenable survives an async return or a promise resolution, which would
// otherwise take the broadcast out from under the request that owns it.
test("a request is not awaitable, so an async return keeps the handle", async () => {
	const origin = new Producer();
	const route = origin.route(Path.from("room"));
	const request = origin.request(Path.from("room"));
	const returned = await (async () => request)();
	expect(returned).toBe(request);
	expect("then" in request).toBe(false);
	request.close();
	route.close();
	origin.close();
});

test("the first call fixes a request's answer", async () => {
	const origin = new Producer();
	const route = origin.route(Path.from("room"));
	const request = origin.request(Path.from("room"));
	const broadcast = await request.broadcast();
	route.close();
	await settle();
	// The identity ended, so the request closed, yet a later await keeps the first answer.
	expect(request.closed.peek()).not.toBeUndefined();
	expect(await request.broadcast()).toBe(broadcast);

	// Awaited only after it ended, the same request would have rejected.
	const again = origin.route(Path.from("room"));
	const late = origin.request(Path.from("room"));
	await settle();
	again.close();
	await settle();
	expect(late.closed.peek()).not.toBeUndefined();
	await expect(late.broadcast()).rejects.toBeDefined();

	request.close();
	late.close();
	origin.close();
});

// Unlike a Rust origin, which answers for its own table at once, a JS origin usually fronts a
// reconnecting connection: no session yet means nothing has synced.
test("a pending request waits for a session before concluding absence", async () => {
	const origin = new Producer();
	const wire = wireOf(origin);
	const request = origin.request(Path.from("room/missing"));
	await settle();
	expect(request.closed.peek()).toBeUndefined();

	let synced: (() => void) | undefined;
	const stop = wire.interests((prefix, wanted) => {
		if (wanted) synced = wire.snapshot(prefix);
	});
	const detach = wire.attach(true);
	await settle();
	expect(request.closed.peek()).toBeUndefined();
	synced?.();
	await settle();
	expect((request.closed.peek() as StreamError).code).toBe(StreamCode.Unroutable);

	request.close();
	stop();
	detach();
	origin.close();
});

test("a follower retains a selected handler's explicit unroutable refusal", async () => {
	const origin = new Producer();
	const path = Path.from("room/audio");
	const route = origin.claim(path);
	const pending = route.requested();
	const requested = origin.follow(path);
	const request = (await pending.next()).value;
	if (!request) throw new Error("request did not reach its handler");
	const refused = new StreamError(StreamCode.Unroutable);
	request.reject(refused);
	await settle();
	expect(requested.closed.peek()).toBe(refused);
	requested.close();
	route.close();
	origin.close();
});

test("a pending request retries a route gap and never retargets after resolving", async () => {
	const origin = new Producer();
	const path = Path.from("room/audio");
	const first = origin.claim(path);
	const requested = origin.request(path);
	const before = await first.requested().next();
	expect(before.value).toBeDefined();
	first.close();
	await settle();
	expect(requested.closed.peek()).toBeUndefined();
	const second = origin.claim(path);
	const pending = (await second.requested().next()).value;
	if (!pending) throw new Error("replacement route was not requested");
	const source = new BroadcastProducer();
	const keeper = source.consume();
	pending.serve(source.consume());
	await settle();
	expect(requested.active.peek()?.identity).toBe(second.identity);
	const replacement = origin.route(path);
	await settle();
	expect(requested.active.peek()?.identity).toBe(second.identity);
	second.close();
	await settle();
	expect(requested.closed.peek()).toBeInstanceOf(StreamError);
	expect(requested.active.peek()).toBeUndefined();
	requested.close();
	replacement.broadcast.close();
	keeper.close();
	source.close();
	origin.close();
});

test("a plain identity pin never takes an answer without that identity", () => {
	const origin = new Producer();
	const wire = wireOf(origin);
	const detach = wire.attach(false);
	const path = Path.from("room/audio");
	const requested = origin.request(path, { identity: Identity.random() });
	expect(requested.closed.peek()).toBeUndefined();
	const source = new BroadcastProducer();
	const withdraw = wire.answer(path, source.consume());
	expect(requested.active.peek()).toBeUndefined();
	expect(requested.closed.peek()).toBeUndefined();
	requested.close();
	withdraw?.();
	source.close();
	detach();
	origin.close();
});

// Both identities stay live, and the cheaper one wins the path: a pin follows its own
// identity's routes, as Rust's lookup does, rather than filter the winner afterward.
test.each(["request", "follow"] as const)("a %s pinned to a losing identity resolves it", async (method) => {
	const origin = new Producer();
	const path = Path.from("room/audio");
	const pinned = Identity.random();
	const losing = origin.claim(path, { identity: { id: pinned, epoch: 0n }, cost: 9n });
	const winning = origin.claim(path, { identity: { id: Identity.random(), epoch: 0n }, cost: 1n });
	const asked = losing.requested();
	const requested = origin[method](path, { identity: pinned });
	const pending = (await asked.next()).value;
	if (!pending) throw new Error("the pinned identity's route was not asked");
	const source = new BroadcastProducer();
	pending.serve(source.consume());
	await settle();
	expect(requested.closed.peek()).toBeUndefined();
	expect(requested.active.peek()?.identity).toBe(pinned);

	// A second pin shares the answer, and the path's own requests still resolve the winner.
	const again = origin.request(path, { identity: pinned });
	expect(again.active.peek()?.identity).toBe(pinned);
	const plain = origin.request(path);
	const answer = (await winning.requested().next()).value;
	if (!answer) throw new Error("the winning route was not asked");
	const other = new BroadcastProducer();
	answer.serve(other.consume());
	await settle();
	expect(plain.active.peek()?.identity).toBe(winning.identity);

	requested.close();
	again.close();
	await settle();
	expect(plain.active.peek()?.identity).toBe(winning.identity);
	plain.close();
	source.close();
	other.close();
	losing.close();
	winning.close();
	origin.close();
});

// A detached request follows its identity's cheapest route, as Rust's does, rather than stay on
// the route it first resolved while that one still serves.
test("a pinned request moves to a cheaper route of its identity", async () => {
	const origin = new Producer();
	const path = Path.from("room/audio");
	const pinned = Identity.random();
	const far = origin.claim(path, { identity: { id: pinned, epoch: 0n }, cost: 9n });
	const winning = origin.claim(path, { identity: { id: Identity.random(), epoch: 0n }, cost: 1n });
	const requested = origin.request(path, { identity: pinned });
	const first = (await far.requested().next()).value;
	if (!first) throw new Error("the pinned identity's route was not asked");
	const farSource = new BroadcastProducer();
	first.serve(farSource.consume());
	await settle();
	expect(requested.active.peek()?.identity).toBe(pinned);

	// A cheaper route of the same identity, still above the winner: the request moves to it.
	const near = origin.claim(path, { identity: { id: pinned, epoch: 0n }, cost: 5n });
	const asked = near.requested().next();
	const moved = await Promise.race([asked, settle().then(() => undefined)]);
	if (!moved?.value) throw new Error("the cheaper route of the identity was not asked");
	const nearSource = new BroadcastProducer();
	moved.value.serve(nearSource.consume());
	await settle();
	expect(requested.closed.peek()).toBeUndefined();
	expect(requested.active.peek()?.identity).toBe(pinned);

	// The far route leaving no longer touches it.
	far.close();
	farSource.close();
	await settle();
	expect(requested.closed.peek()).toBeUndefined();

	requested.close();
	nearSource.close();
	near.close();
	winning.close();
	origin.close();
});

test("a peer's pin is served by a local broadcast that loses the path", async () => {
	const origin = new Producer();
	const wire = wireOf(origin.consume());
	const path = Path.from("room/audio");
	const pinned = Identity.random();
	const publication = origin.route(path, { identity: { id: pinned, epoch: 0n }, cost: 9n });
	const winning = origin.claim(path, { identity: { id: Identity.random(), epoch: 0n }, cost: 1n });
	expect(wire.local(path)).toBeUndefined();
	expect(wire.local(path, pinned)).toBeDefined();
	expect(await wire.demand(path, pinned)).toBeDefined();
	winning.close();
	publication.broadcast.close();
	origin.close();
});

// A peer pinned to the claim's identity, such as one on lite-07 that resolved the path through the
// claim, is answered for a sibling path whatever other jobs beneath the claim have ended meanwhile:
// their ends never move the claim off the identity it pinned.
test("a peer's pin to the claim survives a sibling job's end", async () => {
	const origin = new Producer();
	const wire = wireOf(origin.consume());
	const claim = origin.claim(Path.from("room"));
	const routing = claim.identity;
	const requests = claim.requested();
	const reader = origin.request(Path.from("room/alice"));
	const asked = (await requests.next()).value;
	if (!asked) throw new Error("expected a request");
	const alice = asked.route();
	await settle();

	const demanded = wire.demand(Path.from("room/bob"), routing);
	const next = (await requests.next()).value;
	if (!next) throw new Error("expected a request");
	alice.close();
	expect(claim.identity).toBe(routing);
	const held = new BroadcastProducer();
	next.serve(held.consume());
	expect(await demanded).toBeDefined();

	reader.close();
	held.close();
	claim.close();
	origin.close();
});

// A job's route carries its own identity: a reader resolved through the claim is handed the job's
// broadcast under the job's identity, once, while the claim keeps its own.
test.each(["request", "follow"] as const)(
	"a %s through a claim reads its job under the job's identity",
	async (method) => {
		onTestFinished(new Manual().install().close);
		const origin = new Producer();
		const path = Path.from("room/alice");
		const claim = origin.claim(Path.from("room"));
		const routing = claim.identity;
		const requests = claim.requested();
		const reader = method === "request" ? origin.request(path) : origin.follow(path);
		const handed: unknown[] = [];
		const stop = reader.active.subscribe((active) => {
			if (active) handed.push(active);
		});
		const pending = (await requests.next()).value;
		if (!pending) throw new Error("expected a request");
		const job = pending.route({ hidden: true });
		const identity = job.identity;
		expect(identity).not.toBe(routing);
		const data = job.broadcast.createTrack("data");
		data.writeFrame({ payload: new TextEncoder().encode("first"), timestamp: Timestamp.unscaled(0n) });
		job.announce();
		await settle();
		expect(job.identity).toBe(identity);
		expect(claim.identity).toBe(routing);
		const active = reader.active.peek();
		expect(active?.identity).toBe(identity);
		const track = active?.track("data").subscribe().ordered();
		expect(await track?.readFrame().then(frameText)).toBe("first");
		expect(handed).toEqual([active]);
		expect(reader.closed.peek()).toBeUndefined();
		stop();
		track?.close();
		reader.close();
		job.close();
		claim.close();
		origin.close();
	},
);

// A job announcing releases the requesters waiting on its path through the claim rather than
// answering them under the claim's identity: an unpinned one resolves the job's own identity,
// while one pinned to the claim's is refused, and a later one pinned to it is refused without
// asking the claim's handler for a second job, here or from a peer.
test("a request pinned to the claim is refused once its job announces", async () => {
	const origin = new Producer();
	const wire = wireOf(origin.consume());
	const path = Path.from("room/alice");
	const claim = origin.claim(Path.from("room"));
	const routing = claim.identity;
	const requests = claim.requested();
	const pinned = origin.request(path, { identity: routing });
	const unpinned = origin.request(path);
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const job = pending.route({ hidden: true });
	const identity = job.identity;
	job.announce();
	expect(job.identity).toBe(identity);
	await settle();
	expect((pinned.closed.peek() as StreamError).code).toBe(StreamCode.Unroutable);
	expect(unpinned.active.peek()?.identity).toBe(identity);

	const again = origin.request(path, { identity: routing });
	await settle();
	expect((again.closed.peek() as StreamError).code).toBe(StreamCode.Unroutable);
	await expect(wire.demand(path, routing)).rejects.toMatchObject({ code: StreamCode.Unroutable });
	let asked = false;
	void requests.next().then(() => {
		asked = true;
	});
	await settle();
	expect(asked).toBe(false);

	for (const request of [pinned, unpinned, again]) request.close();
	job.close();
	claim.close();
	origin.close();
});

// A job may name its claim's identity: a peer pinned to that identity and waiting on the claim
// reads the job once it announces, rather than being refused.
test("a peer pinned to the claim reads a job carrying the claim's identity", async () => {
	const origin = new Producer();
	const wire = wireOf(origin.consume());
	const path = Path.from("room/alice");
	const claim = origin.claim(Path.from("room"));
	const routing = claim.identity;
	const requests = claim.requested();
	const demanded = wire.demand(path, routing);
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const job = pending.route({ identity: { id: routing, epoch: 0n } });
	expect(job.identity).toBe(routing);
	expect(await demanded).toBeDefined();
	job.close();
	claim.close();
	origin.close();
});

// A claim's held answer belongs to the claim's identity, but once this origin publishes the path
// under another identity, the claim refuses a request pinned to it rather than hand that answer out
// again, here or to a peer, as it refuses before ever answering.
test("a claim's held answer is refused once this origin publishes its path", async () => {
	const origin = new Producer();
	const wire = wireOf(origin.consume());
	const path = Path.from("room/alice");
	const claim = origin.claim(Path.from("room"));
	const routing = claim.identity;
	const requests = claim.requested();
	const first = origin.request(path);
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const source = new BroadcastProducer();
	pending.serve(source.consume());
	await settle();
	expect(first.active.peek()?.identity).toBe(routing);

	const route = origin.route(path);
	await settle();
	const pinned = origin.request(path, { identity: routing });
	await settle();
	expect((pinned.closed.peek() as StreamError).code).toBe(StreamCode.Unroutable);
	await expect(wire.demand(path, routing)).rejects.toMatchObject({ code: StreamCode.Unroutable });

	for (const request of [first, pinned]) request.close();
	route.close();
	source.close();
	claim.close();
	origin.close();
});

// The same for a fresh pin to a broader claim that a narrower one outranks: it must not join the
// slot an earlier pin holds the broader claim's answer on.
test("a fresh pin to a broader claim is refused once this origin publishes its path", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const broad = origin.claim(Path.from("room"));
	const narrow = origin.claim(path);
	const routing = broad.identity;
	const requests = broad.requested();
	const first = origin.request(path, { identity: routing });
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const source = new BroadcastProducer();
	pending.serve(source.consume());
	await settle();
	expect(first.active.peek()?.identity).toBe(routing);

	const route = origin.route(path);
	await settle();
	const pinned = origin.request(path, { identity: routing });
	await settle();
	expect((pinned.closed.peek() as StreamError).code).toBe(StreamCode.Unroutable);

	for (const request of [first, pinned]) request.close();
	route.close();
	source.close();
	narrow.close();
	broad.close();
	origin.close();
});

// A job that ends ends only its own stream: the claim keeps its identity, a request pinned to the
// ended job's identity is refused rather than handed the next job, and the restarted job is a new
// stream.
test("a restarted job is a new stream and its old identity is refused", async () => {
	const origin = new Producer();
	const wire = wireOf(origin.consume());
	const path = Path.from("room/alice");
	const claim = origin.claim(Path.from("room"));
	const routing = claim.identity;
	const requests = claim.requested();
	const first = origin.request(path);
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const job = pending.route();
	await settle();
	const spent = job.identity;
	const pinned = origin.request(path, { identity: spent });
	expect(pinned.active.peek()?.identity).toBe(spent);

	job.close();
	expect(claim.identity).toBe(routing);
	for (const request of [first, pinned]) {
		expect((request.closed.peek() as StreamError).code).toBe(StreamCode.Unroutable);
	}
	// A peer naming the ended identity is refused rather than handed the next job.
	await expect(wire.demand(path, spent)).rejects.toMatchObject({ code: StreamCode.Unroutable });

	const later = origin.request(path);
	const next = (await requests.next()).value;
	if (!next) throw new Error("expected another request");
	expect(next.path).toBe(path);
	const restarted = next.route();
	await settle();
	expect(restarted.identity).not.toBe(spent);
	expect(restarted.identity).not.toBe(routing);
	expect(later.active.peek()?.identity).toBe(restarted.identity);
	later.close();
	restarted.close();
	claim.close();
	origin.close();
});

// Each job carries its own identity, and one ending leaves the claim's and its siblings' alone.
test("a job's end leaves the claim's identity and its siblings", async () => {
	const origin = new Producer();
	const claim = origin.claim(Path.from("room"));
	const routing = claim.identity;
	const requests = claim.requested();
	const jobs = [];
	for (const name of ["alice", "bob"]) {
		const request = origin.request(Path.from(`room/${name}`));
		const pending = (await requests.next()).value;
		if (!pending) throw new Error("expected a request");
		jobs.push({ request, job: pending.route() });
	}
	const [alice, bob] = jobs;
	await settle();
	expect(alice.job.identity).not.toBe(routing);
	expect(bob.job.identity).not.toBe(alice.job.identity);
	const identity = bob.job.identity;

	alice.job.close();
	expect(claim.identity).toBe(routing);
	await settle();
	expect(bob.job.identity).toBe(identity);
	expect(bob.request.closed.peek()).toBeUndefined();
	expect(bob.request.active.peek()?.identity).toBe(identity);

	bob.job.close();
	expect(claim.identity).toBe(routing);
	for (const { request } of jobs) request.close();
	claim.close();
	origin.close();
});

// Named identities stay as named: a claim's, whatever its jobs do, and a job's.
test("named identities stay named", async () => {
	const origin = new Producer();
	const stable = Identity.parse("stable");
	const claim = origin.claim(Path.from("room"), { identity: { id: stable, epoch: 1n } });
	const requests = claim.requested();
	const request = origin.request(Path.from("room/alice"));
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const named = Identity.parse("named");
	const job = pending.route({ identity: { id: named, epoch: 0n } });
	await settle();
	expect(job.identity).toBe(named);
	expect(request.active.peek()?.identity).toBe(named);
	job.close();
	expect(claim.identity).toBe(stable);
	request.close();
	claim.close();
	origin.close();
});

// A job's end leaves the answers its claim served from held broadcasts: a reader of one keeps it,
// and a later request for its path is answered again without asking the handler.
test("a job's end keeps the claim's held answers", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Producer();
	const claim = origin.claim(Path.from("room"));
	const routing = claim.identity;
	const requests = claim.requested();
	const held = new BroadcastProducer();
	defined(held.createTrack("data")).writeFrame({
		payload: new TextEncoder().encode("held"),
		timestamp: Timestamp.unscaled(0n),
	});
	const reader = origin.request(Path.from("room/held"));
	const asked = (await requests.next()).value;
	if (!asked) throw new Error("expected a request");
	asked.serve(held.consume());
	const alice = origin.request(Path.from("room/alice"));
	const pending = (await requests.next()).value;
	if (!pending) throw new Error("expected a request");
	const job = pending.route();
	await settle();
	expect(reader.active.peek()?.identity).toBe(routing);

	job.close();
	await settle();
	expect(reader.closed.peek()).toBeUndefined();
	const track = reader.active.peek()?.track("data").subscribe().ordered();
	expect(await track?.readFrame().then(frameText)).toBe("held");
	const later = origin.request(Path.from("room/held"));
	expect(later.active.peek()?.identity).toBe(routing);
	const again = later.active.peek()?.track("data").subscribe().ordered();
	expect(await again?.readFrame().then(frameText)).toBe("held");

	track?.close();
	again?.close();
	for (const request of [reader, alice, later]) request.close();
	claim.close();
	held.close();
	origin.close();
});

// Whether `request` reported that nobody waits on it, by the next turn.
function unwanted(request: { unwanted(): Promise<void> }): () => boolean {
	let done = false;
	void request.unwanted().then(() => {
		done = true;
	});
	return () => done;
}

test("a held request is unwanted once its requester leaves, and stays so", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const claim = origin.claim(Path.from("room"));
	const requested = claim.requested();
	const requester = origin.request(path);
	const held = defined((await requested.next()).value);
	const left = unwanted(held);
	await settle();
	expect(left()).toBe(false);

	requester.close();
	await settle();
	expect(left()).toBe(true);

	// A new requester gets a new request rather than reviving the skipped one.
	const again = origin.request(path);
	const fresh = defined((await requested.next()).value);
	expect(fresh).not.toBe(held);
	const freshLeft = unwanted(fresh);
	await settle();
	expect(freshLeft()).toBe(false);
	again.close();
	claim.close();
	origin.close();
});

test("a coalesced request is unwanted only once the last requester leaves", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const claim = origin.claim(Path.from("room"));
	const requested = claim.requested();
	const first = origin.request(path);
	const held = defined((await requested.next()).value);
	const hold = new AbortController();
	const second = wireOf(origin.consume())
		.demand(path, undefined, hold.signal)
		.catch(() => undefined);
	const left = unwanted(held);

	first.close();
	await settle();
	expect(left()).toBe(false);

	hold.abort();
	await second;
	await settle();
	expect(left()).toBe(true);
	claim.close();
	origin.close();
});

test("a held request is unwanted once its requester moves to a cheaper route", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const pool = origin.claim(Path.from("room"), { cost: 5n });
	const requester = origin.request(path);
	const held = defined((await pool.requested().next()).value);
	const left = unwanted(held);

	const node = origin.claim(Path.from("room"), { cost: 1n });
	const moved = defined((await node.requested().next()).value);
	await settle();
	expect(left()).toBe(true);
	const source = new BroadcastProducer();
	moved.serve(source.consume());
	expect((await requester.broadcast()).closed.peek()).toBeUndefined();
	requester.close();
	source.close();
	node.close();
	pool.close();
	origin.close();
});

test("a held request is unwanted once a direct route takes over", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const pool = origin.claim(Path.from("room"), { cost: 5n });
	const requester = origin.request(path);
	const held = defined((await pool.requested().next()).value);
	const left = unwanted(held);

	const direct = origin.route(path, { cost: 1n });
	await settle();
	expect(left()).toBe(true);
	expect((await requester.broadcast()).closed.peek()).toBeUndefined();
	requester.close();
	direct.close();
	pool.close();
	origin.close();
});

test("a held request is unwanted once its requester gives up the switch", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const id = Identity.random();
	const serving = origin.claim(Path.from("room"), { identity: { id, epoch: 0n }, cost: 5n });
	const requester = origin.request(path);
	const source = new BroadcastProducer();
	defined((await serving.requested().next()).value).serve(source.consume());
	await requester.broadcast();

	const cheaper = origin.claim(Path.from("room"), { identity: { id, epoch: 0n }, cost: 1n });
	const held = defined((await cheaper.requested().next()).value);
	const left = unwanted(held);
	await settle();
	expect(left()).toBe(false);

	cheaper.setCost(10n);
	await settle();
	expect(left()).toBe(true);
	requester.close();
	source.close();
	cheaper.close();
	serving.close();
	origin.close();
});

// A claim of `src`'s one identity at `epoch`, through a peer, shown `above` levels beneath its prefix.
const epochClaim = (epoch: bigint, above = 0n): Partial<WireRoute> => ({
	identity: Identity.parse("stable"),
	epoch,
	hops: [toHop(10n)],
	claimed: true,
	above,
});

// A front held through an older epoch keeps serving its readers while it waits on the newer one,
// but a fresh request never resolves through it: with the newer epoch winning and turned
// unavailable before it answers, the request waits on that epoch and fails with its refusal, as
// `a_superseded_epoch_never_answers_a_fresh_request` in Rust.
test("a superseded epoch never answers a fresh request", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Producer();
	const path = Path.from("src/a/b");
	// A claim of `src` filed at `src/a`, shown a level beneath its prefix.
	const filed = wireOf(origin).receive(Path.from("src/a"), epochClaim(1n, 1n));
	const held = origin.request(path);
	const source = new BroadcastProducer();
	defined((await filed.requested().next()).value).serve(source.consume());
	const reader = await held.broadcast();
	expect(readsFrom(reader, source)).toBe(true);

	const newer = wireOf(origin).receive(Path.from("src"), epochClaim(2n));
	const asked = newer.requested();
	const switching = defined((await asked.next()).value);
	wireOf(newer).update({ ...epochClaim(2n), available: false });

	const fresh = origin.request(path);
	await settle();
	expect(fresh.active.peek()).toBeUndefined();
	expect(readsFrom(reader, source)).toBe(true);

	// No route reaches the newer epoch, so its session refuses whatever it is asked.
	const refused = new StreamError(StreamCode.Unroutable);
	switching.reject(refused);
	await settle();
	expect(fresh.closed.peek()).toBe(refused);

	fresh.close();
	held.close();
	source.close();
	newer.close();
	filed.close();
	origin.close();
});

// A request that moved onto a newer epoch asks it again once its answer closes while the claim
// still serves, as one that never switched epochs does.
test("a request that moved epochs re-requests a closed answer", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Producer();
	const path = Path.from("src/a/b");
	const filed = wireOf(origin).receive(Path.from("src/a"), epochClaim(1n, 1n));
	const held = origin.request(path);
	const source = new BroadcastProducer();
	defined((await filed.requested().next()).value).serve(source.consume());
	const reader = await held.broadcast();

	const newer = wireOf(origin).receive(Path.from("src"), epochClaim(2n));
	const asked = newer.requested();
	const moved = new BroadcastProducer();
	defined((await asked.next()).value).serve(moved.consume());
	await settle();
	expect(readsFrom(reader, moved)).toBe(true);

	moved.close();
	await settle();
	// The reader parks meanwhile rather than ask the closed answer.
	const info = reader.track("video").info();
	const again = await Promise.race([asked.next().then((next) => next.value), settle().then(() => undefined)]);
	const replacement = new BroadcastProducer();
	replacement.createTrack("video");
	defined(again).serve(replacement.consume());
	await settle();
	expect(readsFrom(reader, replacement)).toBe(true);
	expect(await info).toBeDefined();

	held.close();
	source.close();
	replacement.close();
	newer.close();
	filed.close();
	origin.close();
});

// A pinned request is held to the same rule: while its identity's newer epoch has yet to answer,
// a fresh request pinned to it never joins the slot still serving the older one.
test("a superseded epoch never answers a fresh pinned request", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Producer();
	const path = Path.from("room/audio");
	const pinned = Identity.random();
	const older = origin.claim(path, { identity: { id: pinned, epoch: 1n }, cost: 9n });
	const winning = origin.claim(path, { identity: { id: Identity.random(), epoch: 0n }, cost: 1n });
	const held = origin.request(path, { identity: pinned });
	const source = new BroadcastProducer();
	defined((await older.requested().next()).value).serve(source.consume());
	const reader = await held.broadcast();

	const newer = origin.claim(path, { identity: { id: pinned, epoch: 2n }, cost: 9n });
	const switching = defined((await newer.requested().next()).value);
	const fresh = origin.request(path, { identity: pinned });
	await settle();
	expect(fresh.active.peek()).toBeUndefined();
	expect(readsFrom(reader, source)).toBe(true);

	const refused = new StreamError(StreamCode.Unroutable);
	switching.reject(refused);
	await settle();
	expect(fresh.closed.peek()).toBe(refused);

	fresh.close();
	held.close();
	source.close();
	newer.close();
	winning.close();
	older.close();
	origin.close();
});

// A pinned request whose answer closes waits on its identity's route to answer again, but ends
// once that identity's last route leaves first, as one that never parked does.
test("a parked pinned request ends when its last route leaves", async () => {
	const origin = new Producer();
	const path = Path.from("room/audio");
	const pinned = Identity.random();
	const claim = origin.claim(path, { identity: { id: pinned, epoch: 0n }, cost: 9n });
	const winning = origin.claim(path, { identity: { id: Identity.random(), epoch: 0n }, cost: 1n });
	const held = origin.request(path, { identity: pinned });
	const asked = claim.requested();
	const source = new BroadcastProducer();
	defined((await asked.next()).value).serve(source.consume());
	await held.broadcast();

	source.close();
	await settle();
	expect(held.closed.peek()).toBeUndefined();

	claim.close();
	await settle();
	expect(held.closed.peek()).toBeInstanceOf(StreamError);
	expect((held.closed.peek() as StreamError).code).toBe(StreamCode.Unroutable);

	held.close();
	winning.close();
	origin.close();
});

// A newer epoch taking the path releases the cheaper route of the older one the request was
// moving to: nothing waits on its answer any more.
test("a held request is unwanted once a newer epoch wins", async () => {
	const origin = new Producer();
	const path = Path.from("room/alice");
	const id = Identity.random();
	const serving = origin.claim(Path.from("room"), { identity: { id, epoch: 1n }, cost: 5n });
	const requester = origin.request(path);
	const source = new BroadcastProducer();
	defined((await serving.requested().next()).value).serve(source.consume());
	await requester.broadcast();

	const cheaper = origin.claim(Path.from("room"), { identity: { id, epoch: 1n }, cost: 1n });
	const held = defined((await cheaper.requested().next()).value);
	const left = unwanted(held);
	await settle();
	expect(left()).toBe(false);

	const newer = origin.claim(Path.from("room"), { identity: { id, epoch: 2n }, cost: 10n });
	await settle();
	expect(left()).toBe(true);
	requester.close();
	source.close();
	newer.close();
	cheaper.close();
	serving.close();
	origin.close();
});

for (const [method, full, beforeConnect] of [
	["request", false],
	["request", true],
	["follow", true],
	["follow", false, true],
] as const) {
	test(`${method} ranks a cheaper peer before asking a local claim (full: ${full})`, async () => {
		using _clock = manual();
		const origin = new Producer();
		const wire = wireOf(origin);
		const path = Path.from("pipe/u/job");
		const prefix = Path.from("pipe/u");
		const early = beforeConnect ? origin.follow(path) : undefined;
		const snapshots: (() => void)[] = [];
		const stop = wire.interests((head, wanted) => {
			if (wanted) snapshots.push(wire.snapshot(head));
		});
		const local = origin.claim(prefix, { cost: 1000n });
		const source = new BroadcastProducer();
		const heard: string[] = [];
		const serve = async (claim: Claim, name: string) => {
			for await (const job of claim.requested()) {
				heard.push(name);
				if (full && claim === local) job.reject(new StreamError(StreamCode.Unroutable));
				else job.serve(source.consume());
			}
		};
		const serving = serve(local, "local");
		const request = early ?? origin[method](path);
		await settle();
		expect(heard).toEqual([]);
		const peer = wire.receive(prefix, { identity: Identity.random(), cost: 0n, claimed: true });
		const remote = serve(peer, "peer");
		await settle();
		expect(heard).toEqual([]);
		for (const land of snapshots) land();
		await settle();
		expect(request.active.peek()?.identity).toBe(peer.identity);
		expect(heard).toEqual(["peer"]);
		request.close();
		stop();
		peer.close();
		local.close();
		await Promise.all([serving, remote]);
		source.close();
		origin.close();
	});
}

test("follow waits only for initial unpinned discovery", async () => {
	using _clock = manual();
	const origin = new Producer();
	const path = Path.from("room/audio");
	const route = origin.route(path);
	const wire = wireOf(origin);
	const land = wire.snapshot(Path.from("room"));
	const offline = wire.snapshot(Path.empty(), "offline");
	const waiting = origin.follow(path);
	const pinned = origin.follow(path, { identity: route.identity });
	expect(pinned.active.peek()?.identity).toBe(route.identity);
	await settle();
	expect(waiting.active.peek()).toBeUndefined();
	land();
	await settle();
	expect(waiting.active.peek()?.identity).toBe(route.identity);
	const synced = origin.follow(path);
	expect(synced.active.peek()?.identity).toBe(route.identity);
	const later = wire.snapshot(Path.empty());
	const next = origin.route(path);
	await settle();
	expect(waiting.active.peek()?.identity).toBe(next.identity);
	expect(synced.active.peek()?.identity).toBe(next.identity);
	later();
	offline();
	for (const handle of [waiting, pinned, synced, next, route]) handle.close();
	origin.close();
});

test("only unpinned requests wait for all covering snapshots, even on a shared broadcast", async () => {
	const origin = new Producer();
	const path = Path.from("room/audio");
	const route = origin.route(path);
	const wire = wireOf(origin);
	const first = wire.snapshot(Path.empty());
	const last = wire.snapshot(Path.from("room"));
	const unrelated = wire.snapshot(Path.from("elsewhere"));
	const waiting = origin.request(path);
	const pinned = origin.request(path, { identity: route.identity });
	expect(pinned.active.peek()?.identity).toBe(route.identity);
	first();
	await settle();
	expect(waiting.active.peek()).toBeUndefined();
	last();
	expect((await waiting.broadcast()).identity).toBe(route.identity);
	const synced = origin.request(path);
	expect(synced.active.peek()?.identity).toBe(route.identity);
	unrelated();
	for (const handle of [waiting, pinned, synced, route]) handle.close();
	origin.close();
});

test.each(["request", "follow"] as const)(
	"%s waits for a local claim during discovery and respects cancellation",
	async (method) => {
		using _clock = manual();
		const origin = new Producer();
		const land = wireOf(origin).snapshot(Path.from("room"));
		const cancelled = origin[method](Path.from("room/cancelled"));
		const waiting = origin[method](Path.from("room/live"));
		const claim = origin.claim(Path.from("room"));
		const source = new BroadcastProducer();
		const heard: string[] = [];
		const serving = (async () => {
			for await (const job of claim.requested()) {
				heard.push(job.path);
				job.serve(source.consume());
			}
		})();
		await settle();
		expect(heard).toEqual([]);
		cancelled.close();
		land();
		await settle();
		expect(waiting.active.peek()?.identity).toBe(claim.identity);
		expect(heard).toEqual(["room/live"]);
		waiting.close();
		claim.close();
		await serving;
		source.close();
		origin.close();
	},
);

test("closing the origin ends a request waiting on discovery", async () => {
	const origin = new Producer();
	const land = wireOf(origin).snapshot(Path.empty());
	const request = origin.request(Path.from("room"));
	const abort = new Error("origin stopped");
	origin.close(abort);
	expect(await request.closed).toBe(abort);
	request.close();
	land();
});

test("a new snapshot delays a retry but not an answer already in flight", async () => {
	const origin = new Producer();
	const path = Path.from("room");
	const claim = origin.claim(path);
	const answering = origin.request(path);
	const job = defined((await claim.requested().next()).value);
	const other = Path.from("other");
	const retry = origin.request(other);
	const land = wireOf(origin).snapshot(Path.empty());
	const source = new BroadcastProducer();
	job.serve(source.consume());
	const route = origin.route(other);
	await settle();
	expect(answering.active.peek()?.identity).toBe(claim.identity);
	expect(retry.active.peek()).toBeUndefined();
	land();
	expect((await retry.broadcast()).identity).toBe(route.identity);
	for (const handle of [answering, retry, route, claim, source]) handle.close();
	origin.close();
});
