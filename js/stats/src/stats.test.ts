import { expect, onTestFinished, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Json from "@moq/json";
import { type Broadcast, Origin, Path, Time } from "@moq/net";
import { defined } from "./defined.test-util.ts";
import {
	bucketTrack,
	Consumer,
	Nodes,
	OutcomeSchema,
	outcomesTrack,
	PresenceSchema,
	parseBucketTrack,
	parseNodePath,
	prefixTrack,
	presenceTrack,
	TrafficSchema,
	UsageSchema,
} from "./index.ts";

test("rejects ambiguous epochs and invalid counters", () => {
	for (const epoch of ["", "a/b"]) expect(() => bucketTrack("my-bucket", epoch)).toThrow();
	expect(TrafficSchema.parse({ bytes: 2 ** 60 }).bytes).toBe(2 ** 60);
	for (const bytes of [-1, 0.5, Infinity]) expect(TrafficSchema.safeParse({ bytes }).success).toBe(false);
});

// A scale-less snapshot write names the group it opens; keys only have to increase.
let keys = 0n;
const key = () => Time.Timestamp.unscaled(keys++);

function publish(broadcast: Broadcast.Producer, name: string) {
	return new Json.Snapshot.Producer<unknown>({ track: defined(broadcast.createTrack(name)) });
}

test("discovers each node under the prefix", async () => {
	const origin = new Origin.Producer();
	const nodes = new Nodes(origin.consume());
	const a = origin.route(Path.from(".stats/node/a"));
	origin.route(Path.from(".stats/node/b/1"));
	origin.route(Path.from(".stats/cluster/c"));

	const seen = [await nodes.next(), await nodes.next()].map((e) => [String(e?.node), e?.active]);
	expect(seen.sort()).toEqual([
		["a", true],
		["b/1", true],
	]);

	a.close();
	expect(await nodes.next()).toMatchObject({ node: "a", active: false });
	nodes.close();
	origin.close();
});

test("a bucket follows the listing to each new run", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Origin.Producer();
	const broadcast = origin.route(Path.from(".stats/node/a")).broadcast;
	const bucket = new Consumer(broadcast.consume()).bucket("");

	const first = publish(broadcast, "bucket.e1.json");
	first.update({ epoch: "e1", tiers: { "": { paths: { cam: { publisher: { bytes: 5 } } } } } }, key());
	const update = await bucket.next();
	if (update?.kind !== "frame") throw new Error("expected a frame");
	expect(update.frame.epoch).toBe("e1");
	// Missing counters read as zero.
	expect(update.frame.tiers[""]?.paths.cam?.publisher).toMatchObject({ bytes: 5, frames: 0, stale: { bytes: 0 } });

	// A merge-patch delta lands on the snapshot.
	first.update({ epoch: "e1", tiers: { "": { paths: { cam: { publisher: { bytes: 9 } } } } } }, key());
	expect(await bucket.next()).toMatchObject({
		kind: "frame",
		frame: { tiers: { "": { paths: { cam: { publisher: { bytes: 9 } } } } } },
	});

	// The next run starts its counters over.
	const second = publish(broadcast, "bucket.e2.json");
	first.finish();
	broadcast.removeTrack("bucket.e1.json");
	second.update({ epoch: "e2", tiers: {} }, key());
	expect(await bucket.next()).toMatchObject({ kind: "frame", frame: { epoch: "e2", tiers: {} } });

	// Another bucket's run is not this one's.
	publish(broadcast, "acme/bucket.e3.json").update({ epoch: "e3" }, key());
	second.finish();
	broadcast.removeTrack("bucket.e2.json");
	expect(await bucket.next()).toEqual({ kind: "ended" });

	const resumed = publish(broadcast, "bucket.e4.json");
	resumed.update({ epoch: "e4" }, key());
	expect(await bucket.next()).toMatchObject({ kind: "frame", frame: { epoch: "e4" } });
	bucket.close();
	expect(await bucket.next()).toBeUndefined();
	origin.close();
});

