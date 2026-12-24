/** Sweep observers against routes for one route update, and against tracks for one listing change. */

import { Wall } from "@moq/clock";
import { Signal } from "@moq/signals";
import type { Grant } from "../src/auth.ts";
import { Producer as BroadcastProducer } from "../src/broadcast.ts";
import { BroadcastCache } from "../src/consume.ts";
import { defined } from "../src/defined.test-util.ts";
import { toHop, WireRoute } from "../src/hop.ts";
import * as Identity from "../src/identity.ts";
import { decodeAnnounceBroadcast } from "../src/lite/announce.ts";
import { Publisher } from "../src/lite/publisher.ts";
import { DataType } from "../src/lite/stream.ts";
import { Subscriber } from "../src/lite/subscriber.ts";
import { ALPN_07, Version } from "../src/lite/version.ts";
import { createMockTransportPair } from "../src/mock.ts";
import { Producer } from "../src/origin.ts";
import * as Path from "../src/path.ts";
import { Readers } from "../src/stream.ts";
import { fakeTransport } from "../src/transport.test-util.ts";
import { wireOf } from "../src/wire.ts";

// Keep protocol diagnostics out of the measured CSV on stdout.
console.debug = console.error;

const routeCounts = [8, 32, 128];
const observerCounts = [1, 8, 32];
const updates = 32;
let checksum = 0;

console.log("scope,routes,observers,update_us");
for (const scope of [
	"unscoped",
	"distinct-scopes",
	"producer-scopes",
	"rooted-producers",
	"full-name",
	"overlap-only",
] as const) {
	for (const routeCount of routeCounts) {
		for (const observerCount of observerCounts) {
			const origin = new Producer();
			const handles = Array.from({ length: routeCount }, (_, index) =>
				origin.claim(Path.from(`room/${index}${scope === "full-name" ? ".chat" : ""}`)),
			);
			const touched = Path.from(
				scope === "rooted-producers" ? "0" : scope === "full-name" ? "room/0.chat" : "room/0",
			);
			let notifications = 0;
			const streams = Array.from({ length: observerCount }, (_, index) =>
				scope === "full-name"
					? origin.consume().wireRoutes(touched)
					: scope === "overlap-only"
						? // Beneath the touched route without covering, so it lists nothing.
							origin.consume().wireRoutes(Path.from(`room/0/${index}.chat`))
						: (scope === "producer-scopes"
								? origin.scope(Path.empty(), Path.Prefixes.parse([`room/0/tag-${index}`]))
								: scope === "rooted-producers"
									? origin.scope(Path.from("room"), Path.Prefixes.parse([`0/tag-${index}`]))
									: origin
							).wireRoutes(
								scope === "distinct-scopes" ? Path.from(`room/0/tag-${index}`) : undefined,
								// These scopes only lie beneath the touched route, so they measure the covering view.
								{ covering: scope !== "unscoped" },
							),
			);
			const readers = streams.map(async (stream) => {
				for await (const event of stream) {
					if (event.kind !== "update") continue;
					if (event.prefix !== touched) throw new Error("unexpected touched route");
					notifications++;
					checksum++;
				}
			});
			await new Promise<void>((resolve) => setImmediate(resolve));

			const start = performance.now();
			for (let index = 0; index < updates; index++) {
				handles[0].setCost(BigInt(index + 1));
				await new Promise<void>((resolve) => setImmediate(resolve));
			}
			const elapsed = performance.now() - start;
			const expected = scope === "overlap-only" ? 0 : updates * observerCount;
			if (notifications !== expected) {
				throw new Error(`expected ${expected} notifications, got ${notifications}`);
			}
			console.log(`${scope},${routeCount},${observerCount},${((elapsed * 1000) / updates).toFixed(1)}`);
			for (const stream of streams) stream.close();
			await Promise.all(readers);
			for (const handle of handles) handle.close();
			origin.close();
		}
	}
}
if (checksum === 0) throw new Error("benchmark did no work");

