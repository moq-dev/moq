import { afterEach, beforeEach, describe, expect, it, onTestFinished } from "bun:test";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { Duration, type Installed, Instant, now, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";

// A monotonic instant `ms` after the clock origin.
const at = (ms: number) => Instant.ZERO.saturatingAdd(Duration.millis(ms));

import * as Catalog from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import { playoutDelay, target } from "./audio/latency.ts";
import { CAP } from "./audio/stretch.ts";
import { defined } from "./defined.test-util.ts";
import { DELAY_MAX, type Delay, type Span, Sync, type TrackDelay } from "./sync.ts";
import { Timeline, type TimelineDelay } from "./timeline.ts";
import { waitFor } from "./wait-for.test-util.ts";

// Effects in @moq/signals flush on a microtask, so let pending updates drain before asserting.
const flush = () => yieldNow();

// Where a member stands with its timeline.
const apart = (sync: Sync) => sync.out.timeline.peek().kind === "apart";
const joined = (sync: Sync) => sync.out.timeline.peek().kind === "joined";
const errorOf = (sync: Sync) => {
	const state = sync.out.timeline.peek();
	return state.kind === "apart" ? state.error : undefined;
};

describe("delay and lookahead", () => {
	it("holds no lookahead by default", async () => {
		onTestFinished(new Manual().install().close);
		const sync = new Sync();
		const track = sync.track({ target: new Signal<Duration | undefined>(Duration.millis(100)) });
		await waitFor(sync.out.maxDelay, (value) => value.eq(Duration.millis(100)));
		expect(sync.out.buffered.peek()).toBe(false);
		track.close();
		sync.close();
	});

	it("caps maxDelay at the delay when no lookahead is configured", async () => {
		onTestFinished(new Manual().install().close);
		const sync = new Sync({ delay: Duration.millis(100) });
		await waitFor(sync.out.maxDelay, (value) => value.eq(Duration.millis(100)));
		expect(sync.out.buffered.peek()).toBe(false);
		expect(sync.out.delay.peek()).toEqual(Duration.millis(100));
		expect(sync.out.maxDelay.peek()).toEqual(Duration.millis(100));
		sync.close();
	});

	it("adds the lookahead on top of the delay", async () => {
		onTestFinished(new Manual().install().close);
		// The lookahead is measured from the live edge, so it does not swallow the delay: a frame may
		// sit `delay + lookahead` ahead of the playhead before playback skips forward.
		const sync = new Sync({ delay: Duration.millis(100), lookahead: Duration.millis(30_000) });
		await waitFor(sync.out.maxDelay, (value) => value.eq(Duration.millis(30_100)));
		expect(sync.out.buffered.peek()).toBe(true);
		expect(sync.out.maxDelay.peek()).toEqual(Duration.millis(30_100));
		sync.close();
	});

	it("stays unbuffered for a zero lookahead", async () => {
		onTestFinished(new Manual().install().close);
		const sync = new Sync({ delay: Duration.millis(200), lookahead: Duration.millis(0) });
		await waitFor(sync.out.maxDelay, (value) => value.eq(Duration.millis(200)));
		expect(sync.out.buffered.peek()).toBe(false);
		expect(sync.out.maxDelay.peek()).toEqual(Duration.millis(200));
		sync.close();
	});

	it("reacts to a lookahead set after construction", async () => {
		onTestFinished(new Manual().install().close);
		const lookahead = new Signal<Duration>(Duration.millis(0));
		const sync = new Sync({ delay: Duration.millis(100), lookahead });
		await waitFor(sync.out.maxDelay, (value) => value.eq(Duration.millis(100)));
		expect(sync.out.buffered.peek()).toBe(false);

		lookahead.set(Duration.millis(30_000));
		await waitFor(sync.out.maxDelay, (value) => value.eq(Duration.millis(30_100)));
		expect(sync.out.buffered.peek()).toBe(true);
		expect(sync.out.maxDelay.peek()).toEqual(Duration.millis(30_100));
		sync.close();
	});

	it("holds nothing when instant, whatever the lookahead says", async () => {
		onTestFinished(new Manual().install().close);
		const delay = new Signal<Delay>("instant");
		const sync = new Sync({ delay, lookahead: Duration.millis(30_000) });
		const video = sync.track({ target: new Signal(Duration.millis(100)) });
		await waitFor(sync.out.instant, (value) => value === true);
		expect(sync.out.instant.peek()).toBe(true);
		expect(sync.out.buffered.peek()).toBe(false);
		expect(sync.out.delay.peek()).toEqual(Duration.millis(0));
		expect(sync.out.maxDelay.peek()).toEqual(Duration.millis(0));
		delay.set(Duration.millis(250));
		await yieldNow();
		expect(sync.out.delay.peek()).toEqual(Duration.millis(250));
		video.close();
		sync.close();
	});
});

describe("auto delay", () => {
	it("holds nothing until a decoder registers", async () => {
		onTestFinished(new Manual().install().close);
		const sync = new Sync();
		// An empty track registry should leave the delay at its initial zero.
		await yieldNow();
		expect(sync.out.delay.peek()).toEqual(Duration.millis(0));
		sync.close();
	});

	it("follows the deepest registered target until it unregisters", async () => {
		onTestFinished(new Manual().install().close);
		const audio = new Signal<Duration | undefined>(Duration.millis(120));
		const video = new Signal<Duration | undefined>(Duration.millis(40));
		const sync = new Sync();
		const unregisterAudio = sync.track({ target: audio });
		sync.track({ target: video });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(120)));
		expect(sync.out.delay.peek()).toEqual(Duration.millis(120));

		// A publisher flushing 250ms at once needs 250ms of buffer, whatever the round trip is.
		audio.set(Duration.millis(270));
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(270)));
		expect(sync.out.delay.peek()).toEqual(Duration.millis(270));

		unregisterAudio.close();
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(40)));
		expect(sync.out.delay.peek()).toEqual(Duration.millis(40));
		sync.close();
	});

	it("unregisters duplicate targets independently", async () => {
		onTestFinished(new Manual().install().close);
		const media = new Signal<Duration | undefined>(Duration.millis(20));
		const sync = new Sync();
		const unregisterFirst = sync.track({ target: media });
		const unregisterSecond = sync.track({ target: media });

		unregisterFirst.close();
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(20)));
		expect(sync.out.delay.peek()).toEqual(Duration.millis(20));

		unregisterSecond.close();
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(0)));
		expect(sync.out.delay.peek()).toEqual(Duration.millis(0));
		sync.close();
	});

	it("caps an auto delay that a catalog advertises past the ceiling", async () => {
		onTestFinished(new Manual().install().close);
		// An hour of advertised jitter and catalog delay, through the audio target the decoder builds.
		const hour = Duration.secs(3600);
		const audio = new Signal<Duration | undefined>(
			target({ measured: Duration.millis(0), advertised: hour, frame: Duration.millis(20), delay: hour }),
		);
		const sync = new Sync();
		sync.track({ target: audio });
		await waitFor(sync.out.maxDelay, (value) => value.eq(Duration.millis(10_000)));
		expect(sync.out.delay.peek()).toEqual(Duration.secs(10));
		expect(sync.out.maxDelay.peek()).toEqual(Duration.secs(10));
		sync.close();
	});

	it("takes a fixed delay past the ceiling literally, since the viewer chose it", async () => {
		onTestFinished(new Manual().install().close);
		const sync = new Sync({ delay: Duration.secs(20) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(20_000)));
		expect(sync.out.delay.peek()).toEqual(Duration.secs(20));
		sync.close();
	});

	it("takes a fixed delay literally, ignoring the measured targets", async () => {
		onTestFinished(new Manual().install().close);
		const media = new Signal<Duration | undefined>(Duration.millis(250));
		const sync = new Sync({ delay: Duration.millis(100) });
		sync.track({ target: media });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		expect(sync.out.delay.peek()).toEqual(Duration.millis(100));
		sync.close();
	});

	it("holds a bounded automatic delay at its minimum and still rises with jitter", async () => {
		onTestFinished(new Manual().install().close);
		const target = new Signal<Duration | undefined>(Duration.millis(20));
		const sync = new Sync({ delay: { min: Duration.millis(100) } });
		const track = sync.track({ target });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		expect(sync.out.delay.peek()).toEqual(Duration.millis(100));
		target.set(Duration.millis(250));
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(250)));
		expect(sync.out.delay.peek()).toEqual(Duration.millis(250));
		track.close();
		sync.close();
	});

	for (const lookahead of [Duration.ZERO, Duration.millis(500)]) {
		it(`caps the shared target below measured and advertised jitter with ${lookahead.asMillis()}ms lookahead`, async () => {
			onTestFinished(new Manual().install().close);
			const sync = new Sync({ delay: { max: Duration.millis(250) }, lookahead });
			const track = sync.track({
				target: new Signal<TrackDelay | undefined>({
					network: Duration.millis(600),
					extra: Duration.millis(300),
				}),
			});
			await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(250)));
			expect(sync.out.delay.peek()).toEqual(Duration.millis(250));
			expect(sync.out.maxDelay.peek()).toEqual(Duration.millis(250).add(lookahead));
			track.close();
			sync.close();
		});
	}

	it("clamps both sides of a bounded automatic delay", async () => {
		onTestFinished(new Manual().install().close);
		const target = new Signal<Duration | undefined>(Duration.millis(50));
		const sync = new Sync({ delay: { min: Duration.millis(100), max: Duration.millis(200) } });
		const track = sync.track({ target });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		target.set(Duration.millis(400));
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(200)));
		expect(sync.out.delay.peek()).toEqual(Duration.millis(200));
		track.close();
		sync.close();
	});

	it("rejects invalid automatic delay bounds", () => {
		onTestFinished(new Manual().install().close);
		expect(() => new Sync({ delay: { min: Duration.millis(501), max: Duration.millis(500) } })).toThrow(
			"minimum must not exceed maximum",
		);
		expect(() => new Sync({ delay: { min: DELAY_MAX.add(Duration.millis(1)) } })).toThrow("at most");
		expect(() => new Sync({ delay: { max: DELAY_MAX.add(Duration.millis(1)) } })).toThrow("at most");
	});
});

