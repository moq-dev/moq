import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import * as Announce from "./announced.ts";
import type { Credential } from "./auth.ts";
import type { Producer as BroadcastProducer } from "./broadcast.ts";
import { incarnation, toHop, UNKNOWN_HOP, WireRoute } from "./hop.ts";
import * as Identity from "./identity.ts";
import { Producer as OriginProducer } from "./origin.ts";
import * as Path from "./path.ts";
import { wireOf } from "./wire.ts";

function publish(origin: OriginProducer, path: Path.Valid): BroadcastProducer {
	const broadcastRoute = origin.route(path);
	const broadcast = broadcastRoute.broadcast;
	return broadcast;
}

const p = (s: string) => Path.from(s);

test("idle route churn leaves one start with the latest route", async () => {
	const producer = new Announce.Producer();
	const routes = producer.consume();
	const prefix = p("a");
	producer.append(start("a"));
	for (let cost = 1n; cost <= 100n; cost++) {
		producer.append({ prefix, kind: "update", route: { ...WireRoute.default, cost } });
	}
	producer.append(start("b"));
	expect(await routes.next()).toMatchObject({ prefix, kind: "start", route: { cost: 100n } });
	expect(await routes.next()).toEqual(start("b"));
});

test("independent claims at one prefix coalesce per identity", async () => {
	const producer = new Announce.Producer({ claims: true });
	const routes = producer.consume();
	const a = WireRoute.normalize({ identity: Identity.random() });
	const b = WireRoute.normalize({ identity: Identity.random() });
	producer.append({ ...start("room"), route: a });
	producer.append({ ...start("room"), route: b });
	producer.append({ prefix: p("room"), kind: "end", route: a });
	producer.append(start("other"));
	expect(await routes.next()).toEqual({ ...start("room"), route: b });
	expect(await routes.next()).toEqual(start("other"));

	// A withdrawal must not inherit an unread update's place ahead of the new claim.
	producer.append({ prefix: p("room"), kind: "update", route: b });
	producer.append({ ...start("room"), route: a });
	producer.append({ prefix: p("room"), kind: "end", route: b });
	expect(await routes.next()).toEqual({ ...start("room"), route: a });
	expect(await routes.next()).toEqual({ prefix: p("room"), kind: "end", route: b });
});

test("withdrawing an unread start cancels its sync debt", async () => {
	const producer = new Announce.Producer();
	const routes = producer.consume();
	producer.append(start("a"));
	producer.synced();
	producer.append(start("b"));
	producer.append({ ...start("a"), kind: "end" });
	expect(routes.synced.peek()).toBe(true);
	expect(await routes.next()).toEqual(start("b"));
});

test("a restart after a read survives a pending reprice", async () => {
	const origin = new OriginProducer();
	const routes = origin.consume().wireRoutes();
	const prefix = p("a");
	const first = wireOf(origin).receive(prefix);
	const held = await routes.next();
	if (!held) throw new Error("expected an initial route");
	first.close();
	const next = wireOf(origin).receive(prefix);
	await yieldNow();
	wireOf(next).update({ ...wireOf(next).info, cost: 3n });
	await yieldNow();
	const event = await routes.next();
	expect(event).toMatchObject({ prefix, kind: "restart", route: { cost: 3n } });
	expect(event?.route.identity).not.toBe(held.route.identity);
	routes.close();
	origin.close();
});

test("withdrawing an unread takeover retracts the lost identity offline", async () => {
	const origin = new OriginProducer();
	const routes = origin.consume().wireRoutes();
	const prefix = p("a");
	const first = wireOf(origin).receive(prefix);
	const held = await routes.next();
	if (!held) throw new Error("expected an initial route");
	first.close();
	const next = wireOf(origin).receive(prefix);
	await yieldNow();
	wireOf(next).end();
	await yieldNow();
	expect(await routes.next()).toEqual({ prefix, kind: "offline", route: held.route });
	routes.close();
	origin.close();
});

