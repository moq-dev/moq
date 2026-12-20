// Replay the Rust publisher's Group Stream after losing it inside the first frame.
// Return both recovered payloads on stdout for byte-for-byte comparison in Rust.
import assert from "node:assert/strict";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Producer } from "../../js/net/src/broadcast.ts";
import { DEFAULT_EXPIRY } from "../../js/net/src/cache.ts";
import { defined } from "../../js/net/src/defined.test-util.ts";
import { hooks } from "../../js/net/src/internal.ts";
import { Group, readFrames } from "../../js/net/src/lite/group.ts";
import { Version } from "../../js/net/src/lite/version.ts";
import { Front } from "../../js/net/src/resume.ts";
import { Reader } from "../../js/net/src/stream.ts";
import { Timescale, Timestamp } from "../../js/net/src/time.ts";

const bytes = await Bun.stdin.bytes();
const version = Version.DRAFT_07;
const size = Number(process.argv[2]);
const format = { scale: 1000, lengthFirst: true };
const info = { timescale: Timescale.MILLI, maxAge: null };

async function stream(body: Uint8Array, more?: ReadableStream<Uint8Array>) {
	const reader = more ? new Reader(more, body, version) : new Reader(undefined, body, version);
	await reader.u53();
	const header = await Group.decode(reader, version);
	assert.equal(header.frameStart, 0);
	return reader;
}

for (const flight of [false, true]) {
	const clock = new Manual();
	const installed = clock.install();
	const front = new Front();
	const source = new Producer();
	const target = new Producer();
	const track = defined(source.createTrack("test", info));
	const group = hooks.createEmpty(track, 0n);
	const requests = track.requests();
	front.serve(source.consume());
	const sub = (flight ? track : front.consumer.track("test")).subscribe({ ranges: [{ start: 0n }] });
	const pipe = new TransformStream<Uint8Array, Uint8Array>();
	const input = await stream(bytes.subarray(0, Math.floor(size / 2)), pipe.readable);
	const ingest = readFrames(input, group, format);
	const reader = defined(await sub.recvGroup());
	const frame = defined(await reader.nextFrame());
	const prefix = defined(await frame.readChunk());
	assert(prefix.length > 0 && prefix.length < size);
	const suffix = frame.readAll();
	const replacement = await stream(bytes);
	if (flight) {
		for (const key of [1, 2]) {
			track.appendGroup({ payload: new Uint8Array(1), timestamp: Timestamp.fromMillis(key) });
			clock.jump(DEFAULT_EXPIRY.saturatingAdd(Duration.millis(200)));
		}
		const fill = defined(await requests.requestedFill());
		assert.equal(fill.frameStart(0n), 0);
		const replay = defined(fill.accept(0n));
		fill.close();
		replay.finishAt(defined(await readFrames(replacement, replay, format)));
	} else {
		const next = defined(target.createTrack("test", info));
		const replay = hooks.createEmpty(next, 0n);
		replay.finishAt(defined(await readFrames(replacement, replay, format)));
		front.serve(target.consume());
	}
	const remaining = await suffix;
	assert.equal(prefix.length + remaining.length, size);
	assert.equal(new TextDecoder().decode((await reader.readFrame())?.payload), "tail");
	assert.equal(await reader.readFrame(), undefined);
	process.stdout.write(prefix);
	process.stdout.write(remaining);
	group.abort();
	await ingest;
	await pipe.writable.close();
	reader.close();
	sub.close();
	requests.close();
	front.conclude();
	source.close();
	target.close();
	installed.close();
}