// One created and removed track reaches every listing, however many tracks the broadcast holds.
const listed = 256;
console.log("tracks,listings,create_remove_and_read_us");
for (const trackCount of [8, 128, 1024]) {
	for (const listingCount of [1, 8, 32]) {
		const broadcast = new BroadcastProducer();
		for (let index = 0; index < trackCount; index++) defined(broadcast.createTrack(`held-${index}`));
		const listings = Array.from({ length: listingCount }, () => broadcast.consume().tracks());
		// Past each listing's initial set and SYNCED.
		for (const listing of listings) {
			for (let index = 0; index <= trackCount; index++) await listing.next();
		}
		const start = performance.now();
		for (let index = 0; index < listed; index++) {
			defined(broadcast.createTrack(`new-${index}`));
			for (const listing of listings) {
				const event = await listing.next();
				if (event?.kind !== "added" || event.name !== `new-${index}`) throw new Error("listing missed a track");
			}
			broadcast.removeTrack(`new-${index}`);
			for (const listing of listings) {
				if ((await listing.next())?.kind !== "removed") throw new Error("listing missed a removal");
				checksum++;
			}
		}
		console.log(`${trackCount},${listingCount},${(((performance.now() - start) * 1000) / listed).toFixed(1)}`);
		broadcast.close();
	}
}

// Resolve one touched path while both the table and that path's readers grow.
console.log("request,routes,readers,update_and_read_us");
const identity = Identity.parse("01900000-0000-7000-8000-000000000001");
for (const pinned of [false, true]) {
	for (const routeCount of routeCounts) {
		for (const readerCount of observerCounts) {
			const origin = new Producer();
			const reader = origin.consume();
			const options = pinned ? { identity } : {};
			const publishers = Array.from({ length: routeCount }, (_, index) =>
				origin.route(Path.from(`room/${index}`), { identity: { id: identity, epoch: 0n } }),
			);
			const background = publishers.map((_, index) => reader.request(Path.from(`room/${index}`), options));
			const requests = Array.from({ length: readerCount }, () => reader.request(Path.from("room/0"), options));
			const start = performance.now();
			for (let index = 0; index < updates; index++) {
				publishers[0].setCost(BigInt(index + 1));
				await Promise.resolve();
				for (const request of requests) {
					if (!request.active.peek()) throw new Error("same-identity request lost its front");
					checksum++;
				}
			}
			console.log(
				`${pinned ? "pinned" : "unpinned"},${routeCount},${readerCount},${(((performance.now() - start) * 1000) / updates).toFixed(1)}`,
			);
			for (const request of [...requests, ...background]) request.close();
			origin.close();
		}
	}
}

// Grant updates touch every live fetch, with pattern lookup as the independent table axis. The peer
// never answers, so each fetch stays in setup, holding its grant watch.
const quic = fakeTransport({
	createBidirectionalStream: async () => ({ readable: new ReadableStream(), writable: new WritableStream() }),
});
console.log("auth,prefixes,fetches,grant_update_us");
for (const prefixCount of [8, 32, 128]) {
	for (const fetchCount of [1, 8, 32]) {
		const subscribe = Path.Prefixes.parse([
			"room",
			...Array.from({ length: prefixCount - 1 }, (_, i) => `other/${i}`),
		]);
		const grant = new Signal<Grant | undefined>({ publish: new Path.Prefixes(), subscribe });
		const subscriber = new Subscriber(quic, Version.DRAFT_07, toHop(1n), undefined, undefined, undefined, grant);
		let ended = false;
		const fetches = Array.from({ length: fetchCount }, (_, i) =>
			subscriber.fetchGroup(Path.from(`room/${i}`), "video", 0n).catch(() => {
				ended = true;
			}),
		);
		// Every fetch arms its grant watch before opening its streams.
		await new Promise((resolve) => setTimeout(resolve, 0));
		const start = performance.now();
		for (let i = 0; i < 1024; i++) {
			grant.set({ publish: new Path.Prefixes(), subscribe, expires: Wall.unixMillis(i) });
			await Promise.resolve();
		}
		console.log(`fetch,${prefixCount},${fetchCount},${(((performance.now() - start) * 1000) / 1024).toFixed(2)}`);
		if (ended) throw new Error("allowed fetch ended");
		subscriber.close();
		await Promise.all(fetches);
	}
}

