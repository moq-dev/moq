import { expect, onTestFinished, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Hang from "@moq/hang";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import { EchoBandwidth, estimate } from "./echo-bandwidth.ts";

test("viewer estimate uses transport and playout signals", () => {
	const previous = Hang.Echo.SnapshotSchema.parse({
		transport: { rate: 4_000_000, uptime: 1000, lostBytes: 0, sentBytes: 1_000 },
		renditions: { video: {} },
	});
	const current = Hang.Echo.SnapshotSchema.parse({
		transport: { rate: 4_000_000, uptime: 2000, rtt: 350, lostBytes: 30, sentBytes: 2_000 },
		renditions: { video: { stalls: 1 } },
	});
	expect(estimate(current, previous, 4_000_000)).toBe(3_000_000);
});

test("viewer playout feedback still caps when the latest rate is unavailable", () => {
	const previous = Hang.Echo.SnapshotSchema.parse({
		transport: { rate: 4_000_000, uptime: 1000 },
		renditions: { video: { stalled: 0 } },
	});
	const current = Hang.Echo.SnapshotSchema.parse({
		transport: { lostPackets: 1, uptime: 2000 },
		renditions: { video: { stalled: 10 } },
	});
	expect(estimate(current, previous, 4_000_000)).toBe(3_000_000);
});

test("echo consumer follows feedback lifecycle", async () => {
	const clock = new Manual();
	onTestFinished(clock.install().close);
	const origin = new Moq.Origin.Producer();
	const name = Moq.Path.from("room");
	const feedbackPath = Moq.Path.from("room/echo.echo");
	const feedbackRoute = origin.route(feedbackPath, { hidden: true });
	const feedbackTrack = feedbackRoute.broadcast.createTrack(Hang.Echo.TRACK);
	if (!feedbackTrack) throw new Error("feedback track was not created");
	const snapshots = new Json.Snapshot.Producer({ track: feedbackTrack });
	const echo = new EchoBandwidth(origin, name);
	onTestFinished(() => {
		echo.close();
		origin.close();
	});
	feedbackRoute.announce();
	const probe = new Moq.Broadcast.Producer().createTrack("probe");
	if (!probe) throw new Error("probe track was not created");
	const reservation = echo.allocator.reserve(probe.demand(), 10_000_000);
	onTestFinished(() => reservation.close());
	await clock.advance(Duration.millis(731));
	snapshots.update({ transport: { rate: 1_000_000 } }, Moq.Time.Timestamp.unscaled(0n));
	await yieldNow();
	expect(reservation.peek()).toBe(1_000_000);
	const second = origin.route(Moq.Path.from("room/other.echo"));
	await yieldNow();
	expect(reservation.peek()).toBeUndefined();
	second.close();
	await yieldNow();
	expect(reservation.peek()).toBe(1_000_000);
	await clock.advance(Duration.millis(873));
	snapshots.update({ transport: { rate: 2_000_000 } }, Moq.Time.Timestamp.unscaled(1n));
	await yieldNow();
	await clock.advance(Duration.secs(1));
	for (const [key, rtt, expected] of [
		[2n, 350, 1_500_000],
		[3n, 800, 1_000_000],
		[4n, 0, 2_000_000],
	] as const) {
		snapshots.update({ transport: { rtt } }, Moq.Time.Timestamp.unscaled(key));
		await yieldNow();
		expect(reservation.peek()).toBe(expected);
	}
	await clock.advance(Duration.millis(3999));
	expect(reservation.peek()).toBe(2_000_000);
	await clock.advance(Duration.millis(1));
	expect(reservation.peek()).toBeUndefined();
	feedbackTrack.finish();
	feedbackRoute.close();
	const replacement = origin.route(feedbackPath);
	const track = replacement.broadcast.createTrack(Hang.Echo.TRACK);
	if (!track) throw new Error("replacement track was not created");
	const fresh = new Json.Snapshot.Producer({ track });
	fresh.update({ transport: { rate: 500_000 } }, Moq.Time.Timestamp.unscaled(0n));
	await yieldNow();
	expect(reservation.peek()).toBe(500_000);
	replacement.close();
	await yieldNow();
	expect(reservation.peek()).toBeUndefined();
});