test("totals, presence, and prefix tracks decode with defaults", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Origin.Producer();
	const broadcast = origin.route(Path.from(".stats/node")).broadcast;
	const consumer = new Consumer(broadcast.consume());

	publish(broadcast, "totals.json").update({ "": { sessions: { sessions_started: 2 } } }, key());
	publish(broadcast, presenceTrack("acme")).update({ gold: {} }, key());
	publish(broadcast, prefixTrack("acme/live")).update({ "": { self: { publisher: { bytes: 3 } } } }, key());

	expect((await consumer.totals().next())?.[""]?.sessions.sessions_started).toBe(2);
	expect((await consumer.presence("acme").next())?.gold?.sessions_failed.transport).toBe(0);
	const prefix = (await consumer.prefix("acme/live").next())?.[""];
	expect(prefix?.self.publisher.bytes).toBe(3);
	expect(prefix?.children).toEqual({});
	origin.close();
});

test("concurrent bucket reads each get a frame", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Origin.Producer();
	const broadcast = origin.route(Path.from(".stats/node/a")).broadcast;
	const bucket = new Consumer(broadcast.consume()).bucket("");
	const run = publish(broadcast, "bucket.e1.json");
	run.update({ epoch: "e1" }, key());

	const first = bucket.next();
	const second = bucket.next();
	expect((await first)?.kind).toBe("frame");
	run.update({ epoch: "e1", tiers: { "": {} } }, key());
	expect(await second).toMatchObject({ kind: "frame", frame: { tiers: { "": {} } } });
	bucket.close();
	origin.close();
});

test("a frame names each counter once and a missing counter reads zero", () => {
	const traffic = TrafficSchema.parse({ announces_started: 3, broadcasts_started: 2, broadcasts_ended: 1 });
	expect(traffic).toMatchObject({
		announces_started: 3,
		announces_ended: 0,
		broadcasts_started: 2,
		broadcasts_ended: 1,
	});
	expect(traffic).not.toHaveProperty("announced");
	expect(PresenceSchema.parse({ sessions_started: 4, sessions_ended: 2 })).toMatchObject({
		sessions_started: 4,
		sessions_ended: 2,
		tracks_peak: 0,
		// A label that never routed sends no `routes`.
		routes: { changed: 0, closed: { other: 0 } },
	});
	expect(PresenceSchema.parse({ tracks_peak: 7 }).tracks_peak).toBe(7);
	// A node that predates a reading leaves it absent, distinct from a measured zero.
	expect(PresenceSchema.parse({}).subscribers).toBeUndefined();
	expect(PresenceSchema.parse({ subscribers: 0 }).subscribers).toBe(0);
	expect(PresenceSchema.parse({ subscribers: 2 }).subscribers).toBe(2);
	expect(PresenceSchema.parse({}).transmitted_bytes).toBeUndefined();
	expect(PresenceSchema.parse({ transmitted_bytes: 0 }).transmitted_bytes).toBe(0);
	// The pre-rename spellings are neither read nor kept.
	expect(PresenceSchema.parse({ sessions: 4, sessions_closed: 2 })).toMatchObject({
		sessions_started: 0,
		sessions_ended: 0,
	});
});

test("ingress timeliness decodes, a missing bucket or counter reading zero", () => {
	const traffic = TrafficSchema.parse({ drift: { "50ms": 900, "2s": 40 }, timestamp_regressions: 2, stalls: 1 });
	expect(traffic.drift).toEqual({
		"50ms": 900,
		"100ms": 0,
		"250ms": 0,
		"500ms": 0,
		"1s": 0,
		"2s": 40,
		"5s": 0,
		inf: 0,
	});
	expect(traffic).toMatchObject({ timestamp_regressions: 2, stalls: 1 });
	expect(TrafficSchema.parse({}).drift.inf).toBe(0);
});

test("a path reads since when each side holds it announced", () => {
	const usage = UsageSchema.parse({
		subscriber: { announces_started: 1 },
		publishers: ["alpha", "beta"],
		announced: { subscriber: 1_735_689_600_000 },
	});
	expect(usage.publishers).toEqual(["alpha", "beta"]);
	expect(usage.announced).toEqual({ subscriber: 1_735_689_600_000 });
	// A relay that predates the field sends none.
	expect(UsageSchema.parse({}).announced).toEqual({});
});