// Restart a served prefix while both its path count and readers per path grow.
console.log("restart,paths,readers,update_us");
const nextIdentity = Identity.parse("01900000-0000-7000-8000-000000000002");
for (const pathCount of routeCounts) {
	for (const readerCount of observerCounts) {
		const origin = new Producer();
		const dynamic = origin.claim(Path.from("room"), { identity: { id: identity, epoch: 0n } });
		const pending = dynamic.requested();
		const requests = Array.from({ length: pathCount }, (_, index) =>
			Array.from({ length: readerCount }, () => origin.consume().request(Path.from(`room/${index}`))),
		).flat();
		const broadcasts = Array.from({ length: pathCount }, () => new BroadcastProducer());
		for (const broadcast of broadcasts) {
			const request = (await pending.next()).value;
			if (request) request.serve(broadcast);
		}
		await Promise.resolve();
		const before = requests.map((request) => request.active.peek());
		const start = performance.now();
		wireOf(dynamic).update({ identity: nextIdentity });
		await Promise.resolve();
		const elapsed = performance.now() - start;
		for (const [index, request] of requests.entries()) {
			if (!before[index] || request.active.peek() !== before[index]) throw new Error("Restart lost an answer");
			checksum++;
		}
		console.log(`restart,${pathCount},${readerCount},${(elapsed * 1000).toFixed(1)}`);
		for (const request of requests) request.close();
		await pending.return?.();
		for (const broadcast of broadcasts) broadcast.close();
		dynamic.close();
		origin.close();
	}
}

// Only a touched announcement and path should cost work, regardless of unrelated routes or consumes.
console.log("subscriber,announcements,consumers,update_and_consume_us");
for (const routeCount of routeCounts) {
	for (const consumerCount of [8, 32, 128]) {
		const cache = new BroadcastCache();
		const owners = Array.from({ length: routeCount }, () => ({}));
		for (let i = 0; i < routeCount; i++) cache.announce(Path.from(`pool/${i}`), owners[i], WireRoute.default);
		const sources = Array.from({ length: consumerCount }, () => new BroadcastProducer());
		const held = sources.map((source, i) => {
			const path = Path.from(`pool/${i % routeCount}/job/${i}`);
			return cache.insert(path, cache.identity(path), source.consume());
		});
		const touched = Path.from("pool/0/job/0");
		const start = performance.now();
		for (let i = 0; i < 4096; i++) {
			cache.announce(Path.from("pool/0"), owners[0], { ...WireRoute.default, cost: BigInt(i) });
			const shared = cache.get(touched, cache.identity(touched));
			if (!shared || shared.closed !== held[0].closed) throw new Error("update replaced the source");
			shared.close();
		}
		console.log(`cache,${routeCount},${consumerCount},${(((performance.now() - start) * 1000) / 4096).toFixed(2)}`);
		for (const consumer of held) consumer.close();
		for (const source of sources) source.close();
	}
}

// Switching a more-specific route on and off must recover all held fallback consumers.
console.log("alternation,announcements,consumers,select_us,duplicates");
for (const routeCount of routeCounts) {
	for (const consumerCount of [1, 8, 32]) {
		const cache = new BroadcastCache();
		const owners = Array.from({ length: routeCount }, () => ({}));
		for (let i = 0; i < routeCount; i++) cache.announce(Path.from(`pool/${i}`), owners[i], WireRoute.default);
		const sources = Array.from({ length: consumerCount }, () => new BroadcastProducer());
		const paths = sources.map((_, i) => Path.from(`pool/0/job/${i}`));
		const held = sources.map((source, i) => cache.insert(paths[i], cache.identity(paths[i]), source.consume()));
		const specific = {};
		const prefix = Path.from("pool/0/job");
		const identity = Identity.random();
		let duplicates = 0;
		const start = performance.now();
		for (let round = 0; round < 256; round++) {
			if (round % 2 === 0) cache.announce(prefix, specific, { ...WireRoute.default, identity });
			else cache.withdraw(prefix, specific);
			for (let i = 0; i < consumerCount; i++) {
				const identity = cache.identity(paths[i]);
				const shared = cache.get(paths[i], identity);
				if (shared) shared.close();
				else {
					if (round > 0) duplicates++;
					held.push(cache.insert(paths[i], identity, sources[i].consume()));
				}
			}
		}
		console.log(
			`alternation,${routeCount},${consumerCount},${(((performance.now() - start) * 1000) / 256).toFixed(2)},${duplicates}`,
		);
		for (const consumer of held) consumer.close();
		for (const source of sources) source.close();
	}
}

