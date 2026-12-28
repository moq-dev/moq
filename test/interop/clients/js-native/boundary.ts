/**
 * TEMPORARY MIGRATION: reads video from a moq-cli 0.22.0-0.22.4 publisher, whose groups each end
 * with an empty frame at the next group's start. Delete in 0.23 with `#floorAfter` in @moq/net.
 *
 * The scenario matches `test/interop/clients/rust/boundary.rs`, which documents it; keep the two
 * in step.
 *
 *     boundary.ts URL BROADCAST [FINGERPRINT]
 *
 * @module
 */
import assert from "node:assert/strict";
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import { install } from "@moq/web-transport";

install();
console.debug = console.error;
console.info = console.error;

const VERSION = "moq-lite-07";
const GROUPS = 8;

const [address, path, fingerprint] = process.argv.slice(2);
assert(address && path, "usage: boundary.ts URL BROADCAST [FINGERPRINT]");
const url = new URL(address);

/** Dial a server pinned by its certificate, which `connect` otherwise fetches from a relay. */
async function pinned(sha256: string): Promise<WebTransport> {
	const transport = new WebTransport(url, {
		protocols: [VERSION],
		serverCertificateHashes: [{ algorithm: "sha-256", value: Uint8Array.from(Buffer.from(sha256, "hex")) }],
	});
	await transport.ready;
	return transport;
}

const origin = new Moq.Origin.Producer();
const connection = await Moq.Connection.connect(
	fingerprint
		? { url, consume: origin, transport: await pinned(fingerprint) }
		: { url, consume: origin, websocket: { enabled: false }, versions: [VERSION] },
);
assert.equal(connection.version, VERSION, "negotiated version");

// Followed, as the publisher may announce after this session has synced.
const request = origin.follow(Moq.Path.from(path));
let broadcast = request.active.peek();
while (!broadcast) {
	await request.active.changed();
	broadcast = request.active.peek();
}
const catalog = new Json.Snapshot.Consumer<Catalog.Root>({
	track: broadcast.track("catalog.json"),
	schema: Catalog.RootSchema,
	subscription: { ranges: [{ start: { live: { min: null } }, priority: Catalog.PRIORITY.catalog }] },
});
let name: string | undefined;
while (!name) {
	const root = (await catalog.latest())?.value;
	assert(root, "catalog ended without video");
	name = Object.keys(root.video?.renditions ?? {})[0];
}

// A budget wide enough that no group is given up for being late: a missing one was refused.
const live = { min: Duration.ZERO, max: Duration.millis(10_000) };
const track = broadcast.track(name).subscribe({ ranges: [{ start: { live } }] });
// Each group's start and last frame.
const groups: { start: bigint; last: bigint }[] = [];
while (groups.length < GROUPS) {
	const group = await track.recvGroup();
	assert(group, "track ended early");
	let last: bigint | undefined;
	for (let frame = await group.readFrame(); frame; frame = await group.readFrame())
		last = BigInt(frame.timestamp.value);
	assert(last !== undefined, "empty group");
	groups.push({ start: group.start, last });
}
groups.sort((a, b) => Number(a.start - b.start));
for (const [i, { start, last }] of groups.slice(0, -1).entries())
	assert.equal(last, groups[i + 1].start, `group ${start}'s last frame, against the next group's start`);

console.error(`boundary clean groups=${GROUPS}`);
request.close();
connection.close();
await connection.closed;
origin.close();
process.exit(0);
