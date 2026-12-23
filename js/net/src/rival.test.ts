import { afterEach, expect, test } from "bun:test";
import { Duration, Instant, now, sleepUntil, yieldNow } from "@moq/clock";
import { type Dispose, type Getter, Signal } from "@moq/signals";
import type * as broadcast from "./broadcast.ts";
import { Producer as BroadcastProducer } from "./broadcast.ts";
import { useManualClock } from "./clock.test-util.ts";
import { defined } from "./defined.test-util.ts";
import type { Producer as GroupProducer } from "./group.ts";
import { WireRoute } from "./hop.ts";
import * as Identity from "./identity.ts";
import { hooks } from "./internal.ts";
import { fresh } from "./mint.ts";
import { type Claim, Producer } from "./origin.ts";
import * as Path from "./path.ts";
import { Examined, Judge, patience, Seen, Silence, Sweep, setup, Watch } from "./rival.ts";
import { DEFAULT_BUDGET, live, MAX_DOUBLINGS } from "./standby.ts";
import { Timestamp } from "./time.ts";
import type * as track from "./track.ts";
import { wireOf } from "./wire.ts";

const BUDGET = Duration.secs(2);
const A = Identity.parse("01900000-0000-7000-8000-00000000000a");
const B = Identity.parse("01900000-0000-7000-8000-00000000000b");
const path = Path.from("live");
const enc = new TextEncoder();
const dec = new TextDecoder();

const cleanups: (() => void)[] = [];
afterEach(() => {
	for (const cleanup of cleanups.splice(0).reverse()) cleanup();
});

const manual = useManualClock();

/** One publisher's copy of the track `name` in `broadcast` and the groups it is writing. */
class Copy {
	readonly broadcast: BroadcastProducer;
	readonly track: track.Producer;
	#groups = new Map<bigint, GroupProducer>();

	constructor(broadcast = new BroadcastProducer(), name = "video") {
		this.broadcast = broadcast;
		this.track = defined(this.broadcast.createTrack(name, { maxAge: null }));
		cleanups.push(() => this.broadcast.close());
	}

	/** Write the next frame of the group starting at `start`, then finish it. */
	write(start: bigint, payload = `${start}`): void {
		let group = this.#groups.get(start);
		if (!group) {
			group = hooks.createEmpty(this.track, start);
			this.#groups.set(start, group);
		}
		group.writeFrame({ payload: enc.encode(payload), timestamp: Timestamp.unscaled(start) });
	}
}

/** A probe: the serving identity's copy, the rival's, and the watch on the rival's. */
interface Track {
	copy: Copy;
	rival: Copy;
	seen: Seen;
	watch?: Watch;
	budget: Duration;
	owes: boolean;
}

/** Read tracks watching their rivals, judged as the front judges them, with time under the test's hand. */
function fixture(budgets: Duration[] = [BUDGET]) {
	const clock = manual();
	const silence = new Silence();
	const tracks: Track[] = budgets.map((budget) => {
		const copy = new Copy();
		return { copy, rival: new Copy(), seen: new Seen(copy.track), budget, owes: false };
	});
	/** Open each track's watch on its rival, as the judge does once its rival answered. */
	const open = (feed = true) => {
		for (const t of tracks) {
			const subscriber = feed
				? t.rival.broadcast.consume().timestamps("video").subscribe(live(t.budget))
				: undefined;
			t.watch = new Watch(subscriber, t.budget, () => {});
			const watch = t.watch;
			cleanups.push(() => watch.close());
		}
	};
	/** Whether the judge would find the serving identity silent now. */
	const judge = (): boolean => {
		const at = now();
		let heard = false;
		for (const t of tracks) if (t.seen.heard(t.copy.track, t.owes)) heard = true;
		if (heard) silence.hear(at);
		let ready = false;
		let widest = Duration.ZERO;
		for (const t of tracks) {
			widest = widest.max(t.budget);
			if (t.watch?.poll(silence, t.budget, at)) ready = true;
		}
		return ready && silence.silent(at, widest);
	};
	return {
		tracks,
		open,
		/** Move time to `millis`, let the feeds report, and judge. */
		at: async (millis: number): Promise<boolean> => {
			await clock.advance(Duration.millis(millis).saturatingSub(clock.now().since(Instant.ZERO)));
			await yieldNow();
			return judge();
		},
	};
}

test("a silent copy against an advancing rival is silent", async () => {
	const { tracks, open, at } = fixture();
	open();
	const [t] = tracks;
	for (let tick = 0; tick < 20; tick++) {
		t.rival.write(BigInt(tick));
		expect(await at(tick * 100)).toBe(false);
	}
	t.rival.write(20n);
	expect(await at(2_000)).toBe(true);
});

test("an advancing copy is never silent", async () => {
	const { tracks, open, at } = fixture();
	open();
	const [t] = tracks;
	for (let tick = 0; tick < 60; tick++) {
		t.rival.write(BigInt(tick));
		t.copy.write(BigInt(tick));
		expect(await at(tick * 100)).toBe(false);
	}
});

test("a copy committing between reports is never silent, though each finds only a group's header", async () => {
	const { tracks, open, at } = fixture();
	open();
	const [t] = tracks;
	for (let tick = 0; tick < 60; tick++) {
		const group = hooks.createEmpty(t.copy.track, BigInt(tick));
		t.rival.write(BigInt(tick));
		expect(await at(tick * 100)).toBe(false);
		group.writeFrame({ payload: enc.encode("x"), timestamp: Timestamp.unscaled(BigInt(tick)) });
	}
});

test("both quiet is no evidence", async () => {
	const { open, at } = fixture();
	open();
	for (let tick = 0; tick < 60; tick++) expect(await at(tick * 100)).toBe(false);
});

test("a standby owing a frame is progress", async () => {
	const { tracks, open, at } = fixture();
	open();
	const [t] = tracks;
	t.owes = true;
	for (let tick = 0; tick < 60; tick++) {
		t.rival.write(BigInt(tick));
		expect(await at(tick * 100)).toBe(false);
	}
});

test("the rival's first frames prove nothing", async () => {
	const { tracks, open, at } = fixture();
	const [t] = tracks;
	expect(await at(5_000)).toBe(false);
	// The serving identity was silent all along, but the window opens with the rival's feed.
	open();
	for (let tick = 50; tick < 70; tick++) {
		t.rival.write(BigInt(tick));
		expect(await at(tick * 100)).toBe(false);
	}
	t.rival.write(70n);
	expect(await at(7_000)).toBe(true);
});

test("silence waits out the widest budget", async () => {
	const { tracks, open, at } = fixture([BUDGET, Duration.secs(5)]);
	open();
	const [t] = tracks;
	for (let tick = 0; tick < 50; tick++) {
		t.rival.write(BigInt(tick));
		expect(await at(tick * 100)).toBe(false);
	}
	t.rival.write(50n);
	expect(await at(5_000)).toBe(true);
});

