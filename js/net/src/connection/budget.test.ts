import { expect, test } from "bun:test";
import { Duration, Instant } from "@moq/clock";
import { Budget, type Reading } from "./budget.ts";

const TICK = Duration.millis(100);

/** Feeds a {@link Budget} one reading per ticker period. */
function feed() {
	const budget = new Budget();
	let at = Instant.ZERO;
	return (reading: Omit<Reading, "at">, ticks = 1): number => {
		let rate = 0;
		for (let i = 0; i < ticks; i++) {
			at = at.saturatingAdd(TICK);
			rate = budget.next({ ...reading, at });
		}
		return rate;
	};
}

const rtt = Duration.millis(80);
const idle = { delivered: 0, outstanding: 0 };

test("a link that keeps up gets the whole estimate, however it moves", () => {
	const next = feed();
	for (const estimate of [200_000, 5_000_000, 900_000, 20_000_000]) {
		expect(next({ estimate, rtt, egress: idle }, 30)).toBe(estimate);
	}
});

test("a queue that only one keyframe builds costs nothing", () => {
	const next = feed();
	next({ estimate: 1_000_000, rtt, egress: idle }, 10);
	// 250 ms at the estimate, gone before it stands for the window.
	for (const outstanding of [31_000, 22_000, 12_000, 2_000, 0]) {
		expect(next({ estimate: 1_000_000, rtt, egress: { delivered: 0, outstanding } })).toBe(1_000_000);
	}
});

test("a standing send buffer backs off below what the link really delivered, not the estimate", () => {
	const next = feed();
	let delivered = 0;
	let rate = 0;
	const send = (outstanding: number, ticks: number) => {
		for (let i = 0; i < ticks; i++) {
			// 1 Mbps gets through.
			delivered += 12_500;
			rate = next({ estimate: 1_200_000, rtt, egress: { delivered, outstanding } });
		}
	};
	send(10_000, 10);
	expect(rate).toBe(1_200_000);
	// 60 KB stays: 480 ms, of which an empty path is 80.
	send(60_000, 6);
	// 400 ms of queue, to drain over a second.
	expect(rate).toBeCloseTo(600_000, -4);
});

test("a stall that delivers its backlog resumes at the rate it left at", () => {
	const next = feed();
	next({ estimate: 700_000, rtt, egress: idle }, 10);
	const stalled = { delivered: 0, outstanding: 60_000 };
	expect(next({ estimate: 700_000, rtt, egress: stalled }, 15)).toBeLessThan(100_000);
	// 600 kbps leaves until nothing waits.
	let rate = 0;
	for (let delivered = 7_500; delivered <= 60_000; delivered += 7_500) {
		rate = next({ estimate: 700_000, rtt, egress: { delivered, outstanding: 60_000 - delivered } });
	}
	rate = next({ estimate: 700_000, rtt, egress: { delivered: 60_000, outstanding: 0 } }, 5);
	expect(rate).toBeGreaterThan(500_000);
	expect(rate).toBeLessThan(600_000);
});

/** Drops a 2 Mbps uplink to 500 kbps: no acknowledgements for `stall` ticks, then the link's rate. */
function dropped(stall: number, ticks: number): number[] {
	const next = feed();
	const estimate = 1_960_000;
	let delivered = 0;
	for (let i = 0; i < 10; i++) {
		delivered += 25_000;
		next({ estimate, rtt, egress: { delivered, outstanding: 20_000 } });
	}
	return Array.from({ length: ticks }, (_, i) => {
		if (i >= stall) delivered += 6_250;
		return next({ estimate, rtt, egress: { delivered, outstanding: 150_000 } });
	});
}

test("a cut made before the link's rate shows is raised to half of it while the queue still drains", () => {
	// Nothing was delivered for a whole window, so the first cuts know no better than the floor.
	const rates = dropped(8, 20);
	expect(Math.min(...rates)).toBe(64_000);
	// A window after deliveries resume, and through every later cut, half of 500 kbps.
	for (const rate of rates.slice(13)) expect(rate).toBe(250_000);
	// Rising as they show, not all at once.
	expect(rates[10]).toBeGreaterThan(64_000);
	expect(rates[10]).toBeLessThan(250_000);
});

