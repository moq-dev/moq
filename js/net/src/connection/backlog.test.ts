import { expect, test } from "bun:test";
import { Duration, Instant } from "@moq/clock";
import { Signal } from "@moq/signals";
import { Allocator, cut } from "../bandwidth.ts";
import { useManualClock } from "../clock.test-util.ts";
import { Producer as TrackProducer } from "../track.ts";
import { Budget } from "./budget.ts";
import { STEP, Uplink, type Upload } from "./uplink.test-util.ts";

const manual = useManualClock();

/** One group a modelled encoder sent. */
interface Sent {
	stream: Upload;
	at: number;
	/** Where each frame ends in the stream. */
	frames: number[];
	/** When its keyframe was acknowledged. */
	keyed?: number;
	/** When it was given up for a new keyframe. */
	reset?: number;
}

/**
 * Publish 30 fps video beside 64 kbps audio through the real budget, allocator and per-track backlog, as the
 * encoder does: at its grant, holding frames once 250 ms over it, with a keyframe every 2 s of at least
 * `keyframe` bytes, and giving its group up for a keyframe whenever the reservation counts a cut.
 */
async function publish(props: {
	link: (secs: number) => number;
	secs: number;
	keyframe?: number;
	/** Bytes queued at 5 s on a stream that yields to the video. */
	other?: number;
	/** Whether the encoder follows the reservation's cuts (default true). */
	resets?: boolean;
	/** The most the video reserves (default 1.8 Mbps). */
	ceiling?: number;
	/** The transport's estimate as a multiple of the link it opened on (default 1). */
	overestimate?: number;
}) {
	using _clock = manual();
	const { link, secs, keyframe = 0, other, resets = true, ceiling = 1_800_000 } = props;
	const start = link(0) * (props.overestimate ?? 1);
	const uplink = new Uplink({ trip: Duration.millis(80), estimate: start, buffer: Duration.millis(500) });
	const budget = new Budget();
	const estimate = new Signal<number | undefined>(start);
	const allocator = new Allocator(estimate);
	const audio = new TrackProducer("audio", { priority: 80 });
	const video = new TrackProducer("video", { priority: 60 });
	const readers = [audio.subscribe(), video.subscribe()];
	const voice = allocator.reserve(audio.demand(), 64_000);
	const share = allocator.reserve(video.demand(), ceiling);
	const sound = uplink.open(Number.POSITIVE_INFINITY, { track: audio.demand(), group: 0n });

	const groups: Sent[] = [];
	const rates: number[] = [];
	const painted: number[] = [];
	const step = STEP.asSecs();
	let open: Sent | undefined;
	let over = 0;
	let cuts = 0;
	try {
		for (let i = 1; i * step < secs; i++) {
			const at = i * step;
			if (other && i === 500) uplink.open(0).write(other);
			if (i % 2 === 0) sound.write(160);
			if (Math.floor(at * 30) !== Math.floor((at - step) * 30)) {
				const grant = (share.peek() ?? 0) / 8;
				over = Math.max(0, over - grant / 30);
				if (grant > 0 && over < grant / 4) {
					const key = !open || at - open.at >= 2;
					if (key) {
						open?.stream.finish();
						const track = video.demand();
						open = { stream: uplink.open(i, { track, group: BigInt(i) }), at, frames: [] };
						groups.push(open);
					}
					const bytes = Math.round(
						key ? Math.max(keyframe, grant * 0.19) : Math.max(80, (grant / 30) * 0.85),
					);
					open?.stream.write(bytes);
					if (key && open) open.stream.head = bytes;
					open?.frames.push(open.stream.written);
					over += bytes;
				}
			}
			uplink.step(link(at));
			for (const group of groups) {
				const { stream, frames } = group;
				if (stream.head !== undefined && stream.acknowledged >= stream.head) group.keyed ??= at;
				while (frames.length > 0 && frames[0] <= stream.acknowledged) {
					frames.shift();
					painted.push(at);
				}
			}
			if (i % 10 !== 0) continue;
			const reading = await uplink.reading(Instant.ZERO.saturatingAdd(Duration.secs(at)));
			const rate = budget.next(reading);
			rates.push(rate);
			estimate.set(rate);
			if (budget.limit !== undefined) cut(allocator, { limit: budget.limit, tracks: reading.egress.tracks });
			if (share.cuts.peek() === cuts) continue;
			cuts = share.cuts.peek();
			if (!resets || !open) continue;
			open.stream.reset();
			open.reset = at;
			open = undefined;
			over = 0;
		}
	} finally {
		voice.close();
		share.close();
		allocator.close();
		for (const reader of readers) reader.close();
		audio.close();
		video.close();
	}
	painted.push(secs);
	/** The longest gap between painted frames after `from`. */
	const freeze = (from: number) =>
		painted.reduce((gap, at, index) => (at > from ? Math.max(gap, at - (painted[index - 1] ?? 0)) : gap), 0);
	return { groups, rates, freeze, resets: groups.filter(({ reset }) => reset !== undefined) };
}