test("track and node names", () => {
	expect(parseBucketTrack("bucket.x.json")).toEqual({ bucket: "", epoch: "x" });
	expect(parseBucketTrack("acme/live/bucket.x.json")).toEqual({ bucket: "acme/live", epoch: "x" });
	for (const name of ["bucket.json", "acme/bucket..json", "/bucket.x.json", "a//bucket.x.json", "acme/totals.json"]) {
		expect(parseBucketTrack(name)).toBeUndefined();
	}

	const node = (path: string) => parseNodePath(Path.from(".stats"), Path.from(path)) as string | undefined;
	expect(node(".stats/node/sjc/1")).toBe("sjc/1");
	expect(node(".stats/node")).toBe("");
	expect(node(".stats/nodes/sjc")).toBeUndefined();
	expect(node(".stats/acme/node/sjc")).toBeUndefined();
	expect(node("other/node/sjc")).toBeUndefined();
});

test("a finished run yields its final frame before it ends", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Origin.Producer();
	const broadcast = origin.route(Path.from(".stats/node/a")).broadcast;
	const bucket = new Consumer(broadcast.consume()).bucket("");
	const run = publish(broadcast, "bucket.e1.json");
	run.update({ epoch: "e1" }, key());
	expect((await bucket.next())?.kind).toBe("frame");

	// The final frame and the listing's `finished` arrive together; the frame must not be lost.
	run.update({ epoch: "e1", tiers: { "": {} } }, key());
	run.finish();
	broadcast.removeTrack("bucket.e1.json");
	// Let the listing report the run finished, so it is ready before the frame is read.
	await yieldNow();
	expect(await bucket.next()).toMatchObject({ kind: "frame", frame: { tiers: { "": {} } } });
	expect(await bucket.next()).toEqual({ kind: "ended" });
	bucket.close();
	origin.close();
});

test("a bucket reader refuses a bucket no track name could carry", () => {
	const origin = new Origin.Producer();
	const consumer = new Consumer(origin.route(Path.from(".stats/node/a")).broadcast.consume());
	for (const bucket of ["/acme", "acme/", "acme//live"]) expect(() => consumer.bucket(bucket)).toThrow();
	consumer.bucket("acme/live").close();
	origin.close();
});

// Mirrors the Rust `outcomes_start_at_the_latest_group_and_skip_none_after`.
test("outcomes start at the latest group and skip none after", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Origin.Producer();
	const broadcast = origin.route(Path.from(".stats/node/a")).broadcast;
	const track = defined(
		broadcast.createTrack("acme/outcomes.json", { timescale: Time.Timescale.MILLI, maxAge: null }),
	);
	const publish = (at: number) => {
		const payload = new Json.Stream.Encoder().encode({ type: "refused", at, reason: "forbidden", endpoint: null });
		track.appendGroup({ timestamp: Time.Timestamp.fromMillis(at), payload }).finish();
	};
	for (const retained of [0, 1000, 2000]) publish(retained);
	const reader = new Consumer(broadcast.consume()).outcomes("acme");
	expect(await reader.next()).toMatchObject({ at: 2000 });
	const later = [3000, 4000, 5000, 60_000];
	for (const at of later) publish(at);
	for (const at of later) expect(await reader.next()).toMatchObject({ at });
	const pending = reader.next();
	reader.close();
	expect(await pending).toBeUndefined();

	// Closed before the track names a group.
	const empty = new Consumer(broadcast.consume()).outcomes("empty");
	defined(broadcast.createTrack("empty/outcomes.json"));
	const waiting = empty.next();
	empty.close();
	expect(await waiting).toBeUndefined();
	origin.close();
});

