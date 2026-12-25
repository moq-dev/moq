/**
 * moq-lite-07 delivery interop: one publisher and one subscriber session through the relay.
 *
 * The scenario, its step lines, every range's parameters, and the expected listing match `test/interop/clients/rust/lite07.rs`,
 * which documents them; keep the two in step.
 *
 *     lite07.ts publish|subscribe URL BROADCAST
 *
 * @module
 */
import assert from "node:assert/strict";
import { createInterface } from "node:readline";
import { Duration } from "@moq/clock";
import * as Moq from "@moq/net";
import { install } from "@moq/web-transport";

install();
console.debug = console.error;
console.info = console.error;

const VERSION = "moq-lite-07";
// Each group's span, and the spacing of its frames.
const SPAN = 1000n;
const FRAMES = [0n, 250n, 500n, 750n];
// The groups written before any subscriber, the retracted one, and the track's end.
const HISTORY = [0n, 1000n, 2000n, 3000n, 4000n, 5000n, 7000n];
const RETRACTED = 6000n;
const LATEST = 7000n;
const LIVE = 8000n;
const REFRESHED = 9000n;
const END = 10000n;
// The listing every subscriber must see, sorted.
const LISTING = [
	"datagrams clock priority=2 timescale=1000",
	"track clock priority=3 timescale=1000 max_age=none refresh=1000/0 compression=none",
	"track spare priority=1 timescale=none max_age=500 refresh=none/none compression=deflate",
];

const [role, url, path] = process.argv.slice(2);
assert(url && path && ["publish", "subscribe"].includes(role), "usage: lite07.ts publish|subscribe URL BROADCAST");

const at = (ms: bigint) => Moq.Time.Timestamp.fromMillis(Number(ms));
const text = (value: bigint) => new TextEncoder().encode(value.toString());

/** Append the group starting at `start` with all its frames, leaving it open. */
function write(track: Moq.Track.Producer, start: bigint): Moq.Group.Producer {
	const group = track.appendGroup({ payload: text(start), timestamp: at(start) });
	for (const offset of FRAMES.slice(1))
		group.writeFrame({ payload: text(start + offset), timestamp: at(start + offset) });
	return group;
}

/** Append the group starting at `start`, ending it at the next second. */
function append(track: Moq.Track.Producer, start: bigint) {
	write(track, start).finishAt(start + SPAN);
}

/** Read one whole group, checking every frame's timestamp and payload, and release it. */
async function read(group: Moq.Group.Consumer): Promise<bigint> {
	try {
		const start = group.start;
		assert.equal(start % SPAN, 0n, `group ${start} is not on a second`);
		for (const offset of FRAMES) {
			const want = start + offset;
			const frame = await group.readFrame();
			assert(frame, `short group ${start}`);
			assert.equal(frame.timestamp.scale, Moq.Time.Timescale.MILLI, `frame ${want} lost its timescale`);
			assert.equal(BigInt(frame.timestamp.value), want, `frame ${want} stamped ${frame.timestamp.value}`);
			assert.equal(new TextDecoder().decode(frame.payload), want.toString(), `wrong payload at ${want}`);
		}
		assert.equal(await group.readFrame(), undefined, `extra frame in group ${start}`);
		return start;
	} finally {
		group.close();
	}
}

/** The next group a subscription delivers, read whole. */
async function next(track: Moq.Track.Subscriber, why: string): Promise<bigint> {
	const group = await track.recvGroup();
	assert(group, why);
	return read(group);
}

/** Read every group a bounded subscription delivers, until it ends. */
async function drain(track: Moq.Track.Subscriber): Promise<bigint[]> {
	const seen: bigint[] = [];
	try {
		for (let group = await track.recvGroup(); group; group = await track.recvGroup()) {
			const start = await read(group);
			assert(!seen.includes(start), `group ${start} delivered twice`);
			seen.push(start);
		}
	} finally {
		track.close();
	}
	return seen.sort((a, b) => (a < b ? -1 : 1));
}

