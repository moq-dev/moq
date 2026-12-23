import { afterEach, beforeEach, describe, expect, it, onTestFinished } from "bun:test";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { Duration, type Installed, Instant, now, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";

// A monotonic instant `ms` after the clock origin.
const at = (ms: number) => Instant.ZERO.saturatingAdd(Duration.millis(ms));

import { Signal } from "@moq/signals";
import { playoutDelay, target } from "./audio/latency.ts";
import { CAP } from "./audio/stretch.ts";
import { defined } from "./defined.test-util.ts";
import { type Delay, type Span, Sync, type TrackDelay } from "./sync.ts";
import { waitFor } from "./wait-for.test-util.ts";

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

	it("presents at once when constructed instant, before effects flush", async () => {
		const sync = new Sync({ delay: "instant" });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		video.received(Duration.millis(nowMs()));
		expect(await video.wait(Duration.millis(nowMs() + 10_000))).toBe(true);
		sync.close();
	});

	it("waits on the shared playout clock without a track handle", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		video.received(Duration.millis(nowMs()), at(nowMs()));
		const waiting = sync.wait(Duration.millis(nowMs()));
		await clock.advance(Duration.ZERO);
		expect(Bun.peek.status(waiting)).toBe("pending");
		await clock.advance(Duration.millis(100));
		expect(await waiting).toBe(true);
		video.close();
		sync.close();
	});

	it("resolves a public wait false when a skip passes its timestamp", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		const timestamp = nowMs();
		video.received(Duration.millis(timestamp));
		const controller = new AbortController();
		const waiting = sync.wait(Duration.millis(timestamp), controller.signal);
		await clock.advance(Duration.ZERO);
		video.received(Duration.millis(timestamp + 10_000));
		expect(await waiting).toBe(false);
		video.close();
		sync.close();
	});

	it("parks a public wait while paused and resumes it afterward", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		const timestamp = nowMs();
		video.received(Duration.millis(timestamp));
		const controller = new AbortController();
		const waiting = sync.wait(Duration.millis(timestamp), controller.signal);
		await clock.advance(Duration.ZERO);
		expect(Bun.peek.status(waiting)).toBe("pending");
		sync.pause(true);
		await clock.advance(Duration.secs(10));
		await clock.advance(Duration.ZERO);
		expect(Bun.peek.status(waiting)).toBe("pending");
		sync.pause(false);
		video.received(Duration.millis(timestamp + 1));
		await clock.advance(Duration.ZERO);
		expect(Bun.peek.status(waiting)).toBe("pending");
		controller.abort();
		expect(await waiting).toBe(false);
		video.close();
		sync.close();
	});

	it("wakes a public wait when the delay changes", async () => {
		const delay = new Signal<Delay>(Duration.secs(10));
		const sync = new Sync({ delay });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.secs(10)));
		const timestamp = nowMs();
		video.received(Duration.millis(timestamp));
		const waiting = sync.wait(Duration.millis(timestamp));
		await clock.advance(Duration.ZERO);
		expect(Bun.peek.status(waiting)).toBe("pending");
		delay.set("instant");
		expect(await waiting).toBe(true);
		video.close();
		sync.close();
	});

	it("resolves a public wait false when a DVR seek re-anchors the clock", async () => {
		const sync = new Sync({ mode: "dvr", delay: Duration.millis(100) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		const timestamp = nowMs();
		video.received(Duration.millis(timestamp));
		const waiting = sync.wait(Duration.millis(timestamp));
		await clock.advance(Duration.ZERO);
		sync.seek(Duration.ZERO);
		expect(await waiting).toBe(false);
		video.close();
		sync.close();
	});

	it("resolves a public wait false when its signal aborts", async () => {
		const sync = new Sync({ delay: Duration.secs(10) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.secs(10)));
		const timestamp = nowMs();
		video.received(Duration.millis(timestamp));
		const controller = new AbortController();
		const waiting = sync.wait(Duration.millis(timestamp), controller.signal);
		await clock.advance(Duration.ZERO);
		controller.abort();
		expect(await waiting).toBe(false);
		video.close();
		sync.close();
	});

	it("resolves a public wait false when closed", async () => {
		const sync = new Sync({ delay: Duration.secs(10) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.secs(10)));
		const timestamp = nowMs();
		video.received(Duration.millis(timestamp));
		const waiting = sync.wait(Duration.millis(timestamp));
		await clock.advance(Duration.ZERO);
		sync.close();
		expect(await waiting).toBe(false);
		video.close();
	});

	it("resolves the public wait on reset while the internal window wait stays parked", async () => {
		const sync = new Sync({ delay: Duration.millis(100) });
		const video = sync.track({ target: new Signal<Duration | undefined>(undefined) });
		await waitFor(sync.out.delay, (value) => value.eq(Duration.millis(100)));
		video.received(Duration.millis(nowMs()), at(nowMs()));
		const publicWait = sync.wait(Duration.millis(nowMs()));
		const internalWait = sync.waitForWindow(Duration.millis(nowMs()), new AbortController().signal);
		await clock.advance(Duration.ZERO);
		sync.reset();
		expect(await publicWait).toBe(false);
		expect(Bun.peek.status(internalWait)).toBe("pending");
		video.close();
		sync.close();
		expect(await internalWait).toBe(false);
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
