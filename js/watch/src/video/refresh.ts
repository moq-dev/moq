import { Duration } from "@moq/clock";
import type { Effect, Signal } from "@moq/signals";

// Callback intervals to measure per burst: enough that a median ignores a few janky frames.
const SAMPLES = 9;

// How often to measure again while playing, to follow a window moved to another display or a
// display that changed its rate.
const PERIOD = Duration.secs(5);

// Intervals a display plausibly refreshes at, in milliseconds (20 to 500 Hz). Anything else is a
// repeated callback, a stall, or a throttled page.
const PLAUSIBLE = { min: 2, max: 50 };

// How far a new measurement may differ before it replaces the last. Callback timestamps are rounded,
// and every change wakes the parked pictures, so follow a change of rate and not the rounding.
const TOLERANCE = 0.1;

// How many refreshes pass between drawing a picture and it showing. The compositor takes it at the
// next refresh, half an interval away on average, and the display shows it one refresh later.
const REFRESHES = 1.5;

/**
 * Keep `lead` at how long a picture drawn now takes to show on this display, measured from animation
 * callbacks in short bursts. The caller runs it only while the page is visible, since a hidden one
 * throttles its callbacks. The last measurement stands afterwards, and without animation callbacks,
 * as in some workers, the lead is left alone.
 */
export function measureLead(effect: Effect, lead: Signal<Duration>): void {
	if (typeof requestAnimationFrame === "undefined") return;

	const measure = (burst: Effect) => {
		const intervals: number[] = [];
		let previous: number | undefined;
		// Counts callbacks rather than plausible intervals, so a burst ends even on a throttled page.
		let left = SAMPLES;
		const sample = (at: number) => {
			if (previous !== undefined) {
				const interval = at - previous;
				if (interval >= PLAUSIBLE.min && interval <= PLAUSIBLE.max) intervals.push(interval);
				left--;
			}
			previous = at;
			if (left > 0) {
				burst.animate(sample);
				return;
			}
			// Mostly implausible, so the page is stalled or throttled rather than showing its refresh.
			if (intervals.length <= SAMPLES / 2) return;
			intervals.sort((a, b) => a - b);
			const next = intervals[intervals.length >> 1] * REFRESHES;
			const current = lead.peek().asMillis();
			if (Math.abs(next - current) > current * TOLERANCE) lead.set(Duration.millis(next));
		};
		burst.animate(sample);
	};

	let stop = effect.run(measure);
	effect.interval(() => {
		stop();
		stop = effect.run(measure);
	}, PERIOD);
}
