import { afterEach, beforeEach, expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration, Instant, now } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Container } from "@moq/hang";
import * as Moq from "@moq/net";
import { Time } from "@moq/net";
import { Derived, Effect, Signal } from "@moq/signals";
import { defined } from "./defined.test-util.ts";
import { nextMedia, subscribeMedia } from "./media.ts";
import { Sync } from "./sync.ts";
import { waitFor } from "./wait-for.test-util.ts";

let fixture: { clock: Manual; effect: Effect };
beforeEach(() => {
	const clock = new Manual();
	const effect = new Effect();
	const installed = clock.install();
	onTestFinished(installed.close);
	fixture = { clock, effect };
});
afterEach(() => {
	// Bun can time out a test without unwinding its async body.
	fixture.effect.close();
});

// These count what is still attached rather than the heap: `Bun.gc` scans the stack conservatively,
// so a stale pointer can pin thousands of dead cells and fail a heap count under load.

// Reactions `run` attaches to promises still pending once it returns, which each hold until they
// settle. Recorded by hand: Bun's `mock.contexts` misses the engine's own calls from `Promise.race`.
async function pendingReactions(effect: Effect, run: () => Promise<void>): Promise<number> {
	const reacted: Promise<unknown>[] = [];
	const then = Promise.prototype.then;
	const spy = spyOn(Promise.prototype, "then").mockImplementation(function (this: Promise<unknown>, ...args) {
		reacted.push(this);
		return then.apply(this, args);
	} as typeof then);
	effect.cleanup(() => spy.mockRestore());
	await run();
	return reacted.filter((promise) => Bun.peek.status(promise) === "pending").length;
}

// Signal listeners `run` registers that neither fired nor were disposed by the time it returns.
async function pendingListeners(effect: Effect, run: () => Promise<void>): Promise<number> {
	const listening = new Set<object>();
	const changed = Signal.prototype.changed;
	const spy = spyOn(Signal.prototype, "changed").mockImplementation(function (
		this: Signal<unknown>,
		fn?: (value: unknown) => void,
	) {
		if (!fn) return (changed as () => Promise<unknown>).call(this);
		const token = {};
		listening.add(token);
		const dispose = changed.call(this, (value) => {
			listening.delete(token);
			fn(value);
		});
		return () => {
			listening.delete(token);
			dispose();
		};
	} as typeof changed);
	effect.cleanup(() => spy.mockRestore());
	await run();
	return listening.size;
}

// Frames sleep on the clock once each, so a sleep that keeps anything on a clock that never changes
// piles it up for the life of the player.
test("waits on a stable clock leave nothing behind", async () => {
	const { clock, effect } = fixture;
	const signal = effect.abort;
	const delay = Duration.millis(10);
	const sync = new Sync({ delay });
	effect.cleanup(() => sync.close());
	const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
	await waitFor(sync.out.delay, (value) => value.eq(delay));
	if (signal.aborted) return;
	video.received(now().since(Instant.ZERO));

	const wait = async () => {
		for (let round = 0; round < 10 && !signal.aborted; round++) {
			const at = now().since(Instant.ZERO);
			const batch = Promise.all(Array.from({ length: 100 }, () => video.wait(at, signal)));
			clock.jump(delay);
			await batch;
		}
	};
	const reactions = await pendingReactions(effect, wait);
	if (signal.aborted) return;
	expect(reactions).toBe(0);
	const listeners = await pendingListeners(effect, wait);
	if (signal.aborted) return;
	expect(listeners).toBe(0);
});

// The player path a decoder drives, one frame per group like AAC audio: the container consumer
// reads each frame, the shared clock anchors on it, and presentation waits on the clock against
// the effect's teardown. Retention anywhere along it grows with the frame count.
test("a long subscription through the player path leaves nothing behind", async () => {
	const { clock, effect } = fixture;
	const signal = effect.abort;
	const broadcast = new Moq.Broadcast.Producer();
	effect.cleanup(() => broadcast.close());
	// The track's cache keeps every group here for its fixed 30s idle window whatever maxAge the
	// track declares, and holds no reactions or listeners while it does.
	const track = defined(broadcast.createTrack("audio", { timescale: Time.Timescale.MILLI }));
	const format = new Container.Legacy.Format("audio");
	const producer = new Container.Legacy.Producer(track, format);

	const sync = new Sync({ delay: Duration.millis(10) });
	effect.cleanup(() => sync.close());
	const audio = sync.track({ target: new Signal<Duration | undefined>(undefined) });
	const sub = subscribeMedia(effect, {
		broadcast: broadcast.consume(),
		track: "audio",
		priority: 0,
		delay: new Derived([sync.out.delay, sync.out.maxDelay], (min, max) => ({ min, max })),
	});
	if (!sub) throw new Error("no subscription");
	const consumer = new Container.Consumer(sub, {
		format,
		delay: new Derived([sync.out.maxDelay], (max) => ({ max })),
	});
	effect.cleanup(() => consumer.close());

	// Presentations overlap, as a decoder's outputs do, so the clock's sleeps are shared.
	const presenting = new Set<Promise<unknown>>();
	const frameCount = 2000;
	let presentedFrames = 0;
	const play = async () => {
		for (let i = 0; i < frameCount; i++) {
			producer.encode(
				new Uint8Array([i & 0xff]),
				Duration.micros(Math.round(now().since(Instant.ZERO).asMicros())),
				true,
			);
			let next = await nextMedia(consumer, signal);
			while (!signal.aborted && (next?.kind === "gap" || next?.kind === "end")) {
				next = await nextMedia(consumer, signal);
			}
			if (signal.aborted) return;
			if (next?.kind !== "frame") throw new Error("the track ended");

			const timestamp = next.frame.timestamp;
			audio.received(timestamp);
			const presented = effect.race([audio.wait(timestamp, signal)]);
			presenting.add(presented);
			void presented.then((ready) => {
				presenting.delete(presented);
				if (ready) presentedFrames++;
			});
			// Reads yield to the delivery and presentation microtasks. Only move the clock here:
			// draining host tasks for every frame would pace this loop on the host scheduler.
			clock.jump(Duration.millis(1));
		}
		await clock.drive(Promise.all(presenting));
	};

	// What stays is bounded by the track's window of open groups, not the frame count.
	let reactions = 0;
	const listeners = await pendingListeners(effect, async () => {
		reactions = await pendingReactions(effect, play);
	});
	if (signal.aborted) return;
	expect(presentedFrames).toBe(frameCount);
	expect(reactions).toBeLessThan(100);
	expect(listeners).toBeLessThan(100);
});