test("an uplink that drops without a stall never cuts media below half the link", () => {
	for (const rate of dropped(0, 20)) expect(rate).toBeGreaterThanOrEqual(250_000);
});

test("a cut on the round trip alone is not raised to an estimate nobody measured", () => {
	const next = feed();
	next({ estimate: 700_000, rtt }, 10);
	next({ estimate: 700_000, rtt: Duration.millis(400) }, 10);
	next({ estimate: 700_000, rtt });
	expect(next({ estimate: 14_000_000, rtt: Duration.millis(400) }, 15)).toBeLessThan(1_000_000);
});

test("a round trip that swells backs off where streams report nothing", () => {
	const next = feed();
	expect(next({ estimate: 1_000_000, rtt }, 10)).toBe(1_000_000);
	expect(next({ estimate: 1_000_000, rtt: rtt.add(Duration.millis(300)) }, 10)).toBeCloseTo(700_000, -3);
});

test("a sender that offers little keeps most of its budget when the round trip swells", () => {
	const swollen = Duration.millis(200);
	const quiet = feed();
	quiet({ estimate: 5_000_000, rtt, egress: idle }, 10);
	expect(quiet({ estimate: 5_000_000, rtt: swollen, egress: idle }, 30)).toBe(5_000_000);

	// A microphone alone, at 64 kbps, always owes a round trip of audio.
	const next = feed();
	let delivered = 0;
	let rate = 0;
	const speak = (rtt: Duration, ticks: number) => {
		for (let i = 0; i < ticks; i++) {
			delivered += 800;
			rate = next({ estimate: 5_000_000, rtt, egress: { delivered, outstanding: 8 * rtt.asMillis() } });
		}
	};
	speak(rtt, 10);
	speak(swollen, 30);
	expect(rate).toBeGreaterThan(1_000_000);
});

test("a deep queue still leaves media half the link", () => {
	const next = feed();
	next({ estimate: 1_000_000, rtt }, 10);
	expect(next({ estimate: 1_000_000, rtt: Duration.secs(5) }, 10)).toBe(500_000);
});

test("a drained uplink climbs back to a flat estimate, so the sender stops being application-limited", () => {
	const next = feed();
	next({ estimate: 1_000_000, rtt }, 10);
	next({ estimate: 1_000_000, rtt: Duration.millis(400) }, 10);
	// Resumes just under the link, then takes a few seconds, not one step.
	expect(next({ estimate: 1_000_000, rtt })).toBe(850_000);
	expect(next({ estimate: 1_000_000, rtt }, 10)).toBeLessThan(950_000);
	expect(next({ estimate: 1_000_000, rtt }, 20)).toBe(1_000_000);
});

test("a link that grew many times over is followed within seconds", () => {
	const next = feed();
	next({ estimate: 700_000, rtt }, 10);
	next({ estimate: 700_000, rtt: Duration.millis(400) }, 10);
	expect(next({ estimate: 7_000_000, rtt }, 100)).toBe(7_000_000);
});

test("an estimate that leaps for a second is not followed once the link is known", () => {
	const next = feed();
	next({ estimate: 700_000, rtt }, 10);
	next({ estimate: 700_000, rtt: Duration.millis(400) }, 10);
	next({ estimate: 700_000, rtt }, 30);
	expect(next({ estimate: 14_000_000, rtt }, 10)).toBeLessThan(1_000_000);
});

test("a path that moved to a longer round trip is not a queue for good", () => {
	const next = feed();
	next({ estimate: 1_000_000, rtt }, 10);
	expect(next({ estimate: 1_000_000, rtt: Duration.millis(300) }, 10)).toBeLessThan(1_000_000);
	expect(next({ estimate: 1_000_000, rtt: Duration.millis(300) }, 150)).toBe(1_000_000);
});