test("a withdrawal and fresh start both precede sync", async () => {
	const producer = new Announce.Producer();
	const routes = producer.consume();
	producer.append(start("a"));
	await routes.next();
	producer.append({ ...start("a"), kind: "offline" });
	producer.append(start("a"));
	producer.synced();
	producer.append(start("b"));
	expect((await routes.next())?.kind).toBe("offline");
	expect(await routes.next()).toEqual(start("a"));
	expect(routes.synced.peek()).toBe(false);
	expect(await routes.next()).toEqual(start("b"));
	expect(routes.synced.peek()).toBe(true);
});

test("a listing reports only a path becoming present or absent", async () => {
	const producer = new Announce.Producer();
	const listing = Announce.list(producer.consume());

	// The origin mints every delivered route's identity.
	const route = WireRoute.normalize({ identity: Identity.random() });
	producer.append({ prefix: p("a"), kind: "start", route });
	expect((await listing.next())?.kind).toBe("present");
	producer.append({ prefix: p("a"), kind: "update", route });
	producer.append({ prefix: p("a"), kind: "restart", route, old: route, lost: false });
	producer.append({ prefix: p("a"), kind: "end", route });

	expect((await listing.next())?.kind).toBe("absent");
});

test("a listing shows a route's facts, never its epoch, hops, or credential", async () => {
	const producer = new Announce.Producer();
	const listing = Announce.list(producer.consume());

	const identity = Identity.random();
	const route = WireRoute.normalize({
		identity,
		epoch: 3n,
		hops: [toHop(7n), UNKNOWN_HOP],
		cost: 5n,
		auth: {} as Credential,
		draining: true,
	});
	producer.append({ prefix: p("a"), kind: "start", route });

	const event = await listing.next();
	expect(event).toEqual({
		kind: "present",
		prefix: p("a"),
		route: { identity, incarnation: incarnation(identity, 3n), cost: 5n, available: true, draining: true },
	});
	expect(event?.route.incarnation).toBe(incarnation(identity, 3n));
	expect(Object.keys(event?.route ?? {}).sort()).toEqual([
		"available",
		"cost",
		"draining",
		"identity",
		"incarnation",
	]);
});

test("a listing stays quiet as availability flips and reports a let-go path absent", async () => {
	const producer = new Announce.Producer();
	const listing = Announce.list(producer.consume());
	const route = WireRoute.normalize({ identity: Identity.random() });
	const held = { ...route, available: false };

	producer.append({ prefix: p("a"), kind: "start", route: held });
	const seen = [await listing.next()];
	// Neither a re-price nor an availability flip is reported.
	producer.append({ prefix: p("a"), kind: "update", route: { ...held, cost: 3n } });
	producer.append({ prefix: p("a"), kind: "update", route });
	producer.append({ prefix: p("a"), kind: "update", route: held });
	producer.append({ prefix: p("a"), kind: "offline", route: held });
	producer.append({ prefix: p("b"), kind: "start", route });
	seen.push(await listing.next(), await listing.next());
	producer.append({ prefix: p("b"), kind: "end", route });

	seen.push(await listing.next());
	expect(seen.map((event) => `${event?.kind} ${event?.prefix} ${event?.route.available}`)).toEqual([
		"present a false",
		"absent a false",
		"present b true",
		"absent b true",
	]);
});

test("the consumer is an async iterable of the same events", async () => {
	const producer = new Announce.Producer();
	const consumer = producer.consume();

	const route = WireRoute.default;
	producer.append({ prefix: p("a"), kind: "start", route });

	const events = consumer[Symbol.asyncIterator]();
	expect((await events.next()).value?.kind).toBe("start");
	producer.append({ prefix: p("a"), kind: "end", route });
	expect((await events.next()).value?.kind).toBe("end");
	// A close drops what was queued and ends the iteration.
	producer.close();
	expect((await events.next()).done).toBe(true);
});

test("closing resolves next with undefined", async () => {
	const producer = new Announce.Producer();
	const consumer = producer.consume();

	producer.close();
	expect(await consumer.next()).toBeUndefined();
});

