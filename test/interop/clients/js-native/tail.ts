/**
 * Finite raw-track interop: publish until the harness acknowledges, or read through clean EOF.
 *
 * `fetch` reads one past group. `drop` cuts group 1. `join` reads from whichever group the subscription starts at: a
 * moq-transport subscription starts at the largest group rather than at the range asked for, so
 * it must read a contiguous run of groups through the last one. `compress` publishes a compressed
 * track with several frames, one empty, in each group. `cached` publishes every group before
 * announcing, for a FETCH of a past group. `history` writes only the last group live and serves the
 * ones below it, never cached, from an in-memory responder on `track.requests()`. `datagram` publishes
 * an untimed datagram track and sends each 900-byte datagram only after the harness says the subscriber
 * read the last one. `late` writes the head of group 0 before announcing and the rest only once the
 * harness relays that the subscriber read it, so a join that skips the head stalls rather than racing
 * the publisher.
 *
 * @module
 */
import { strict as assert } from "node:assert";
import { createInterface } from "node:readline";
import { Duration } from "@moq/clock";
import * as Moq from "@moq/net";
import { install } from "@moq/web-transport";

// Append the group after the newest on a scale-less track, opened with the first of `payloads`
// and holding the rest: its start is the next key.
function appendNext(track: Moq.Track.Producer, [first, ...rest]: Uint8Array[]): Moq.Group.Producer {
	const timestamp = Moq.Time.Timestamp.unscaled((track.largest()?.group ?? -1n) + 1n);
	const group = track.appendGroup({ payload: first, timestamp });
	for (const payload of rest) group.writeFrame({ payload, timestamp });
	return group;
}

install();
const GROUPS = 4;
const BYTES = 256 * 1024;
// The groups a `late` track publishes, and how many frames of group 0 precede the subscriber.
const LATE_GROUPS = 2;
const LATE_HEAD = 2;
const [role, url, path, version, mode] = process.argv.slice(2);
const drop = mode === "drop";
const compress = mode === "compress";
console.debug = console.error;
console.info = console.error;
const join = mode === "join" || mode === "status";
const datagram = mode === "datagram";
const status = mode === "status";
const cached = mode === "cached";
const history = mode === "history";
const late = mode === "late";
const fetch = mode === "fetch";
const meta = mode === "meta";
if (
	!url ||
	!path ||
	!["publish", "subscribe"].includes(role) ||
	![
		undefined,
		"drop",
		"join",
		"compress",
		"datagram",
		"status",
		"cached",
		"history",
		"late",
		"fetch",
		"meta",
	].includes(mode)
) {
	throw new Error(
		"usage: tail.ts publish|subscribe URL BROADCAST [VERSION [drop|join|compress|datagram|status|cached|history|late|fetch|meta]]",
	);
}

/**
 * The frames of each group. A compressed track spans several frames, one empty, per window.
 * `cached`, `history`, `fetch`, and `late` give every frame its own bytes, so a FETCH or join that drops, repeats, or
 * reorders one fails.
 */
function frames(sequence: number): Uint8Array[] {
	if (compress)
		return [new Uint8Array(BYTES / 2).fill(sequence), new Uint8Array(0), new Uint8Array(BYTES / 2).fill(sequence)];
	if (cached || history || late || fetch)
		return [0, 1, 2].map((index) => new Uint8Array(BYTES / 4).fill(sequence * 16 + index));
	return [new Uint8Array(BYTES).fill(sequence)];
}

/** Publish every group, cutting group 1 for `drop`. The end precedes the last group's data. */
function write(track: Moq.Track.Producer) {
	track.finishAt({ group: BigInt(GROUPS), frame: 0 });
	for (let sequence = 0; sequence < GROUPS; sequence++) {
		if (drop && sequence === 1) {
			appendNext(track, frames(sequence).slice(0, 1)).abort(new Error("cut"));
			continue;
		}
		appendNext(track, frames(sequence)).finish();
	}
	track.finish();
}

/**
 * Write only the last group, and serve the groups below it from an in-memory responder: this
 * producer never cached them, as one resumed past its storage would not have.
 */