test("an outage leaves a rate to grow from", () => {
	const next = feed();
	next({ estimate: 2_000_000, rtt, egress: idle }, 10);
	expect(next({ estimate: 2_000_000, rtt, egress: { delivered: 0, outstanding: 100_000 } }, 30)).toBeGreaterThan(0);
	expect(next({ estimate: 2_000_000, rtt, egress: { delivered: 100_000, outstanding: 0 } }, 150)).toBe(2_000_000);
});

test("a drop far below the last climbed rate backs off on the round trip alone", () => {
	const next = feed();
	let delivered = 0;
	let rate = 0;
	const send = (estimate: number, rtt: Duration, ticks: number) => {
		for (let i = 0; i < ticks; i++) {
			delivered += estimate / 80;
			// Everything owed is crossing the path, so nothing waits here.
			rate = next({ estimate, rtt, egress: { delivered, outstanding: (estimate / 8) * rtt.asSecs() } });
		}
	};
	send(20_000_000, rtt, 10);
	send(20_000_000, Duration.millis(300), 10);
	send(20_000_000, rtt, 60);
	expect(rate).toBe(20_000_000);

	send(1_000_000, Duration.millis(600), 20);
	expect(rate).toBeLessThan(600_000);
});

/** What a {@link simulate} run measured in one tick, with `queue` the seconds a byte waits beyond the empty path. */
type Tick = { secs: number; budget: number; estimate: number; queue: number };

/**
 * An encoder at its budget over a tail-drop bottleneck behind a congestion controller that behaves as
 * Chromium's was measured to: it reports `bias` times the link while limited by it, keeps up to two
 * round trips of that in flight whatever the path drops, and stops learning while the application
 * offers less.
 */
function simulate(props: {
	link: (secs: number) => number;
	bias: number;
	secs: number;
	/** The wire bytes each media byte costs: 1.17 was measured for frames too small to fill packets. */
	framing?: number;
	/** The budget to test, or the raw estimate as before this controller. */
	raw?: boolean;
	/** The seconds a round trip takes on the empty path. */
	trip?: number;
	/** The most the encoder makes of its budget. */
	ceiling?: number;
	/** The seconds of media the bottleneck queues before it drops the rest. */
	buffer?: number;
}): Tick[] {
	const STEP = 0.01;
	const BASE = props.trip ?? 0.08;
	const TRIP = Math.round(BASE / STEP);
	const framing = props.framing ?? 1.07;
	const budget = new Budget();
	const ticks: Tick[] = [];
	// Media bytes, all but the rates.
	let waiting = 0;
	let queued = 0;
	let delivered = 0;
	let estimate = props.link(0);
	let rate = estimate;
	let limited = 0;
	let smoothed = BASE;
	// What each step put through the bottleneck and dropped at it, which the sender learns a round trip later.
	const through: number[] = [];
	const dropped: number[] = [];
	for (let step = 0; step * STEP < props.secs; step++) {
		const secs = step * STEP;
		const link = props.link(secs) / framing / 8;
		// A keyframe every 2 s worth 250 ms of the budget.
		const frame = step % 200 === 0 ? 0.25 : STEP * (1.75 / 2);
		waiting += (Math.min(rate, props.ceiling ?? rate) * frame) / 8;

		const learned = through.length - TRIP;
		if (learned >= 0) {
			delivered += through[learned];
			waiting += dropped[learned];
		}
		const flight = queued + sum(through.slice(-TRIP)) + sum(dropped.slice(-TRIP));
		const window = (2 * BASE * estimate) / 8;
		const sent = Math.max(0, Math.min(waiting, window - flight, (1.25 * estimate * STEP) / 8));
		waiting -= sent;
		const room = link * ((props.buffer ?? 0.1) + STEP) - queued;
		const kept = Math.min(sent, Math.max(0, room));
		queued += kept;
		const out = Math.min(queued, link * STEP);
		queued -= out;
		through.push(out);
		dropped.push(sent - kept);

		limited = waiting > 0 ? limited + STEP : 0;
		smoothed += (BASE + queued / link - smoothed) * 0.1;
		// Only a sender held back by its window learns: at once when the link shrank, by doubling when it grew.
		const known = props.link(secs) * props.bias;
		if (limited > 0.3 || estimate > known) estimate = Math.min(known, estimate * (1 + STEP));
		if (step % 10 !== 9) continue;
		const outstanding = waiting + queued + sum(through.slice(-TRIP)) + sum(dropped.slice(-TRIP));
		rate = props.raw
			? estimate
			: budget.next({
					at: Instant.ZERO.saturatingAdd(Duration.secs(secs)),
					estimate,
					rtt: Duration.secs(smoothed),
					egress: { delivered, outstanding },
				});
		ticks.push({ secs, budget: rate, estimate, queue: (waiting + queued + sum(dropped.slice(-TRIP))) / link });
	}
	return ticks;
}