/** The drop's phase within a 2 s group decides what is queued as it hits. */
const PHASES = [10.1, 10.4, 10.7, 11, 11.3, 11.6, 11.9];

for (const [low, keyframe] of [
	[500_000, 12_000],
	[500_000, 30_000],
	[250_000, 30_000],
])
	test(`a drop to ${low / 1000} kbps with ${keyframe / 1000} KB keyframes freezes less for giving up its backlog`, async () => {
		const freezes = { kept: [] as number[], reset: [] as number[] };
		for (const drop of PHASES) {
			const props = { link: (secs: number) => (secs < drop ? 2_000_000 : low), secs: 26, keyframe };
			freezes.kept.push((await publish({ ...props, resets: false })).freeze(drop));
			const { freeze, groups, rates, resets } = await publish(props);
			freezes.reset.push(freeze(drop));

			const after = resets.filter(({ reset = 0 }) => reset > drop);
			expect(after.length).toBeGreaterThan(0);
			expect(after.length).toBeLessThanOrEqual(2);
			for (const group of after) {
				// The keyframe that replaces it reaches the peer before anything gives that one up.
				const { keyed, reset } = groups[groups.indexOf(group) + 1];
				expect(keyed).toBeDefined();
				if (reset !== undefined) expect(reset).toBeGreaterThanOrEqual(keyed ?? reset);
			}
			// The last 5 s use most of the new link.
			expect(rates.slice(-50).reduce((sum, rate) => sum + rate) / 50).toBeGreaterThan(low / 2);
		}
		const median = (secs: number[]) => secs.toSorted((a, b) => a - b)[3];
		expect(median(freezes.reset)).toBeLessThan(median(freezes.kept));
		expect(Math.max(...freezes.reset)).toBeLessThan(Math.max(...freezes.kept));
	});

test("a 250 kbps uplink delivers every 30 KB keyframe, however long it queues", async () => {
	const { groups, resets } = await publish({ link: () => 250_000, secs: 40, keyframe: 30_000 });
	expect(resets).toEqual([]);
	expect(groups.length).toBeGreaterThan(15);
	// The last may still be crossing as the run ends.
	for (const { keyed } of groups.slice(0, -1)) expect(keyed).toBeDefined();
});

for (const ceiling of [1_200_000, 1_500_000])
	for (const overestimate of [0.95, 1, 1.055, 1.2])
		test(`${ceiling / 1000} kbps video on a 2 Mbps uplink estimated at ${overestimate}x plays through 1 MB queued on another track`, async () => {
			const props = { link: () => 2_000_000, secs: 30, ceiling, overestimate };
			const alone = await publish(props);
			const beside = await publish({ ...props, other: 1_000_000 });
			// The other track's bytes do cut the budget.
			expect(Math.min(...alone.rates)).toBeGreaterThan(1_500_000);
			expect(Math.min(...beside.rates)).toBeLessThan(ceiling);
			expect(beside.resets).toEqual([]);
			expect(beside.freeze(1)).toBeLessThan(0.25);
		});