function serveHistory(track: Moq.Track.Producer) {
	track.finishAt({ group: BigInt(GROUPS), frame: 0 });
	const timestamp = Moq.Time.Timestamp.unscaled(BigInt(GROUPS - 1));
	const [first, ...rest] = frames(GROUPS - 1);
	// Opened first, so the groups below the live one stay owed to it rather than skipped.
	const requests = track.requests();
	const live = requests.createGroup({ payload: first, timestamp });
	for (const payload of rest) live.writeFrame({ payload, timestamp });
	live.finish();
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) {
			for (let sequence = fill.wanted(); sequence !== undefined; sequence = fill.wanted()) {
				const group = fill.accept(sequence);
				if (!group) throw new Error("the group was already answered");
				for (const payload of frames(Number(sequence)))
					group.writeFrame({ payload, timestamp: Moq.Time.Timestamp.unscaled(group.start) });
				group.finish();
				console.error(`history served ${sequence}`);
			}
			fill.close();
		}
	})();
}

/** Read one whole group, checking every frame's bytes, and report when the `late` head is in. */
async function read(group: Moq.Group.Consumer) {
	for (const [index, want] of frames(Number(group.start)).entries()) {
		const frame = await group.readFrame();
		assert(frame, "short group");
		assert(Buffer.from(frame.payload).equals(want), `wrong frame ${index} in group ${group.start}`);
		if (late && group.start === 0n && index + 1 === LATE_HEAD) process.stdout.write("late head\n");
	}
	assert.equal(await group.readFrame(), undefined, "extra frame");
}