describe("wait", () => {
	// Sleeps run on a manual clock, so a parked wait only wakes on what the test changes.
	let clock: Manual;
	let installed: Installed;
	beforeEach(() => {
		clock = new Manual();
		clock.jump(Duration.millis(1000));
		installed = clock.install();
	});
	afterEach(() => installed.close());
	const nowMs = () => now().since(Instant.ZERO).asMillis();

	it("DVR starts at the earlier opening and ignores bursts far ahead of playback", async () => {
		const sync = new Sync({ mode: "dvr" });
		const target = new Signal(Duration.millis(50));
		const video = sync.track({ target, startup: new Signal({ start: Duration.secs(4), end: Duration.secs(6) }) });
		const audio = sync.track({ target, startup: new Signal({ start: Duration.secs(3), end: Duration.secs(5) }) });
		try {
			video.received(Duration.secs(4));
			audio.received(Duration.secs(3));
			await clock.advance(Duration.ZERO);
			expect(sync.now()).toEqual(Duration.secs(3));
			video.received(Duration.secs(90));
			target.set(Duration.secs(2));
			await clock.advance(Duration.secs(1));
			expect(sync.now()).toEqual(Duration.secs(4));
			expect(audio.presentable(Duration.secs(4))).toBe(true);
		} finally {
			audio.close();
			video.close();
			sync.close();
		}
	});

	it("changes historical speed without moving the playhead", async () => {
		const speed = new Signal(1);
		const sync = new Sync({ mode: "dvr", speed });
		const video = sync.track({
			target: new Signal(Duration.millis(50)),
			startup: new Signal({ start: Duration.secs(0), end: Duration.secs(2) }),
		});
		try {
			video.received(Duration.ZERO);
			await clock.advance(Duration.ZERO);
			expect(sync.now()).toEqual(Duration.ZERO);
			await clock.advance(Duration.secs(1));
			expect(sync.now()).toEqual(Duration.secs(1));
			speed.set(2);
			await clock.advance(Duration.ZERO);
			expect(sync.now()).toEqual(Duration.secs(1));
			await clock.advance(Duration.secs(1));
			expect(sync.now()).toEqual(Duration.secs(3));
			speed.set(0.5);
			await clock.advance(Duration.ZERO);
			expect(sync.now()).toEqual(Duration.secs(3));
			await clock.advance(Duration.secs(1));
			expect(sync.now()).toEqual(Duration.millis(3500));
			speed.set(1);
			await clock.advance(Duration.ZERO);
			expect(sync.now()).toEqual(Duration.millis(3500));
			await clock.advance(Duration.secs(1));
			expect(sync.now()).toEqual(Duration.millis(4500));
		} finally {
			video.close();
			sync.close();
		}
	});

	it("presents history when the playhead reaches it at every speed, through a pause", async () => {
		const speed = new Signal(1);
		const sync = new Sync({ mode: "dvr", speed });
		const video = sync.track({
			target: new Signal(Duration.millis(300)),
			startup: new Signal({ start: Duration.ZERO, end: Duration.secs(2) }),
		});
		try {
			video.received(Duration.ZERO);
			await clock.advance(Duration.ZERO);
			// The playhead a frame a second ahead presented at.
			const next = async () => {
				const due = defined(sync.now()).add(Duration.secs(1));
				let presented: number | undefined;
				void video.wait(due).then(() => {
					presented = sync.now()?.asMillis();
				});
				for (let i = 0; i < 250 && presented === undefined; i++) await clock.advance(Duration.millis(10));
				return defined(presented) - due.asMillis();
			};
			for (const rate of [1, 2, 0.5, 4, 1]) {
				speed.set(rate);
				await clock.advance(Duration.ZERO);
				expect(Math.abs(await next())).toBeLessThanOrEqual(10 * rate);
				const held = sync.now();
				sync.pause(true);
				await clock.advance(Duration.secs(3));
				expect(sync.now()).toEqual(held);
				sync.pause(false);
				expect(sync.now()).toEqual(held);
			}
			// Audio reads its target from the reference and the whole delay again.
			const at = nowMs() - defined(sync.out.reference.peek()) - sync.out.delay.peek().asMillis();
			expect(sync.out.delay.peek()).toEqual(Duration.millis(300));
			expect(sync.position()).toBe(at);
			expect(sync.now()?.asMillis()).toBeCloseTo(at, 3);
		} finally {
			video.close();
			sync.close();
		}
	});

	it("a DVR seek restarts the timeline at its target, past the preroll its tracks hold", async () => {
		const mode = new Signal<"live" | "dvr">("dvr");
		const sync = new Sync({ mode });
		const target = new Signal(Duration.millis(50));
		const span = new Signal({ start: Duration.secs(4), end: Duration.secs(6) });
		const video = sync.track({ target, startup: span });
		try {
			video.received(Duration.secs(4));
			await clock.advance(Duration.ZERO);
			expect(sync.now()).toEqual(Duration.secs(4));

			// The group holding the target opens a second before it.
			const before = sync.origin.peek();
			sync.seek(Duration.secs(11));
			expect(sync.now()).toBeUndefined();
			expect(sync.out.timestamp.peek()).toBeUndefined();
			span.set({ start: Duration.secs(10), end: Duration.secs(12) });
			video.received(Duration.secs(10));
			await clock.advance(Duration.ZERO);
			expect(sync.now()).toEqual(Duration.secs(11));
			await clock.advance(Duration.secs(1));
			expect(sync.now()).toEqual(Duration.secs(12));

			// Seeking to the same time again still starts over.
			sync.seek(Duration.secs(11));
			expect(sync.origin.peek()).toEqual({ start: Duration.secs(11), id: before.id + 2 });

			// Live has no origin: switching back to DVR opens at the oldest retained media again.
			mode.set("live");
			await clock.advance(Duration.ZERO);
			expect(() => sync.seek(Duration.secs(1))).toThrow();
			mode.set("dvr");
			await clock.advance(Duration.ZERO);
			expect(sync.origin.peek().start).toEqual(Duration.ZERO);
		} finally {
			video.close();
			sync.close();
		}
	});

	it("continues a rise from the current presentation position and snaps at timeline and mode boundaries", async () => {
		const delay = new Signal<Delay>("auto");
		const sync = new Sync({ delay });
		const target = new Signal(Duration.millis(33));
		const video = sync.track({ target });
		const depth = () => nowMs() - (sync.now()?.asMillis() ?? 0);
		try {
			video.received(Duration.millis(nowMs()));
			await clock.advance(Duration.ZERO);
			expect(depth()).toBe(33);
			// A cold Bluetooth join, followed by a smaller packet duration than first estimated.
			target.set(Duration.millis(260));
			await clock.advance(Duration.millis(100));
			expect(depth()).toBe(43);
			target.set(Duration.millis(259.999));
			await clock.advance(Duration.millis(100));
			expect(depth()).toBe(53);
			delay.set(Duration.millis(150));
			await clock.advance(Duration.ZERO);
			expect(depth()).toBe(150);
			target.set(Duration.millis(180));
			delay.set("auto");
			await clock.advance(Duration.ZERO);
			expect(depth()).toBe(180);
			target.set(Duration.millis(210));
			await clock.advance(Duration.millis(100));
			expect(depth()).toBe(190);
			sync.reset();
			video.received(Duration.millis(nowMs()));
			await clock.advance(Duration.ZERO);
			expect(depth()).toBe(210);
			target.set(Duration.millis(900));
			await clock.advance(Duration.ZERO);
			expect(depth()).toBe(900);
			target.set(Duration.millis(33));
			await clock.advance(Duration.ZERO);
			expect(depth()).toBe(33);
		} finally {
			sync.close();
		}
	});

	it("keeps cold output refinements smooth, then follows established audio even under a deeper video estimate", async () => {
		const sync = new Sync({ delay: "auto", stretch: Duration.ZERO });
		const target = new Signal<TrackDelay | undefined>(undefined);
		let sounding = false;
		const audio = sync.track({ target, sounding: () => sounding });
		const video = sync.track({ target: new Signal(Duration.millis(100)) });
		const depth = () => nowMs() - (sync.now()?.asMillis() ?? 0);
		try {
			video.received(Duration.millis(nowMs()));
			await clock.advance(Duration.ZERO);
			const extra = Duration.millis(250);
			target.set({ network: Duration.millis(40), extra });
			await clock.advance(Duration.millis(100));
			expect(depth()).toBe(110);
			sounding = true;
			target.set({ network: Duration.millis(50), extra });
			await clock.advance(Duration.millis(100));
			expect(depth()).toBe(120);
			await clock.advance(Duration.secs(2));
			target.set({ network: Duration.millis(90), extra });
			await clock.advance(Duration.ZERO);
			expect(depth()).toBe(340);
			expect(sync.now()?.asMillis()).toBe(sync.position());
			// Catalog changes are uncompensated, even when the network target is unchanged.
			target.set({ network: Duration.millis(90), extra: Duration.millis(450) });
			await clock.advance(Duration.ZERO);
			expect(depth()).toBe(540);
		} finally {
			video.close();
			audio.close();
			sync.close();
		}
	});

	it("takes the speaker step immediately and eases only the rise the buffered ring can stretch", async () => {
		const sync = new Sync({ lookahead: Duration.millis(400) });
		const target = new Signal(playoutDelay({ measured: Duration.millis(50) }));
		const audio = sync.track({ target, sounding: () => true });
		try {
			audio.received(Duration.millis(nowMs()));
			await clock.advance(Duration.ZERO);
			const output = Duration.millis(250);
			target.set(playoutDelay({ measured: Duration.millis(350), output }));
			await clock.advance(Duration.millis(100));
			// The speaker shifted 250 ms and 90% playback absorbed 10 ms of the 300 ms rise.
			expect(nowMs() - (sync.now()?.asMillis() ?? 0)).toBe(310);
			target.set(playoutDelay({ measured: Duration.millis(480), output }));
			await clock.advance(Duration.ZERO);
			// A further 130 ms puts the outstanding 420 ms beyond the ring's 400 ms.
			expect(sync.now()?.asMillis()).toBe(sync.position());
		} finally {
			audio.close();
			sync.close();
		}
	});

	for (const drop of [20, 40, 80]) {
		it(`releases parked frames at 110% speed across a ${drop} ms fall`, async () => {
			const sync = new Sync();
			const target = new Signal(Duration.millis(200));
			const video = sync.track({ target, sounding: () => true });
			const start = nowMs();
			const shown: number[] = [];
			try {
				video.received(Duration.millis(start));
				await clock.advance(Duration.ZERO);
				// 100 fps, dense enough that several frames fall due inside the fall.
				const waits = Array.from({ length: 110 }, (_, i) =>
					video.wait(Duration.millis(start + i * 10)).then((ok) => {
						expect(ok).toBe(true);
						shown[i] = nowMs() - start;
					}),
				);
				for (let at = 0; at < 1500; at++) {
					if (at === 205) {
						target.set(Duration.millis(200 - drop));
						await clock.advance(Duration.ZERO);
						// Audio and the buffers take the whole fall at once.
						expect(sync.position()).toBe(at - (200 - drop) + start);
						expect(sync.out.maxDelay.peek()).toEqual(Duration.millis(200 - drop));
					}
					await clock.advance(Duration.millis(1));
				}
				await Promise.all(waits);
				for (let i = 1; i < shown.length; i++) {
					// A wait skips a timer under 5 ms, so a frame may show that much early.
					const media = i * 10;
					const depth = 200 - Math.min(drop, Math.max(0, (media + 200 - 205) / (1 + CAP)) * CAP);
					expect(shown[i] - media).toBeLessThanOrEqual(depth + 1);
					expect(shown[i] - media).toBeGreaterThan(depth - 6);
				}
				const gaps = shown.slice(1).map((at, i) => at - shown[i]);
				expect(Math.min(...gaps)).toBeGreaterThanOrEqual(4);
				expect(shown[109] - 1090).toBeLessThanOrEqual(200 - drop + 1);
			} finally {
				video.close();
				sync.close();
			}
		});
	}

	it("eases a fall from the current presentation position and turns around mid-fall", async () => {
		const sync = new Sync();
		const target = new Signal(Duration.millis(200));
		const video = sync.track({ target });
		const depth = () => nowMs() - (sync.now()?.asMillis() ?? 0);
		try {
			video.received(Duration.millis(nowMs()));
			await clock.advance(Duration.ZERO);
			target.set(Duration.millis(160));
			await clock.advance(Duration.millis(100));
			expect(depth()).toBe(190);
			target.set(Duration.millis(170));
			await clock.advance(Duration.millis(100));
			expect(depth()).toBe(180);
			target.set(Duration.millis(200));
			await clock.advance(Duration.millis(100));
			expect(depth()).toBe(190);
			await clock.advance(Duration.secs(1));
			expect(depth()).toBe(200);
		} finally {
			video.close();
			sync.close();
		}
	});

	it("keeps the playhead moving when the reference moves later as the delay falls", async () => {
		const sync = new Sync();
		const target = new Signal(Duration.millis(100));
		const audio = sync.track({ target });
		const video = sync.track({ target });
		const depth = () => nowMs() - (sync.now()?.asMillis() ?? 0);
		const origin = nowMs();
		try {
			// Video's arrivals trail audio's by 50 ms, which the delay covers on audio's reference.
			for (let at = 0; at <= 2000; at += 100) {
				audio.received(Duration.millis(origin + at));
				video.received(Duration.millis(origin + at - 50));
				await clock.advance(Duration.millis(at < 2000 ? 100 : 0));
			}
			expect(sync.out.delay.peek()).toEqual(Duration.millis(150));
			await clock.advance(Duration.secs(1));
			expect(depth()).toBe(150);
			// Audio leaves: video's reference is 50 ms later and needs 50 ms less delay.
			audio.reset();
			await clock.advance(Duration.ZERO);
			expect(sync.out.delay.peek()).toEqual(Duration.millis(100));
			expect(depth()).toBe(150);
			// Only a fall past what the reference absorbed eases.
			target.set(Duration.millis(80));
			await clock.advance(Duration.millis(100));
			expect(depth()).toBe(140);
		} finally {
			audio.close();
			video.close();
			sync.close();
		}
	});

	it("snaps a fall the ring cannot stretch across", async () => {
		const sync = new Sync({ stretch: Duration.millis(50) });
		const target = new Signal(Duration.millis(200));
		const audio = sync.track({ target, sounding: () => true });
		const depth = () => nowMs() - (sync.now()?.asMillis() ?? 0);
		try {
			audio.received(Duration.millis(nowMs()));
			await clock.advance(Duration.ZERO);
			target.set(Duration.millis(140));
			await clock.advance(Duration.ZERO);
			expect(depth()).toBe(140);
			target.set(Duration.millis(90));
			await clock.advance(Duration.millis(100));
			expect(depth()).toBe(130);
		} finally {
			audio.close();
			sync.close();
		}
	});

	it("releases a track's frames early by its lead, leaving the playhead and other tracks alone", async () => {
		const lead = new Signal(Duration.ZERO);
		const sync = new Sync({ delay: Duration.millis(100) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined), lead });
		const audio = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		try {
			const start = nowMs();
			video.received(Duration.millis(start));
			await clock.advance(Duration.ZERO);
			const shown: Record<string, number> = {};
			const wait = (name: string, track: typeof video, ms: number) =>
				void track.wait(Duration.millis(start + ms)).then(() => {
					shown[name] = nowMs() - start;
				});
			wait("video", video, 100);
			wait("audio", audio, 100);
			// A change reaches the frames already parked.
			lead.set(Duration.millis(25));
			for (let i = 0; i < 250; i++) await clock.advance(Duration.millis(1));
			expect(shown).toEqual({ video: 175, audio: 200 });
			expect(sync.now()?.asMillis()).toBe(start + 150);
			expect(sync.position()).toBe(start + 150);
			expect(sync.out.delay.peek()).toEqual(Duration.millis(100));
		} finally {
			video.close();
			audio.close();
			sync.close();
		}
	});

	it("holds an auto delay deep enough for a track's lead, and no deeper", async () => {
		const lead = new Signal(Duration.ZERO);
		const sync = new Sync({ delay: "auto" });
		const audioTarget = new Signal<Duration | undefined>(undefined);
		const video = sync.track({ target: new Signal(Duration.millis(40)), lead });
		const audio = sync.track({ target: audioTarget });
		try {
			await clock.advance(Duration.ZERO);
			expect(sync.out.delay.peek()).toEqual(Duration.millis(40));
			lead.set(Duration.millis(25));
			await clock.advance(Duration.ZERO);
			expect(sync.out.delay.peek()).toEqual(Duration.millis(65));
			audioTarget.set(Duration.millis(80));
			await clock.advance(Duration.ZERO);
			expect(sync.out.delay.peek()).toEqual(Duration.millis(80));
		} finally {
			video.close();
			audio.close();
			sync.close();
		}
	});

	it("presents at once when constructed instant, before effects flush", async () => {
		const sync = new Sync({ delay: "instant" });
		const lead = new Signal(Duration.millis(25));
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined), lead });
		video.received(Duration.millis(nowMs()));
		expect(await video.wait(Duration.millis(nowMs() + 10_000))).toBe(true);
		sync.close();
	});

	it("drops an unanchored frame", async () => {
		const sync = new Sync({ delay: "instant" });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		expect(await video.wait(Duration.millis(nowMs()))).toBe(false);
		sync.close();
	});

	it("presents a frame once its deadline comes due", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		const timestamp = nowMs();
		video.received(Duration.millis(timestamp));

		const waiting = video.wait(Duration.millis(timestamp));
		// The deadline has not arrived, so the wait should remain parked.
		await clock.advance(Duration.ZERO);
		expect(Bun.peek.status(waiting)).toBe("pending");

		await clock.advance(Duration.millis(100));
		expect(await waiting).toBe(true);
		sync.close();
	});

	it("wakes a sleeping wait to present when the delay switches to instant", async () => {
		const delay = new Signal<Delay>(Duration.millis(10_000));
		const sync = new Sync({ delay });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(10_000)));
		video.received(Duration.millis(nowMs()));

		const waiting = video.wait(Duration.millis(nowMs()));
		// The original delay should keep the frame parked.
		await clock.advance(Duration.ZERO);
		expect(Bun.peek.status(waiting)).toBe("pending");

		delay.set("instant");
		expect(await waiting).toBe(true);
		sync.close();
	});

	it("drops a frame a skip passed over, before and after it parks", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		const timestamp = nowMs();
		video.received(Duration.millis(timestamp));

		const parked = video.wait(Duration.millis(timestamp));
		// The frame should remain parked until the skip.
		await clock.advance(Duration.ZERO);
		expect(Bun.peek.status(parked)).toBe("pending");

		// A frame 10s newer, with no lookahead, skips the playhead past the parked one.
		video.received(Duration.millis(timestamp + 10_000));
		expect(await parked).toBe(false);
		expect(await video.wait(Duration.millis(timestamp))).toBe(false);
		sync.close();
	});

	it("drops a sleeping wait at a reset, even when the next anchor restores the reference", async () => {
		const sync = new Sync({ delay: Duration.millis(10_000) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(10_000)));
		const timestamp = nowMs();
		video.received(Duration.millis(timestamp));

		const waiting = video.wait(Duration.millis(timestamp));
		await clock.advance(Duration.ZERO);
		expect(Bun.peek.status(waiting)).toBe("pending");

		// In one turn, so the reference never visibly changes.
		sync.reset();
		video.received(Duration.millis(timestamp));
		expect(await waiting).toBe(false);
		sync.close();
	});

	it("drops a sleeping wait when its signal aborts", async () => {
		const sync = new Sync({ delay: Duration.millis(10_000) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(10_000)));
		const timestamp = nowMs();
		video.received(Duration.millis(timestamp));

		const controller = new AbortController();
		const waiting = video.wait(Duration.millis(timestamp), controller.signal);
		await clock.advance(Duration.ZERO);
		expect(Bun.peek.status(waiting)).toBe("pending");
		controller.abort();
		expect(await waiting).toBe(false);
		sync.close();
	});

	it("drops a sleeping wait when closed", async () => {
		const sync = new Sync({ delay: Duration.millis(10_000) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(10_000)));
		const timestamp = nowMs();
		video.received(Duration.millis(timestamp));

		const waiting = video.wait(Duration.millis(timestamp));
		await clock.advance(Duration.ZERO);
		expect(Bun.peek.status(waiting)).toBe("pending");
		sync.close();
		expect(await waiting).toBe(false);
	});
});

