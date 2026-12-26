// A copy's cache trusts the publisher's max age: a group it holds is served without asking upstream
// while the max age says it is fresh. One it cannot judge, held with neither a successor nor a live
// feed that would bring one, expires by its arrival at the copy into a miss, whole or not,
// which asks upstream and gets the publisher's current verdict. A copy fed live judges by the feed
// instead and asks nothing. Both for `fetchGroup` and for a bounded subscription. Mirrors the Rust
// `max_age_cache` integration tests.
import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import { useManualClock } from "../clock.test-util.ts";
import { accept as acceptSession, connect as connectSession } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timescale, Timestamp } from "../time.ts";
import type { Subscriber } from "../track.ts";
import { wireOf } from "../wire.ts";
import * as Lite from "./index.ts";

const manual = useManualClock();

const url = new URL("https://localhost:4443/test");

// A range is read in arrival order (`recvGroup`) or key order (`ordered().nextGroup()`).
type Read = "fetch" | "range" | "ordered";
const READS: Read[] = ["fetch", "range", "ordered"];

// A bounded read of the one group `key`.
function bounded(key: bigint) {
	return withMax({ ranges: [{ start: key, end: key }], delay: { max: null }, order: "ascending" });
}

// A publisher and two sessions reading it: a warm one, whose reads stay open on a copy and whose
// asks upstream are counted, and a cold one, which holds nothing and so answers as the publisher does.
async function fixture(maxAge: Duration) {
	const origin = new OriginProducer();
	const sessions = await Promise.all(
		[0, 1].map(async () => {
			const pair = createMockTransportPair(Lite.ALPN_07);
			const [client, server] = await Promise.all([
				connectSession({ url, transport: pair.client }),
				acceptSession({ transport: pair.server, url, publish: origin.consume() }),
			]);
			return { pair, client, server, remote: wireOf(client).consume(Path.from("room")) };
		}),
	);
	const publication = origin.route(Path.from("room"));
	const track = defined(publication.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge }));
	const [warm, cold] = sessions;
	return {
		warm: warm.remote,
		cold: cold.remote,
		// Write group `key`, finished with no timed end, or `whole` with one: either way only a
		// successor judges its age.
		write(key: bigint, whole = false) {
			const group = track.appendGroup({
				payload: new Uint8Array([1]),
				timestamp: Timestamp.fromMillis(Number(key)),
			});
			if (whole) group.finishAt(key + 1n);
			else group.finish();
		},
		// Every TRACK, SUBSCRIBE, and fill the warm session sends opens a bidi stream of its own.
		asks: () => warm.pair.client.sendStreams.bidi.length,
		close() {
			for (const { remote, client, server } of sessions) {
				remote.close();
				client.abort();
				server.abort();
			}
			origin.close();
		},
	};
}

type Remote = Awaited<ReturnType<typeof fixture>>["warm"];

// What `read` of group `key` gets from `remote`: the groups it reads, or its error's name.
async function read(read: Read, remote: Remote, key: bigint): Promise<bigint[] | string> {
	if (read === "fetch") {
		try {
			const group = await remote.track("video").fetchGroup(key);
			group.close();
			return [group.start];
		} catch (err) {
			return (err as Error).name;
		}
	}
	const sub = remote.track("video").subscribe(bounded(key));
	const ordered = read === "ordered" ? sub.ordered() : undefined;
	const next = () => (ordered ? ordered.nextGroup() : sub.recvGroup());
	const got: bigint[] = [];
	try {
		for (let group = await next(); group; group = await next()) {
			got.push(group.start);
			group.close();
		}
		return got;
	} catch (err) {
		return (err as Error).name;
	} finally {
		sub.close();
	}
}

// Run `fn` under a manual clock against a fresh fixture.
async function run(maxAge: Duration, fn: (f: Awaited<ReturnType<typeof fixture>>, clock: Manual) => Promise<void>) {
	const clock = manual();
	const f = await fixture(maxAge);
	try {
		await fn(f, clock);
	} finally {
		f.close();
	}
}

// A copy a bounded read of group 0 keeps open, holding the group with nothing feeding it past it.
async function hold(f: Awaited<ReturnType<typeof fixture>>): Promise<Subscriber> {
	const held = f.warm.track("video").subscribe(bounded(0n));
	expect((await held.recvGroup())?.start).toBe(0n);
	return held;
}

// While the max age says a held group is fresh, the copy serves it without asking upstream, however
// often it is read, though the publisher already holds its successor: a hit never extends its life
// past the max age. Once that passes, the copy asks upstream and answers as the publisher now does,
// which a cold session shows.
test.each(READS.flatMap((kind) => [false, true].map((whole) => [kind, whole] as const)))(
	"a fresh %s (whole: %p) is served from cache until its max age",
	async (kind, whole) => {
		await run(Duration.millis(10_000), async (f, clock) => {
			f.write(0n, whole);
			f.write(1n, whole);
			const held = await hold(f);
			const asked = f.asks();
			for (let i = 0; i < 3; i++) {
				await clock.advance(Duration.millis(3_000));
				expect(await read(kind, f.warm, 0n)).toEqual([0n]);
			}
			expect(f.asks()).toBe(asked);

			await clock.advance(Duration.millis(2_000));
			const cold = await read(kind, f.cold, 0n);
			expect(cold).not.toEqual([0n]);
			expect(await read(kind, f.warm, 0n)).toEqual(cold);
			expect(f.asks()).toBeGreaterThan(asked);
			held.close();
		});
	},
);

// Under a max age of zero, a held group the copy cannot judge is past it at once: each read asks
// upstream, so once the publisher moved on, the copy answers as a cold session does.
test.each<Read>(READS)("an expired %s asks upstream", async (kind) => {
	await run(Duration.ZERO, async (f, clock) => {
		f.write(0n);
		const held = await hold(f);
		const asked = f.asks();
		await clock.advance(Duration.millis(1));
		expect(await read(kind, f.warm, 0n)).toEqual([0n]);
		expect(f.asks()).toBeGreaterThan(asked);

		f.write(1n);
		await clock.advance(Duration.millis(100));
		const cold = await read(kind, f.cold, 0n);
		expect(cold).not.toEqual([0n]);
		expect(await read(kind, f.warm, 0n)).toEqual(cold);
		held.close();
	});
});

// A copy fed live learns of each successor from its feed, so it serves the current group from cache
// under a max age of zero without asking upstream, however long it has held it.
test.each<Read>(READS)("a live copy serves a %s of the current group without asking", async (kind) => {
	await run(Duration.ZERO, async (f, clock) => {
		f.write(0n);
		const live = f.warm.track("video").subscribe(withMax({ delay: { max: null } }));
		expect((await live.recvGroup())?.start).toBe(0n);
		const asked = f.asks();
		await clock.advance(Duration.millis(5_000));
		expect(await read(kind, f.warm, 0n)).toEqual([0n]);
		expect(f.asks()).toBe(asked);
		live.close();
	});
});