test("progress on any track restarts the window", async () => {
	const { tracks, open, at } = fixture([BUDGET, BUDGET]);
	open();
	const [t, other] = tracks;
	for (let tick = 0; tick < 35; tick++) {
		t.rival.write(BigInt(tick));
		if (tick === 15) other.copy.write(0n);
		expect(await at(tick * 100)).toBe(false);
	}
	t.rival.write(35n);
	expect(await at(3_500)).toBe(true);
});

test("a rival with no feed proves nothing", async () => {
	const { tracks, open, at } = fixture();
	open(false);
	const [t] = tracks;
	for (let tick = 0; tick < 60; tick++) {
		t.rival.write(BigInt(tick));
		expect(await at(tick * 100)).toBe(false);
	}
});

test("a patience doubles per turn, up to the cap", () => {
	expect(patience(BUDGET, 0).eq(BUDGET)).toBe(true);
	expect(patience(BUDGET, 2).eq(BUDGET.mul(4))).toBe(true);
	expect(patience(BUDGET, 99).eq(patience(BUDGET, MAX_DOUBLINGS))).toBe(true);
});

test("a sweep waits for the probes it asked", () => {
	const sweep = new Sweep(3, ["video", "audio"]);
	expect(sweep.asks("video")).toBe(true);
	expect(sweep.asks("late")).toBe(false);
	// Audio has not finished.
	expect(
		sweep.done([
			["video", 3],
			["audio", 2],
			["late", 0],
		]),
	).toBe(false);
	// Audio left, and the late probe is not asked.
	expect(
		sweep.done([
			["video", 3],
			["late", 0],
		]),
	).toBe(true);
	// A probe that left is not asked again when it returns.
	expect(
		sweep.done([
			["video", 3],
			["audio", 0],
		]),
	).toBe(true);
});

test("a standby examines each route for a budget", () => {
	const at = (millis: number) => Instant.ZERO.saturatingAdd(Duration.millis(millis));
	expect(new Examined<number>(1).step([], undefined, false, BUDGET, at(0))).toBe("done");

	const examined = new Examined<number>(1);
	const routes = [2, 3];
	// Watching route 2 since 1 s: it has its budget at 3 s.
	expect(examined.step(routes, { route: 2, sent: at(1_000), accepted: at(1_000) }, false, BUDGET, at(1_500))).toEqual(
		at(3_000),
	);
	// A route reporting a frame the copy owes is no route examined.
	expect(examined.step(routes, { route: 2, sent: at(1_000), accepted: at(1_000) }, true, BUDGET, at(3_000))).toBe(
		"wait",
	);
	expect(examined.step(routes, { route: 2, sent: at(1_000), accepted: at(1_000) }, false, BUDGET, at(3_000))).toBe(
		"move",
	);
	// The standby's own patience moved it on to route 3 at 4 s, before the sweep did: it gets its
	// full budget.
	expect(examined.step(routes, { route: 3, sent: at(4_000), accepted: at(4_000) }, false, BUDGET, at(4_000))).toEqual(
		at(6_000),
	);
	expect(examined.step(routes, { route: 3, sent: at(4_000), accepted: at(4_000) }, false, BUDGET, at(6_000))).toBe(
		"done",
	);
	expect(examined.done).toBe(true);

	// A route watched a full budget before the sweep began counts at once.
	expect(
		new Examined<number>(2).step([2], { route: 2, sent: at(0), accepted: at(0) }, false, BUDGET, at(5_000)),
	).toBe("done");

	// The sweep examines the routes there when it began: one that left is waited for no more, and one
	// that arrived waits for the next sweep, so churn never holds it up.
	const churned = new Examined<number>(3);
	expect(churned.step([2, 3], { route: 2, sent: at(0), accepted: at(0) }, false, BUDGET, at(1_000))).toEqual(
		at(2_000),
	);
	expect(churned.step([2, 4], { route: 4, sent: at(1_500), accepted: at(1_500) }, false, BUDGET, at(1_500))).toBe(
		"move",
	);
	expect(churned.step([2, 4], { route: 2, sent: at(1_600), accepted: at(1_600) }, false, BUDGET, at(3_600))).toBe(
		"done",
	);

	// A route still setting up is not examined until twice the budget after the standby was sent
	// there, whatever the standby's own patience; once accepted, it gets a full budget from acceptance.
	const slow = new Examined<number>(4);
	const pending = { route: 2, sent: at(9_000), accepted: undefined };
	expect(slow.step([2, 3], pending, false, BUDGET, at(11_000))).toEqual(at(13_000));
	expect(slow.step([2, 3], pending, false, BUDGET, at(13_000))).toBe("move");
	const accepted = { route: 3, sent: at(13_000), accepted: at(16_000) };
	expect(slow.step([2, 3], accepted, false, BUDGET, at(17_000))).toEqual(at(18_000));
	expect(slow.step([2, 3], accepted, false, BUDGET, at(18_000))).toBe("done");
	// The setup is never shorter than the default budget, however narrow the readers' budget.
	expect(setup(Duration.millis(300)).eq(DEFAULT_BUDGET)).toBe(true);
});

/** A stand-in session announcing `path` under `identity` at `cost`, serving `source`. */
function serve(origin: Producer, identity: Identity.Valid, source: BroadcastProducer, cost: bigint) {
	const handle = wireOf(origin).receive(path, WireRoute.normalize({ identity, cost }));
	void (async () => {
		for await (const request of handle.requested()) request.serve(source.consume());
	})();
	cleanups.push(() => handle.close());
	return handle;
}

/**
 * Two publishers of `path`, `a` cheaper than `b`, each its own identity, writing a frame every
 * 100 ms while asked, and a follower of the path reading the track.
 */
