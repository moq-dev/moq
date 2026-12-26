import { expect, onTestFinished, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Container } from "@moq/hang";
import * as Moq from "@moq/net";
import { Derived, Effect, Once, Signal } from "@moq/signals";
import { hooks } from "../../net/src/internal.ts";
import { manual } from "../../net/src/mock.ts";
import { mediaOrder, nextMedia, subscribeDvr, subscribeMedia } from "./media.ts";
import { Sync } from "./sync.ts";
import { waitFor } from "./wait-for.test-util.ts";

test("media joins within reach of its min delay, then keeps the reader's own max", async () => {
	let initial: Moq.Track.Subscription | undefined;
	const updates: Moq.Track.Subscription[] = [];
	const current = new Signal<Moq.Track.Subscription | undefined>(undefined);
	const subscriber = {
		close: () => undefined,
		subscription: current,
		update: (subscription: Moq.Track.Subscription) => {
			updates.push(subscription);
			current.set(subscription);
		},
	} as unknown as Moq.Track.Subscriber;
	const broadcast = {
		closed: new Once<Error | null>(),
		track: () => ({
			subscribe: (subscription: Moq.Track.Subscription) => {
				initial = subscription;
				current.set(subscription);
				return subscriber;
			},
		}),
	} as unknown as Moq.Broadcast.Consumer;
	const delay = new Signal<Container.Delay>({ min: Duration.millis(100), max: Duration.millis(250) });
	const place = new Signal<Container.Place | undefined>(undefined);
	const priority = new Signal(7);
	const effect = new Effect();
	const live = (max: number, priority = 7) => [
		{ start: { live: { min: null, max: Duration.millis(max) } }, priority },
	];

	// The min delay and the headroom to fetch it, whatever the max, and no min.
	subscribeMedia(effect, { broadcast, track: "media", priority, delay, place });
	expect(initial).toEqual({ ranges: live(600) });
	delay.set({ min: Duration.millis(300), max: Duration.millis(1000) });
	await yieldNow();
	expect(updates.at(-1)).toEqual({ ranges: live(800) });

	// Started, it keeps the wider max from there on rather than reaching below.
	place.set({ group: 40n, settled: false });
	await yieldNow();
	expect(updates.at(-1)).toEqual({ ranges: live(1000), placed: new Map([[0, 40n]]) });

	priority.set(-3);
	await yieldNow();
	expect(updates.at(-1)).toEqual({ ranges: live(1000, -3), placed: new Map([[0, 40n]]) });

	// A placed join stays placed however short its max gets.
	delay.set({ min: Duration.millis(100), max: Duration.millis(100) });
	await yieldNow();
	expect(updates.at(-1)).toEqual({ ranges: live(600, -3), placed: new Map([[0, 40n]]) });
	// Caught up, the headroom has nothing left to fetch.
	place.set({ group: 40n, settled: true });
	await yieldNow();
	expect(updates.at(-1)).toEqual({ ranges: live(100, -3), placed: new Map([[0, 40n]]) });
	effect.close();

	// Raising the delay soon after the start reaches no further back either, though a join at it would.
	const raised = new Effect();
	const started = new Signal<Container.Place | undefined>(undefined);
	subscribeMedia(raised, { broadcast, track: "raised", priority: 0, delay, place: started });
	started.set({ group: 50n, settled: false });
	await yieldNow();
	expect(updates.at(-1)).toEqual({ ranges: live(600, 0) });
	delay.set({ min: Duration.millis(2000), max: Duration.millis(2000) });
	await yieldNow();
	expect(updates.at(-1)).toEqual({ ranges: live(2500, 0), placed: new Map([[0, 50n]]) });
	raised.close();

	// A player at the live edge buffers nothing: the latest group alone, throughout.
	const instant = new Effect();
	const at = new Signal<Container.Place | undefined>(undefined);
	delay.set({ min: Duration.ZERO, max: Duration.ZERO });
	subscribeMedia(instant, { broadcast, track: "instant", priority: 0, delay, place: at });
	const latest = { ranges: [{ start: { live: { min: Duration.ZERO, max: Duration.ZERO } }, priority: 0 }] };
	expect(initial).toEqual(latest);
	at.set({ group: 40n, settled: true });
	await yieldNow();
	expect(updates.at(-1)).toEqual(latest);
	instant.close();

	// A replacement stays at the same media time even when its delay changes.
	const replacement = new Effect();
	const began = new Signal<Container.Place | undefined>(undefined);
	subscribeMedia(replacement, { broadcast, track: "replacement", seek: 375n, place: began, priority, delay });
	expect(initial?.ranges).toEqual([{ start: 375n, priority: -3 }]);
	delay.set({ max: Duration.millis(200) });
	priority.set(5);
	await yieldNow();
	expect(updates.at(-1)?.ranges).toEqual([{ start: 375n, priority: 5 }]);

	// Once the containing group arrives, restore expiry there without resolving a new lag.
	began.set({ group: 300n, settled: true });
	await yieldNow();
	expect(updates.at(-1)).toEqual({ ranges: live(200, 5), placed: new Map([[0, 300n]]) });
	delay.set({ max: Duration.ZERO });
	await yieldNow();
	expect(updates.at(-1)?.placed).toEqual(new Map([[0, 300n]]));
	expect(updates.at(-1)?.ranges?.[0].start).toEqual({ live: { min: null, max: Duration.ZERO } });
	replacement.close();
});

