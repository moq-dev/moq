// A live read of a finished track ends whichever groups its publisher aborted: each aborted group the
// read's budget already gave up is still named on the wire, so the subscriber waits on none of them.

import { expect, test } from "bun:test";
import { Duration, timeout } from "@moq/clock";
import { useManualClock } from "../clock.test-util.ts";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Timescale, Timestamp } from "../time.ts";
import { wireOf } from "../wire.ts";
import { ALPN_07 } from "./version.ts";

const manual = useManualClock();

const url = new URL("https://localhost:4443/test");
const path = Path.from("room");
const payload = new TextEncoder().encode("x");
const STALL = Duration.millis(10_000);
const SETTLE = Duration.millis(50);
/** The groups published, each ending where the next starts. */
const GROUPS = [0n, 1000n, 1500n, 2000n, 7000n];

/** A lite-07 session reading `origin`, and an origin serving what it reads in turn, as a relay does. */
async function hop(origin: OriginProducer) {
	const pair = createMockTransportPair(ALPN_07);
	const [serve, read] = await Promise.all([
		accept({ transport: pair.server, url, publish: origin.consume() }),
		connect({ url, transport: pair.client }),
	]);
	const copy = wireOf(read).consume(path);
	const next = new OriginProducer();
	const claim = next.claim(path);
	void (async () => {
		for await (const request of claim.requested()) request.serve(copy.clone());
	})();
	return {
		copy,
		origin: next,
		close() {
			claim.close();
			next.close();
			copy.close();
			read.abort();
			serve.abort();
		},
	};
}

const ABORTED = {
	start: [0n],
	middle: [1500n],
	"start and middle": [0n, 1500n],
	tail: [7000n],
	"middle and tail": [2000n, 7000n],
	all: GROUPS,
};
const JOINS = [
	{ min: null, max: Duration.ZERO },
	{ min: null, max: Duration.millis(1_000) },
	{ min: null, max: Duration.millis(60_000) },
	{ min: null, max: null },
	{ min: Duration.ZERO, max: Duration.ZERO },
];

for (const [name, aborted] of Object.entries(ABORTED)) {
	// An end past the last group is reached only by that group's own end, so an aborted tail leaves
	// the track unfinished there: the groups up to it may still be written.
	for (const past of aborted.includes(7000n) ? [false] : [false, true]) {
		// Before the subscriber joins, while it does, or after it read the first group.
		for (const when of ["before", "while", "after"] as const) {
			test(`a live read ends past aborted groups: ${name}, end ${past ? "past" : "at"} the last group, published ${when} the join`, async () => {
				for (const hops of [1, 2]) {
					for (const { min, max } of JOINS) {
						const clock = manual();
						const source = new OriginProducer();
						const broadcast = source.route(path).broadcast;
						const track = defined(
							broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }),
						);
						const publish = (groups: bigint[]) => {
							for (const key of groups) {
								const group = track.appendGroup({
									payload,
									timestamp: Timestamp.fromMillis(Number(key)),
								});
								if (aborted.includes(key)) group.abort();
								else group.finishAt(GROUPS.find((next) => next > key) ?? (past ? 8001n : 7001n));
							}
						};
						const finish = () => {
							if (past) track.finishAt({ group: 8001n, frame: 0 });
							else track.finish();
						};
						if (when === "before") {
							publish(GROUPS);
							finish();
						} else if (when === "after") publish(GROUPS.slice(0, 1));

						const chain = [await hop(source)];
						while (chain.length < hops) chain.push(await hop(chain[chain.length - 1].origin));
						const reader = chain[chain.length - 1].copy
							.track("video")
							.subscribe({ ranges: [{ start: { live: { min, max } }, order: "ascending" }] });
						const got: bigint[] = [];
						const reading = (async () => {
							for (;;) {
								const group = await reader.recvGroup();
								if (!group) return;
								got.push(group.start);
								group.close();
							}
						})();
						if (when !== "before") {
							await clock.advance(SETTLE);
							publish(when === "after" ? GROUPS.slice(1) : GROUPS);
							finish();
						}
						const shape = `${hops} hops, min ${min?.asMillis()}, max ${max?.asMillis()}`;
						await clock.drive(timeout(STALL, reading)).catch((err) => {
							throw new Error(`${shape}: hangs after ${got}`, { cause: err });
						});
						for (const key of aborted) expect(got, shape).not.toContain(key);
						// Without a max every group left is read, else at least the newest one is.
						if (max === null) expect(got, shape).toEqual(GROUPS.filter((key) => !aborted.includes(key)));
						else if (!aborted.includes(7000n)) expect(got, shape).toContain(7000n);

						reader.close();
						for (const each of chain.reverse()) each.close();
						broadcast.close();
						source.close();
					}
				}
			});
		}
	}
}