async function publishers(standby: boolean, alternate = false) {
	const clock = manual();
	const origin = new Producer({ standby });
	cleanups.push(() => origin.close());
	const a = new Copy();
	const b = new Copy();
	// A second route of `a`'s identity, whose copy keeps delivering when `a`'s own stalls.
	const mirror = alternate ? new Copy() : undefined;
	const claims = {
		a: serve(origin, A, a.broadcast, 1n),
		b: serve(origin, B, b.broadcast, 100n),
		mirror: mirror && serve(origin, A, mirror.broadcast, 50n),
	};
	const following = origin.consume().follow(path);
	cleanups.push(() => following.close());
	const restarts: string[] = [];
	// What a listing of the path presents: another identity taking it over is a restart.
	const listing = origin.consume().routes();
	cleanups.push(() => listing.close());
	void (async () => {
		for await (const event of listing) {
			if (event.kind === "restart" && event.route.identity) restarts.push(Identity.text(event.route.identity));
		}
	})();
	let sub: track.Subscriber | undefined;
	let reading: broadcast.Consumer | undefined;
	const follow = () => {
		const active = following.active.peek();
		if (active === reading) return;
		reading = active;
		sub?.close();
		sub = active?.track("video").subscribe({ ranges: [{ start: { live: { min: Duration.ZERO, max: BUDGET } } }] });
	};
	cleanups.push(() => sub?.close());
	const unsubscribe = following.active.subscribe(follow);
	cleanups.push(unsubscribe);
	await clock.advance(Duration.ZERO);
	follow();
	/** Every frame readable now, as payloads. */
	const read = async (): Promise<string[]> => {
		await clock.advance(Duration.ZERO);
		follow();
		const frames: string[] = [];
		for (let group = sub?.tryRecvGroup(); group; group = sub?.tryRecvGroup()) {
			for (let frame = group.tryReadFrame(); frame; frame = group.tryReadFrame()) {
				frames.push(dec.decode(frame.payload));
			}
		}
		return frames;
	};
	let tick = 0n;
	/** Advance `millis` 100 ms at a time, `writing` publishers each writing a frame per step. */
	const run = async (millis: number, writing: { a?: boolean; b?: boolean; mirror?: boolean }) => {
		const seen: string[] = [];
		for (let left = millis; left > 0; left -= 100) {
			if (writing.a) a.write(tick, `A:${tick}`);
			if (writing.mirror) mirror?.write(tick, `A:${tick}`);
			if (writing.b) b.write(tick, `B:${tick}`);
			tick++;
			await clock.advance(Duration.millis(100));
			seen.push(...(await read()));
		}
		return seen;
	};
	const identity = () => following.active.peek()?.identity;
	return { clock, origin, claims, run, identity, restarts, read, following };
}

test("a silent publisher yields to a live one", async () => {
	const { run, identity, restarts } = await publishers(true);
	expect(await run(1_000, { a: true, b: true })).toContain("A:9");
	expect(identity()).toBe(A);
	// A falls silent while B keeps advancing: after the budget, the follower moves to B.
	expect(await run(1_900, { b: true })).toEqual([]);
	expect(identity()).toBe(A);
	const moved = await run(1_000, { b: true });
	expect(identity()).toBe(B);
	expect(moved.some((frame) => frame.startsWith("B:"))).toBe(true);
	expect(restarts).toEqual([Identity.text(B)]);
});

test("without standbys a silent publisher keeps the path", async () => {
	const { run, identity, restarts } = await publishers(false);
	expect(await run(1_000, { a: true, b: true })).toContain("A:9");
	expect(await run(10_000, { b: true })).toEqual([]);
	expect(identity()).toBe(A);
	expect(restarts).toEqual([]);
});

test("both quiet stays put", async () => {
	const { run, identity, restarts, following } = await publishers(true);
	expect(await run(1_000, { a: true, b: true })).toContain("A:9");
	expect(await run(10_000, {})).toEqual([]);
	// Another reader of the track wakes the front's judge: still no evidence.
	const late = defined(following.active.peek()).track("video").subscribe();
	cleanups.push(() => late.close());
	expect(await run(1_000, {})).toEqual([]);
	expect(identity()).toBe(A);
	expect(restarts).toEqual([]);
});

test("a publisher's own route recovers first", async () => {
	const { run, identity, restarts } = await publishers(true, true);
	expect(await run(1_000, { a: true, mirror: true, b: true })).toContain("A:9");
	// A's cheapest route stalls while its publisher still delivers through the other: the track
	// moves to A's other route, never to B.
	const seen = await run(10_000, { mirror: true, b: true });
	expect(identity()).toBe(A);
	expect(seen.some((frame) => frame.startsWith("A:"))).toBe(true);
	expect(seen.some((frame) => frame.startsWith("B:"))).toBe(false);
	expect(restarts).toEqual([]);
});

test("a demoted publisher returns once its rival withdraws, and not before", async () => {
	const { run, identity, claims, restarts } = await publishers(true);
	await run(1_000, { a: true, b: true });
	await run(3_000, { b: true });
	expect(identity()).toBe(B);
	// A recovers, cheaper, but does not flap back while B serves.
	expect(await run(5_000, { a: true, b: true })).not.toContain("A:50");
	expect(identity()).toBe(B);
	// B leaves: A serves again.
	claims.b.close();
	const back = await run(1_000, { a: true });
	expect(identity()).toBe(A);
	expect(back.some((frame) => frame.startsWith("A:"))).toBe(true);
	expect(restarts).toEqual([Identity.text(B), Identity.text(A)]);
});

test("a request pinned to the silent publisher still resolves it", async () => {
	const { origin, run, identity } = await publishers(true);
	await run(1_000, { a: true, b: true });
	await run(3_000, { b: true });
	expect(identity()).toBe(B);
	const pinned = origin.consume().request(path, { identity: A });
	await run(100, { b: true });
	expect(pinned.active.peek()?.identity).toBe(A);
	pinned.close();
	const plain = origin.consume().request(path);
	await run(100, { b: true });
	expect(plain.active.peek()?.identity).toBe(B);
	plain.close();
});

/** One publisher's broadcast, writing `video` and `audio`, and the routes it is served through. */
class Pub {
	readonly name: string;
	readonly identity: Identity.Valid;
	readonly broadcast = new BroadcastProducer();
	readonly #tracks = new Map<string, Copy>();
	readonly #origin: Producer;
	readonly #routes: Claim[] = [];
	/** Whether its video froze while its audio carries on. */
	frozen = false;
	/** How many requests its routes were asked. */
	requests = 0;
	/** The epoch its next route announces, raised as a restart does. */
	epoch = 0n;
	/** Whether its routes arrive as lite-07 claims, as a relay forwards a minted identity. */
	claimed = false;

	constructor(origin: Producer, name: string, identity: Identity.Valid) {
		this.#origin = origin;
		this.name = name;
		this.identity = identity;
		cleanups.push(() => this.broadcast.close());
		for (const track of ["video", "audio"]) {
			const copy = new Copy(this.broadcast, track);
			this.#tracks.set(track, copy);
		}
	}

	/**
	 * Serve the broadcast through a route at `cost`; a `held` route never answers, and one with a
	 * `delay` answers that long after each request. One announced `at` a prefix of the path claims
	 * it, answering on demand.
	 */
	route(cost: bigint, held = false, at: Path.Valid = path, delay?: Duration) {
		const handle = wireOf(this.#origin).receive(
			at,
			WireRoute.normalize({ identity: this.identity, epoch: this.epoch, cost, claimed: this.claimed }),
		);
		void (async () => {
			for await (const request of handle.requested()) {
				this.requests++;
				if (held) continue;
				if (!delay) {
					request.serve(this.broadcast.consume());
					continue;
				}
				void sleepUntil(now().saturatingAdd(delay)).then(() => request.serve(this.broadcast.consume()));
			}
		})();
		cleanups.push(() => handle.close());
		this.#routes.push(handle);
		return handle;
	}