test("media asks its group order on the request and carries a change of it in an update", async () => {
	let initial: Moq.Track.Subscription | undefined;
	const current = new Signal<Moq.Track.Subscription | undefined>(undefined);
	const subscriber = {
		close: () => undefined,
		subscription: current,
		update: (subscription: Moq.Track.Subscription) => current.set(subscription),
	} as unknown as Moq.Track.Subscriber;
	const broadcast = {
		closed: new Once<Error | null>(),
		track: () => ({
			subscribe: (subscription: Moq.Track.Subscription) => {
				initial = subscription;
				current.set(subscription);
				return subscriber;
			},
		}),
	} as unknown as Moq.Broadcast.Consumer;
	const delay = new Signal<Container.Delay>({ min: Duration.millis(100), max: Duration.millis(250) });
	const buffered = new Signal(true);
	const effect = new Effect();
	try {
		subscribeMedia(effect, {
			broadcast,
			track: "media",
			priority: 1,
			delay,
			order: new Derived([buffered], mediaOrder),
		});
		const start = { live: { min: null, max: Duration.millis(600) } };
		expect(initial).toEqual({ ranges: [{ start, priority: 1, order: "ascending" }] });

		// Going live keeps the join where it started and only turns the order newest first.
		buffered.set(false);
		await waitFor(current, (value) => value?.ranges?.[0]?.order === "descending");
		expect(current.peek()).toEqual({ ranges: [{ start, priority: 1, order: "descending" }] });
	} finally {
		effect.close();
	}
});

for (const end of [
	new Moq.Errors.Stream(Moq.StreamCode.Cancel),
	new Moq.Errors.Stream(Moq.StreamCode.Internal),
	new Moq.Errors.Stream(Moq.StreamCode.app(1170)),
	new Moq.Errors.Dropped(),
	new Moq.Errors.Session(Moq.SessionCode.Internal),
	new Error("decoder failed"),
]) {
	test(`media subscription end: ${end}`, async () => {
		onTestFinished(new Manual().install().close);
		const track = new Moq.Track.Producer("test", {});
		const consumer = new Container.Consumer(track.subscribe(), { format: new Container.Legacy.Format("data") });
		try {
			const pending = nextMedia(consumer, new AbortController().signal);
			hooks.abortTrack(track, end);
			if (end instanceof Moq.Errors.Stream || end instanceof Moq.Errors.Dropped)
				expect(await pending).toBeUndefined();
			else await expect(pending).rejects.toBe(end);
		} finally {
			consumer.close();
		}
	});
}

// Only the publisher's clean finish says the media ended; its owner closing the reader does not.
test("media reads a clean finish, but not its own close, as the end", async () => {
	onTestFinished(new Manual().install().close);
	const track = new Moq.Track.Producer("test", {});
	const finished = new Container.Consumer(track.subscribe(), { format: new Container.Legacy.Format("data") });
	const owner = new AbortController();
	const closed = new Container.Consumer(track.subscribe(), { format: new Container.Legacy.Format("data") });
	try {
		const pending = nextMedia(finished, new AbortController().signal);
		const closing = nextMedia(closed, owner.signal);
		owner.abort();
		closed.close();
		expect(await closing).toBeUndefined();
		track.finish();
		expect(await pending).toEqual({ kind: "finish" });
	} finally {
		finished.close();
		closed.close();
	}
});

test("media does not subscribe through a closed broadcast handle", () => {
	const broadcast = new Moq.Broadcast.Producer();
	const handle = broadcast.consume();
	broadcast.close();
	const effect = new Effect();
	try {
		expect(
			subscribeMedia(effect, {
				broadcast: handle,
				track: "video",
				priority: 0,
				delay: new Signal<Container.Delay>({}),
			}),
		).toBeUndefined();
	} finally {
		effect.close();
		handle.close();
	}
});

test("DVR widens one timed range with the playhead and keeps its bound while paused", async () => {
	using clock = manual();
	const publisher = new Moq.Broadcast.Producer();
	publisher.createTrack("sound", { timescale: Moq.Time.Timescale.MILLI });
	const broadcast = publisher.consume();
	const sync = new Sync({ mode: "dvr", delay: Duration.ZERO });
	const audio = sync.track({ target: new Signal(undefined) });
	const priority = new Signal(5);
	const effect = new Effect();
	try {
		await clock.advance(Duration.ZERO);
		const { sub, refill } = await subscribeDvr(effect, sync, { broadcast, track: "sound", priority });
		const range = (end: bigint): Moq.Track.Range[] => [
			{ start: 0n, end, order: "ascending", priority: priority.peek() },
		];
		expect(sub.subscription.peek()?.ranges).toEqual(range(1000n));
		await refill.next(false);
		expect(sub.subscription.peek()?.ranges).toEqual(range(2000n));
		await refill.next(false);
		expect(sub.subscription.peek()?.ranges).toEqual(range(4000n));
		await refill.next(false);
		expect(sub.subscription.peek()?.ranges).toEqual(range(8000n));
		audio.received(Duration.millis(4500));
		refill.open(4500n);
		expect(sub.subscription.peek()?.ranges).toEqual(range(5500n));
		await clock.advance(Duration.ZERO);
		sync.pause(true);
		const waiting = refill.next(true);
		priority.set(4);
		await clock.advance(Duration.secs(60));
		expect(sub.subscription.peek()?.ranges).toEqual(range(5500n));
		sync.pause(false);
		await clock.advance(Duration.millis(500));
		expect(await waiting).toBe(true);
		expect(sub.subscription.peek()?.ranges).toEqual(range(6000n));
	} finally {
		effect.close();
		audio.close();
		sync.close();
		broadcast.close();
		publisher.close();
	}
});
