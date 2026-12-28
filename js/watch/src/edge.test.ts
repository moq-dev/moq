import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Origin, Path, Time } from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { fixture } from "../../net/src/fixture.test-util.ts";
import { defined } from "./defined.test-util.ts";
import { type Edge, watchEdge } from "./edge.ts";

const frame = (at: number) => ({ payload: new Uint8Array(1), timestamp: Time.Timestamp.fromMillis(at) });

async function follow(run: (ctx: Awaited<ReturnType<typeof open>>) => Promise<void>) {
	const { scope, clock } = fixture();
	using _ = scope;
	await run(await open(clock));
}

async function open(clock: ReturnType<typeof fixture>["clock"]) {
	const { broadcast } = new Origin.Producer().route(Path.from("edge"));
	const track = defined(broadcast.createTrack("hd", { timescale: Time.Timescale.MILLI, maxAge: null }));
	const edge = new Signal<Edge>({ final: false });
	const seen: (number | undefined)[] = [];
	edge.subscribe(({ at }) => seen.push(at?.asMillis()));
	const join = () => {
		const effect = new Effect();
		watchEdge(effect, broadcast.consume().meta("hd"), 0, edge);
		return effect;
	};
	return { track, edge, seen, join, settle: () => clock.advance(Duration.ZERO) };
}

test("the live edge is what the track publishes after the join, never the newest group's start", async () => {
	await follow(async ({ track, edge, seen, join, settle }) => {
		const group = track.appendGroup(frame(1000));
		for (const at of [1040, 1080]) group.writeFrame(frame(at));
		const effect = join();
		await settle();
		// Nothing says yet whether this is live or a recording's end.
		expect(edge.peek()).toEqual({ final: false });
		group.writeFrame(frame(1120));
		await settle();
		group.finish();
		track.appendGroup(frame(2000)).finish();
		await settle();
		expect(seen).toEqual([1120, 2000]);
		expect(edge.peek().final).toBe(false);
		effect.close();
	});
});

test("a finished track only ever reports its last frame, as its end", async () => {
	await follow(async ({ track, edge, seen, join, settle }) => {
		const group = track.appendGroup(frame(1000));
		group.writeFrame(frame(1040));
		group.finish();
		track.finish();
		const effect = join();
		await settle();
		expect(seen).toEqual([1040]);
		expect(edge.peek().final).toBe(true);
		effect.close();
	});
});