function describe(event: Moq.Broadcast.TracksEvent & { kind: "added" }): string {
	const opt = (value: unknown) => (value === null || value === undefined ? "none" : String(value));
	if (event.type === "datagrams")
		return `datagrams ${event.name} priority=${event.info.priority} timescale=${opt(event.info.timescale)}`;
	const info = event.info;
	return [
		`track ${event.name}`,
		`priority=${info.priority}`,
		`timescale=${opt(info.timescale)}`,
		`max_age=${opt(info.maxAge?.asMillis())}`,
		`refresh=${opt(info.refresh.ratio)}/${opt(info.refresh.interval?.asMillis())}`,
		`compression=${info.compression}`,
	].join(" ");
}

/** The next listing change, as `<event> <kind> <name>`. */
async function change(tracks: Moq.Broadcast.Tracks): Promise<string> {
	const event = await tracks.next();
	assert(event, "listing ended");
	assert(event.kind === "removed" || event.kind === "finished", `unexpected listing event: ${event.kind}`);
	return `${event.kind} ${event.type} ${event.name}`;
}

const origin = new Moq.Origin.Producer();
const connection = await Moq.Connection.connect({
	url: new URL(url),
	websocket: { enabled: false },
	versions: [VERSION],
	...(role === "publish" ? { publish: origin.consume() } : { consume: origin }),
});

async function publish() {
	const route = origin.route(Moq.Path.from(path), { hidden: true });
	const broadcast = route.broadcast;
	const track = broadcast.createTrack("clock", {
		timescale: Moq.Time.Timescale.MILLI,
		priority: 3,
		maxAge: null,
		// A ratio no join reaches, so only an explicit refresh asks, at once.
		refresh: { ratio: 1000, interval: Duration.ZERO },
	});
	assert(track, "the track already exists");
	const spare = broadcast.createTrack("spare", {
		priority: 1,
		maxAge: Duration.millis(500),
		compression: "deflate",
	});
	assert(spare, "the track already exists");
	const datagrams = broadcast.createDatagrams("clock", { timescale: Moq.Time.Timescale.MILLI, priority: 2 });
	assert(datagrams, "the datagram track already exists");
	for (const start of HISTORY) {
		// Retracted while open: never produced, so its start is skipped for good.
		if (start === LATEST) track.appendGroup({ payload: text(RETRACTED), timestamp: at(RETRACTED) }).skip();
		// The newest group declares no end, so the wall clock never ages it out while the track
		// pauses: the latest join finds it however long the earlier steps take.
		if (start === LATEST) write(track, start).finish();
		else append(track, start);
	}
	route.announce();

	const lines = createInterface({ input: process.stdin });
	const commands = lines[Symbol.asyncIterator]();
	const command = async (want: string) =>
		assert.equal((await commands.next()).value, want, `expected command ${want}`);
	try {
		await command("live");
		append(track, LIVE);
		const demand = track.demand();
		while (!demand.refresh.peek()) await demand.refresh.changed();
		append(track, REFRESHED);
		console.error("lite07 refreshed");

		await command("tracks");
		// Removing a track unlists it unfinished; finishing a datagram track finishes it.
		broadcast.removeTrack("spare");
		spare.close();
		datagrams.finish();

		await command("end");
		track.finishAt({ group: END, frame: 0 });
		// A track that declared its end leaves the listing finished once its producer is released.
		track.close();

		// A finished track is not a drained transport: hold the session until the reader is done.
		await command("clean end");
	} finally {
		lines.close();
	}
	broadcast.close();
	console.error("lite07 acknowledged");
}