test("outcomes preserve distinct records across groups", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Origin.Producer();
	const broadcast = origin.route(Path.from(".stats/node/a")).broadcast;
	expect(outcomesTrack("")).toBe("outcomes.json");
	const track = defined(broadcast.createTrack("team/outcomes.json"));
	const reader = new Consumer(broadcast.consume()).outcomes("team");
	const encoder = new Json.Stream.Encoder();
	const events: unknown[] = await Bun.file(new URL("../../../rs/moq-stats/outcomes.json", import.meta.url)).json();
	for (const [reason, read] of [
		["limit", "limit"],
		["future", "refused"],
	]) {
		const record = { type: "refused", at: 0, endpoint: null, reason };
		track.appendGroup({ timestamp: key(), payload: encoder.encode(record) }).finish();
		expect(await reader.next()).toEqual({ ...record, reason: read } as never);
	}
	for (const [reason, read] of [
		["protocol_violation", "protocol_violation"],
		["unauthorized", "unauthorized"],
		["too_many_requests", "too_many_requests"],
		["future", "application"],
	]) {
		const record = { type: "failed", at: 0, endpoint: null, duration_ms: 1, reason };
		track.appendGroup({ timestamp: key(), payload: encoder.encode(record) }).finish();
		expect(await reader.next()).toEqual({ ...record, reason: read } as never);
	}
	for (const event of events) {
		const group = track.appendGroup({ timestamp: key(), payload: encoder.encode(event) });
		group.finish();
		expect(event).toEqual(await reader.next());
	}
	expect(OutcomeSchema.safeParse({ type: "failed", at: 0, reason: "transport", endpoint: null }).success).toBe(false);
	const reasonless = { type: "failed", at: 0, endpoint: null, duration_ms: 1 };
	expect(OutcomeSchema.safeParse(reasonless).success).toBe(false);
	// A relay from before a kind existed omits its counter.
	const failed = { idle_timeout: 1, transport: 0, application: 2, expired: 0 };
	expect(OutcomeSchema.parse({ type: "summary", at: 0, refused: {}, failed })).toMatchObject({
		failed: { ...failed, protocol_violation: 0, unauthorized: 0, too_many_requests: 0 },
	});
	reader.close();
	origin.close();
});

test("a slow bucket reader drains the active run before switching or reporting listing failure", async () => {
	onTestFinished(new Manual().install().close);
	const origin = new Origin.Producer();
	const broadcast = origin.route(Path.from(".stats/node/a")).broadcast;
	const consumer = broadcast.consume();
	const tracks = consumer.tracks();
	consumer.tracks = () => tracks;
	const bucket = new Consumer(consumer).bucket("");
	const first = publish(broadcast, "bucket.one.json");
	first.update({ epoch: "one" }, key());
	expect(await bucket.next()).toMatchObject({ kind: "frame", frame: { epoch: "one" } });

	// Unlisting leaves the subscription open for the final counters.
	broadcast.removeTrack("bucket.one.json");
	const pending = bucket.next();
	const skipped = publish(broadcast, "bucket.two.json");
	skipped.update({ epoch: "two" }, key());
	await yieldNow();
	skipped.finish();
	broadcast.removeTrack("bucket.two.json");
	const live = publish(broadcast, "bucket.three.json");
	live.update({ epoch: "three" }, key());
	first.update({ epoch: "one", tiers: { "": {} } }, key());
	first.finish();
	expect(await pending).toMatchObject({ kind: "frame", frame: { epoch: "one", tiers: { "": {} } } });
	expect(await bucket.next()).toMatchObject({ kind: "frame", frame: { epoch: "three" } });

	const failure = new Error("listing failed");
	tracks.next = async () => {
		throw failure;
	};
	live.update({ epoch: "three", tiers: { "": {} } }, key());
	live.finish();
	expect(await bucket.next()).toMatchObject({ kind: "frame", frame: { epoch: "three", tiers: { "": {} } } });
	await expect(bucket.next()).rejects.toBe(failure);
	expect(await bucket.next()).toBeUndefined();
	origin.close();
});

test("keeps viewer lag and drops only when the sender reports them", () => {
	const dropped = { bytes: 7, frames: 1, groups: 1, datagrams: 0 };
	const reported = TrafficSchema.parse({ lag: { "100ms": 9, inf: 3 }, dropped });
	expect(reported).toMatchObject({ lag: { "50ms": 0, "100ms": 9, inf: 3 }, dropped });
	const unsupported = TrafficSchema.parse({});
	expect(unsupported).not.toHaveProperty("lag");
	expect(unsupported).not.toHaveProperty("dropped");
	expect(unsupported.stale).toEqual({ bytes: 0, frames: 0, groups: 0 });
	expect(TrafficSchema.safeParse({ lag: { inf: -1 } }).success).toBe(false);
});