describe("recorded ingress", () => {
	it("anchors and classifies using arrival rather than delayed delivery", async () => {
		const clock = new Manual();
		clock.jump(Duration.millis(10_000));
		const installed = clock.install();
		const sync = new Sync({ delay: Duration.millis(100) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		try {
			await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
			expect(video.received(Duration.millis(0), at(1000))).toBe(false);
			expect(sync.out.reference.peek()).toBe(1000);
			expect(video.received(Duration.millis(20), at(1020))).toBe(false);
			expect(video.received(Duration.millis(40), at(1200))).toBe(true);
		} finally {
			installed.close();
			sync.close();
		}
	});
});

describe("skip floor", () => {
	// Arrivals are on the local clock, pinned here so a skip's playhead does not depend on wall time.
	let clock: Manual;
	let installed: Installed;
	beforeEach(() => {
		clock = new Manual();
		clock.jump(Duration.millis(5000));
		installed = clock.install();
	});
	afterEach(() => installed.close());

	it("a skip passes over only frames behind the playhead it jumped to, ignoring small jitter nudges", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const audio = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		video.received(Duration.millis(1000), at(5000));
		expect(video.presentable(Duration.millis(0))).toBe(true);

		// A small nudge within the delay buffer (e.g. audio arriving 50ms earlier than video)
		// tightens the reference without raising the skip floor, so slightly late video still paints.
		audio.received(Duration.millis(1050), at(5000));
		expect(video.presentable(Duration.millis(1000))).toBe(true);
		expect(video.presentable(Duration.millis(949))).toBe(true);
		expect(await video.wait(Duration.millis(949))).toBe(true);

		// A real skip (> delay) passes over earlier frames.
		video.received(Duration.millis(10_000), at(5000));
		expect(video.presentable(Duration.millis(1000))).toBe(false);
		expect(video.presentable(Duration.millis(9900))).toBe(true);
		audio.close();
		video.close();
		sync.close();
	});

	it("a skip never lowers the floor and a reset clears it", async () => {
		const delay = new Signal<Delay>(Duration.millis(100));
		const sync = new Sync({ delay });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		video.received(Duration.millis(0), at(5000));
		video.received(Duration.millis(10_000), at(5000));
		expect(video.presentable(Duration.millis(9000))).toBe(false);

		// A larger cap re-anchors to a lower playhead, but cannot revive what was passed over.
		delay.set(Duration.millis(5000));
		await waitFor(sync.out.maxDelay, (value) => value.eq(Duration.millis(5000)));
		video.received(Duration.millis(11_000), at(5000));
		expect(video.presentable(Duration.millis(9000))).toBe(false);

		// A new timeline may start its timestamps over, once it is anchored.
		sync.reset();
		expect(video.presentable(Duration.millis(9000))).toBe(false);
		video.received(Duration.millis(0), at(5000));
		expect(video.presentable(Duration.millis(9000))).toBe(true);
		sync.close();
	});

	it("a skip counts how long the skipping frame waited after ingress", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		video.received(Duration.millis(0), at(5000));

		// Reordering held this audio for 200ms, so the new reference puts the playhead at 10.1s now.
		clock.jump(Duration.millis(200));
		video.received(Duration.millis(10_000), at(5000));
		expect(video.presentable(Duration.millis(10_050))).toBe(false);
		expect(video.presentable(Duration.millis(10_100))).toBe(true);
		sync.close();
	});

	it("instant skips pass over nothing", async () => {
		const sync = new Sync({ delay: "instant" });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.instant, (value) => value === true);
		video.received(Duration.millis(0), at(5000));
		video.received(Duration.millis(10_000), at(5000));
		expect(video.presentable(Duration.millis(0))).toBe(true);
		sync.close();
	});
});

describe("buffered startup", () => {
	// The second span either fills the floor, or stays short because the publisher finished its track.
	for (const [first, finished] of [
		["audio", false],
		["video", false],
		["audio", true],
	] as const) {
		it(`waits for both spans when ${first} fills first${finished ? ", or the other finished" : ""}`, async () => {
			const clock = new Manual();
			const installed = clock.install();
			const sync = new Sync({ delay: Duration.millis(100), lookahead: Duration.millis(1000) });
			const spans = {
				audio: new Signal<Span | null>(null),
				video: new Signal<Span | null>(null),
			};
			const tracks = Object.values(spans).map((startup) =>
				sync.track({ target: new Signal(Duration.millis(100)), startup }),
			);
			const [video] = tracks;
			try {
				await clock.advance(Duration.ZERO);
				video.received(Duration.millis(500));
				spans[first].set({ start: Duration.millis(500), end: Duration.millis(600) });
				await clock.advance(Duration.ZERO);
				let delivered = false;
				const waiting = video.wait(Duration.millis(500)).then((ok) => {
					delivered = ok;
				});
				await clock.advance(Duration.millis(1000));
				expect(delivered).toBe(false);
				expect(sync.now()).toBeUndefined();
				spans[first === "audio" ? "video" : "audio"].set({
					start: Duration.millis(500),
					end: Duration.millis(599),
				});
				await clock.advance(Duration.ZERO);
				expect(delivered).toBe(false);
				spans[first === "audio" ? "video" : "audio"].set({
					start: Duration.millis(500),
					end: Duration.millis(finished ? 599 : 600),
					complete: finished,
				});
				await clock.advance(Duration.ZERO);
				await waiting;
				expect(delivered).toBe(true);
				expect(sync.now()).toEqual(Duration.millis(500));
			} finally {
				for (const track of tracks) track.close();
				sync.close();
				installed.close();
			}
		});
	}
	// Audio's output sounds its opening a while after it renders, so that wait counts toward the
	// delay, and the opening, even at media zero, comes due as it first sounds instead of being skipped.
	it("holds the opening's turn back by the time its output takes to sound it", async () => {
		const clock = new Manual();
		const installed = clock.install();
		const sync = new Sync({ delay: Duration.millis(300), lookahead: Duration.millis(1000) });
		const span = new Signal<{ start: Duration; end: Duration; lead?: Duration } | null>(null);
		const audio = sync.track({ target: new Signal(Duration.millis(300)), startup: span });
		try {
			await clock.advance(Duration.ZERO);
			audio.received(Duration.ZERO);
			span.set({ start: Duration.ZERO, end: Duration.millis(170), lead: Duration.millis(120) });
			await clock.advance(Duration.ZERO);
			expect(sync.now()).toBeUndefined();
			span.set({ start: Duration.ZERO, end: Duration.millis(180), lead: Duration.millis(120) });
			await clock.advance(Duration.ZERO);
			// Short of media zero, which the clock reads as zero until the opening's turn.
			expect(sync.now()).toEqual(Duration.ZERO);
			await clock.advance(Duration.millis(150));
			expect(sync.now()).toEqual(Duration.millis(30));
		} finally {
			audio.close();
			sync.close();
			installed.close();
		}
	});

	it("releases startup waits on abort, reset, and close without starting playback", async () => {
		const clock = new Manual();
		const installed = clock.install();
		const sync = new Sync({ delay: Duration.millis(100), lookahead: Duration.millis(1000) });
		const video = sync.track({ target: new Signal(Duration.millis(100)), startup: new Signal(null) });
		try {
			await clock.advance(Duration.ZERO);
			video.received(Duration.millis(0));
			await clock.advance(Duration.ZERO);
			const abort = new AbortController();
			const cancelled = video.wait(Duration.millis(0), abort.signal);
			abort.abort();
			expect(await cancelled).toBe(false);
			const reset = video.wait(Duration.millis(0));
			sync.reset();
			video.received(Duration.millis(0));
			expect(await reset).toBe(false);
			const closed = video.wait(Duration.millis(0));
			sync.close();
			expect(await closed).toBe(false);
		} finally {
			video.close();
			sync.close();
			installed.close();
		}
	});
	// A video track's startup span opens at the first picture of its timeline, which a live stream
	// played long ago. Turning lookahead on mid-stream must not anchor playback back there.
	it("keeps playing when lookahead turns on mid-stream", async () => {
		const clock = new Manual();
		const installed = clock.install();
		const lookahead = new Signal(Duration.ZERO);
		const sync = new Sync({ delay: Duration.millis(100), lookahead });
		const span = new Signal<{ start: Duration; end: Duration } | null>({
			start: Duration.millis(0),
			end: Duration.millis(200),
		});
		const video = sync.track({ target: new Signal(Duration.millis(100)), startup: span });
		try {
			await clock.advance(Duration.ZERO);
			video.received(Duration.millis(0));
			await clock.advance(Duration.millis(10_000));
			video.received(Duration.millis(10_000));
			expect(sync.now()).toEqual(Duration.millis(9900));

			lookahead.set(Duration.millis(1000));
			await clock.advance(Duration.ZERO);
			expect(sync.playing.peek()).toBe(true);
			expect(sync.now()).toEqual(Duration.millis(9900));
		} finally {
			video.close();
			sync.close();
			installed.close();
		}
	});
	it("removes a disabled track from the floor and leaves live pacing unchanged", async () => {
		const clock = new Manual();
		const installed = clock.install();
		const lookahead = new Signal(Duration.millis(1000));
		const sync = new Sync({ delay: Duration.millis(100), lookahead });
		const absent = new Signal<{ start: Duration; end: Duration } | null | undefined>(null);
		const remove = sync.track({ target: new Signal(Duration.millis(100)), startup: absent });
		const video = sync.track({
			target: new Signal(Duration.millis(100)),
			startup: new Signal({ start: Duration.millis(0), end: Duration.millis(100) }),
		});
		try {
			await clock.advance(Duration.ZERO);
			video.received(Duration.millis(0));
			await clock.advance(Duration.ZERO);
			expect(sync.playing.peek()).toBe(false);
			absent.set(undefined);
			await clock.advance(Duration.ZERO);
			expect(await video.wait(Duration.millis(0))).toBe(true);
			lookahead.set(Duration.ZERO);
			sync.reset();
			absent.set(null);
			await clock.advance(Duration.ZERO);
			video.received(Duration.millis(0));
			const waiting = video.wait(Duration.millis(0));
			await clock.advance(Duration.millis(100));
			expect(await waiting).toBe(true);
		} finally {
			remove.close();
			video.close();
			sync.close();
			installed.close();
		}
	});
});

describe("tracks", () => {
	// Local time is pinned, so every playhead and deadline below is exact.
	let clock: Manual;
	let installed: Installed;
	beforeEach(() => {
		clock = new Manual();
		clock.jump(Duration.millis(5000));
		installed = clock.install();
	});
	afterEach(() => installed.close());

	const target = () => new Signal<Duration | undefined>(undefined);

	it("a video-only discontinuity leaves audio's timeline alone", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const audio = sync.track({ target: target() });
		const video = sync.track({ target: target() });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		// Video arrived earliest and anchors the clock.
		audio.received(Duration.millis(1000), at(5000));
		video.received(Duration.millis(1010), at(5000));
		expect(sync.now()).toEqual(Duration.millis(910));

		// Video's parked frame belongs to the timeline that ended; audio's arrivals take the reference
		// and its parked frame stays on its own timeline.
		const parked = video.wait(Duration.millis(950));
		const playing = audio.wait(Duration.millis(950));
		video.reset();
		expect(await parked).toBe(false);
		expect(sync.now()).toEqual(Duration.millis(900));
		await clock.advance(Duration.millis(50));
		expect(await playing).toBe(true);

		// An audio break likewise leaves video's parked frames alone.
		video.received(Duration.millis(1100), at(5050));
		const picture = video.wait(Duration.millis(1040));
		audio.reset();
		await clock.advance(Duration.millis(50));
		expect(await picture).toBe(true);
		sync.close();
	});

	it("never hands the reference to an anchor earlier than it, as one recorded during startup", async () => {
		const sync = new Sync({ delay: Duration.millis(100), lookahead: Duration.millis(1000) });
		const spans = { video: new Signal<Span | null>(null), audio: new Signal<Span | null>(null) };
		const video = sync.track({ target: target(), startup: spans.video, video: true });
		const audio = sync.track({ target: target(), startup: spans.audio });
		await flush();
		// Video's first frame opens the reference; audio's, 200ms earlier, lands while startup holds it still.
		video.received(Duration.millis(1000), at(5000));
		audio.received(Duration.millis(1200), at(5000));
		expect(sync.out.reference.peek()).toBe(4000);
		spans.video.set({ start: Duration.millis(1000), end: Duration.millis(2000), complete: true });
		spans.audio.set({ start: Duration.millis(1200), end: Duration.millis(2200), complete: true });
		await flush();
		// Startup anchors at the opening, moving both anchors by the same offset: audio's stays 200ms earlier.
		const opening = sync.out.reference.peek();
		expect(opening).toBe(3900);
		// Video's path slows 500ms for a whole window: its anchor moves later and hands the reference on.
		for (let arrival = 5040; arrival <= 7200; arrival += 40)
			video.received(Duration.millis(arrival - 4500), at(arrival));
		expect(sync.out.reference.peek()).toBe(opening);
		sync.close();
	});

	it("releases the reference of the earliest track when it leaves", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const audio = sync.track({ target: target() });
		const video = sync.track({ target: target() });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		// Video trails audio by 300ms, so audio anchors the clock and video is late against it.
		audio.received(Duration.millis(1000), at(5000));
		expect(video.received(Duration.millis(1000), at(5300))).toBe(true);

		// Once audio stops arriving, video plays against its own arrivals instead.
		audio.reset();
		expect(sync.out.reference.peek()).toBe(4300);
		expect(video.received(Duration.millis(1033), at(5333))).toBe(false);

		// Closing the last track leaves nothing anchored.
		video.close();
		expect(sync.now()).toBeUndefined();
		sync.close();
	});

	it("forgets a departed track's skip once the reference moves back to the survivor's", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const audio = sync.track({ target: target() });
		const video = sync.track({ target: target() });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		// Audio's burst skips the playhead to 1900; video's own arrivals put it at 900.
		video.received(Duration.millis(1000), at(5000));
		audio.received(Duration.millis(2000), at(5000));
		expect(video.presentable(Duration.millis(1100))).toBe(false);

		audio.reset();
		expect(sync.now()).toEqual(Duration.millis(900));
		const waiting = video.wait(Duration.millis(1100));
		await clock.advance(Duration.millis(200));
		expect(await waiting).toBe(true);
		sync.close();
	});

	it("keeps the survivor's own skip when the reference moves back to it", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const audio = sync.track({ target: target() });
		const video = sync.track({ target: target() });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		// Video skips its own playhead from 900 to 1400, then audio's burst skips it to 2900.
		video.received(Duration.millis(1000), at(5000));
		video.received(Duration.millis(1500), at(5000));
		audio.received(Duration.millis(3000), at(5000));

		audio.reset();
		expect(sync.now()).toEqual(Duration.millis(1400));
		expect(video.presentable(Duration.millis(1300))).toBe(false);
		expect(video.presentable(Duration.millis(1450))).toBe(true);
		sync.close();
	});

	it("keeps audio in charge until it resets when video follows a delay step within the lookahead", async () => {
		const sync = new Sync({ delay: Duration.millis(100), lookahead: Duration.millis(1000) });
		const audio = sync.track({ target: target() });
		const video = sync.track({ target: target() });
		await waitFor(sync.out.maxDelay, (value) => value.eq(Duration.millis(1100)));

		// Video leads audio by 500 ms, within the lookahead, so audio still owns the clock.
		audio.received(Duration.ZERO, at(1000));
		video.received(Duration.millis(500), at(1000));
		// A full window of later arrivals shrinks video's lead to 300 ms.
		video.received(Duration.millis(2300), at(3000));
		video.received(Duration.millis(4300), at(5000));
		expect(sync.now()).toEqual(Duration.millis(3900));

		audio.reset();
		expect(sync.now()).toEqual(Duration.millis(4200));
		sync.close();
	});

	it("keeps the playhead where buffered startup put it when the owner leaves", async () => {
		const sync = new Sync({ delay: Duration.millis(100), lookahead: Duration.millis(1000) });
		const audioSpan = new Signal<{ start: Duration; end: Duration } | null>(null);
		const videoSpan = new Signal<{ start: Duration; end: Duration } | null>(null);
		const audio = sync.track({ target: target(), startup: audioSpan });
		const video = sync.track({ target: target(), startup: videoSpan });
		await waitFor(sync.out.maxDelay, (value) => value.eq(Duration.millis(1100)));
		audio.received(Duration.millis(500), at(5000));
		video.received(Duration.millis(500), at(5000));

		// Startup releases a second later, anchoring at the retained opening rather than its arrival.
		await clock.advance(Duration.millis(1000));
		audioSpan.set({ start: Duration.millis(500), end: Duration.millis(700) });
		videoSpan.set({ start: Duration.millis(500), end: Duration.millis(700) });
		await waitFor(sync.playing, (value) => value === true);
		expect(sync.now()).toEqual(Duration.millis(500));

		audio.reset();
		expect(sync.now()).toEqual(Duration.millis(500));
		sync.close();
	});

	it("drops every track's parked frames at a reset", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const audio = sync.track({ target: target() });
		const video = sync.track({ target: target() });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		audio.received(Duration.millis(1000), at(5000));
		const sound = audio.wait(Duration.millis(1500));
		const picture = video.wait(Duration.millis(1500));
		sync.reset();
		expect(await sound).toBe(false);
		expect(await picture).toBe(false);
		expect(sync.now()).toBeUndefined();

		// The next frame anchors a new timeline, ignoring the anchors before the reset.
		video.received(Duration.millis(3000), at(5000));
		expect(sync.now()).toEqual(Duration.millis(2900));
		sync.close();
	});

	it("reads zero until media time zero's turn", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const video = sync.track({ target: target() });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		video.received(Duration.millis(0), at(5000));
		expect(sync.now()).toEqual(Duration.ZERO);
		await clock.advance(Duration.millis(110));
		expect(sync.now()).toEqual(Duration.millis(10));
		sync.close();
	});
});