async function subscribe() {
	const request = origin.follow(Moq.Path.from(path));
	try {
		let broadcast = request.active.peek();
		while (!broadcast) {
			await request.active.changed();
			broadcast = request.active.peek();
		}
		const remote = broadcast.track("clock");

		// TRACKS: every listed track with its info, then SYNCED.
		const tracks = broadcast.tracks();
		try {
			const listed: string[] = [];
			for (;;) {
				const event = await tracks.next();
				assert(event, "listing ended before syncing");
				if (event.kind === "synced") break;
				assert(event.kind === "added", `unexpected listing event before syncing: ${event.kind}`);
				listed.push(describe(event));
			}
			assert.deepEqual(listed.sort(), LISTING, "wrong listing");
			console.error("lite07 step=tracks ok");

			// A time range: the group containing each end, every frame's timestamp intact.
			let seen = await drain(
				remote.subscribe({ ranges: [{ start: 2500n, end: 4200n, priority: 1, order: "ascending" }] }),
			);
			assert.deepEqual(seen, [2000n, 3000n, 4000n], "time range");
			console.error("lite07 step=time ok");

			// Two ranges of their own priority and order: the oldest group, and one in the middle.
			seen = await drain(
				remote.subscribe({
					ranges: [
						{ end: 0n, priority: 0, order: "descending" },
						{ start: 5000n, end: 5999n, priority: 5, order: "ascending" },
					],
				}),
			);
			assert.deepEqual(seen, [0n, 5000n], "multi-range");
			console.error("lite07 step=ranges ok");

			// One group by its exact start.
			assert.equal(await read(await remote.fetchGroup(3000n)), 3000n, "fetched the wrong group");
			console.error("lite07 step=fetch ok");

			// A bounded range across the retracted group ends only once its start is accounted for. It
			// ends at the newest group's own start, the one time that group, declaring no end, provably holds.
			seen = await drain(
				remote.subscribe({ ranges: [{ start: 5000n, end: LATEST, priority: 0, order: "ascending" }] }),
			);
			assert.deepEqual(seen, [5000n, 7000n], "range across the retracted group");
			console.error("lite07 step=skip ok");

			// The default subscription joins the latest group.
			const latest = remote.subscribe();
			try {
				assert.equal(await next(latest, "no latest group"), LATEST, "joined other than the latest");
			} finally {
				latest.close();
			}
			console.error("lite07 step=latest ok");

			// A live join whose max age reaches past every group, however long the earlier steps took.
			const reaching = { live: { min: null, max: Duration.secs(3600) } };
			seen = await drain(
				remote.subscribe({ ranges: [{ start: reaching, end: LATEST, priority: 0, order: "ascending" }] }),
			);
			assert.deepEqual(seen, HISTORY, "max age");
			console.error("lite07 step=age ok");

			// A live join follows the live edge.
			const live: Moq.Track.Range = {
				start: { live: { min: null, max: Duration.ZERO } },
				priority: 2,
				order: "descending",
			};
			const track = remote.subscribe({ ranges: [live] });
			try {
				assert.equal(await next(track, "live join ended"), LATEST, "live join");
				process.stdout.write("live\n");
				assert.equal(await next(track, "live join ended"), LIVE, `live join missed group ${LIVE}`);
				console.error("lite07 step=live ok");

				// Retune the live range and add a history range: only the newly covered group arrives.
				track.update({
					ranges: [
						{ ...live, priority: 4 },
						{ start: 1000n, end: 1000n, priority: 0, order: "ascending" },
					],
				});
				assert.equal(await next(track, "update ended the subscription"), 1000n, "widening");
				console.error("lite07 step=update ok");

				// An explicit refresh asks the publisher for a newer group, whatever the ratio.
				await track.refresh();
				assert.equal(await next(track, "refresh ended the subscription"), REFRESHED, "refresh");
				console.error("lite07 step=refresh ok");

				process.stdout.write("tracks\n");
				const changes = [await change(tracks), await change(tracks)].sort();
				assert.deepEqual(changes, ["finished datagrams clock", "removed track spare"], "listing changes");
				console.error("lite07 step=listing ok");

				process.stdout.write("end\n");
				assert.equal(await track.recvGroup(), undefined, "a group past the end");
				assert.deepEqual(await track.finished(), { group: END, frame: 0 }, "wrong declared end");
				console.error("lite07 step=end ok");
			} finally {
				track.close();
			}

			// The publisher released the track after declaring its end, so it leaves the listing finished.
			assert.equal(await change(tracks), "finished track clock", "listing change at the end");
			console.error("lite07 step=unlisted ok");
		} finally {
			tracks.close();
		}
	} finally {
		request.close();
	}
	console.error("lite07 clean tracks,time,ranges,fetch,skip,latest,age,live,update,refresh,listing,end,unlisted");
}

try {
	if (role === "publish") await publish();
	else await subscribe();
} finally {
	connection.close();
	origin.close();
}
process.exit(0);
