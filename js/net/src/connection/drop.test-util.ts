import { Duration, Instant } from "@moq/clock";
import type { Delivery } from "../egress.ts";
import type { Reading } from "./budget.ts";
import { holding, STEP, Uplink, type Upload } from "./uplink.test-util.ts";

/**
 * Chromium's readings as `cellular-step` dropped its uplink from 2 Mbps to 500 kbps, from a second before:
 * the milliseconds since the last one, the estimate in kbps, the round trip in milliseconds, the bytes
 * acknowledged since the last one, and the bytes still owed.
 */
const DROP = [
	[100, 2109, 84, 23356, 31673],
	[102, 2109, 84, 23607, 29429],
	[99, 2109, 101, 20942, 36072],
	[100, 2109, 122, 24192, 40205],
	[102, 2109, 127, 23348, 33639],
	[101, 2110, 158, 24238, 47244],
	[100, 2110, 152, 22848, 42798],
	[100, 2110, 188, 20528, 42204],
	[100, 2110, 182, 23588, 36633],
	[101, 2109, 157, 24589, 25867],
	[100, 2110, 148, 16415, 63323],
	[101, 2110, 163, 7296, 62788],
	[100, 2110, 212, 5885, 120050],
	[102, 2110, 242, 4864, 126264],
	[100, 2110, 283, 4864, 129241],
	[101, 2110, 390, 5746, 128382],
	[100, 2110, 472, 393, 86345],
	[101, 2110, 494, 358, 90859],
	[100, 2110, 506, 1219, 99269],
	[101, 2110, 503, 463, 102736],
	[100, 2110, 504, 219, 102921],
	[103, 2110, 514, 115, 106838],
	[101, 2110, 513, 1522, 105791],
	[99, 2110, 519, 2436, 103727],
	[100, 2110, 518, 301, 103918],
	[102, 2110, 515, 490, 108891],
	[98, 2110, 516, 303, 108987],
	[100, 2110, 513, 195, 109188],
	[100, 2110, 513, 2758, 106865],
	[102, 2110, 487, 943, 106405],
	[99, 2110, 491, 153, 106712],
	[101, 1477, 433, 5025, 102092],
	[100, 1477, 395, 7291, 95195],
	[100, 1477, 366, 39338, 63718],
	[105, 1477, 361, 21226, 49471],
	[98, 1477, 343, 8506, 48732],
	[100, 1477, 328, 4868, 50517],
	[100, 1477, 313, 8280, 48596],
	[100, 1477, 306, 2499, 42762],
	[103, 1477, 300, 7203, 43343],
	[107, 1477, 294, 6046, 44150],
	[96, 1477, 288, 4861, 47688],
	[105, 1477, 282, 7274, 43334],
	[96, 1477, 280, 4843, 42185],
	[100, 1477, 283, 4839, 40991],
	[100, 1477, 285, 7280, 37147],
	[102, 1477, 284, 6063, 33871],
	[100, 1477, 280, 4842, 31964],
	[100, 1477, 276, 7280, 27939],
	[101, 1477, 275, 4836, 25772],
	[100, 1477, 279, 4846, 24333],
	[100, 1477, 283, 7275, 20426],
	[100, 1477, 284, 4853, 18871],
	[100, 1477, 286, 7273, 17818],
	[101, 1477, 287, 4853, 15329],
	[100, 1477, 287, 6745, 11384],
	[100, 1477, 286, 4855, 10102],
	[100, 1477, 244, 6529, 6119],
	[101, 1477, 195, 4679, 5386],
	[100, 1477, 147, 4111, 3382],
	[100, 1477, 67, 4447, 6313],
	[100, 1477, 79, 6313, 6498],
	[100, 1477, 96, 4237, 7245],
	[101, 1477, 113, 5709, 8337],
	[100, 2110, 124, 5962, 6797],
	[100, 2110, 137, 4783, 8078],
];

/** The trace as {@link Budget} reads it, with what each reading had newly acknowledged. */
export const readings: (Required<Reading> & { acknowledged: number })[] = [];
let at = Instant.ZERO;
let delivered = 0;
for (const [ms, kbps, rtt, acknowledged, outstanding] of DROP) {
	at = at.saturatingAdd(Duration.millis(ms));
	delivered += acknowledged;
	readings.push({
		at,
		estimate: kbps * 1000,
		rtt: Duration.millis(rtt),
		egress: { delivered, outstanding },
		acknowledged,
	});
}

/** The tick whose round trip alone swells past the queue target, with the link still at 2 Mbps. */
export const SWELL = 7;

/** The first tick whose owed bytes stood for a whole window, once the link dropped. */
export const CUT = 15;

/** The link the trace drops to. */
const LOW = 500_000;

/**
 * What the bottleneck held at the cut, by the same bench's own count, which no reset takes back. It was
 * dropping packets by then, so this is also the most it holds.
 */
const STANDING = 33_000;

/**
 * The traced drop as the streams of a page live through it: they owe the trace's bytes until one is reset,
 * which the trace never did. From there on, a modelled 500 kbps link carries what replaces them, behind what
 * already stands on the path.
 */
export class Drop {
	readonly uplink = new Uplink({
		trip: Duration.millis(84),
		estimate: 2_110_000,
		buffer: holding(STANDING, LOW),
		rtt: readings[CUT].rtt,
	});
	#tick = 0;
	#modelled = false;

	/** Take the next reading, `owing` naming the streams that share the traced bytes, by how much. */
	async next(owing: readonly { stream: Upload; share: number }[]): Promise<Reading & { egress: Delivery }> {
		const { at, estimate, rtt, egress: traced, acknowledged } = readings[this.#tick++];
		if (!this.#modelled && owing.some(({ stream }) => stream.over === "reset")) {
			this.#modelled = true;
			this.uplink.strand(STANDING);
		}
		if (this.#modelled) {
			for (let steps = Math.round(0.1 / STEP.asSecs()); steps > 0; steps--) this.uplink.step(LOW);
			return this.uplink.reading(at);
		}
		for (const { stream, share } of owing) {
			stream.acknowledged += acknowledged * share;
			stream.written = stream.acknowledged + traced.outstanding * share;
		}
		return { ...(await this.uplink.reading(at)), estimate, rtt };
	}
}