describe("group", () => {
	// Local time is pinned, so every deadline below is exact.
	let clock: Manual;
	let installed: Installed;
	beforeEach(() => {
		clock = new Manual();
		clock.jump(Duration.millis(5000));
		installed = clock.install();
	});
	afterEach(() => installed.close());

	// A catalog clock whose PTS zero was captured `ms` after the moq epoch.
	const zero = (ms: number) => ({ wall: Catalog.u53(ms * 1000), timescale: 1_000_000 });

	// A member with one track measuring `target` ms, on `group` under the catalog clock `wall`, or under
	// `wall` itself when it is a signal: a video track, or an audio one when `kind` says so.
	const member = (
		group: Timeline | undefined,
		wall: number | Signal<Catalog.Clock | undefined> | undefined,
		ms = 20,
		kind: "video" | "audio" = "video",
	) => {
		const clock = typeof wall === "number" ? zero(wall) : wall;
		const sync = new Sync({ timeline: group, clock });
		const target = new Signal<Duration | undefined>(Duration.millis(ms));
		const video = sync.track({ target, video: kind === "video" });
		return { sync, video, target };
	};

	it("uses the group delay while live and restores bounded automatic delay when playing apart", async () => {
		const group = new Timeline({ delay: Duration.millis(300) });
		const mode = new Signal<"live" | "dvr">("live");
		const sync = new Sync({ timeline: group, clock: zero(1000), delay: { max: Duration.millis(40) }, mode });
		const track = sync.track({ target: new Signal(Duration.millis(80)), video: true });
		try {
			await flush();
			expect(sync.out.delay.peek()).toEqual(Duration.millis(300));
			mode.set("dvr");
			await flush();
			expect(errorOf(sync)?.message).toContain("live");
			expect(sync.out.delay.peek()).toEqual(Duration.millis(40));
			mode.set("live");
			await flush();
			expect(joined(sync)).toBe(true);
			expect(sync.out.delay.peek()).toEqual(Duration.millis(300));
			group.close();
			await flush();
			expect(sync.out.delay.peek()).toEqual(Duration.millis(40));
		} finally {
			track.close();
			sync.close();
			group.close();
		}
	});

	it("includes the display lead in the shared target and releases that track early", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = new Sync({ timeline: group, clock: zero(1000) });
		const video = b.track({
			target: new Signal({ network: Duration.millis(30), extra: Duration.millis(20) }),
			lead: new Signal(Duration.millis(15)),
			video: true,
		});
		try {
			await flush();
			for (const track of [a.video, video]) track.received(Duration.millis(1000));
			await flush();
			expect(a.sync.out.delay.peek()).toEqual(Duration.millis(65));
			const normal = a.video.wait(Duration.millis(1000));
			const early = video.wait(Duration.millis(1000));
			await clock.advance(Duration.millis(50));
			expect(await early).toBe(true);
			expect(Bun.peek.status(normal)).toBe("pending");
			await clock.advance(Duration.millis(15));
			expect(await normal).toBe(true);
			expect(b.now()).toEqual(a.sync.now());
		} finally {
			a.sync.close();
			b.close();
			group.close();
		}
	});

	it("presents the same capture instant together, whatever each member's latency", async () => {
		const group = new Timeline();
		// Both cameras capture the same instant at their PTS 1000 and 950: B's clock started 50ms later.
		const a = member(group, 1000);
		const b = member(group, 1050);
		await flush();

		// A's frame arrives at once; B's 100ms later.
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(950), at(5100));
		await flush();
		// B is the slowest, so it holds only its own target and A holds the rest.
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));

		const first = a.video.wait(Duration.millis(1000));
		const second = b.video.wait(Duration.millis(950));
		await clock.advance(Duration.millis(119));
		expect(Bun.peek.status(first)).toBe("pending");
		expect(Bun.peek.status(second)).toBe("pending");
		await clock.advance(Duration.millis(1));
		expect(await first).toBe(true);
		expect(await second).toBe(true);
		expect(apart(a.sync)).toBe(false);
		expect(apart(b.sync)).toBe(false);

		for (const { sync } of [a, b]) sync.close();
		group.close();
	});

	it("leaves a member past the cap to play alone, and takes it back once it fits", async () => {
		const group = new Timeline({ cap: Duration.millis(500) });
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();

		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(7000));
		await flush();
		// B trails by 2s, past the 500ms cap: A keeps its own pace and B plays alone, flagged.
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(a.sync)).toBe(false);
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(b.sync)).toBe(true);

		// B's path recovers: a new timeline within the cap rejoins at the shared playhead.
		b.video.reset();
		b.video.received(Duration.millis(3200), at(7300));
		await flush();
		expect(apart(b.sync)).toBe(false);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));

		for (const { sync } of [a, b]) sync.close();
		group.close();
	});

	it("leaves out the one member whose clock is far off, not everyone else", async () => {
		const group = new Timeline({ cap: Duration.millis(500) });
		const a = member(group, 1000);
		const b = member(group, 1000);
		// C's clock reads 5s ahead, so its frames seem to arrive 5s before they were captured.
		const c = member(group, 6000);
		await flush();

		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5030));
		c.video.received(Duration.millis(1000), at(5000));
		await flush();
		expect(apart(a.sync)).toBe(false);
		expect(apart(b.sync)).toBe(false);
		expect(apart(c.sync)).toBe(true);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(50));

		for (const { sync } of [a, b, c]) sync.close();
		group.close();
	});

	it("realigns a continuing track on the first arrival after a clock correction", async () => {
		const group = new Timeline({ cap: Duration.millis(500) });
		const a = member(group, 1000);
		// C's clock reads 2s ahead, so its frames seem to arrive 2s before they were captured.
		const wall = new Signal<Catalog.Clock | undefined>(zero(3000));
		const c = member(group, wall);
		await flush();
		a.video.received(Duration.millis(1000), at(5100));
		c.video.received(Duration.millis(1000), at(5000));
		await flush();
		// Holding C 2s more is past the cap: it plays alone at its own pace rather than wait.
		expect(apart(c.sync)).toBe(true);
		expect(c.sync.out.delay.peek()).toEqual(Duration.millis(20));

		// C's publisher fixes its clock without replacing the track. The next frame
		// arrives 60 ms ahead of A's, so C must hold 80 ms to present them together.
		const parked = c.video.wait(Duration.millis(1000));
		wall.set(zero(1000));
		await flush();
		c.video.received(Duration.millis(1100), at(5140));
		a.video.received(Duration.millis(1100), at(5200));
		await flush();
		expect(joined(c.sync)).toBe(true);
		expect(c.sync.out.delay.peek()).toEqual(Duration.millis(80));
		expect(c.sync.now()).toEqual(a.sync.now());
		await clock.advance(Duration.millis(119));
		expect(Bun.peek.status(parked)).toBe("pending");
		await clock.advance(Duration.millis(1));
		expect(await parked).toBe(true);

		for (const sync of [a.sync, c.sync, group]) sync.close();
	});

	it("plays a member without a catalog clock alone", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, undefined, 40);
		await flush();
		// Nothing received yet, as before its catalog arrives: it only waits, unflagged.
		expect(apart(b.sync)).toBe(false);

		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5100));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(40));
		expect(apart(b.sync)).toBe(true);

		for (const { sync } of [a, b]) sync.close();
		group.close();
	});

	it("holds a fixed group delay behind every member instead of its own target", async () => {
		const group = new Timeline({ delay: Duration.millis(300) });
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();

		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5100));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(400));
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(300));

		for (const { sync } of [a, b]) sync.close();
		group.close();
	});

	it.each([
		["an instant member", {}, { delay: "instant" }, '"instant"'],
		["a lookahead member", {}, { lookahead: Duration.secs(1) }, "lookahead"],
	] as const)("refuses %s, and plays it alone", async (_, shared, own, reason) => {
		const group = new Timeline(shared);
		const sync = new Sync({ timeline: group, clock: zero(1000), ...own });
		await flush();
		expect(errorOf(sync)?.message).toContain(reason);
		expect(apart(sync)).toBe(true);

		for (const s of [sync, group]) s.close();
	});

	it("leaves the others' delay and reference alone when a faster member joins", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		await flush();
		const reference = a.sync.out.reference.peek();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));

		// B's frames arrive 50ms sooner after capture: it waits for A, and A doesn't move.
		const b = member(group, 1000);
		await flush();
		b.video.received(Duration.millis(1000), at(4950));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(a.sync.out.reference.peek()).toBe(reference);
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(70));

		for (const { sync } of [a, b]) sync.close();
		group.close();
	});

	it("keeps a member in step up to the cap, but takes one back only with a tenth to spare", async () => {
		const cap = new Signal(Duration.millis(500));
		const group = new Timeline({ cap });
		const a = member(group, 1000);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		await flush();

		// B and C trail A by 470ms: A holds 490ms, within the cap, even on its first check.
		const b = member(group, 1000);
		const c = member(group, 1000);
		await flush();
		b.video.received(Duration.millis(1000), at(5470));
		c.video.received(Duration.millis(1000), at(5470));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(490));
		expect(apart(a.sync)).toBe(false);

		// Below 490ms A leaves, and comes back only once 490ms is a tenth under the cap.
		cap.set(Duration.millis(480));
		await flush();
		expect(apart(a.sync)).toBe(true);
		expect(apart(b.sync)).toBe(false);
		cap.set(Duration.millis(530));
		await flush();
		expect(apart(a.sync)).toBe(true);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		cap.set(Duration.millis(550));
		await flush();
		expect(apart(a.sync)).toBe(false);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(490));

		// A newcomer has nothing to earn back: D, arriving like A, joins at 490ms under a 500ms cap.
		cap.set(Duration.millis(500));
		const d = member(group, 1000);
		await flush();
		d.video.received(Duration.millis(1000), at(5000));
		await flush();
		expect(apart(d.sync)).toBe(false);
		expect(d.sync.out.delay.peek()).toEqual(Duration.millis(490));

		for (const { sync } of [a, b, c, d]) sync.close();
		group.close();
	});

	it("starts a member moved to another group without the margin it owed the last one", async () => {
		const first = new Timeline({ cap: Duration.millis(480) });
		const second = new Timeline({ cap: Duration.millis(500) });
		const groupSignal = new Signal<Timeline | undefined>(first);
		const x = new Sync({ timeline: groupSignal, clock: zero(1000) });
		const video = x.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		const others = [first, first, second, second].map((group) => member(group, 1000));
		await flush();
		video.received(Duration.millis(1000), at(5000));
		for (const other of others) other.video.received(Duration.millis(1000), at(5470));
		await flush();
		// 490ms is past the first group's 480ms cap: X plays alone, and owes a margin to rejoin it.
		expect(apart(x)).toBe(true);

		// The second group's cap fits 490ms, which a newcomer needs no margin for.
		groupSignal.set(second);
		await flush();
		expect(apart(x)).toBe(false);
		expect(x.out.delay.peek()).toEqual(Duration.millis(490));

		for (const sync of [x, ...others.map((other) => other.sync), first, second]) sync.close();
	});

	it("keeps the member that sets the playhead in step, however large its clock and odd its target", async () => {
		// PTS zero 7 years after the moq epoch, and a target with a fraction of a millisecond.
		const group = new Timeline();
		const wall = 7 * 365 * 24 * 3600 * 1000;
		for (const target of [20.123457, 33.333333, 41.7, 0.000001]) {
			const sync = new Sync({ timeline: group, clock: zero(wall) });
			const video = sync.track({ target: new Signal<Duration | undefined>(Duration.millis(target)) });
			await flush();
			video.received(Duration.millis(1000), at(5000));
			await flush();
			expect(apart(sync)).toBe(false);
			sync.close();
			await flush();
		}
		group.close();
	});

	it("drops nothing when a joined member's reference moves earlier", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5100));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));

		// A's frame 1050 is due at 5170. Then one of A's frames arrives 170ms sooner than any before.
		const parked = a.video.wait(Duration.millis(1050));
		await clock.advance(Duration.millis(30));
		a.video.received(Duration.millis(1200), at(5030));
		await flush();
		// A's delay grows by as much, so the group's playhead, and A's place on it, don't move.
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(290));
		await clock.advance(Duration.millis(139));
		expect(Bun.peek.status(parked)).toBe("pending");
		await clock.advance(Duration.millis(1));
		expect(await parked).toBe(true);

		for (const { sync } of [a, b]) sync.close();
		group.close();
	});

	it("brings the member setting the playhead back to its target when its reference moves earlier", async () => {
		for (const delay of ["auto", Duration.millis(300)] as TimelineDelay[]) {
			const group = new Timeline({ delay });
			const a = member(group, 1000);
			const b = member(group, 1000);
			await flush();
			a.video.received(Duration.millis(1000), at(5000));
			b.video.received(Duration.millis(1000), at(5100));
			await flush();
			const target = delay === "auto" ? 20 : 300;
			expect(b.sync.out.delay.peek()).toEqual(Duration.millis(target));

			// B, which sets the playhead, gets a frame 50ms faster: the wall moves up with it.
			b.video.received(Duration.millis(1100), at(5150));
			await flush();
			expect(b.sync.out.delay.peek()).toEqual(Duration.millis(target));
			expect(a.sync.out.delay.peek()).toEqual(Duration.millis(target + 50));
			for (const { sync } of [a, b]) sync.close();
			group.close();
		}
	});

	it("refuses members of a group whose fixed delay is past its cap", async () => {
		const delay = new Signal<TimelineDelay>(Duration.secs(2));
		const group = new Timeline({ delay, cap: Duration.millis(500) });
		const a = member(group, 1000);
		await flush();
		expect(errorOf(a.sync)?.message).toContain("can't exceed its cap");
		expect(apart(a.sync)).toBe(true);
		delay.set(Duration.millis(300));
		await flush();
		expect(errorOf(a.sync)).toBeUndefined();
		for (const sync of [a.sync, group]) sync.close();
	});

	it("leaves the playhead to the others when a video member's own target is past the cap", async () => {
		const group = new Timeline({ cap: Duration.millis(500) });
		// V shows video but measures a 600ms target, which no delay within the cap can hold.
		const v = member(group, 1000, 600);
		const audio = member(group, 1000, 20, "audio");
		await flush();

		v.video.received(Duration.millis(1000), at(5000));
		audio.video.received(Duration.millis(1000), at(5200));
		await flush();
		// V plays alone; the audio member, the only one that fits, places the playhead at its own target.
		expect(apart(v.sync)).toBe(true);
		expect(apart(audio.sync)).toBe(false);
		expect(audio.sync.out.delay.peek()).toEqual(Duration.millis(20));

		for (const { sync } of [v, audio]) sync.close();
		group.close();
	});

	it("lets a member without video follow the playhead the video members place, but not place it", async () => {
		const group = new Timeline({ cap: Duration.millis(500) });
		const a = member(group, 1000);
		const early = member(group, 1000, 20, "audio");
		const late = member(group, 1000, 20, "audio");
		await flush();

		a.video.received(Duration.millis(1000), at(5000));
		early.video.received(Duration.millis(1000), at(4950));
		late.video.received(Duration.millis(1000), at(5200));
		await flush();
		// The slower one's first arrivals may only be a backlog: it plays at its own pace, unflagged.
		expect(apart(late.sync)).toBe(false);
		expect(joined(late.sync)).toBe(true);
		steady(a.video, 4000, 5040, 2300);
		steady(early.video, 3950, 5040, 2300);
		steady(late.video, 4200, 5240, 2100);
		await flush();
		// Settled, the faster audio-only member follows A; the slower one would hold the wall back, so it
		// plays alone, flagged.
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(early.sync.out.delay.peek()).toEqual(Duration.millis(70));
		expect(apart(early.sync)).toBe(false);
		expect(apart(late.sync)).toBe(true);

		for (const { sync } of [a, early, late]) sync.close();
		group.close();
	});

	it("lets members without video place the playhead when none shows video", async () => {
		const group = new Timeline();
		const a = member(group, 1000, 20, "audio");
		const b = member(group, 1000, 20, "audio");
		await flush();

		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5100));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(a.sync)).toBe(false);
		expect(apart(b.sync)).toBe(false);

		for (const { sync } of [a, b]) sync.close();
		group.close();
	});

	// The group never reads the viewer's wall clock, so a step in it has nothing to move; only
	// differences between members' clocks count.
	it("ignores any offset every member's clock shares", async () => {
		const run = async (offset: number) => {
			const group = new Timeline({ cap: Duration.millis(500) });
			const a = member(group, 1000 + offset);
			const b = member(group, 1050 + offset);
			await flush();
			a.video.received(Duration.millis(1000), at(5000));
			b.video.received(Duration.millis(950), at(5100));
			await flush();
			const delays = [a, b].map(({ sync }) => sync.out.delay.peek().asMillis());
			const out = [a, b].map(({ sync }) => apart(sync));
			for (const { sync } of [a, b]) sync.close();
			group.close();
			return { delays, out };
		};
		const base = await run(0);
		expect(base).toEqual({ delays: [120, 20], out: [false, false] });
		// Every publisher's clock 5s off the viewer's, as an unsynced viewer sees them.
		expect(await run(5000)).toEqual(base);
	});

	it("refuses a member switched to instant while grouped, and takes it back once it isn't", async () => {
		const group = new Timeline();
		const delay = new Signal<Delay>("auto");
		const sync = new Sync({ timeline: group, clock: zero(1000), delay });
		const video = sync.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		const b = member(group, 1000);
		await flush();
		video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5100));
		await flush();
		expect(sync.out.delay.peek()).toEqual(Duration.millis(120));

		delay.set("instant");
		await flush();
		expect(errorOf(sync)?.message).toContain('"instant"');
		expect(apart(sync)).toBe(true);
		expect(sync.out.delay.peek()).toEqual(Duration.ZERO);

		delay.set("auto");
		await flush();
		expect(errorOf(sync)).toBeUndefined();
		expect(apart(sync)).toBe(false);
		expect(sync.out.delay.peek()).toEqual(Duration.millis(120));

		for (const s of [sync, b.sync, group]) s.close();
	});

	it("aligns frames captured before the page loaded, as a warmup replays", async () => {
		const group = new Timeline();
		// PTS zero years before the viewer's clock origin, and frames from its first seconds.
		const a = member(group, 0);
		const b = member(group, 50);
		await flush();
		a.video.received(Duration.millis(0), at(5000));
		b.video.received(Duration.millis(0), at(5100));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(70));
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(20));

		const first = a.video.wait(Duration.millis(50));
		const second = b.video.wait(Duration.millis(0));
		await clock.advance(Duration.millis(119));
		expect(Bun.peek.status(first)).toBe("pending");
		await clock.advance(Duration.millis(1));
		expect(await first).toBe(true);
		expect(await second).toBe(true);

		for (const { sync } of [a, b]) sync.close();
		group.close();
	});

	it("plays its members alone once the shared sync closes", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5100));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));

		// Closing a member closes only its own sync; closing the shared one releases the rest.
		b.sync.close();
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		group.close();
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(a.sync)).toBe(false);

		a.sync.close();
	});

	// B's publisher restarts on another clock, the new catalog landing before or after the old track
	// ends: the place B kept was read on the old clock, so it is dropped either way.
	it.each(["before", "after"] as const)(
		"drops a restarting member's place when its clock changes %s its timeline ends",
		async (order) => {
			const group = new Timeline();
			const a = member(group, 1000);
			const clock = new Signal<Catalog.Clock | undefined>(zero(1000));
			const b = member(group, clock);
			await flush();
			a.video.received(Duration.millis(1000), at(5000));
			b.video.received(Duration.millis(1000), at(5100));
			await flush();
			expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));

			if (order === "before") {
				clock.set(zero(500));
				await flush();
				// Its reference is still the old track's, read on the old clock: paired with the new zero it
				// would put B 500 ms later and hold A that much longer. It waits for an arrival on the new
				// clock, playing its old frames at its own delay meanwhile.
				expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
				expect(b.sync.out.delay.peek()).toEqual(Duration.millis(20));
				b.video.reset();
			} else {
				b.video.reset();
				clock.set(zero(500));
			}
			await flush();
			expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));

			// Its new frames place it afresh, on the new clock: the capture instant A showed at 1000 is 2500 on it.
			b.video.received(Duration.millis(2500), at(6100));
			await flush();
			expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));

			for (const sync of [a.sync, b.sync, group]) sync.close();
		},
	);

	it("reports the group's delay as applying only while linked to an open group and in step", async () => {
		const groupSignal = new Signal<Timeline | undefined>(new Timeline({ cap: Duration.millis(500) }));
		const group = groupSignal.peek();
		const a = new Sync({ timeline: groupSignal, clock: zero(1000) });
		const video = a.track({ target: new Signal<Duration | undefined>(Duration.millis(20)), video: true });
		const b = member(group, 1000);
		const c = member(group, 1000);
		await flush();
		expect(joined(a)).toBe(true);

		// Out of step, A plays alone at its own delay: it trails B and C by 2s, past the cap.
		video.received(Duration.millis(1000), at(7000));
		b.video.received(Duration.millis(1000), at(5000));
		c.video.received(Duration.millis(1000), at(5000));
		await flush();
		expect(apart(a)).toBe(true);
		expect(joined(a)).toBe(false);

		// Back in step, then the group closes while A stays linked: A plays alone again.
		video.reset();
		video.received(Duration.millis(3000), at(7050));
		await flush();
		expect(apart(a)).toBe(false);
		expect(joined(a)).toBe(true);
		group?.close();
		await flush();
		expect(joined(a)).toBe(false);

		groupSignal.set(undefined);
		await flush();
		expect(joined(a)).toBe(false);

		for (const sync of [a, b.sync, c.sync]) sync.close();
	});

	it("holds the group's delay from before its first frame, so it joins the live edge that far behind", async () => {
		// A fixed group delay replaces the member's own, received anything or not.
		const fixed = new Timeline({ delay: Duration.secs(2) });
		const a = member(fixed, 1000);
		await flush();
		expect(joined(a.sync)).toBe(true);
		expect(a.sync.out.delay.peek()).toEqual(Duration.secs(2));

		// The member's own fixed delay doesn't apply under an "auto" group: its measured target does.
		const auto = new Timeline();
		const b = new Sync({ timeline: auto, clock: zero(1000), delay: Duration.secs(2) });
		b.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		await flush();
		expect(joined(b)).toBe(true);
		expect(b.out.delay.peek()).toEqual(Duration.millis(20));

		// Once its group closes, its own applies again.
		auto.close();
		await flush();
		expect(b.out.delay.peek()).toEqual(Duration.secs(2));

		for (const sync of [a.sync, fixed, b]) sync.close();
	});

	it("follows a lasting step in a member's path against its own target, not the group's delay", async () => {
		const group = new Timeline();
		// A's path takes 0ms, B's 1.5s: A holds about 1.5s behind its reference to stay in step.
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(6500));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(1520));

		// A's path takes 400ms more for good: two windows of its arrivals all trail its anchor by that.
		for (let arrival = 5040; arrival <= 9500; arrival += 40) {
			a.video.received(Duration.millis(arrival - 4400), at(arrival));
			// B keeps arriving at its own 1.5s path.
			if (arrival >= 6540) b.video.received(Duration.millis(arrival - 5500), at(arrival));
		}
		await flush();
		// Its anchor follows, so its place on the group's timeline is where its frames really arrive.
		expect(a.sync.out.reference.peek()).toBe(4400);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(1120));

		for (const { sync } of [a, b]) sync.close();
		group.close();
	});

	it("asks upstream for a bound that moves in coarse steps, not with every move of the playhead", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5300));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(320));
		const bound = a.sync.out.budget.peek();
		// Never below what A holds: upstream drops nothing A can still play.
		expect(bound.ge(a.sync.out.maxDelay.peek())).toBe(true);

		// B, which places the playhead, catches up a few ms at a time: A's delay follows each step, the
		// bound it asks upstream doesn't.
		let updates = 0;
		const dispose = a.sync.out.budget.subscribe(() => updates++);
		for (let i = 1; i <= 10; i++) {
			b.video.received(Duration.millis(1000 + 40 * i), at(5300 + 40 * i - 3 * i));
			await flush();
		}
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(290));
		expect(updates).toBe(0);

		// B's timeline restarts 1s slower; once its arrivals settle there, A's delay rises past the bound,
		// which rises with it at once.
		b.video.reset();
		steady(b.video, 5300, 7300, 2100);
		await flush();
		expect(a.sync.out.budget.peek().ge(a.sync.out.maxDelay.peek())).toBe(true);
		expect(updates).toBe(1);
		dispose();

		// Alone, the bound is exactly the max delay, as before groups.
		const alone = new Sync();
		alone.track({ target: new Signal<Duration | undefined>(Duration.millis(37)) });
		await flush();
		expect(alone.out.budget.peek()).toEqual(alone.out.maxDelay.peek());

		for (const sync of [a.sync, b.sync, group, alone]) sync.close();
	});

	it("keeps the upstream bound still while the delay hovers around its lowest step", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		// B places the playhead 81ms behind A, so A holds 101ms, just past the 100ms step.
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5081));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(101));
		let updates = 0;
		const dispose = a.sync.out.budget.subscribe(() => updates++);
		// B's arrivals creep 2ms sooner: A's delay falls to 99ms, under the step, and the bound holds.
		b.video.received(Duration.millis(1040), at(5119));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(99));
		expect(updates).toBe(0);
		dispose();
		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("keeps the upstream bound coarse near the 10s cap", async () => {
		const group = new Timeline({ cap: Duration.secs(10) });
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		// B's path takes 9.5s more: A holds about 9.5s.
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(14500));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(9520));
		let updates = 0;
		const dispose = a.sync.out.budget.subscribe(() => updates++);
		for (let i = 1; i <= 5; i++) {
			b.video.received(Duration.millis(1000 + 40 * i), at(14500 + 40 * i - 2 * i));
			await flush();
		}
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(9510));
		expect(updates).toBe(0);
		expect(a.sync.out.budget.peek().ge(a.sync.out.maxDelay.peek())).toBe(true);
		dispose();
		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("plays exactly as alone once it leaves its group", async () => {
		const groupSignal = new Signal<Timeline | undefined>(new Timeline());
		const group = groupSignal.peek();
		const a = new Sync({ timeline: groupSignal, clock: zero(1000) });
		const b = member(group, 1000);
		const video = a.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		await flush();
		video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5100));
		await flush();
		expect(a.out.delay.peek()).toEqual(Duration.millis(120));

		groupSignal.set(undefined);
		await flush();
		expect(a.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(a)).toBe(false);
		expect(errorOf(a)).toBeUndefined();

		for (const sync of [a, b.sync, group]) sync?.close();
	});

	it("keeps the member setting the playhead in step when its reference moves earlier near the cap", async () => {
		const group = new Timeline({ delay: Duration.millis(490), cap: Duration.millis(500) });
		const a = member(group, 1000);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(490));

		// 20ms sooner than any before: against the old playhead A would need 510ms, past the cap.
		a.video.received(Duration.millis(1100), at(5080));
		await flush();
		expect(apart(a.sync)).toBe(false);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(490));

		for (const sync of [a.sync, group]) sync.close();
	});

	it("presents nothing early when the member setting the playhead moves its reference later", async () => {
		const group = new Timeline({ delay: Duration.millis(300) });
		const a = member(group, 1000);
		const b = new Sync({ timeline: group, clock: zero(1000) });
		const audio = b.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		const video = b.track({ target: new Signal<Duration | undefined>(Duration.millis(20)), video: true });
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		// B trails A by 100ms, and its audio, which holds its reference, arrives 40ms before its video.
		audio.received(Duration.millis(1000), at(5100));
		video.received(Duration.millis(1000), at(5140));
		await flush();
		expect(b.out.delay.peek()).toEqual(Duration.millis(300));

		// B's video frame 800 is due at 5100 - 1000 + 800 + 300 = 5200.
		const parked = video.wait(Duration.millis(800));
		await clock.advance(Duration.millis(10));
		// The audio track ends: B's reference moves 40ms later, to its video's.
		audio.reset();
		await flush();
		expect(Bun.peek.status(parked)).toBe("pending");
		expect(apart(b)).toBe(false);
		// The group follows B 40ms later, so the frame comes due 40ms later, never sooner.
		expect(b.out.delay.peek()).toEqual(Duration.millis(300));
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(440));
		await clock.advance(Duration.millis(229));
		expect(Bun.peek.status(parked)).toBe("pending");
		await clock.advance(Duration.millis(1));
		expect(await parked).toBe(true);

		for (const sync of [a.sync, b, group]) sync.close();
	});

	it("gives a member that receives nothing, as captions alone, the playhead in its own media time", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		// C's clock started 50ms after A's, and it holds a track that never receives, as captions do.
		const c = new Sync({ timeline: group, clock: zero(1050) });
		c.track({ target: new Signal<Duration | undefined>(Duration.millis(500)) });
		await flush();
		expect(c.now()).toBeUndefined();
		a.video.received(Duration.millis(1000), at(5000));
		await flush();
		await clock.advance(Duration.millis(220));
		expect(a.sync.now()).toEqual(Duration.millis(1200));
		expect(c.now()).toEqual(Duration.millis(1150));
		expect(apart(c)).toBe(false);
		// It follows without placing: A's delay is still its own target, not C's 500ms.
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));

		for (const sync of [a.sync, c, group]) sync.close();
	});

	it("takes back a member dropped under a fixed delay near the cap once its stream recovers", async () => {
		for (const [delay, target] of [
			[Duration.millis(9500), 20],
			["auto", 9500],
		] as [TimelineDelay, number][]) {
			const group = new Timeline({ delay, cap: Duration.secs(10) });
			const a = member(group, 1000, target);
			const b = member(group, 1000, target);
			await flush();
			a.video.received(Duration.millis(1000), at(5000));
			b.video.received(Duration.millis(1000), at(7000));
			await flush();
			expect(apart(b.sync)).toBe(true);

			// B's publisher restarts, and its frames come back 100ms faster than A's.
			b.video.reset();
			b.video.received(Duration.millis(3000), at(6900));
			await flush();
			expect(apart(b.sync)).toBe(false);

			for (const sync of [a.sync, b.sync, group]) sync.close();
		}
	});

	it("keeps the margin a member owes when its clock reads the same in other units", async () => {
		const cap = new Signal(Duration.millis(480));
		const group = new Timeline({ cap });
		const clock = new Signal<Catalog.Clock | undefined>(zero(1000));
		const a = member(group, clock);
		const b = member(group, 1000);
		const c = member(group, 1000);
		await flush();
		// B and C trail A by 470ms: A would hold 490ms, past the 480ms cap, so it plays alone and owes
		// the margin.
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5470));
		c.video.received(Duration.millis(1000), at(5470));
		await flush();
		expect(apart(a.sync)).toBe(true);
		cap.set(Duration.millis(530));
		await flush();
		expect(apart(a.sync)).toBe(true);

		// The same PTS zero in milliseconds: A still owes the margin.
		clock.set({ wall: Catalog.u53(1000), timescale: 1000 });
		await flush();
		expect(apart(a.sync)).toBe(true);

		for (const sync of [a.sync, b.sync, c.sync, group]) sync.close();
	});

	it("keeps a member apart whose catalog said it has no clock, when that catalog goes for now", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const clock = new Signal<Catalog.Clock | null | undefined>(zero(1000));
		const b = new Sync({ timeline: group, clock });
		const video = b.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		video.received(Duration.millis(1000), at(5000));
		await flush();
		expect(apart(b)).toBe(false);

		// Its catalog now says it carries no clock: B plays apart.
		clock.set(null);
		await flush();
		expect(apart(b)).toBe(true);
		// Then the catalog goes for now while its media plays on: the clock it dropped doesn't come back.
		clock.set(undefined);
		await flush();
		expect(apart(b)).toBe(true);

		for (const sync of [a.sync, b, group]) sync.close();
	});

	it("ranks members by when they linked, not when their clock arrived or changed", async () => {
		const group = new Timeline({ cap: Duration.millis(500) });
		// A links first, though its clock arrives after B's, which reads 2s ahead of it.
		const clock = new Signal<Catalog.Clock | undefined>(undefined);
		const a = member(group, clock);
		const b = member(group, 3000);
		await flush();
		clock.set(zero(1000));
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5000));
		await flush();
		expect(apart(a.sync)).toBe(false);
		expect(apart(b.sync)).toBe(true);

		// The same PTS zero in milliseconds keeps A first.
		clock.set({ wall: Catalog.u53(1000), timescale: 1000 });
		await flush();
		expect(apart(a.sync)).toBe(false);
		expect(apart(b.sync)).toBe(true);

		for (const sync of [a.sync, b.sync, group]) sync.close();
	});

	it("presents nothing early when the clock of the member placing the playhead changes", async () => {
		const group = new Timeline({ delay: Duration.millis(2000) });
		const wall = new Signal<Catalog.Clock | undefined>(zero(6000));
		const b = member(group, wall);
		const a = member(group, 6000);
		await flush();
		// B places the playhead; A, 100ms faster, follows it.
		b.video.received(Duration.millis(1000), at(5000));
		await flush();
		a.video.received(Duration.millis(1100), at(5000));
		await flush();
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(2000));

		// B's frame 2500 is due at 4000 + 2000 + 2500 = 8500.
		const parked = b.video.wait(Duration.millis(2500));
		// B's catalog moves its PTS zero 5s earlier: B still places the playhead, at the same instant in
		// its own media time, so nothing it holds comes due any sooner.
		wall.set(zero(1000));
		await flush();
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(2000));
		expect(b.sync.position()).toBe(5000 - 6000);
		await clock.advance(Duration.millis(3499));
		expect(Bun.peek.status(parked)).toBe("pending");
		await clock.advance(Duration.millis(1));
		expect(await parked).toBe(true);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("presents nothing early when the group's delay changes in the turn the placer's reference moves", async () => {
		const delay = new Signal<TimelineDelay>(Duration.millis(300));
		const group = new Timeline({ delay });
		const a = member(group, 1000);
		const b = member(group, 1000);
		// B's audio arrives 160ms before its video, so it holds B's reference.
		const audio = b.sync.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		await flush();
		// B places the playhead, 100ms behind A.
		a.video.received(Duration.millis(1000), at(5000));
		audio.received(Duration.millis(1000), at(5100));
		b.video.received(Duration.millis(1000), at(5260));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(400));

		// A's frame 750 is due at 4400 + 750 = 5150.
		const parked = a.video.wait(Duration.millis(750));
		await flush();
		// In one turn the group's delay drops to 100ms and B's audio ends, so its video holds its
		// reference, 160ms later: the playhead lands at 4260 + 100, and the frame comes due at 5110.
		delay.set(Duration.millis(100));
		audio.reset();
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(360));
		await clock.advance(Duration.millis(109));
		expect(Bun.peek.status(parked)).toBe("pending");
		await clock.advance(Duration.millis(1));
		expect(await parked).toBe(true);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("plays a member that falls out of step at its own delay from the first instant, never the group's", async () => {
		const group = new Timeline({ delay: Duration.millis(50) });
		const a = member(group, 1000);
		// B shows no video, so it follows A's playhead; alone, it holds its own 109ms target.
		const b = member(group, 1000, 109, "audio");
		await flush();
		a.video.received(Duration.millis(1000), at(5100));
		b.video.received(Duration.millis(1000), at(5000));
		await flush();
		expect(apart(b.sync)).toBe(false);
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(150));

		// B's frame 1100 is due at 4150 + 1100 = 5250 on the playhead.
		const parked = b.video.wait(Duration.millis(1100));
		await clock.advance(Duration.millis(160));
		// A arrives 300ms sooner: the playhead moves before what B can hold, so B plays alone, where the
		// frame comes due at 4000 + 109 + 1100 = 5209.
		a.video.received(Duration.millis(1360), at(5160));
		await flush();
		expect(apart(b.sync)).toBe(true);
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(109));
		await clock.advance(Duration.millis(48));
		expect(Bun.peek.status(parked)).toBe("pending");
		await clock.advance(Duration.millis(1));
		expect(await parked).toBe(true);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("keeps a member's delay while its timeline restarts in step, so it joins again as far behind", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		// A's path takes 1.5s more than B's: B holds 1520ms to stay in step.
		a.video.received(Duration.millis(1000), at(6500));
		b.video.received(Duration.millis(1000), at(5000));
		await flush();
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(1520));

		// B is hidden: it stops showing video and its timeline ends. It still follows the playhead, so
		// the delay it subscribes with on return must still reach it, not its own 20ms target.
		b.video.reset();
		await flush();
		expect(apart(b.sync)).toBe(false);
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(1520));

		// Back on screen, its first frame places it again.
		b.video.received(Duration.millis(2000), at(6010));
		await flush();
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(1510));

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("brings a slow member back only with the margin to spare on every side, so the wall doesn't jump", async () => {
		const group = new Timeline({ cap: Duration.millis(500) });
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		// B trails A by 505ms: past the 500ms cap, so B plays alone and A at its own 20ms.
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5505));
		await flush();
		expect(apart(b.sync)).toBe(true);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));

		// B creeps back to 480ms behind, inside the cap but not by a tenth of A's slack (48ms): A would
		// hold 500ms, its whole cap, and lose it again at B's next small step. Nothing moves.
		b.video.received(Duration.millis(1025), at(5505));
		await flush();
		expect(apart(b.sync)).toBe(true);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));

		// 430ms behind leaves the margin on both sides: B comes back, and A holds 450ms.
		b.video.received(Duration.millis(1075), at(5505));
		await flush();
		expect(apart(b.sync)).toBe(false);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(450));

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("settles in one pass: running it again on the same inputs changes no verdict", async () => {
		const cap = new Signal(Duration.millis(500));
		const group = new Timeline({ cap });
		// C and D, linked first, trail A and B by 2s, so A and B play alone and owe the margin.
		const c = member(group, 1000);
		const d = member(group, 1000);
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		c.video.received(Duration.millis(1000), at(7000));
		d.video.received(Duration.millis(1000), at(7000));
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5470));
		await flush();
		expect([c, d, a, b].map(({ sync }) => apart(sync))).toEqual([false, false, true, true]);

		// C and D stop showing video, so A and B place the playhead.
		c.video.reset();
		d.video.reset();
		await flush();
		const state = () => [a, b].map(({ sync }) => [apart(sync), sync.out.delay.peek().asMillis()]);
		const settled = state();
		cap.set(cap.peek(), true);
		await flush();
		expect(state()).toEqual(settled);

		for (const { sync } of [a, b, c, d]) sync.close();
		group.close();
	});

	// Arrivals at a steady path delay from `from` for `ms`, every 40ms: a whole window, so the member settles.
	const steady = (
		track: { received(timestamp: Duration, arrival: ReturnType<typeof at>): boolean },
		ref: number,
		from: number,
		ms: number,
	) => {
		for (let arrival = from; arrival <= from + ms; arrival += 40)
			track.received(Duration.millis(arrival - ref), at(arrival));
	};

	it("lets a restarting member's backlog move no one, and places it again once its arrivals settle", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4100, 5000, 2100);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));
		// B's publisher restarts: nothing says it will return, so it holds no one back meanwhile.
		b.video.reset();
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		// Its new timeline opens on a backlog 1s old: B follows the playhead without moving it, unflagged.
		b.video.received(Duration.millis(3000), at(8100));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(b.sync)).toBe(false);
		// Once its live arrivals settle, they place it, and the wall is back in step with it.
		steady(a.video, 4000, 7140, 3300);
		steady(b.video, 4100, 8140, 2300);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));
		expect(apart(b.sync)).toBe(false);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("keeps a member placed while its catalog is gone, until its tracks end, and never flags it", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const wall = new Signal<Catalog.Clock | undefined>(zero(1000));
		const b = member(group, wall);
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4100, 5000, 2100);
		await flush();
		// The catalog goes a turn before the tracks end, as `Player` orders a withdrawal.
		wall.set(undefined);
		await flush();
		expect(apart(b.sync)).toBe(false);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));
		b.video.reset();
		await flush();
		expect(apart(b.sync)).toBe(false);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		// It returns on the same clock; its settled arrivals place it again.
		wall.set(zero(1000));
		steady(a.video, 4000, 7140, 3300);
		steady(b.video, 4100, 8140, 2300);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("lets a tile shown again mid-GOP follow until its arrivals settle, so its backlog stalls no one", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4100, 5000, 2100);
		await flush();
		// Hidden, B lets go of the playhead at once.
		b.video.reset();
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		// Shown again: its first frames are the head of a backlog 1s old, draining toward the live edge.
		for (let i = 0; i < 25; i++) b.video.received(Duration.millis(3000 + 40 * i), at(8100 + 4 * i));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(b.sync)).toBe(false);
		steady(a.video, 4000, 7140, 3300);
		steady(b.video, 4100, 8240, 2300);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("lets a tile muted while its returning picture's link stalls follow, its backlog moving no one", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		const audio = b.sync.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4100, 5000, 2100);
		steady(audio, 4100, 5000, 2100);
		await flush();
		// Hidden, B's audio plays on, settled, following A.
		b.video.reset();
		steady(a.video, 4000, 7140, 900);
		steady(audio, 4100, 7140, 900);
		await flush();
		// Shown again on a GOP 800ms old; its link stalls 2.5s, then two frames land a tick apart: a
		// span past the window, but too few instants to show the video settled.
		b.video.received(Duration.millis(3200), at(8100));
		steady(audio, 4100, 8100, 2500);
		steady(a.video, 4000, 8100, 2500);
		b.video.received(Duration.millis(3240), at(10600));
		b.video.received(Duration.millis(3280), at(10601));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));
		// Muted now: its reference passes to the video's backlog, which moves no one.
		audio.reset();
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(b.sync)).toBe(false);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("keeps a settled tile placed when its audio, holding its reference, stops", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		const audio = b.sync.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		await flush();
		// B's path is 300ms slower for video, 250ms for audio: its audio holds its reference, and B the playhead.
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4300, 5000, 2100);
		steady(audio, 4250, 5000, 2100);
		await flush();
		// The 50ms settled video offset counts even while audio holds the reference.
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(70));
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(320));
		// Muting B shifts its reference by 50ms and removes that offset. A stays put.
		audio.reset();
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(320));
		expect(apart(b.sync)).toBe(false);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("lets a tile whose audio restarts just after its picture returns follow until its video settles", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		const audio = b.sync.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4100, 5000, 2100);
		steady(audio, 4100, 5000, 2100);
		await flush();
		// Hidden, B's audio plays on, settled, and follows the playhead A places.
		b.video.reset();
		steady(a.video, 4000, 7140, 900);
		steady(audio, 4100, 7140, 900);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		// Shown again on a backlog 1s old; its audio restarts at the live edge just after the first picture,
		// handing the reference to the backlog's anchor.
		b.video.received(Duration.millis(3000), at(8100));
		await flush();
		audio.reset();
		for (let i = 1; i < 25; i++) b.video.received(Duration.millis(3000 + 40 * i), at(8100 + 4 * i));
		await flush();
		// The backlog moves no one: B follows, unflagged, until its arrivals settle.
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(b.sync)).toBe(false);
		steady(a.video, 4000, 8100, 2300);
		steady(b.video, 4100, 8240, 2300);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("doesn't settle a tile shown again on a stale reference when its link stalls and resumes a tick apart", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4100, 5000, 2100);
		await flush();
		b.video.reset();
		await flush();
		// Shown again, B's first frame opens a GOP 800ms old, then its link stalls 2.5s and two frames land
		// a tick apart: three arrival instants over the window, though only one before the stall.
		b.video.received(Duration.millis(3200), at(8100));
		steady(a.video, 4000, 7140, 3500);
		b.video.received(Duration.millis(3240), at(10600));
		b.video.received(Duration.millis(3280), at(10601));
		await flush();
		// B's reference is still the backlog's: it follows without moving the wall 800ms later.
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(b.sync)).toBe(false);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("lets a member restarted on a slower path catch up unflagged, then places it there", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4100, 5000, 2100);
		await flush();
		b.video.reset();
		await flush();
		// 300ms slower now: until its arrivals settle, B follows the playhead, its frames late, unflagged.
		for (let t = 8000; t < 9900; t += 40) {
			a.video.received(Duration.millis(t - 4000), at(t));
			b.video.received(Duration.millis(t - 4400), at(t));
			await flush();
			expect(apart(b.sync)).toBe(false);
		}
		for (let t = 9900; t < 10_300; t += 40) {
			a.video.received(Duration.millis(t - 4000), at(t));
			b.video.received(Duration.millis(t - 4400), at(t));
		}
		await flush();
		// Settled, it places the playhead where it is, and the wall follows it there.
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(420));
		expect(apart(b.sync)).toBe(false);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("keeps an unmuted tile playing, unflagged, when the whole wall stops showing video", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const audio = a.sync.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		const b = member(group, 1000);
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(audio, 4000, 5000, 2100);
		steady(b.video, 4300, 5000, 2100);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(320));
		// A background tab: no tile shows video, and a hidden tile holds no one back. A's audio places
		// the playhead from its own arrivals.
		for (const m of [a, b]) {
			m.video.reset();
		}
		steady(audio, 4000, 7140, 200);
		await flush();
		expect(apart(a.sync)).toBe(false);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("places a tile whose frames arrive in sparse bursts once enough of them settle", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		steady(a.video, 4000, 5000, 2100);
		await flush();
		// B's ingest sends one fragment per 2s GOP: its 50 frames all arrive at one instant, its newest
		// 140ms behind A's path. It is no backlog, so once a few fragments settle it places the playhead.
		for (let fragment = 0; fragment < 3; fragment++) {
			const arrival = 7200 + fragment * 2000;
			for (let i = 0; i < 50; i++) b.video.received(Duration.millis(arrival - 4100 - 2000 + i * 40), at(arrival));
			steady(a.video, 4000, arrival - 1960, 1960);
			await flush();
		}
		expect(apart(b.sync)).toBe(false);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(160));

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("never flags a following member whose catalog goes a turn before its tracks end", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const wall = new Signal<Catalog.Clock | undefined>(zero(1000));
		// B plays audio only: it follows the playhead A places, never placing it.
		const b = member(group, wall, 20, "audio");
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 3950, 5000, 2100);
		await flush();
		expect(apart(b.sync)).toBe(false);
		const flags: boolean[] = [];
		const dispose = b.sync.out.timeline.subscribe((state) => {
			if (state.kind === "apart") flags.push(true);
		});
		wall.set(undefined);
		await flush();
		b.video.reset();
		await flush();
		dispose();
		expect(flags).toEqual([]);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("moves no one when members in step settle at different times", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5100));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));
		// A's arrivals close a whole window first, B's a moment later: nothing moves either time.
		steady(a.video, 4000, 5040, 2100);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));
		expect(apart(b.sync)).toBe(false);
		steady(b.video, 4100, 5140, 2300);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(120));

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("keeps a tile that joined and fit in step when the playhead then moves sooner", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		await flush();
		steady(a.video, 4000, 5000, 2400);
		await flush();
		// B joins with a backlog 1s old, draining to its true path, 3ms faster than A's: it fits.
		const b = member(group, 1000);
		await flush();
		for (let ts = 7440 - 3997 - 1000; ts <= 7440 - 3997; ts += 40) b.video.received(Duration.millis(ts), at(7440));
		await flush();
		expect(apart(b.sync)).toBe(false);
		// One of A's frames arrives 5ms sooner than any before: B still fits, and is not flagged.
		a.video.received(Duration.millis(7480 - 3995), at(7480));
		b.video.received(Duration.millis(7480 - 3997), at(7480));
		await flush();
		expect(apart(b.sync)).toBe(false);
		expect(apart(a.sync)).toBe(false);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("keeps a wall's playhead when every member stops showing video while audio still arrives", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4300, 5000, 2100);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(320));
		// The tab goes to the background: no member shows video, but A's audio keeps arriving.
		a.video.reset();
		b.video.reset();
		const audio = a.sync.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		steady(audio, 4000, 7140, 400);
		await flush();
		// Members playing audio place the playhead where none shows video: A stays locked to one.
		expect(apart(a.sync)).toBe(false);
		expect(a.sync.position()).toBe(clock.now().since(Instant.ZERO).asMillis() - (a.sync.anchor() ?? 0));
		expect(a.sync.anchor()).not.toBe(a.sync.out.reference.peek());

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("updates a hidden member's delay as the playhead moves, so it rejoins as far behind as the group is", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4080, 5000, 2100);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(100));
		// A is hidden: it follows the playhead with nothing received.
		a.video.reset();
		await flush();
		// A slower camera joins and settles 400ms later than B: the playhead moves 400ms later.
		const c = member(group, 1000);
		await flush();
		steady(c.video, 4480, 7200, 2100);
		await flush();
		// The delay A will join the live edge with when shown follows the playhead it holds now.
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(500));

		for (const s of [a.sync, b.sync, c.sync, group]) s.close();
	});

	it("drops a hidden member's delay when its clock changes, rather than mix its old reference in", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const wall = new Signal<Catalog.Clock | undefined>(zero(1000));
		const b = member(group, wall);
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4080, 5000, 2100);
		await flush();
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(20));
		// B's timeline ends, then its new catalog puts PTS zero an hour later.
		b.video.reset();
		await flush();
		wall.set(zero(1000 + 3_600_000));
		await flush();
		// Nothing B received is on the new clock: no delay read across the two.
		expect(b.sync.out.delay.peek().lt(Duration.secs(10))).toBe(true);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("drops a hidden member's join delay once the playhead moves past the cap from it", async () => {
		const group = new Timeline({ cap: Duration.millis(500) });
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		steady(a.video, 4100, 5000, 2100);
		steady(b.video, 4000, 5000, 2100);
		await flush();
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(120));
		// B is hidden; a camera 450ms slower than A joins and settles, and the playhead follows it.
		b.video.reset();
		const c = member(group, 1000);
		await flush();
		steady(c.video, 4550, 7200, 2100);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(470));
		// B's last reading would join 570ms behind, past the cap: it joins at its own target instead.
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(20));

		for (const s of [a.sync, b.sync, c.sync, group]) s.close();
	});

	it("follows when a returning picture's unsettled anchor takes the reference from audio", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		const audio = b.sync.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4000, 5000, 2100);
		steady(audio, 4000, 5000, 2100);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		// Hidden, then shown again: one picture of a retained GOP, 500ms late, and its link stalls.
		b.video.reset();
		await flush();
		b.video.received(Duration.millis(7200 - 4500), at(7200));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		// Congestion moves the audio anchor 800ms later, a window on, past the picture's: the reference passes to the
		// picture, whose arrivals never settled, so it follows rather than drag the wall back 500ms.
		steady(audio, 4800, 7240, 4200);
		await flush();
		expect(b.sync.out.reference.peek()).toBe(4500);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(b.sync)).toBe(false);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("lets a finished tile follow, rather than hold the wall at its last place", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		steady(a.video, 4000, 5000, 2100);
		steady(b.video, 4300, 5000, 2100);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(320));
		// B's publisher finished and its last frame played; its broadcast is still announced.
		b.video.finish();
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(b.sync)).toBe(false);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("lets an audio member joining with a backlog follow a settled audio wall until it settles", async () => {
		const group = new Timeline();
		const a = member(group, 1000, 20, "audio");
		await flush();
		steady(a.video, 4000, 5000, 2100);
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		// B joins with a backlog 1s old: the head of it lands first, the rest of it a moment later.
		const b = member(group, 1000, 20, "audio");
		await flush();
		for (let i = 0; i < 5; i++) b.video.received(Duration.millis(2200 + 40 * i), at(7200));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(b.sync)).toBe(false);
		for (let ts = 2400; ts <= 3200; ts += 40) b.video.received(Duration.millis(ts), at(7240));
		await flush();
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));
		expect(apart(b.sync)).toBe(false);

		for (const s of [a.sync, b.sync, group]) s.close();
	});

	it("lets settled audio members place while a replacement video tile still settles", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000, 20, "audio");
		const d = member(group, 1000, 20, "audio");
		await flush();
		// A's video places the playhead; the audio-only tiles, 300ms and 100ms faster, follow it.
		steady(a.video, 4300, 5000, 2100);
		steady(b.video, 4000, 5000, 2100);
		steady(d.video, 4200, 5000, 2100);
		await flush();
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(320));
		// A replacement camera joins on a backlog that hasn't settled, then A's publisher finishes.
		const c = member(group, 1000);
		await flush();
		for (let i = 0; i < 5; i++) c.video.received(Duration.millis(2200 + 40 * i), at(7200));
		await flush();
		a.video.finish();
		await flush();
		// The settled audio places meanwhile: B stays in step behind D rather than play on its own clock.
		expect(joined(b.sync)).toBe(true);
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(220));
		expect(d.sync.out.delay.peek()).toEqual(Duration.millis(20));

		for (const s of [a.sync, b.sync, c.sync, d.sync, group]) s.close();
	});

	it("plays a member whose catalog carries no clock apart, at its own delay, before its first frame", async () => {
		const group = new Timeline({ delay: Duration.secs(2) });
		// `null`: the catalog arrived, without a clock.
		const sync = new Sync({ timeline: group, clock: null });
		sync.track({ target: new Signal<Duration | undefined>(Duration.millis(30)) });
		await flush();
		expect(apart(sync)).toBe(true);
		expect(joined(sync)).toBe(false);
		expect(sync.out.delay.peek()).toEqual(Duration.millis(30));
		for (const s of [sync, group]) s.close();
	});

	it("refuses a timeline from another copy of the package, and plays alone at its own delay", async () => {
		// A second bundled copy's Timeline: the same shape, none of this copy's private state.
		const foreign = Object.create(Timeline.prototype) as Timeline;
		const sync = new Sync({ timeline: foreign, clock: zero(1000) });
		sync.track({ target: new Signal<Duration | undefined>(Duration.millis(30)) });
		await flush();
		expect(errorOf(sync)?.message).toContain("another copy");
		// Refused like any other refusal: flagged, playing alone.
		expect(apart(sync)).toBe(true);
		expect(joined(sync)).toBe(false);
		expect(sync.out.delay.peek()).toEqual(Duration.millis(30));
		sync.close();
	});

	it("keeps a member's rank when it unlinks and links back in one turn, as a keyed DOM move does", async () => {
		const group = new Timeline({ cap: Duration.millis(500) });
		// A links first; B's clock reads 2s ahead of A's, so only one of them fits the playhead.
		const link = new Signal<Timeline | undefined>(group);
		const a = new Sync({ timeline: link, clock: zero(1000) });
		const video = a.track({ target: new Signal<Duration | undefined>(Duration.millis(20)), video: true });
		const b = member(group, 3000);
		await flush();
		video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5000));
		await flush();
		expect(apart(a)).toBe(false);
		expect(apart(b.sync)).toBe(true);

		// `<moq-watch>` unlinks on disconnect and links again on connect: in one turn, writes to the
		// link coalesce, so A never leaves and keeps its place in line.
		link.set(undefined);
		link.set(group);
		await flush();
		expect(apart(a)).toBe(false);
		expect(apart(b.sync)).toBe(true);

		for (const sync of [a, b.sync, group]) sync.close();
	});

	it("settles an even tie on the earlier playhead, whatever order the others joined in", async () => {
		for (const order of [
			["y", "z"],
			["z", "y"],
		]) {
			const group = new Timeline({ cap: Duration.millis(500) });
			const x = member(group, 1000);
			// Y and Z each measure a 500ms target and fit with X but not with each other.
			const others = Object.fromEntries(order.map((name) => [name, member(group, 1000, 500)]));
			await flush();
			x.video.received(Duration.millis(1000), at(5000));
			others.y.video.received(Duration.millis(1000), at(4600));
			others.z.video.received(Duration.millis(1000), at(4770));
			await flush();
			// X with Y holds X 100ms; X with Z would hold it 270ms.
			expect(x.sync.out.delay.peek()).toEqual(Duration.millis(100));

			for (const sync of [x.sync, others.y.sync, others.z.sync, group]) sync.close();
		}
	});

	it("steps neither its anchor nor its position when a joined member's reference moves", async () => {
		const group = new Timeline();
		const a = member(group, 1000);
		const b = member(group, 1000);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5100));
		await flush();
		await clock.advance(Duration.millis(50));
		const anchor = a.sync.anchor();
		const position = a.sync.position();
		expect(anchor).toBeDefined();

		// A frame 70ms sooner than any before moves A's reference, not the group's playhead, so the
		// audio ring reading the clock sees no step.
		a.video.received(Duration.millis(1100), at(5030));
		expect(a.sync.out.reference.peek()).toBe(3930);
		expect(a.sync.anchor()).toBe(anchor);
		expect(a.sync.position()).toBe(position);

		// Alone, the anchor is the reference, and the position steps the other way with it.
		const solo = new Sync();
		const track = solo.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
		await flush();
		track.received(Duration.millis(1000), at(5050));
		expect(solo.anchor()).toBe(solo.out.reference.peek());

		for (const sync of [a.sync, b.sync, solo, group]) sync.close();
	});

	it("flags a member whose own target is past the cap, even when no one places a playhead", async () => {
		const group = new Timeline({ cap: Duration.millis(500) });
		const a = member(group, 1000, 600);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		await flush();
		expect(apart(a.sync)).toBe(true);

		for (const sync of [a.sync, group]) sync.close();
	});

	it("flags a member whose own target is past the cap before its first frame", async () => {
		const group = new Timeline({ cap: Duration.millis(500) });
		const a = member(group, 1000);
		const b = member(group, 1000, 600);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		await flush();
		// A holds a playhead, which B, with nothing received, could never hold within the cap.
		expect(apart(a.sync)).toBe(false);
		expect(apart(b.sync)).toBe(true);
		expect(b.sync.anchor()).toBeUndefined();

		for (const sync of [a.sync, b.sync, group]) sync.close();
	});

	it("keeps the members in step when one owing the margin linked first and ties with them", async () => {
		const group = new Timeline({ cap: Duration.millis(500) });
		// B links first, and its frames arrive 460ms sooner than A's: at 600ms, its target is past the cap.
		const b = member(group, 1000, 600);
		const a = member(group, 1000);
		await flush();
		b.video.received(Duration.millis(1000), at(5000));
		a.video.received(Duration.millis(1000), at(5460));
		await flush();
		expect(apart(a.sync)).toBe(false);
		expect(apart(b.sync)).toBe(true);

		// B's target drops: it would hold 480ms at A's playhead, past the 452ms its margin leaves it.
		// It can't come back, and it can't take the playhead from A either.
		b.target.set(Duration.millis(20));
		await flush();
		a.target.set(Duration.millis(21));
		await flush();
		expect(apart(a.sync)).toBe(false);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(21));
		expect(apart(b.sync)).toBe(true);
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(20));

		for (const sync of [a.sync, b.sync, group]) sync.close();
	});

	it("never takes a member back past the cap", async () => {
		const cap = new Signal(Duration.millis(500));
		const group = new Timeline({ cap });
		// B joins first, and measures a 600ms target: past the cap, so it plays alone and owes the margin.
		const b = member(group, 1000, 600);
		const a = member(group, 1000);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1000), at(5000));
		await flush();
		expect(apart(b.sync)).toBe(true);

		// A lower cap can't make room for it.
		cap.set(Duration.millis(490));
		await flush();
		expect(apart(b.sync)).toBe(true);
		expect(a.sync.out.delay.peek()).toEqual(Duration.millis(20));

		for (const sync of [a.sync, b.sync, group]) sync.close();
	});

	it("reports a refusal once, however the group changes while it holds", async () => {
		const cap = new Signal(Duration.secs(10));
		const group = new Timeline({ cap });
		const sync = new Sync({ timeline: group, clock: zero(1000), delay: "instant" });
		await flush();
		const refused = errorOf(sync);
		expect(refused?.message).toContain('"instant"');
		let reports = 0;
		const dispose = sync.out.timeline.subscribe(() => reports++);
		cap.set(Duration.secs(9));
		await flush();
		cap.set(Duration.secs(8));
		await flush();
		expect(reports).toBe(0);
		expect(errorOf(sync)).toBe(refused);

		dispose();
		for (const s of [sync, group]) s.close();
	});

	it("folds a joining member's first frames onto its earliest arrival, all in one turn", async () => {
		const group = new Timeline();
		// A places the playhead at 3020 on the group's timeline; B follows it at 4500 in its own.
		const a = member(group, 1000);
		const b = member(group, 1480);
		await flush();
		a.video.received(Duration.millis(1000), at(5000));
		await flush();

		// B's first frame (reference 4000), then one 10ms earlier (3990), before any effect flushes.
		b.video.received(Duration.millis(1000), at(5000));
		b.video.received(Duration.millis(1010), at(5000));
		// The reference is the earliest arrival: never before anything received.
		expect(b.sync.out.reference.peek()).toBe(3990);
		await flush();
		expect(b.sync.out.reference.peek()).toBe(3990);
		expect(b.sync.out.delay.peek()).toEqual(Duration.millis(510));
		expect(apart(b.sync)).toBe(false);

		for (const { sync } of [a, b]) sync.close();
		group.close();
	});

	// A member following a fixed playhead keeps it whatever order its arrivals, track resets, waits
	// and effect flushes come in: every frame presents at the playhead's turn, its position reads the
	// playhead, its reference never falls before anything it received, and its reported delay is
	// what puts that reference at the playhead.
	it("keeps a joined member on the playhead under any order of arrivals, resets and flushes", async () => {
		// mulberry32: a small seeded generator, so a failing seed replays.
		const random = (seed: number) => () => {
			seed = (seed + 0x6d2b79f5) | 0;
			let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
			t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
			return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
		};
		const wall = () => now().since(Instant.ZERO).asMillis();

		for (let seed = 1; seed <= 40; seed++) {
			const rand = random(seed);
			const int = (lo: number, hi: number) => lo + Math.floor(rand() * (hi - lo + 1));

			// A places the playhead at 3020 on the group's timeline, which is 5020 in B's own.
			const group = new Timeline();
			const a = member(group, 1000);
			// B shows no video, so it follows the playhead without moving it.
			const b = new Sync({ timeline: group, clock: zero(2000) });
			const tracks = [0, 1].map(() => b.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) }));
			await flush();
			a.video.received(Duration.millis(1000), at(5000));
			await flush();
			const lock = 5020;

			let least: number | undefined;
			const parked: Promise<void>[] = [];
			for (let step = 0; step < 150; step++) {
				const track = tracks[int(0, 1)];
				const op = int(0, 9);
				if (op < 5) {
					// An arrival whose reference stays within B's reach of the playhead.
					const ref = int(4000, 5000);
					const timestamp = wall() - ref;
					if (timestamp < 0) continue;
					track.received(Duration.millis(timestamp));
					least = least === undefined ? ref : Math.min(least, ref);
				} else if (op === 5) {
					track.reset();
				} else if (op < 8) {
					const timestamp = wall() - lock + int(-20, 200);
					if (timestamp < 0) continue;
					const from = wall();
					parked.push(
						track.wait(Duration.millis(timestamp)).then((present) => {
							if (!present) return;
							const due = Math.max(from, lock + timestamp);
							expect(wall()).toBeGreaterThanOrEqual(due - 5);
							expect(wall()).toBeLessThanOrEqual(due);
						}),
					);
				} else if (op === 8) {
					await clock.advance(Duration.millis(int(1, 40)));
				} else {
					await flush();
				}

				const reference = b.out.reference.peek();
				if (reference !== undefined && least !== undefined) expect(reference).toBeGreaterThanOrEqual(least);
				expect(b.position()).toBe(wall() - lock);
			}

			await flush();
			const reference = b.out.reference.peek();
			if (reference !== undefined) {
				expect(b.out.delay.peek()).toEqual(Duration.millis(Math.max(0, lock - reference)));
			}
			expect(apart(b)).toBe(false);

			// Let every parked frame come due, then release the rest.
			await clock.advance(Duration.secs(2));
			for (const sync of [a.sync, b, group]) sync.close();
			await Promise.all(parked);
		}
	});
});