const origin = new Moq.Origin.Producer();
const connection = await Moq.Connection.connect({
	url: new URL(url),
	websocket: { enabled: false },
	...(version ? { versions: [version] } : {}),
	...(role === "publish" ? { publish: origin.consume() } : { consume: origin }),
});
try {
	if (role === "publish") {
		const broadcastPublication = origin.route(Moq.Path.from(path), { hidden: true });
		const broadcast = broadcastPublication.broadcast;
		if (datagram) {
			// Untimed: each datagram's timestamp is unscaled at its sequence, which the OBJECT_DATAGRAM carries as its group ID.
			const track = broadcast.createDatagrams("tail");
			if (!track) throw new Error("the track already exists");
			broadcastPublication.announce();
			const lines = createInterface({ input: process.stdin });
			const commands = lines[Symbol.asyncIterator]();
			try {
				while (track.priority.peek() === undefined) await track.priority.changed();
				for (let sequence = 0; sequence < GROUPS; sequence++) {
					assert.equal((await commands.next()).value, `datagram ${sequence}`, "missing datagram command");
					track.append(Moq.Time.Timestamp.unscaled(BigInt(sequence)), new Uint8Array(900).fill(sequence));
				}
				const ack = await commands.next();
				assert.equal(ack.value, "clean end", "reader did not acknowledge a clean end");
			} finally {
				lines.close();
			}
			track.finish();
			broadcast.close();
			console.error("tail acknowledged");
		} else {
			// `cached` and `late` read groups a newer one supersedes, which the default zero max age
			// would leave stale.
			const track = broadcast.createTrack("tail", {
				compression: compress ? "deflate" : "none",
				maxAge: null,
				...(status ? { priority: 2 } : {}),
			});
			if (!track) throw new Error("the track already exists");
			if (cached) write(track);
			if (history) serveHistory(track);
			let head: Moq.Group.Producer | undefined;
			if (late) {
				head = appendNext(track, frames(0).slice(0, LATE_HEAD));
			}
			broadcastPublication.announce();
			const lines = createInterface({ input: process.stdin });
			const commands = lines[Symbol.asyncIterator]();
			if (head) {
				assert.equal((await commands.next()).value, "late tail", "subscriber did not read the head");
				for (const payload of frames(0).slice(LATE_HEAD))
					head.writeFrame({ payload, timestamp: Moq.Time.Timestamp.unscaled(head.start) });
				head.finish();
				for (let sequence = 1; sequence < LATE_GROUPS; sequence++) appendNext(track, frames(sequence)).finish();
				track.finish();
				track.close();
			} else if (!status && !cached && !history) {
				const demand = track.demand();
				while (!demand.wanted.peek()) await demand.wanted.changed();
				write(track);
				track.close();
			}
			try {
				const ack = await commands.next();
				assert.equal(ack.value, "clean end", "reader did not acknowledge a clean end");
			} finally {
				lines.close();
			}
			broadcast.close();
			console.error("tail acknowledged");
		}
	} else if (datagram) {
		const request = origin.follow(Moq.Path.from(path));
		try {
			let broadcast = request.active.peek();
			while (!broadcast) {
				await request.active.changed();
				broadcast = request.active.peek();
			}
			const track = broadcast.datagrams("tail");
			try {
				await track.info();
				process.stdout.write("datagram ready\n");
				for (let sequence = 0; sequence < GROUPS; sequence++) {
					const frame = await track.recv();
					assert(frame, "missing datagram");
					assert.equal(frame.sequence, BigInt(sequence), "wrong datagram sequence");
					assert.equal(frame.payload.byteLength, 900, "truncated datagram");
					assert(
						frame.payload.every((byte) => byte === sequence),
						"corrupt datagram",
					);
					// An untimed datagram's timestamp is unscaled at its sequence.
					assert.equal(frame.timestamp.key, BigInt(sequence), "datagram timestamp is not its sequence");
					process.stdout.write(`datagram ${sequence}\n`);
				}
				console.error("datagram clean groups=0,1,2,3 bytes=3600");
			} finally {
				track.close();
			}
		} finally {
			request.close();
		}
	} else {
		const request = origin.follow(Moq.Path.from(path));
		try {
			let broadcast = request.active.peek();
			while (!broadcast) {
				await request.active.changed();
				broadcast = request.active.peek();
			}
			if (meta) {
				// A metadata subscription: every group, each frame's declared size, no payload.
				const track = broadcast.meta("tail").subscribe({ ranges: [{ start: 0n }] });
				try {
					const seen: number[] = [];
					for (;;) {
						const group = await track.recvGroup();
						if (!group) break;
						try {
							assert(group.start < GROUPS, `unexpected group ${group.start}`);
							for (const [index, want] of frames(Number(group.start)).entries()) {
								const header = await group.nextHeader();
								assert(header, "short group");
								assert.equal(
									header.size,
									want.length,
									`wrong size of frame ${index} in group ${group.start}`,
								);
							}
							assert.equal(await group.nextHeader(), undefined, "extra frame");
							seen.push(Number(group.start));
						} finally {
							group.close();
						}
					}
					seen.sort((a, b) => a - b);
					assert.deepEqual(seen, [0, 1, 2, 3]);
					assert.deepEqual(await track.finished(), { group: BigInt(GROUPS), frame: 0 });
					console.error("tail meta clean end=4 groups=0,1,2,3 frames=4");
				} finally {
					track.close();
				}
			} else if (fetch) {
				const group = await broadcast.track("tail").fetchGroup(1n);
				try {
					await read(group);
				} finally {
					group.close();
				}
				console.error("fetch clean group=1 frames=3 bytes=196608");
			} else {
				// `late` joins the latest group as a player does: group 0, whose
				// head predates the subscription.
				const track = broadcast.track("tail").subscribe({
					ranges: [
						late ? { start: { live: { min: Duration.ZERO, max: Duration.millis(5000) } } } : { start: 0n },
					],
				});
				if (compress)
					assert.equal((await track.info()).compression, version === "moq-lite-07-wip" ? "deflate" : "none");
				const seen: number[] = [];
				try {
					if (late) {
						for (let sequence = 0; sequence < LATE_GROUPS; sequence++) {
							const group = await track.recvGroup();
							assert(group, "missing group");
							try {
								assert.equal(group.start, BigInt(sequence), "joined the wrong group");
								await read(group);
							} finally {
								group.close();
							}
						}
						assert.equal(await track.recvGroup(), undefined, "extra group");
						assert.deepEqual(await track.finished(), { group: BigInt(LATE_GROUPS), frame: 0 });
						console.error("late join clean groups=0,1 frames=6");
					} else {
						for (;;) {
							const group = await track.recvGroup();
							if (!group) break;
							try {
								assert(group.start < GROUPS, `unexpected group ${group.start}`);
								await read(group);
								seen.push(Number(group.start));
							} finally {
								group.close();
							}
						}
						seen.sort((a, b) => a - b);
						const first = join ? (seen[0] ?? 0) : 0;
						const all = Array.from({ length: GROUPS - first }, (_, i) => first + i);
						assert.deepEqual(seen, drop ? [0, 2, 3] : all);
						assert.deepEqual(await track.finished(), { group: BigInt(GROUPS), frame: 0 });
						if (join) console.error(`tail join clean end=4 groups=${seen.join(",")}`);
						else if (drop) console.error("tail drop clean end=4 groups=0,2,3 bytes=786432");
						else console.error("tail clean end=4 groups=0,1,2,3 bytes=1048576");
					}
				} finally {
					track.close();
				}
			}
		} finally {
			request.close();
		}
	}
} finally {
	connection.close();
	origin.close();
}
process.exit(0);