function sum(values: number[]): number {
	return values.reduce((a, b) => a + b, 0);
}

function percentile(ticks: Tick[], from: number, to: number, share: number): number {
	const queues = ticks.filter(({ secs }) => secs >= from && secs < to).map(({ queue }) => queue);
	return queues.sort((a, b) => a - b)[Math.floor(queues.length * share)];
}

function mean(ticks: Tick[], from: number, to: number): number {
	const rates = ticks.filter(({ secs }) => secs >= from && secs < to).map(({ budget }) => budget);
	return sum(rates) / rates.length;
}

for (const rate of [250_000, 700_000, 6_000_000, 25_000_000]) {
	for (const [bias, framing] of [
		[0.95, 1.07],
		[1, 1.17],
		[1.2, 1.07],
	]) {
		test(`a ${rate / 1000} kbps uplink estimated at ${bias}x with ${framing}x framing keeps a short queue and most of its rate`, () => {
			const link = () => rate;
			const ticks = simulate({ link, bias, framing, secs: 60 });
			expect(percentile(ticks, 10, 60, 0.5)).toBeLessThan(0.1);
			expect(percentile(ticks, 10, 60, 0.95)).toBeLessThan(0.3);
			expect(mean(ticks, 10, 60)).toBeGreaterThan((rate / framing) * 0.8);
			// Which the raw estimate builds without end.
			const raw = simulate({ link, bias, framing, secs: 60, raw: true });
			expect(percentile(raw, 10, 60, 0.95)).toBeGreaterThan(0.5);
		});
	}
}

for (const [high, low] of [
	[4_000_000, 700_000],
	[2_000_000, 500_000],
	[20_000_000, 3_000_000],
]) {
	test(`an uplink that drops from ${high / 1000} to ${low / 1000} kbps drains, then climbs back`, () => {
		const ticks = simulate({
			link: (secs) => (secs >= 20 && secs < 40 ? low : high),
			bias: 1,
			secs: 70,
		});
		expect(percentile(ticks, 25, 40, 0.5)).toBeLessThan(0.2);
		expect(mean(ticks, 25, 40)).toBeGreaterThan(low * 0.75);
		expect(mean(ticks, 55, 70)).toBeGreaterThan(high * 0.75);
	});
}

for (const trip of [0.02, 0.3, 0.6]) {
	test(`a ${trip * 1000} ms round trip is not a queue on a link with room to spare`, () => {
		const props = { link: () => 20_000_000, bias: 1, secs: 30, trip, ceiling: 3_000_000 };
		for (const { budget } of simulate(props)) expect(budget).toBe(20_000_000);
	});

	test(`a ${trip * 1000} ms round trip still shows the queue behind it`, () => {
		const ticks = simulate({ link: () => 2_000_000, bias: 1, secs: 60, trip });
		expect(percentile(ticks, 10, 60, 0.5)).toBeLessThan(0.15);
		expect(mean(ticks, 10, 60)).toBeGreaterThan(2_000_000 * 0.7);
	});
}