// Properties of the group's placement over seeded random walls: what each example test checks for one
// order of events, these check for many, so a fix for one order can't quietly break another.
describe("group properties", () => {
	const START = 100_000;
	let clock: Manual;
	let installed: Installed;
	beforeEach(() => {
		clock = new Manual();
		clock.jump(Duration.millis(START));
		installed = clock.install();
	});
	afterEach(() => installed.close());

	const zero = (ms: number) => ({ wall: Catalog.u53(ms * 1000), timescale: 1_000_000 });
	// mulberry32: a small seeded generator, so a failing seed replays.
	const random = (seed: number) => {
		let a = seed >>> 0;
		return (n: number) => {
			a = (a + 0x6d2b79f5) >>> 0;
			let t = a;
			t = Math.imul(t ^ (t >>> 15), t | 1);
			t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
			return Math.floor((((t ^ (t >>> 14)) >>> 0) / 4294967296) * n);
		};
	};

	it("holds one playhead on a steady network, however the members start, and flags no one", async () => {
		const failing: string[] = [];
		for (let seed = 1; seed <= 60; seed++) {
			const pick = random(seed);
			const group = new Timeline();
			const members = Array.from({ length: 2 + pick(5) }, () => {
				const sync = new Sync({ timeline: group, clock: zero(1000) });
				const target = 20 * (1 + pick(3));
				const video = sync.track({
					target: new Signal<Duration | undefined>(Duration.millis(target)),
					video: true,
				});
				// A path of 0-600ms, a first frame within 1.5s, then a frame every 40ms.
				return { sync, video, target, path: 4000 + pick(13) * 50, first: START + pick(75) * 20 + pick(2) * 20 };
			});
			await flush();
			const expected = Math.max(...members.map((m) => m.path - 1000 + m.target));
			const started = Math.max(...members.map((m) => m.first)) + 40;
			for (let t = START; t <= START + 6000; t += 20) {
				await clock.advance(Duration.millis(20));
				for (const m of members) {
					if (t >= m.first && (t - m.first) % 40 === 0) m.video.received(Duration.millis(t - m.path), at(t));
				}
				await flush();
				if (t < started) continue;
				const heads = members.map((m) => (apart(m.sync) ? "alone" : (m.sync.anchor() ?? 0) - 1000));
				if (heads.some((head) => head !== expected)) {
					failing.push(`seed ${seed} at +${t - START}ms: ${heads} against ${expected}`);
					break;
				}
			}
			for (const m of members) m.sync.close();
			group.close();
		}
		expect(failing).toEqual([]);
	});

	it("settles in one pass, on one playhead within the cap, under random events", async () => {
		const failing: string[] = [];
		for (let seed = 1; seed <= 100; seed++) {
			const pick = random(seed);
			const capMs = [300, 500, 2000, 10000][pick(4)];
			const cap = new Signal(Duration.millis(capMs));
			const delay = new Signal<TimelineDelay>(pick(4) === 0 ? Duration.millis([50, 200, 290][pick(3)]) : "auto");
			const group = new Timeline({ cap, delay });
			const n = 2 + pick(4);
			const members = Array.from({ length: n }, () => {
				const wall = new Signal<Catalog.Clock | undefined>(zero(1000 + pick(3) * 50));
				const sync = new Sync({ timeline: group, clock: wall });
				const target = new Signal<Duration | undefined>(Duration.millis(20 * (1 + pick(4))));
				const video = sync.track({ target, video: true });
				const audio = sync.track({ target: new Signal<Duration | undefined>(Duration.millis(20)) });
				// Hidden, as off screen: its video track ends and receives nothing until shown again.
				const hidden = false;
				return { sync, video, audio, target, wall, hidden, path: 4000 + pick(8) * (capMs / 6) };
			});
			await flush();
			let now = START;
			const check = async (label: string) => {
				await flush();
				const state = () =>
					members.map(({ sync }) => `${apart(sync)}:${sync.out.delay.peek().asMillis()}:${sync.anchor()}`);
				const before = state();
				cap.set(cap.peek(), true);
				await flush();
				if (state().join() !== before.join()) failing.push(`seed ${seed} ${label}: not settled in one pass`);
				const heads = new Set<number>();
				for (const m of members) {
					const reference = m.sync.out.reference.peek();
					const clock = m.wall.peek();
					const anchor = m.sync.anchor();
					if (!joined(m.sync) || reference === undefined || !clock || anchor === undefined) continue;
					if (anchor === reference) continue;
					heads.add(Math.round((anchor - (clock.wall * 1000) / clock.timescale) * 1000) / 1000);
					const held = m.sync.out.delay.peek().asMillis();
					if (held > capMs + 1e-6)
						failing.push(`seed ${seed} ${label}: holds ${held}ms past the ${capMs}ms cap`);
				}
				if (heads.size > 1) failing.push(`seed ${seed} ${label}: ${heads.size} playheads`);
			};
			for (let step = 0; step < 60; step++) {
				const m = members[pick(n)];
				const op = pick(12);
				const gap = 40 + pick(600);
				await clock.advance(Duration.millis(gap));
				now += gap;
				if (op <= 5) {
					const frames = [1, 3, 60][pick(3)];
					for (let i = 0; i < frames; i++) {
						const arrival = now + i * 40;
						const timestamp = Duration.millis(arrival - m.path - 30 + pick(30));
						if (!m.hidden) m.video.received(timestamp, at(arrival));
					}
					await clock.advance(Duration.millis(frames * 40));
					now += frames * 40;
				} else if (op === 6) m.video.reset();
				else if (op === 7) {
					m.hidden = !m.hidden;
					if (m.hidden) m.video.reset();
				} else if (op === 8) m.path = Math.max(1000, m.path + (pick(3) - 1) * (capMs / 4));
				else if (op === 9) m.target.set(Duration.millis(20 * (1 + pick(6))));
				else if (op === 10) m.wall.set(pick(10) < 3 ? undefined : zero(1000 + pick(3) * 50));
				else m.audio.received(Duration.millis(now - m.path - 10), at(now));
				if (pick(10) < 7) await check(`step ${step}`);
			}
			await check("end");
			for (const m of members) m.sync.close();
			group.close();
		}
		expect(failing).toEqual([]);
	});
});