// Blind invalidation touches only the held paths covered by the new announcement.
console.log("blind,announcements,consumers,invalidate_us,stale");
for (const routeCount of routeCounts) {
	for (const consumerCount of [1, 8, 32]) {
		const cache = new BroadcastCache();
		for (let i = 0; i < routeCount; i++) cache.announce(Path.from(`other/${i}`), {}, WireRoute.default);
		const source = new BroadcastProducer();
		const keeper = source.consume();
		const paths = Array.from({ length: consumerCount }, (_, i) => Path.from(`pool/job/${i}`));
		const prefix = Path.from("pool");
		const owner = {};
		let elapsed = 0;
		let stale = 0;
		for (let round = 0; round < 256; round++) {
			const held = paths.map((path) => cache.insert(path, cache.identity(path), source.consume()));
			const start = performance.now();
			cache.announce(prefix, owner, WireRoute.default);
			cache.withdraw(prefix, owner);
			elapsed += performance.now() - start;
			for (const path of paths) {
				const shared = cache.get(path, cache.identity(path));
				if (shared) {
					stale++;
					shared.close();
				}
			}
			for (const consumer of held) consumer.close();
		}
		console.log(`blind,${routeCount},${consumerCount},${((elapsed * 1000) / 256).toFixed(2)},${stale}`);
		keeper.close();
		source.close();
	}
}

// Retiring a covering route cancels its pending descendants, not unrelated consumers.
console.log("retirement,routes,consumers,retire_us,refused");
for (const routeCount of routeCounts) {
	for (const consumerCount of observerCounts) {
		let elapsed = 0;
		let refused = 0;
		for (let round = 0; round < 256; round++) {
			const cache = new BroadcastCache();
			const source = new BroadcastProducer();
			const owners = Array.from({ length: routeCount }, () => ({}));
			const held = [];
			for (let route = 0; route < routeCount; route++) {
				const prefix = Path.from(`route/${route}`);
				cache.announce(prefix, owners[route], WireRoute.default);
				for (let consumer = 0; consumer < (route === 0 ? consumerCount : 1); consumer++) {
					const path = Path.from(`${prefix}/job/${consumer}`);
					const identity = cache.identity(path);
					if (route === 0)
						identity.validity?.signal.addEventListener(
							"abort",
							() => {
								refused++;
							},
							{ once: true },
						);
					held.push(cache.insert(path, identity, source.consume()));
				}
			}
			const start = performance.now();
			cache.withdraw(Path.from("route/0"), owners[0]);
			elapsed += performance.now() - start;
			for (const consumer of held) consumer.close();
			source.close();
		}
		console.log(`retirement,${routeCount},${consumerCount},${((elapsed * 1000) / 256).toFixed(2)},${refused}`);
	}
}

// Exercise each sender's keyed queue while its first wire write is stalled.
console.log("scope,routes,observers,update_us");
for (const routeCount of routeCounts) {
	for (const observerCount of observerCounts) {
		const origin = new Producer();
		const routes = Array.from({ length: routeCount }, (_, index) => {
			const broadcastRoute = origin.route(Path.from(`z/${index}`));
			const broadcast = broadcastRoute.broadcast;
			return broadcast;
		});
		const senders = Array.from({ length: observerCount }, () => {
			const pair = createMockTransportPair(ALPN_07);
			const entered = Promise.withResolvers<void>();
			const release = Promise.withResolvers<void>();
			// The session's Announce Stream, whose first write stalls.
			const create = pair.server.createUnidirectionalStream.bind(pair.server);
			pair.server.createUnidirectionalStream = async (options) => {
				const writer = (await create(options)).getWriter();
				return new WritableStream<Uint8Array>({
					async write(chunk) {
						entered.resolve();
						await release.promise;
						await writer.write(chunk);
					},
					close: () => writer.close(),
					abort: (reason) => writer.abort(reason),
				}) as Awaited<ReturnType<typeof create>>;
			};
			const publisher = new Publisher(pair.server, Version.DRAFT_07, toHop(1n), origin.consume());
			publisher.request(false, [], [{ prefix: Path.empty(), hidden: false }]);
			return { pair, publisher, entered, release };
		});
		await Promise.all(senders.map((sender) => sender.entered.promise));
		const start = performance.now();
		for (let index = 0; index < updates; index++) {
			const broadcastRoute = origin.route(Path.from(`a/${index}`));
			const broadcast = broadcastRoute.broadcast;
			await new Promise<void>((resolve) => setImmediate(resolve));
			broadcast.close();
			await new Promise<void>((resolve) => setImmediate(resolve));
		}
		console.log(
			`stalled-announce,${routeCount},${observerCount},${(((performance.now() - start) * 1000) / updates).toFixed(1)}`,
		);
		await Promise.all(
			senders.map(async ({ pair, publisher, release }) => {
				const drained = publisher.drain();
				release.resolve();
				await drained;
				publisher.close();
				pair.client.close();
				pair.server.close();
			}),
		);
		for (const route of routes) route.close();
		origin.close();
	}
}