test("closing a consumer releases only that handle", async () => {
	const producer = new Announce.Producer();
	expect(producer.wanted.peek()).toBe(false);
	const first = producer.consume();
	const second = producer.consume();
	expect(producer.wanted.peek()).toBe(true);

	// A reader parked on next() ends when its own handle closes, while another still wants it.
	const early = first.next();
	first.close();
	first.close();
	expect(await early).toBeUndefined();
	expect(await first.next()).toBeUndefined();
	expect(producer.wanted.peek()).toBe(true);
	expect(producer.closed.peek()).toBeUndefined();

	// The other reader keeps the stream: an event still reaches it.
	const route = WireRoute.default;
	producer.append({ prefix: p("a"), kind: "start", route });
	expect((await second.next())?.prefix).toBe(p("a"));

	// The last one leaving is what the producer watches for.
	const unwanted = producer.wanted.changed();
	second.close();
	expect(await unwanted).toBe(false);
	expect(producer.closed.peek()).toBeUndefined();
	producer.close();
});

test("aborting rejects next", async () => {
	const producer = new Announce.Producer();
	const consumer = producer.consume();

	producer.close(new Error("boom"));
	await expect(consumer.next()).rejects.toThrow("boom");
});

async function settle() {
	await yieldNow();
}

test("an origin handle resolves a local publish with no session attached", async () => {
	const origin = new OriginProducer();
	const path = p("loopback");

	const watch = origin.follow(path);
	await settle();
	expect(watch.active.peek()).toBeUndefined();

	// Loopback needs no connection: the table routes the local publish directly, even
	// though `discovery` is still undefined (nothing is attached).
	const first = publish(origin, path);
	await settle();
	const held = watch.active.peek();
	expect(held).toBeDefined();

	// The same request moves to the new publisher identity.
	const second = publish(origin, path);
	await settle();
	expect(watch.active.peek()).toBeDefined();
	expect(watch.active.peek()).not.toBe(held);
	expect(watch.closed.peek()).toBeUndefined();

	// Unpublishing clears active while keeping the request open for another start.
	second.close();
	first.close();
	await settle();
	expect(watch.active.peek()).toBeUndefined();
	expect(watch.closed.peek()).toBeUndefined();

	watch.close();
	origin.close();
});

test("the local route wins over a blind request on a no-discovery origin", async () => {
	const origin = new OriginProducer();
	const path = p("local-first");

	// A session without discovery is attached, so the handle stands a request; but the
	// local publish must still resolve through the table, not wait on an answer.
	const detach = wireOf(origin).attach(false);
	const broadcast = publish(origin, path);

	const watch = origin.follow(path);
	await settle();
	expect(watch.active.peek()).toBeDefined();

	watch.close();
	detach();
	broadcast.close();
	origin.close();
});

const tick = () => yieldNow();
const start = (prefix: string): Announce.WireRouteEvent => ({
	prefix: p(prefix),
	kind: "start",
	route: WireRoute.default,
});

test("a stream syncs once the reader is past what was queued at the boundary", async () => {
	const producer = new Announce.Producer();
	const consumer = producer.consume();
	producer.append(start("a"));
	producer.append(start("b"));
	expect(consumer.synced.peek()).toBe(false);

	producer.synced();
	// Appended after the boundary, so not owed.
	producer.append(start("c"));
	expect(consumer.synced.peek()).toBe(false);

	await consumer.next();
	await consumer.next();
	// Still handling b.
	expect(consumer.synced.peek()).toBe(false);
	expect(await consumer.next()).toMatchObject({ prefix: p("c") });
	expect(consumer.synced.peek()).toBe(true);
});

test("an event taken before the boundary is handled before syncing", async () => {
	const producer = new Announce.Producer();
	const consumer = producer.consume();
	producer.append(start("a"));
	await consumer.next();
	producer.synced();
	expect(consumer.synced.peek()).toBe(false);

	void consumer.next();
	expect(consumer.synced.peek()).toBe(true);
	producer.close();
});