describe("clock corpus", () => {
	for (const reset of ["audio", "video", "clock"] as const) {
		it(`drops the offset when ${reset} resets`, async () => {
			onTestFinished(new Manual().install().close);
			const sync = new Sync();
			const target = new Signal(Duration.millis(100));
			const audio = sync.track({ target });
			const video = sync.track({ target });
			await waitFor(sync.out.delay, (delay) => delay.asMillis() === 100);
			audio.received(Duration.ZERO, at(0));
			video.received(Duration.ZERO, at(50));
			video.received(Duration.millis(2000), at(2050));
			await yieldNow();
			expect(sync.out.delay.peek().asMillis()).toBe(150);
			({ audio, video, clock: sync })[reset].reset();
			await yieldNow();
			expect(sync.out.delay.peek().asMillis()).toBe(100);
			sync.close();
		});
	}

	type Run = {
		tracks: ("audio" | "video")[];
		start: number;
		every: number;
		frames: number;
		offsets: number[];
		resolved?: number;
		reference: number;
	};
	type Target = { network: number; extra: number };
	type Case = { name: string; delay: number; audio?: Target; video?: Target; runs: Run[] };

	// Shared with moq-mux, so neither implementation is graded against the other.
	const corpus = join(dirname(fileURLToPath(import.meta.url)), "../../../doc/concept/audio-jitter/clock/corpus.json");
	const cases = JSON.parse(readFileSync(corpus, "utf8")) as Case[];

	// Arrivals start this far after the clock origin and media this far into the track, so neither is negative.
	const ARRIVAL = 5000;
	const MEDIA = 100_000;

	for (const { name, delay, audio, video, runs } of cases) {
		it(`follows the corpus reference: ${name}`, async () => {
			onTestFinished(new Manual().install().close);
			const sync = new Sync({ delay: audio || video ? "auto" : Duration.millis(delay) });
			const held = (target?: Target) =>
				sync.track({
					target: new Signal(
						target && { network: Duration.millis(target.network), extra: Duration.millis(target.extra) },
					),
				});
			const tracks = { audio: held(audio), video: held(video) };
			await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(delay)));
			for (const [index, run] of runs.entries()) {
				for (let i = 0; i < run.frames; i++) {
					const arrival = run.start + i * run.every;
					const offset = run.offsets[i % run.offsets.length];
					const track = tracks[run.tracks[i % run.tracks.length]];
					track.received(Duration.millis(MEDIA + arrival - offset), at(ARRIVAL + arrival));
				}
				const reference = (sync.out.reference.peek() ?? Number.NaN) - ARRIVAL + MEDIA;
				expect([index, reference]).toEqual([index, run.reference]);
				if (run.resolved !== undefined) {
					await yieldNow();
					expect(sync.out.delay.peek().asMillis()).toBe(run.resolved);
				}
			}
			sync.close();
		});
	}
});
