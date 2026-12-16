import { expect } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { DEFAULT_EXPIRY } from "./cache.ts";
import { defined } from "./defined.test-util.ts";
import { withMax } from "./subscription.test-util.ts";
import { type Timescale, Timestamp } from "./time.ts";
import { type FillGroups, Producer } from "./track.ts";

/** Reclaim group 2 after two reads and check the responder delivers exactly its remaining frames. */
export async function checkFlight(
	serve: (fill: FillGroups, track: Producer) => void | Promise<void>,
	timescale?: Timescale,
): Promise<void> {
	const clock = new Manual();
	const installed = clock.install();
	const track = new Producer("data", { maxAge: null, timescale });
	const requests = track.requests();
	const reader = track.subscribe(withMax({ ranges: [{ start: 2n }], delay: { max: null } }));
	try {
		const frame = (index: number) => ({
			payload: new TextEncoder().encode(`c${index}`),
			timestamp: timescale ? Timestamp.fromMillis(2) : Timestamp.unscaled(2n),
		});
		const group = requests.createGroup(frame(0));
		for (let i = 1; i < 5; i++) group.writeFrame(frame(i));
		group.finish();
		const held = defined(await reader.recvGroup());
		await held.readFrame();
		await held.readFrame();
		clock.jump(DEFAULT_EXPIRY.saturatingAdd(Duration.millis(200)));
		requests.createGroup({
			payload: new Uint8Array(),
			timestamp: timescale ? Timestamp.fromMillis(20) : Timestamp.unscaled(20n),
		});
		const next = held.readFrameIndex();
		const fill = defined(await requests.requestedFill());
		expect(fill.frameStart(2n)).toBe(2);
		await serve(fill, track);
		fill.close();
		for (const index of [2, 3, 4]) {
			const got = defined(await (index === 2 ? next : held.readFrameIndex()));
			expect([got.index, new TextDecoder().decode(got.payload)]).toEqual([index, `c${index}`]);
		}
		expect(await held.readFrame()).toBeUndefined();
	} finally {
		reader.close();
		requests.close();
		track.close();
		installed.close();
	}
}