test("behind takes sync back, and closing hands it back for good", () => {
	const producer = new Announce.Producer();
	const consumer = producer.consume();
	producer.synced();
	expect(consumer.synced.peek()).toBe(true);
	producer.behind();
	expect(consumer.synced.peek()).toBe(false);
	producer.close();
	expect(consumer.synced.peek()).toBe(true);
	producer.behind();
	expect(consumer.synced.peek()).toBe(true);
});

test("an origin with no session delivering syncs on its own replay", async () => {
	const origin = new OriginProducer();
	const room = publish(origin, p("room"));
	const announced = origin.consume().wireRoutes();
	expect(await announced.next()).toMatchObject({ prefix: p("room"), kind: "start" });
	void announced.next();
	await tick();
	expect(announced.synced.peek()).toBe(true);
	room.close();
	announced.close();
});

test("an origin stream waits on every overlapping initial set in flight", async () => {
	const origin = new OriginProducer();
	const wire = wireOf(origin);
	const room = wire.snapshot(p("room"));
	const other = wire.snapshot(p("other"));

	const scoped = origin.consume().wireRoutes(p("room"));
	const all = origin.consume().wireRoutes();
	await tick();
	expect(scoped.synced.peek()).toBe(false);
	expect(all.synced.peek()).toBe(false);

	other();
	await tick();
	// Still held by the room snapshot; the other one never held the scoped stream.
	expect(scoped.synced.peek()).toBe(false);
	expect(all.synced.peek()).toBe(false);

	// The initial set lands, and so does its snapshot.
	const route = wire.receive(p("room/cam"));
	room();
	expect(await scoped.next()).toMatchObject({ prefix: p("room/cam"), kind: "start" });
	void scoped.next();
	await tick();
	expect(scoped.synced.peek()).toBe(true);

	// A new session, as a reconnect makes, takes it back until its own set lands.
	const second = wire.snapshot(p(""));
	await tick();
	expect(scoped.synced.peek()).toBe(false);
	second();
	await tick();
	expect(scoped.synced.peek()).toBe(true);

	route.close();
	scoped.close();
	all.close();
});

test("a snapshot elsewhere never holds a scoped stream", async () => {
	const origin = new OriginProducer();
	const other = wireOf(origin).snapshot(p("other"));
	const scoped = origin.consume().wireRoutes(p("room"));
	await tick();
	expect(scoped.synced.peek()).toBe(true);
	other();
	scoped.close();
});

test("a snapshot under a hidden segment holds only a reader that opts in", async () => {
	const origin = new OriginProducer();
	const stats = wireOf(origin).snapshot(p(".stats"));
	const all = origin.consume().wireRoutes();
	const hidden = origin.consume().wireRoutes(Path.empty(), { hidden: true });
	await tick();
	expect(all.synced.peek()).toBe(true);
	expect(hidden.synced.peek()).toBe(false);
	stats();
	all.close();
	hidden.close();
});

// The public reader restarts only for another identity: one that comes back at a later epoch
// before the reader looks is the stream it holds continuing.
test("the public route reader restarts only for another identity", async () => {
	const producer = new Announce.Producer();
	const routes = Announce.routes(producer.consume());
	const [a, b] = [Identity.parse("a"), Identity.parse("b")];
	const at = (identity: Identity.Valid, epoch: bigint) => WireRoute.normalize({ identity, epoch });
	producer.append({ prefix: p("x"), kind: "start", route: at(a, 1n) });
	expect(await routes.next()).toMatchObject({ kind: "start", route: { identity: a } });

	producer.append({ prefix: p("x"), kind: "restart", route: at(b, 0n), old: at(a, 1n), lost: false });
	producer.append({ prefix: p("x"), kind: "restart", route: at(a, 2n), old: at(b, 0n), lost: false });
	expect(await routes.next()).toEqual({
		kind: "update",
		prefix: p("x"),
		route: { identity: a, incarnation: incarnation(a, 2n), cost: 0n, available: true, draining: false },
	});

	producer.append({ prefix: p("x"), kind: "restart", route: at(b, 0n), old: at(a, 2n), lost: false });
	expect(await routes.next()).toMatchObject({ kind: "restart", route: { identity: b } });
	routes.close();
});
