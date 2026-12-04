/** Decode Rust's lite varints and messages, then echo JS's own encoding of them back. */
import assert from "node:assert/strict";
import { Datagram } from "../../js/net/src/lite/datagram.ts";
import { frameDecoder, Group } from "../../js/net/src/lite/group.ts";
import { frameHeader } from "../../js/net/src/lite/publisher.ts";
import { Setup } from "../../js/net/src/lite/setup.ts";
import { TrackInfo } from "../../js/net/src/lite/track.ts";
import { hasLengthFirst, Version } from "../../js/net/src/lite/version.ts";
import { Reader, Writer } from "../../js/net/src/stream.ts";

const input: {
	version: string;
	values: number;
	varints: number[];
	setup: number[];
	datagram: number[];
	trackInfo: number[];
	group: number[];
	untimedGroup: number[];
} = JSON.parse(process.argv[2]);

const versions: Record<string, Version> = {
	"moq-lite-06": Version.DRAFT_06,
	"moq-lite-07-wip": Version.DRAFT_07,
};
const version = versions[input.version];
assert(version !== undefined, `unknown version ${input.version}`);

const reader = (bytes: number[]) => new Reader(undefined, Uint8Array.from(bytes), version);

// Collects whatever `f` writes with a Writer on this version.
async function write(f: (w: Writer) => Promise<void>): Promise<number[]> {
	const out: number[] = [];
	const w = new Writer(new WritableStream<Uint8Array>({ write: (chunk) => void out.push(...chunk) }), version);
	await f(w);
	w.close();
	await w.closed;
	return out;
}

// Varints: decode every value Rust wrote, then write them back.
const r = reader(input.varints);
const values: bigint[] = [];
for (let i = 0; i < input.values; i++) values.push(await r.u62());
assert(await r.done(), "trailing varint bytes");
const varints = await write(async (w) => {
	for (const v of values) await w.u62(v);
});

// Past 2^62-1 the range is per version: lite-07 carries the full 64 bits, which JS writes and
// Rust reads back; lite-06's QUIC form cannot express it, so JS refuses to write it, as Rust does.
const huge = [1n << 62n, (1n << 64n) - 1n];
let beyond: number[] = [];
if (version === Version.DRAFT_07) {
	beyond = await write(async (w) => {
		for (const v of huge) await w.u62(v);
	});
	const back = reader(beyond);
	for (const v of huge) assert.equal(await back.u62(), v);
} else {
	for (const v of huge) await assert.rejects(write((w) => w.u62(v)));
}

const setup = await Setup.decode(reader(input.setup), version);
const setupBytes = await write((w) => setup.encode(w, version));

const datagram = await Datagram.decode(Uint8Array.from(input.datagram), version);
const datagramBytes = [...datagram.encode(version)];

// Only lite-07 can carry an untimed track; lite-06 stamps it, so it has no untimed bytes.
const untimed = version === Version.DRAFT_07;

const trackInfo = await TrackInfo.decode(reader(input.trackInfo), version);
// Lite-06 declares milliseconds, which a receiver drops along with the frame timestamps.
assert.equal(trackInfo.timescale, undefined);
const trackInfoBytes = await write((w) => trackInfo.encode(w, version));

// A GROUP header, then frames until the stream ends.
const lengthFirst = hasLengthFirst(version);
const g = reader(input.group);
const group = await Group.decode(g, version);
const decode = frameDecoder({ scale: 1_000_000, start: group.key, frameStart: group.frameStart, lengthFirst });
const frames: { timestamp: bigint; payload: Uint8Array }[] = [];
for (;;) {
	const frame = await g.decodeMaybe(decode);
	if (!frame) break;
	if ("end" in frame) throw new Error("a fixture frame decoded as GROUP_END");
	// Lite-06 receivers drop the timestamps; lite-07's are media time.
	if (lengthFirst !== (frame.timestamp !== undefined))
		throw new Error("a frame's timestamp is not what its version delivers");
	// The fixture's frames fit one segment, so each payload decodes with its header.
	if (!frame.payload) throw new Error("a fixture frame streamed past its header");
	frames.push({ timestamp: BigInt(frame.timestamp?.value ?? 0), payload: frame.payload });
}
// Lite-06's dropped timestamps re-encode as zero deltas, which the caller expects.
const groupBytes = await write(async (w) => {
	await group.encode(w, version);
	let prev = lengthFirst ? group.key : 0n;
	for (const [index, { timestamp, payload }] of frames.entries()) {
		const delta = timestamp - prev;
		prev = timestamp;
		// Only frame 0 sits at the group's start with no delta.
		const implicit = index === 0 && group.frameStart === 0;
		await w.write(frameHeader(version, delta, undefined, payload.byteLength, lengthFirst, implicit));
		await w.write(payload);
	}
});

// The same frames on an untimed track: no timestamp delta.
let untimedGroupBytes: number[] = [];
if (untimed) {
	const u = reader(input.untimedGroup);
	const untimedGroup = await Group.decode(u, version);
	const untimedFrames: Uint8Array[] = [];
	for (;;) {
		const frame = await u.decodeMaybe(
			frameDecoder({ scale: 0, start: untimedGroup.key, frameStart: untimedGroup.frameStart, lengthFirst }),
		);
		if (!frame) break;
		if ("end" in frame) throw new Error("a fixture frame decoded as GROUP_END");
		assert.equal(frame.timestamp, undefined);
		if (!frame.payload) throw new Error("a fixture frame streamed past its header");
		untimedFrames.push(frame.payload);
	}
	untimedGroupBytes = await write(async (w) => {
		await untimedGroup.encode(w, version);
		for (const payload of untimedFrames) {
			await w.write(frameHeader(version, undefined, undefined, payload.byteLength, lengthFirst, false));
			await w.write(payload);
		}
	});
}

console.log(
	JSON.stringify({
		values: values.map((v) => v.toString()),
		varints,
		setup: setupBytes,
		datagram: datagramBytes,
		trackInfo: trackInfoBytes,
		group: groupBytes,
		untimedGroup: untimedGroupBytes,
		beyond,
	}),
);