// One announce and its withdrawal reach every listing, however many routes the origin holds.
console.log("listing,routes,observers,announce_and_withdraw_us");
for (const scope of ["unscoped", "producer-scopes", "wide-scopes"] as const) {
	for (const routeCount of [128, 1_000, 10_000]) {
		for (const observerCount of observerCounts) {
			const origin = new Producer();
			const routes = Array.from({ length: routeCount }, (_, index) => origin.route(Path.from(`room/${index}`)));
			// Each producer scope reaches the touched subtree and one held route of its own, or 127
			// of them in a wide scope.
			const members = scope === "wide-scopes" ? 127 : 1;
			const listings = Array.from({ length: observerCount }, (_, index) =>
				(scope === "unscoped"
					? origin
					: origin.scope(
							Path.empty(),
							Path.Prefixes.parse([
								"new",
								...Array.from(
									{ length: members },
									(_, k) => `room/${(index * members + k) % routeCount}`,
								),
							]),
						)
				).announced(),
			);
			// Past each listing's initial set.
			const initial = scope === "unscoped" ? routeCount : members;
			for (const listing of listings) {
				for (let index = 0; index < initial; index++) await listing.next();
			}
			const announces = routeCount >= 10_000 ? 32 : 256;
			const start = performance.now();
			for (let index = 0; index < announces; index++) {
				const path = Path.from(`new/${index}`);
				const route = origin.route(path);
				for (const listing of listings) {
					const event = await listing.next();
					if (event?.kind !== "present" || event.prefix !== path)
						throw new Error("listing missed an announce");
				}
				route.close();
				for (const listing of listings) {
					if ((await listing.next())?.kind !== "absent") throw new Error("listing missed a withdrawal");
					checksum++;
				}
			}
			console.log(
				`${scope},${routeCount},${observerCount},${(((performance.now() - start) * 1000) / announces).toFixed(1)}`,
			);
			for (const listing of listings) listing.close();
			for (const route of routes) route.close();
			origin.close();
		}
	}
}

// Time a round trip through each publisher's scoped view, including decoding at the peer.
console.log("forward,routes,sessions,announce_and_withdraw_us");
for (const routeCount of [1_000, 10_000]) {
	const origin = new Producer();
	for (let i = 0; i < routeCount; i++) origin.route(Path.from(`room/${i}`));
	for (const count of [1, 4]) {
		const sessions = await Promise.all(
			Array.from({ length: count }, async () => {
				const pair = createMockTransportPair(ALPN_07);
				const version = Version.DRAFT_07;
				const view = origin.scope(Path.from("room"), Path.Prefixes.all());
				const publisher = new Publisher(pair.server, version, toHop(1n), view.consume());
				publisher.request(false, [], [{ prefix: Path.empty(), hidden: false }]);
				const reader = defined(await new Readers(pair.client, version).next());
				if ((await reader.u53()) !== DataType.Announce) throw new Error("missing announce stream");
				const next = () => decodeAnnounceBroadcast(reader, version);
				if ((await next()).status !== "ok") throw new Error("missing OK");
				for (let i = 0; i < routeCount; i++) {
					if ((await next()).status !== "start") throw new Error("missing initial claim");
				}
				if ((await next()).status !== "synced") throw new Error("missing SYNCED");
				return { pair, publisher, view, next };
			}),
		);
		const start = performance.now();
		for (let index = 0; index < updates; index++) {
			const route = origin.route(Path.from(`room/new/${index}`));
			for (const session of sessions) {
				const msg = await session.next();
				if (msg.status !== "start" || msg.suffix !== `new/${index}`) throw new Error("wrong announce");
			}
			route.close();
			for (const session of sessions) {
				const msg = await session.next();
				if (msg.status !== "endedId" || msg.id !== BigInt(routeCount + index) || msg.lost)
					throw new Error("wrong withdrawal");
			}
		}
		console.log(`forward,${routeCount},${count},${(((performance.now() - start) * 1000) / updates).toFixed(1)}`);
		for (const { pair, publisher, view } of sessions) {
			publisher.close();
			view.close();
			pair.client.close();
			pair.server.close();
		}
	}
	origin.close();
}