	/** Mark every route it is served through as able to reach it, or not. */
	reach(available: boolean): void {
		for (const route of this.#routes) {
			const wire = wireOf(route);
			wire.update({ ...wire.info, available });
		}
	}

	/** Withdraw every route it is served through. */
	close(): void {
		for (const route of this.#routes.splice(0)) route.close();
	}

	write(tick: bigint): void {
		if (!this.frozen) this.#tracks.get("video")?.write(tick, `${this.name}:${tick}`);
		this.#tracks.get("audio")?.write(tick, `${this.name}:${tick}`);
	}

	/** Whether anything subscribes its video, a metadata subscription included. */
	asked(): boolean {
		return defined(this.#tracks.get("video")).track.demand().wanted.peek();
	}
}

type Reads = "payload" | "meta" | "none";

/** A follower of the path, reading `tracks` of each broadcast it is handed as `reads` says. */
class Follower {
	readonly following: ReturnType<ReturnType<Producer["consume"]>["follow"]>;
	readonly #tracks: string[];
	readonly #reads: Reads;
	readonly #max: Duration;
	#reading?: broadcast.Consumer;
	#subs: { close(): void }[] = [];
	#payload: track.Subscriber[] = [];
	#paused = false;
	/** Who wrote each frame read, and when. */
	readonly frames: { at: Instant; name: string }[] = [];
	/** How many broadcasts it was handed. */
	handed = 0;

	constructor(origin: Producer, tracks: string[], reads: Reads, max = BUDGET) {
		this.#tracks = tracks;
		this.#reads = reads;
		this.#max = max;
		this.following = origin.consume().follow(path);
		const unsubscribe = this.following.active.subscribe(() => this.#follow());
		cleanups.push(() => this.close());
		cleanups.push(unsubscribe);
		this.#follow();
	}

	identity(): Identity.Valid | undefined {
		return this.following.active.peek()?.identity;
	}

	#follow(): void {
		const active = this.following.active.peek();
		if (active === this.#reading) return;
		this.#reading = active;
		if (active) this.handed++;
		this.#open();
	}

	#open(): void {
		this.#release();
		const active = this.#reading;
		if (!active || this.#paused || this.#reads === "none") return;
		for (const name of this.#tracks) {
			const subscription: track.Subscription = {
				ranges: [{ start: { live: { min: Duration.ZERO, max: this.#max } } }],
			};
			if (this.#reads === "meta") this.#subs.push(active.meta(name).subscribe(subscription));
			else {
				const sub = active.track(name).subscribe(subscription);
				this.#subs.push(sub);
				this.#payload.push(sub);
			}
		}
	}

	#release(): void {
		for (const sub of this.#subs.splice(0)) sub.close();
		this.#payload = [];
	}

	/** Ask `max` of every payload subscription from here on, as a reader editing its budget does. */
	narrow(max: Duration): void {
		for (const sub of this.#payload) sub.update({ ranges: [{ start: { live: { min: Duration.ZERO, max } } }] });
	}

	/** Stop reading, still following. */
	pause(): void {
		this.#paused = true;
		this.#release();
	}

	resume(): void {
		this.#paused = false;
		this.#open();
	}

	/** Take every frame readable now. */
	drain(): void {
		for (const sub of this.#payload) {
			for (let group = sub.tryRecvGroup(); group; group = sub.tryRecvGroup()) {
				for (let frame = group.tryReadFrame(); frame; frame = group.tryReadFrame()) {
					this.frames.push({ at: now(), name: dec.decode(frame.payload).split(":")[0] ?? "" });
				}
			}
		}
	}

	/**
	 * Who wrote the frames read after `since`, in order, each once, with when first read: a step
	 * that ends at `since` read what was written before it.
	 */
	since(since: Instant): { name: string; at: Instant }[] {
		const read: { name: string; at: Instant }[] = [];
		for (const { at, name } of this.frames) {
			if (!at.le(since) && read[read.length - 1]?.name !== name) read.push({ name, at });
		}
		return read;
	}

	close(): void {
		this.#release();
		this.following.close();
	}
}

/** Publishers of the path at an origin, each its own identity, and followers, with time in hand. */
async function stage(standby = true) {
	const clock = manual();
	const origin = new Producer({ standby });
	cleanups.push(() => origin.close());
	const followers: Follower[] = [];
	let tick = 0n;
	return {
		clock,
		origin,
		publisher: (name: string, cost: bigint, identity: Identity.Valid = Identity.random()) => {
			const publisher = new Pub(origin, name, identity);
			publisher.route(cost);
			return publisher;
		},
		follower: (tracks = ["video"], reads: Reads = "payload", max = BUDGET) => {
			const follower = new Follower(origin, tracks, reads, max);
			followers.push(follower);
			return follower;
		},
		/** Advance `millis` 100 ms at a time, each of `writing` writing a frame per step. */
		run: async (millis: number, writing: Pub[]) => {
			for (let left = millis; left > 0; left -= 100) {
				for (const publisher of writing) publisher.write(tick);
				tick++;
				await clock.advance(Duration.millis(100));
				for (const follower of followers) follower.drain();
			}
		},
	};
}

test("a quiet rival passes the probe on", async () => {
	const { publisher, follower, run } = await stage();
	const [a, b, c] = [publisher("A", 1n), publisher("B", 50n), publisher("C", 100n)];
	const reader = follower();
	await run(1_000, [a, b, c]);
	expect(reader.identity()).toBe(a.identity);
	// A and B, the rival ranked first, both go quiet: the probe of B moves on to C after its
	// patience, and the follower moves to C, never to B.
	const stopped = now();
	await run(10_000, [c]);
	expect(reader.identity()).toBe(c.identity);
	const read = reader.since(stopped);
	expect(read.map(({ name }) => name)).toEqual(["C"]);
	const moved = defined(read[0]).at.since(stopped);
	expect(moved.le(Duration.millis(4_500))).toBe(true);
});

test("a rival keeps its turn while others come and go", async () => {
	const { publisher, follower, run } = await stage();
	const [a, b] = [publisher("A", 1n), publisher("B", 50n)];
	const reader = follower();
	await run(1_000, [a, b]);
	expect(b.requests).toBe(1);
	// An identity ranked above B comes and goes while B's turn runs: B keeps it, asked once.
	for (let round = 0; round < 5; round++) {
		const c = publisher("C", 10n);
		await run(200, [a, b, c]);
		c.close();
		await run(200, [a, b]);
		expect([round, c.requests, b.requests]).toEqual([round, 0, 1]);
	}
	expect(reader.since(Instant.ZERO).map(({ name }) => name)).toEqual(["A"]);
});

test("fresh identities never hold a recovered rival off", async () => {
	const { publisher, follower, run } = await stage();
	const [a, b] = [publisher("A", 1n), publisher("B", 50n)];
	const reader = follower();
	await run(1_000, [a, b]);
	// A and B go quiet, and a fresh quiet identity ranked below B announces every second, the one
	// before it leaving before its turn can end. Each pass ranks only those there when it began, so
	// B, delivering again once its quiet turn surely ended, gets its next turn.
	let fresh = publisher("C", 100n);
	let resumed: Instant | undefined;
	for (let second = 0; second < 30; second++) {
		if (second >= 8) resumed ??= now();
		await run(1_000, second < 8 ? [] : [b]);
		const next = publisher("C", 100n);
		fresh.close();
		fresh = next;
	}
	expect(reader.since(defined(resumed)).map(({ name }) => name)).toEqual(["B"]);
});

test("a rival's restart is probed while its old route stays", async () => {
	const { origin, publisher, follower, run } = await stage();
	const a = publisher("A", 1n);
	const identity = Identity.random();
	new Pub(origin, "B", identity).route(50n);
	const reader = follower();
	await run(1_000, [a]);
	// Turns of 2, 4, 8 and then 16 s: the restart lands early in the last.
	await run(16_000, []);
	expect(reader.handed).toBe(1);
	// B restarts at a newer epoch on another route while its stalled old one stays announced: it
	// is probed at once.
	const restarted = new Pub(origin, "B", identity);
	restarted.epoch = 1n;
	restarted.route(100n);
	const announced = now();
	await run(10_000, [restarted]);
	expect(reader.since(announced).map(({ name }) => name)).toEqual(["B"]);
});

test("a rival route flapping beside a steady one keeps the probe", async () => {
	const { publisher, follower, run } = await stage();
	const [a, b] = [publisher("A", 1n), publisher("B", 50n)];
	const reader = follower();
	await run(1_000, [a, b]);
	// A goes silent while a second route to the same B broadcast, priced to rank first, comes and
	// goes every second: the judge keeps watching the steady route, so its window runs.
	const stopped = now();
	let flapping: { close(): void } | undefined;
	for (let second = 0; second < 10; second++) {
		if (flapping) {
			flapping.close();
			flapping = undefined;
		} else flapping = b.route(10n);
		await run(1_000, [b]);
	}
	expect(reader.since(stopped).map(({ name }) => name)).toEqual(["B"]);
});

test("a rival rerouting endlessly passes its turn on", async () => {
	const { origin, publisher, follower, run } = await stage();
	const a = publisher("A", 1n);
	const b = new Pub(origin, "B", Identity.random());
	let route = b.route(60n);
	const c = publisher("C", 100n);
	const reader = follower();
	await run(1_000, [a, c]);
	// A goes silent and B stays quiet while C delivers. The route B is watched through is replaced
	// every second by an overlapping one ranked above it: each loss ends B's turn, so C gets its own.
	const stopped = now();
	for (let cost = 59n; cost > 39n; cost--) {
		const next = b.route(cost);
		route.close();
		route = next;
		await run(1_000, [c]);
	}
	expect(reader.since(stopped).map(({ name }) => name)).toEqual(["C"]);
});

test("alternate route churn never holds a sweep up", async () => {
	const { origin, publisher, follower, run } = await stage();
	const a = new Pub(origin, "A", Identity.random());
	a.route(1n);
	const b = publisher("B", 100n);
	const alternates = [a.route(60n)];
	const reader = follower();
	await run(1_000, [a, b]);
	// A goes silent while B delivers. A route of A's comes every second and leaves two seconds later,
	// before a sweep could examine it a full budget: the sweep examines only the routes there when it
	// began, so it ends.
	const stopped = now();
	for (let cost = 61n; cost < 81n; cost++) {
		alternates.push(a.route(cost));
		if (alternates.length > 2) alternates.shift()?.close();
		await run(1_000, [b]);
	}
	expect(reader.since(stopped).map(({ name }) => name)).toEqual(["B"]);
});

test("readers of audio and video on separate handles share one verdict", async () => {
	const { publisher, follower, run } = await stage();
	const [a, b] = [publisher("A", 1n), publisher("B", 100n)];
	const video = follower(["video"]);
	const audio = follower(["audio"]);
	await run(1_000, [a, b]);
	// A's video freezes while its audio carries on: A still shows progress, so neither moves.
	a.frozen = true;
	await run(10_000, [a, b]);
	expect(video.identity()).toBe(a.identity);
	expect(audio.identity()).toBe(a.identity);
	// A stops both: both move to B.
	await run(3_000, [b]);
	expect(video.identity()).toBe(b.identity);
	expect(audio.identity()).toBe(b.identity);
});

test("a reader of no payload asks nothing of the rival", async () => {
	for (const reads of ["meta", "none"] as const) {
		const { publisher, follower, run } = await stage();
		const [a, b] = [publisher("A", 1n), publisher("B", 100n)];
		const reader = follower(["video"], reads);
		await run(5_000, [a, b]);
		expect(b.requests).toBe(0);
		await run(10_000, [b]);
		expect(b.requests).toBe(0);
		expect(b.asked()).toBe(false);
		expect(reader.identity()).toBe(a.identity);
		for (const cleanup of cleanups.splice(0).reverse()) cleanup();
	}
});

test("the rival is asked only while a reader reads the payload", async () => {
	const { publisher, follower, run } = await stage();
	const [a, b] = [publisher("A", 1n), publisher("B", 100n)];
	const reader = follower();
	await run(1_000, [a, b]);
	expect(b.requests).toBe(1);
	expect(b.asked()).toBe(true);
	reader.pause();
	await run(1_000, [a, b]);
	expect(b.asked()).toBe(false);
	reader.resume();
	await run(1_000, [a, b]);
	expect(b.asked()).toBe(true);
});

test("a pause in reading moves no probe on", async () => {
	const { publisher, follower, run } = await stage();
	// B never writes: once A goes silent the probe of B moves on to C, after its first patience.
	const [a, b, c] = [publisher("A", 1n), publisher("B", 50n), publisher("C", 100n)];
	const reader = follower();
	await run(1_000, [a, c]);
	reader.pause();
	await run(60_000, [a, c]);
	expect(b.asked()).toBe(false);
	reader.resume();
	await run(1_000, [a, c]);
	const stopped = now();
	await run(10_000, [c]);
	const read = reader.since(stopped);
	expect(read.map(({ name }) => name)).toEqual(["C"]);
	// The probe looks for A's progress only as its patience runs out, with nothing from B to wake
	// it, so it may move on as late as two patiences after A's last frame.
	const moved = defined(read[0]).at.since(stopped);
	expect(moved.ge(Duration.millis(3_900))).toBe(true);
	expect(moved.le(Duration.millis(6_500))).toBe(true);
});

test("a rival over a hop that carries no identity is never probed", async () => {
	const { publisher, follower, run } = await stage();
	const [a, b] = [publisher("A", 1n), publisher("B", 100n, fresh())];
	const reader = follower();
	await run(1_000, [a, b]);
	await run(15_000, [b]);
	expect(reader.identity()).toBe(a.identity);
	expect(b.requests).toBe(0);
});

test("a rival minted on an older hop is never probed, even forwarded over lite-07", async () => {
	const { origin, publisher, follower, run } = await stage();
	const a = publisher("A", 1n);
	const b = new Pub(origin, "B", fresh());
	b.claimed = true;
	b.route(100n);
	const reader = follower();
	await run(1_000, [a, b]);
	await run(15_000, [b]);
	expect(reader.identity()).toBe(a.identity);
	expect(b.requests).toBe(0);
});

test("a rerouted rival is probed afresh", async () => {
	for (const held of [false, true]) {
		const { origin, publisher, follower, run } = await stage();
		const a = publisher("A", 1n);
		// B's route priced to win among its own, which answers, or never does.
		const b = new Pub(origin, "B", Identity.random());
		const first = b.route(50n, held);
		b.route(100n);
		const reader = follower();
		await run(1_000, [a, b]);
		expect(b.requests).toBe(1);
		const stopped = now();
		await run(1_000, [b]);
		first.close();
		const rerouted = now();
		await run(10_000, [b]);
		const read = reader.since(stopped);
		expect(read.map(({ name }) => name)).toEqual(["B"]);
		expect(defined(read[0]).at.since(rerouted).le(Duration.millis(2_500))).toBe(true);
		for (const cleanup of cleanups.splice(0).reverse()) cleanup();
	}
});

test("a demoted publisher that announces again serves again", async () => {
	const { publisher, follower, run } = await stage();
	const [a, b] = [publisher("A", 1n), publisher("B", 100n)];
	const reader = follower();
	await run(1_000, [a, b]);
	await run(3_000, [b]);
	expect(reader.identity()).toBe(b.identity);
	a.close();
	await run(500, [b]);
	a.route(1n);
	const announced = now();
	await run(1_000, [a, b]);
	expect(reader.identity()).toBe(a.identity);
	expect(reader.since(announced).map(({ name }) => name)).toEqual(["A"]);
});

test("a verdict outlasts its last watcher", async () => {
	const { publisher, follower, run } = await stage();
	const [a, b] = [publisher("A", 1n), publisher("B", 100n)];
	const first = follower();
	await run(1_000, [a, b]);
	await run(3_000, [b]);
	expect(first.identity()).toBe(b.identity);
	first.close();
	await run(60_000, [a, b]);
	// A recovered while nothing read it, but B still delivers: a returning reader goes straight to B.
	const second = follower();
	await run(3_000, [a, b]);
	expect(second.identity()).toBe(b.identity);
	expect(second.handed).toBe(1);
});

test("a replacement's route at the path leaving ends the verdict, though its claim above stays", async () => {
	const { origin, publisher, follower, run } = await stage();
	const a = publisher("A", 1n);
	const b = new Pub(origin, "B", Identity.random());
	const exact = b.route(100n);
	b.route(100n, true, Path.empty());
	const reader = follower();
	await run(1_000, [a, b]);
	await run(3_000, [b]);
	expect(reader.identity()).toBe(b.identity);
	exact.close();
	const left = now();
	await run(2_000, [a, b]);
	expect(reader.identity()).toBe(a.identity);
	expect(reader.since(left).map(({ name }) => name)).toEqual(["A"]);
});

test("a live rival past the sixteenth is found", async () => {
	const { publisher, follower, run } = await stage();
	const a = publisher("A", 1n);
	// Seventeen quiet publishers rank before the live one: each gets one budget on the first pass.
	for (let index = 0; index < 17; index++) publisher(`Q${index}`, BigInt(10 + index));
	const c = publisher("C", 100n);
	const reader = follower();
	await run(1_000, [a, c]);
	const stopped = now();
	await run(60_000, [c]);
	const read = reader.since(stopped);
	expect(read.map(({ name }) => name)).toEqual(["C"]);
	expect(defined(read[0]).at.since(stopped).le(BUDGET.mul(19))).toBe(true);
});

test("an on-demand claim covering the path is never probed", async () => {
	const { origin, publisher, follower, run } = await stage();
	// Two workers claim every path beneath the root, answering each request on demand.
	const workers = ["W", "V"].map((name, index) => {
		const worker = new Pub(origin, name, Identity.random());
		worker.route(BigInt(index + 1), false, Path.empty());
		return worker;
	});
	const asked = () => workers.reduce((sum, worker) => sum + worker.requests, 0);
	const reader = follower();
	await run(3_000, workers);
	// The winning claim answered the reader; its tier-mate, asked, would start a job of its own.
	expect(asked()).toBe(1);
	// A publisher at the path itself shadows both claims, and goes silent: neither is asked.
	const a = publisher("A", 1n);
	await run(3_000, [a, ...workers]);
	expect(reader.identity()).toBe(a.identity);
	await run(15_000, workers);
	expect(asked()).toBe(1);
	expect(reader.identity()).toBe(a.identity);
});

test("an application claim at the path is never asked", async () => {
	const { origin, publisher, follower, run } = await stage();
	const a = publisher("A", 1n);
	// An application claims the path itself, priced behind A, answering a request with a job.
	const claim = origin.claim(path, { cost: 50n });
	cleanups.push(() => claim.close());
	let asked = 0;
	void (async () => {
		for await (const _ of claim.requested()) asked++;
	})();
	const reader = follower();
	await run(30_000, [a]);
	expect(reader.identity()).toBe(a.identity);
	expect(asked).toBe(0);
});

test("an unanswered alternate holds no sweep up", async () => {
	const { origin, follower, run } = await stage();
	const identity = Identity.random();
	// Two routes of one identity that stall together, and a third that never answers.
	const routes = [1n, 20n].map((cost) => {
		const route = new Pub(origin, "A", identity);
		route.route(cost);
		return route;
	});
	new Pub(origin, "A", identity).route(50n, true);
	const b = new Pub(origin, "B", Identity.random());
	b.route(100n);
	const reader = follower();
	await run(3_000, [...routes, b]);
	expect(reader.identity()).toBe(identity);
	// The standby goes quiet on the third unanswered, which counts it examined: the sweep ends.
	const stalled = now();
	await run(30_000, [b]);
	expect(reader.since(stalled).map(({ name }) => name)).toEqual(["B"]);
});

test("a backed-off unanswered standby holds no sweep up", async () => {
	const { origin, follower, run } = await stage();
	const identity = Identity.random();
	const a = new Pub(origin, "A", identity);
	a.route(1n);
	// A's only other route never answers: its standby goes quiet there turn after turn while A
	// delivers, its patience doubling past a minute.
	new Pub(origin, "A", identity).route(50n, true);
	const b = new Pub(origin, "B", Identity.random());
	b.route(100n);
	const reader = follower();
	await run(70_000, [a, b]);
	expect(reader.identity()).toBe(identity);
	// Once A stalls, the sweep allows that setup only `setup(budget)`, not the backed-off patience.
	const stalled = now();
	await run(30_000, [b]);
	const read = reader.since(stalled);
	expect(read.map(({ name }) => name)).toEqual(["B"]);
	expect(defined(read[0]).at.since(stalled).le(BUDGET.mul(4))).toBe(true);
});

test("a healthy route behind stalled ones keeps the path", async () => {
	const { origin, follower, run } = await stage();
	const identity = Identity.random();
	// Four routes of one identity, each a copy of its own: only the last keeps delivering.
	const routes = [1n, 50n, 60n, 70n].map((cost) => {
		const route = new Pub(origin, "A", identity);
		route.route(cost);
		return route;
	});
	const b = new Pub(origin, "B", Identity.random());
	b.route(100n);
	const reader = follower();
	await run(3_000, [...routes, b]);
	expect(reader.identity()).toBe(identity);
	// Its standby's own patience would reach the last route only well past the budget: the judge
	// has it examine each route before B may take the path.
	const stalled = now();
	await run(30_000, [defined(routes[3]), b]);
	expect(reader.identity()).toBe(identity);
	expect(reader.since(stalled).map(({ name }) => name)).toEqual(["A"]);
});

test("a narrowed budget moves the probe on sooner", async () => {
	const { publisher, follower, run } = await stage();
	// B never writes: once A goes silent the probe of B moves on to C after the patience the
	// reader's budget asks now, not the 30 s it asked before it narrowed it.
	const [a, b, c] = [publisher("A", 1n), publisher("B", 50n), publisher("C", 100n)];
	const reader = follower(["video"], "payload", Duration.secs(30));
	await run(3_000, [a, c]);
	reader.narrow(BUDGET);
	await run(3_000, [a, c]);
	const stopped = now();
	await run(15_000, [c]);
	const read = reader.since(stopped);
	expect(read.map(({ name }) => name)).toEqual(["C"]);
	expect(defined(read[0]).at.since(stopped).le(Duration.millis(6_500))).toBe(true);
	expect(b.requests).toBe(1);
});

test("an intermediate replacement leaving keeps the chain", async () => {
	const { publisher, follower, run } = await stage();
	const [a, b, c] = [publisher("A", 1n), publisher("B", 50n), publisher("C", 100n)];
	const reader = follower();
	await run(1_000, [a, b, c]);
	// A goes silent for B, then B for C.
	await run(5_000, [b, c]);
	expect(reader.identity()).toBe(b.identity);
	await run(5_000, [c]);
	expect(reader.identity()).toBe(c.identity);
	// B leaving leaves A demoted for C, so the follower stays on C, never handed A meanwhile.
	b.close();
	await run(500, [c]);
	expect(reader.identity()).toBe(c.identity);
	await run(5_000, [c]);
	expect(reader.identity()).toBe(c.identity);
	// C leaving in turn lets A serve again.
	c.close();
	await run(2_000, [a]);
	expect(reader.identity()).toBe(a.identity);
});

test("a chain of verdicts holds past an unreachable replacement", async () => {
	const { publisher, follower, run } = await stage();
	const [a, b, c] = [publisher("A", 1n), publisher("B", 50n), publisher("C", 100n)];
	const reader = follower();
	await run(1_000, [a, b, c]);
	// A goes silent for B, then B for C.
	await run(5_000, [b, c]);
	await run(5_000, [c]);
	expect(reader.identity()).toBe(c.identity);
	const handed = reader.handed;
	// B out of reach, back, then gone: each verdict applies through the furthest replacement in
	// reach, so the follower stays on C throughout.
	for (const step of [() => b.reach(false), () => b.reach(true), () => b.close()]) {
		step();
		await run(2_000, [c]);
		expect(reader.identity()).toBe(c.identity);
	}
	expect(reader.handed).toBe(handed);
});

test("an idle judge keeps only its current change listener", async () => {
	const signal = new Signal(0);
	let listeners = 0;
	const counted = (dispose: Dispose): Dispose => {
		listeners++;
		let live = true;
		return () => {
			if (!live) return;
			live = false;
			listeners--;
			dispose();
		};
	};
	const changed: Getter<number> = {
		peek: () => signal.peek(),
		changed: ((fn?: (value: number) => void) =>
			fn ? counted(signal.changed(fn)) : signal.changed()) as Getter<number>["changed"],
		subscribe: (fn) => counted(signal.subscribe(fn)),
		watch: (fn) => counted(signal.watch(fn)),
	};
	const judge = new Judge({
		changed,
		holds: () => false,
		route: () => undefined,
		identities: () => [],
		request: async () => undefined,
		demote: () => {},
	});
	cleanups.push(() => judge.close());
	for (let wake = 0; wake < 100; wake++) {
		judge.wake();
		signal.set(wake + 1);
		await yieldNow();
	}
	expect(listeners).toBeLessThanOrEqual(1);
});

test("a slow healthy route keeps the path", async () => {
	const { origin, follower, run } = await stage();
	const identity = Identity.random();
	// Three routes of one identity: the two ranked first stall together, the third, slow to
	// answer, still delivers.
	const routes = [1n, 50n, 70n].map((cost, index) => {
		const route = new Pub(origin, "A", identity);
		route.route(cost, false, path, index === 2 ? Duration.millis(300) : undefined);
		return route;
	});
	const b = new Pub(origin, "B", Identity.random());
	b.route(100n);
	const reader = follower();
	await run(3_000, [...routes, b]);
	expect(reader.identity()).toBe(identity);
	// Whichever moves the standby onto the slow route, its own patience or the judge's sweep, the
	// sweep gives that route a full budget before counting it.
	const stalled = now();
	await run(30_000, [defined(routes[2]), b]);
	expect(reader.identity()).toBe(identity);
	expect(reader.since(stalled).map(({ name }) => name)).toEqual(["A"]);
});

test("a route slow to answer keeps the path", async () => {
	const { origin, follower, run } = await stage();
	const identity = Identity.random();
	// Three routes of one identity: the two ranked first stall together, the third, answering only
	// 3 s after each request, more than a budget, still delivers.
	const routes = [1n, 50n, 70n].map((cost, index) => {
		const route = new Pub(origin, "A", identity);
		route.route(cost, false, path, index === 2 ? Duration.secs(3) : undefined);
		return route;
	});
	const b = new Pub(origin, "B", Identity.random());
	b.route(100n);
	const reader = follower();
	await run(3_000, [...routes, b]);
	expect(reader.identity()).toBe(identity);
	// The sweep waits twice the budget for the route to answer, and the standby stays there that long.
	const stalled = now();
	await run(30_000, [defined(routes[2]), b]);
	expect(reader.identity()).toBe(identity);
	expect(reader.since(stalled).map(({ name }) => name)).toEqual(["A"]);
});

test("a stalled route's full watch counts though its standby goes quiet as it ends", async () => {
	const { origin, follower, run } = await stage();
	const identity = Identity.random();
	// Two routes of one identity that stall together.
	const routes = [1n, 50n].map((cost) => {
		const route = new Pub(origin, "A", identity);
		route.route(cost);
		return route;
	});
	const b = new Pub(origin, "B", Identity.random());
	b.route(100n);
	const reader = follower();
	await run(3_000, [...routes, b]);
	expect(reader.identity()).toBe(identity);
	const stalled = now();
	// A third, stalled too, arrives as they stall, ranked ahead of the second: the standby moves there,
	// and goes quiet just as the sweep's budget on it ends. That watch still counts, so the follower
	// moves to B a budget sooner than on another visit.
	new Pub(origin, "A", identity).route(20n);
	await run(30_000, [b]);
	const read = reader.since(stalled);
	expect(read.map(({ name }) => name)).toEqual(["B"]);
	expect(defined(read[0]).at.since(stalled).le(Duration.millis(5_000))).toBe(true);
});

test("reader churn holds off no verdict", async () => {
	const { origin, follower, run } = await stage();
	const identity = Identity.random();
	// Three routes of one identity, all stalling, so its standbys find nothing on them.
	const routes = [1n, 50n, 60n].map((cost) => {
		const route = new Pub(origin, "A", identity);
		route.route(cost);
		return route;
	});
	const b = new Pub(origin, "B", Identity.random());
	b.route(100n);
	const reader = follower();
	await run(3_000, [...routes, b]);
	expect(reader.identity()).toBe(identity);
	// A new viewer, a front and a probe of its own, joins every 1.5 s and stays: the sweep waits
	// only for the probes it asked when it began, so the reader moves to B once they swept.
	const stalled = now();
	for (let viewer = 0; viewer < 10; viewer++) {
		follower(["audio"]);
		await run(1_500, [b]);
	}
	const read = reader.since(stalled);
	expect(read.map(({ name }) => name)).toEqual(["B"]);
	expect(defined(read[0]).at.since(stalled).le(BUDGET.mul(4))).toBe(true);
});

test("a return after a long quiet restores the patience", async () => {
	const { publisher, follower, run } = await stage();
	const [a, , c] = [publisher("A", 1n), publisher("B", 50n), publisher("C", 100n)];
	const reader = follower();
	await run(3_000, [a]);
	// Four quiet turns: the rival is B again, its patience 2 s doubled four times.
	await run(40_000, []);
	// A returning brings the patience back to one budget at once.
	await run(10_000, [a]);
	const frozen = now();
	await run(20_000, [c]);
	const read = reader.since(frozen);
	expect(read.map(({ name }) => name)).toEqual(["C"]);
	expect(
		defined(read[0])
			.at.since(frozen)
			.le(BUDGET.mul(3).add(Duration.millis(500))),
	).toBe(true);
});

test("a long quiet backs the probe off", async () => {
	const { publisher, follower, run } = await stage();
	const [a, , c] = [publisher("A", 1n), publisher("B", 50n), publisher("C", 100n)];
	const reader = follower();
	await run(3_000, [a]);
	// Every identity quiet: the rival moves on with its patience doubled once each had its turn.
	await run(31_000, []);
	// C, live again while A stays silent, waits out B's long turn.
	const live = now();
	await run(30_000, [c]);
	const read = reader.since(live);
	expect(read.map(({ name }) => name)).toEqual(["C"]);
	const moved = defined(read[0]).at.since(live);
	expect(moved.gt(BUDGET.mul(3))).toBe(true);
});

test("a narrowed budget cuts a sweep short", async () => {
	const { origin, follower, run } = await stage();
	const identity = Identity.random();
	// Three routes of one identity, each a copy of its own, all stalling together.
	const routes = [1n, 50n, 60n].map((cost) => {
		const route = new Pub(origin, "A", identity);
		route.route(cost);
		return route;
	});
	const b = new Pub(origin, "B", Identity.random());
	b.route(100n);
	const reader = follower(["video"], "payload", Duration.secs(30));
	await run(3_000, routes);
	// Both quiet a long while: the standby's own patience doubles turn after turn.
	await run(210_000, []);
	// B advances: a 30 s budget later the judge asks the standby to sweep each route for 30 s.
	await run(40_000, [b]);
	expect(reader.identity()).toBe(identity);
	// The reader narrowing its budget mid-sweep counts the route watched for long enough at once.
	reader.narrow(BUDGET);
	const narrowed = now();
	await run(10_000, [b]);
	const read = reader.since(narrowed);
	expect(read.map(({ name }) => name)).toEqual(["B"]);
	expect(defined(read[0]).at.since(narrowed).le(BUDGET)).toBe(true);
});

test("a restarted publisher is heard afresh", async () => {
	const { origin, publisher, follower, run } = await stage();
	const a = new Pub(origin, "A", Identity.random());
	const old = a.route(1n);
	// A claim of A's covering the path from above keeps epochs of its own.
	a.epoch = 5n;
	a.route(1n, true, Path.empty());
	a.epoch = 0n;
	const b = publisher("B", 100n);
	const reader = follower();
	await run(1_000, [a, b]);
	await run(3_000, [b]);
	expect(reader.identity()).toBe(b.identity);
	const handed = reader.handed;
	a.epoch = 6n;
	a.route(1n, true, Path.empty());
	await run(3_000, [b]);
	expect(reader.handed).toBe(handed);
	// Its new route lands before the old one goes, as a receiver installs a replacement, at an
	// epoch below the claims'.
	a.epoch = 1n;
	a.route(1n);
	old.close();
	const restarted = now();
	await run(1_000, [a, b]);
	expect(reader.identity()).toBe(a.identity);
	expect(reader.since(restarted).map(({ name }) => name)).toEqual(["A"]);
});

test("an alternate route at the same epoch keeps the verdict", async () => {
	const { publisher, follower, run } = await stage();
	const [a, b] = [publisher("A", 1n), publisher("B", 100n)];
	const reader = follower();
	await run(1_000, [a, b]);
	await run(3_000, [b]);
	expect(reader.identity()).toBe(b.identity);
	// Another route to the same stalled publisher, as a second relay path brings.
	a.route(1n);
	const added = now();
	await run(5_000, [b]);
	expect(reader.identity()).toBe(b.identity);
	expect(reader.since(added).map(({ name }) => name)).toEqual(["B"]);
});
