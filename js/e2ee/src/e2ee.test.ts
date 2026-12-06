import { expect, spyOn, test } from "bun:test";
import {
	Broadcast,
	Identity,
	Datagram as NetDatagram,
	Errors as NetError,
	Group as NetGroup,
	Track as NetTrack,
	StreamCode,
	Time,
} from "@moq/net";
// Only a session mints an identity; @moq/net's own module builds one for the refusal test.
import { mint } from "../../net/src/mint.ts";
import * as Protected from "./broadcast.ts";
import { Credential } from "./credential.ts";
import type * as Datagram from "./datagram.ts";
import { defined } from "./defined.test-util.ts";
import { DATAGRAM, type Domain, GROUP } from "./derive.ts";
import { Failure } from "./failure.ts";
import type * as Generation from "./generation.ts";
import { keysOf } from "./generation-internal.ts";
import * as Group from "./group.ts";
import * as E2EE from "./index.ts";
import { Key, openNonce, sealNonce } from "./key.ts";
import {
	DATAGRAM_KEY_SHIFT,
	DATAGRAM_WINDOW,
	MAX_DATAGRAM_PAYLOAD,
	MAX_DATAGRAM_PLAINTEXT,
	MAX_GROUPED_PAYLOAD,
	MAX_GROUPED_PLAINTEXT,
} from "./limits.ts";
import { Pump } from "./pump.ts";
import { Terminal } from "./terminal.ts";
import type * as Track from "./track.ts";

const encoder = new TextEncoder();
const decoder = new TextDecoder();
const SECRET = encoder.encode("moq-e2ee-01 test secret!!!!!!!!!");

function credential(): Credential {
	return new Credential({
		profile: "moq-e2ee-01",
		context: encoder.encode("example.com/meeting-123"),
		key: { kid: 7, secret: SECRET },
	});
}

// The consuming view of a producing generation, as a subscriber binds it.
function consume(generation: Generation.Producer): Generation.Consumer {
	return generation.credential.consume(generation.broadcast, generation.instance);
}

const ms = (value: number) => Time.Timestamp.fromMillis(value);
const text = (value: string) => encoder.encode(value);

// No publisher limit, since the tests read groups a later one has superseded.
function netTrack(name: string, timed = true): NetTrack.Producer {
	const timescale = timed ? Time.Timescale.MILLI : undefined;
	return defined(new Broadcast.Producer().createTrack(name, { timescale, maxAge: null }));
}

// Every group, oldest first, as the tests read their backlogs in order.
function subscribe(net: NetTrack.Producer): NetTrack.Subscriber {
	return net.subscribe({ ranges: [{ order: "ascending" }] });
}

interface Pair {
	semantic: string;
	generation: Generation.Producer;
	consuming: Generation.Consumer;
	net: NetTrack.Producer;
	dg: { net: NetDatagram.Producer; producer: Datagram.Producer; consumer: Datagram.Consumer };
	producer: Track.Producer;
	consumer: Track.Subscriber;
}

async function pair(semantic: string, timed = true): Promise<Pair> {
	const generation = credential().produce("meeting.hang");
	const net = netTrack(await generation.name(semantic));
	const producer = await generation.produce(net, semantic);
	const consuming = consume(generation);
	const consumer = consuming.consume(subscribe(net), semantic);
	const raw = new NetDatagram.Producer(net.name, { timescale: timed ? Time.Timescale.MILLI : undefined });
	const dg = {
		net: raw,
		producer: await generation.produceDatagrams(raw, semantic),
		consumer: consuming.consumeDatagrams(raw.consume(), semantic),
	};
	return { semantic, generation, consuming, net, producer, consumer, dg };
}

// Ciphertext sealed under `generation`'s key for the object at `id`, as its producer would.
async function seal(
	generation: Generation.Consumer,
	semantic: string,
	domain: Domain,
	id: bigint,
	frame: number,
	plaintext: string,
) {
	const limit = domain === GROUP ? MAX_GROUPED_PAYLOAD : MAX_DATAGRAM_PAYLOAD;
	const bytes = text(plaintext);
	return keysOf(generation, semantic, domain)
		.key(id)
		.encrypt(sealNonce(id, frame, bytes.byteLength, limit), bytes);
}

// Ciphertext written straight to the net track, as a relay or attacker would.
async function sealed(pair: Pair, domain: Domain, group: bigint, frame: number, plaintext: string, forge = false) {
	const payload = await seal(pair.consuming, pair.semantic, domain, group, frame, plaintext);
	if (forge) payload[0] ^= 1;
	return payload;
}

async function failure(promise: Promise<unknown>): Promise<string> {
	try {
		await promise;
	} catch (err) {
		if (err instanceof Failure) return err.code;
		throw err;
	}
	throw new Error("expected a failure");
}

function thrown(fn: () => unknown): string {
	try {
		fn();
	} catch (err) {
		if (err instanceof Failure) return err.code;
		throw err;
	}
	throw new Error("expected a failure");
}

// Hold the first open until released, counting every open that starts.
function holdFirstOpen() {
	const decrypt = Key.prototype.decrypt;
	let release!: () => void;
	const gate = new Promise<void>((resolve) => {
		release = resolve;
	});
	let entered!: () => void;
	const opening = new Promise<void>((resolve) => {
		entered = resolve;
	});
	const hold = {
		calls: 0,
		opening,
		release,
		restore: () => {
			Key.prototype.decrypt = decrypt;
			release();
		},
	};
	Key.prototype.decrypt = async function (this: Key, ...args: Parameters<Key["decrypt"]>) {
		if (hold.calls++ === 0) {
			entered();
			await gate;
		}
		return decrypt.apply(this, args);
	};
	return hold;
}

// Resolves once `count` reads have queued on a pump. Awaiting it lets the queuing read run on
// synchronously to its next suspension: the pump, or the open itself.
function queued(count: number) {
	const run = Pump.prototype.run;
	let calls = 0;
	let resolve!: () => void;
	const done = new Promise<void>((r) => {
		resolve = r;
	});
	Pump.prototype.run = function <T>(this: Pump, task: () => Promise<T> | T): Promise<T> {
		const result = run.call(this, task) as Promise<T>;
		if (++calls === count) resolve();
		return result;
	};
	return {
		done,
		restore: () => {
			Pump.prototype.run = run;
		},
	};
}

async function readText(group: Group.Consumer): Promise<string | undefined> {
	const frame = await group.readFrame();
	return frame && decoder.decode(frame.payload);
}

async function recvGroup(consumer: Track.Subscriber): Promise<Group.Consumer> {
	const group = await consumer.recvGroup();
	if (!group) throw new Error("expected a group");
	return group;
}

function datagramText(datagram: Datagram.Datagram | undefined): string {
	return decoder.decode(defined(datagram).payload);
}

test("path is opaque", async () => {
	const path = await credential().path("meeting.hang");
	expect(path.length).toBe(22);
	expect(path).not.toContain("meeting");
});

test("grouped roundtrip", async () => {
	const p = await pair("video");
	const group = await p.producer.appendGroup({ timestamp: ms(1), payload: text("frame-zero") });
	expect(group.start).toBe(1n);
	await group.writeFrame({ timestamp: ms(2), payload: text("frame-one") });
	group.finish();

	const received = await recvGroup(p.consumer);
	expect(received.start).toBe(1n);
	const first = await received.readFrame();
	expect(decoder.decode(first?.payload)).toBe("frame-zero");
	expect(first?.timestamp?.as(Time.Timescale.MILLI)).toBe(1);
	expect(await readText(received)).toBe("frame-one");
	expect(await received.readFrame()).toBeUndefined();
});

test("datagram roundtrip", async () => {
	const p = await pair("audio");
	await p.dg.producer.write({ timestamp: ms(5), payload: text("opus") });
	const datagram = defined(await p.dg.consumer.recv());
	expect(datagram.timestamp?.as(Time.Timescale.MILLI)).toBe(5);
	expect(decoder.decode(datagram.payload)).toBe("opus");
});

// Each group seals under a key of its own, so a group's ciphertext does not open as another's.
test("each group has its own key", async () => {
	const generation = consume(credential().produce("meeting.hang"));
	const keys = keysOf(generation, "video", GROUP);
	expect(await keys.bytes(1n)).not.toEqual(await keys.bytes(2n));
	const bytes = await seal(generation, "video", GROUP, 1n, 0, "same");
	const iv = openNonce(1n, 0, bytes.byteLength, MAX_GROUPED_PAYLOAD);
	expect(await failure(keys.key(2n).decrypt(iv, bytes))).toBe("authentication");
});

// One run of 2^16 datagram timestamps shares a key, and the next run takes another.
test("datagram runs share a key", async () => {
	const keys = keysOf(consume(credential().produce("meeting.hang")), "audio", DATAGRAM);
	const run = 1n << BigInt(DATAGRAM_KEY_SHIFT);
	expect(keys.key(0n).index).toBe(keys.key(run - 1n).index);
	expect(keys.key(run).index).toBe(1n);
	expect(await keys.bytes(0n)).not.toEqual(await keys.bytes(1n));
	// A cached key covers its run and no other.
	const first = keys.key(5n);
	expect(keys.keyIn(first, run - 1n)).toBe(first);
	expect(keys.keyIn(first, run)).not.toBe(first);
});

// A reader crossing into the next run of timestamps derives that run's key, and one reordered
// back into an earlier run still opens.
test("datagrams cross runs", async () => {
	const p = await pair("audio");
	const run = 2 ** DATAGRAM_KEY_SHIFT;
	for (const at of [1, run - 1, run, 3 * run + 7]) {
		await p.dg.producer.write({ timestamp: ms(at), payload: text("x") });
		expect((await p.dg.consumer.recv())?.timestamp.as(Time.Timescale.MILLI)).toBe(at);
	}
	p.dg.net.write({ timestamp: ms(run + 1), payload: await sealed(p, DATAGRAM, BigInt(run + 1), 0, "late") });
	expect(datagramText(await p.dg.consumer.recv())).toBe("late");
	expect(p.dg.consumer.rejected).toBe(0);
});

test("datagram timestamps must rise and group keys are independent", async () => {
	const p = await pair("video");
	const subscriber = p.dg.net.consume();
	expect((await p.producer.appendGroup({ timestamp: ms(0), payload: text("x") })).start).toBe(0n);
	expect((await p.producer.appendGroup({ timestamp: ms(5), payload: text("x") })).start).toBe(5n);
	await p.dg.producer.write({ timestamp: ms(1), payload: text("x") });
	expect((await p.producer.appendGroup({ timestamp: ms(6), payload: text("x") })).start).toBe(6n);
	expect(await failure(p.producer.appendGroup({ timestamp: ms(6), payload: text("x") }))).toBe("reuse");
	expect(await failure(p.producer.appendGroup({ timestamp: ms(3), payload: text("x") }))).toBe("reuse");
	expect(await failure(p.dg.producer.write({ timestamp: ms(1), payload: text("x") }))).toBe("reuse");
	expect(await failure(p.dg.producer.write({ timestamp: ms(0), payload: text("x") }))).toBe("reuse");

	// Only the one admitted datagram reached the net track: a later sentinel is next.
	expect((await subscriber.recv())?.timestamp.value).toBe(1);
	p.dg.net.write({ timestamp: ms(8), payload: new Uint8Array() });
	expect((await subscriber.recv())?.timestamp.value).toBe(8);
});

test("oversize payloads are refused before an identity is spent", async () => {
	const p = await pair("audio");
	expect(
		await failure(p.dg.producer.write({ timestamp: ms(1), payload: new Uint8Array(MAX_DATAGRAM_PLAINTEXT + 1) })),
	).toBe("oversize");
	await p.dg.producer.write({ timestamp: ms(1), payload: new Uint8Array(MAX_DATAGRAM_PLAINTEXT) });

	const huge = new Uint8Array(MAX_GROUPED_PLAINTEXT + 1);
	expect(await failure(p.producer.appendGroup({ timestamp: ms(1), payload: huge }))).toBe("oversize");
	const group = await p.producer.appendGroup({ timestamp: ms(1), payload: text("ok") });
	expect(await failure(group.writeFrame({ timestamp: ms(1), payload: huge }))).toBe("oversize");
	group.finish();
	expect(await readText(await recvGroup(p.consumer))).toBe("ok");
});

test("a broadcast speaks semantic names and puts physical names on the wire", async () => {
	const generation = credential().produce("meeting.hang");
	const net = new Broadcast.Producer();
	const producer = new Protected.Producer(net, generation);
	const video = defined(await producer.createTrack("video", { timescale: Time.Timescale.MILLI }));
	const physical = await generation.name("video");
	expect(video.name).toBe("video");
	expect(video.physical).toBe(physical);

	const track = await new Protected.Consumer(net.consume(), consume(generation)).track("video");
	expect(track.name).toBe("video");
	expect(track.physical).toBe(physical);
	const consumer = track.subscribe({ ranges: [{}] });
	expect(consumer.name).toBe("video");
	const group = await video.appendGroup({ timestamp: ms(1), payload: text("frame") });
	group.finish();
	expect(await readText(await recvGroup(consumer))).toBe("frame");
	consumer.close();
	video.finish();
	video.close();
	net.close();
});

// A relay answering a request for one broadcast with another broadcast's instance and tracks
// under the same credential is refused: both the names and the keys bind the broadcast.
test("another broadcast under the same credential is refused", async () => {
	const cred = credential();
	const lobby = cred.produce("lobby.hang");
	const net = new Broadcast.Producer();
	const video = defined(
		await new Protected.Producer(net, lobby).createTrack("video", {
			timescale: Time.Timescale.MILLI,
			maxAge: null,
		}),
	);
	(await video.appendGroup({ timestamp: ms(1), payload: text("lobby") })).finish();

	// The meeting's subscriber binds the instance the relay presents: the lobby's.
	const swapped = cred.consume("meeting.hang", lobby.instance);
	expect(await swapped.name("video")).not.toBe(await lobby.name("video"));

	// Renaming the lobby's track to the name the subscriber asks for still does not open.
	const renamed = defined(
		net.createTrack(await swapped.name("video"), { timescale: Time.Timescale.MILLI, maxAge: null }),
	);
	renamed
		.appendGroup({ timestamp: ms(1), payload: await seal(consume(lobby), "video", GROUP, 1n, 0, "lobby") })
		.finish();
	const reader = (await new Protected.Consumer(net.consume(), swapped).track("video")).subscribe({ ranges: [{}] });
	expect(await failure((await recvGroup(reader)).readFrame())).toBe("authentication");
	reader.close();
	net.close();
});

// An application protects a single track it already holds, under a name both ends agree on,
// without the broadcast wrapper choosing the track's wire name.
test("a plain-named track is protected alone", async () => {
	const generation = credential().produce("meeting.hang");
	const net = netTrack("control");
	const producer = await generation.produce(net, "control");
	expect(producer.physical).toBe("control");
	const subscriber = consume(generation).consume(subscribe(net), "control");
	expect(subscriber.physical).toBe("control");
	(await producer.appendGroup({ timestamp: ms(1), payload: text("command") })).finish();
	expect(await readText(await recvGroup(subscriber))).toBe("command");

	// The key binds the semantic name both ends pass, not the wire name.
	const other = consume(generation).consume(subscribe(net), "status");
	expect(await failure((await recvGroup(other)).readFrame())).toBe("authentication");

	// A datagram track the same way.
	const raw = new NetDatagram.Producer("pings", { timescale: Time.Timescale.MILLI });
	const pings = await generation.produceDatagrams(raw, "pings");
	const reader = consume(generation).consumeDatagrams(raw.consume(), "pings");
	await pings.write({ timestamp: ms(3), payload: text("ping") });
	expect(datagramText(await reader.recv())).toBe("ping");
});

// A broadcast as a session hands it out: no producer, so it ends once no handle holds it.
class SessionBroadcast extends Broadcast.Consumer {
	// biome-ignore lint/complexity/noUselessConstructor: widens the protected base constructor to public
	constructor() {
		super();
	}
}

test("closing a protected consumer releases its broadcast handle", () => {
	const generation = credential().produce("meeting.hang");
	const net = new SessionBroadcast();
	const consumer = new Protected.Consumer(net, consume(generation));
	expect(consumer.closed.peek()).toBeUndefined();
	consumer.close();
	consumer.close();
	expect(consumer.closed.peek()).toBeNull();
});

test("closing a protected consumer leaves a produced broadcast to its producer", () => {
	const generation = credential().produce("meeting.hang");
	const net = new Broadcast.Producer();
	const consumer = new Protected.Consumer(net.consume(), consume(generation));
	consumer.close();
	expect(net.closed.peek()).toBeUndefined();
	net.close();
	expect(consumer.closed.peek()).toBeNull();
});

test("closing a protected producer ends its broadcast", () => {
	const producer = new Protected.Producer(new Broadcast.Producer(), credential().produce("meeting.hang"));
	expect(producer.closed.peek()).toBeUndefined();
	producer.close();
	producer.close();
	expect(producer.closed.peek()).toBeNull();
});

test("a re-created track resumes above its marks", async () => {
	const generation = credential().produce("meeting.hang");
	const name = await generation.name("video");
	const first = await generation.produce(netTrack(name), "video");
	await first.appendGroup({ timestamp: ms(4), payload: text("") });
	first.close();

	// Reopening the name, on any output, resumes above every start written before.
	const again = defined(
		await new Protected.Producer(new Broadcast.Producer(), generation).createTrack("video", {
			timescale: Time.Timescale.MILLI,
		}),
	);
	for (const start of [0, 4]) {
		expect(await failure(again.appendGroup({ timestamp: ms(start), payload: text("") }))).toBe("reuse");
	}
	expect((await again.appendGroup({ timestamp: ms(5), payload: text("") })).start).toBe(5n);
	// Two live producers of the name share one start namespace.
	const other = await generation.produce(netTrack(name), "video");
	expect(await failure(other.appendGroup({ timestamp: ms(5), payload: text("") }))).toBe("reuse");
	expect((await other.appendGroup({ timestamp: ms(6), payload: text("") })).start).toBe(6n);
	expect(await failure(again.appendGroup({ timestamp: ms(6), payload: text("") }))).toBe("reuse");

	// A datagram track of the name has timestamps of its own, and resumes above them too.
	const datagrams = async () =>
		generation.produceDatagrams(new NetDatagram.Producer(name, { timescale: Time.Timescale.MILLI }), "video");
	await (await datagrams()).write({ timestamp: ms(0), payload: text("x") });
	const second = await datagrams();
	expect(await failure(second.write({ timestamp: ms(0), payload: text("x") }))).toBe("reuse");
	await second.write({ timestamp: ms(1), payload: text("x") });

	// A new instance is a new publisher.
	const fresh = generation.credential.produce("meeting.hang");
	const track = await fresh.produce(netTrack(await fresh.name("video")), "video");
	expect((await track.appendGroup({ timestamp: ms(0), payload: text("") })).start).toBe(0n);

	// Consuming never claims.
	consume(generation).consume(subscribe(netTrack(name)), "video");
	expect(generation.claims).toBe(2);
});

test("a lone surrogate is refused rather than aliasing U+FFFD", async () => {
	const generation = credential().produce("meeting.hang");
	expect(await failure(generation.name("\ud800"))).toBe("identity");
	expect(await failure(generation.credential.path("\ud800"))).toBe("identity");
	const producer = new Protected.Producer(new Broadcast.Producer(), generation);
	await producer.createTrack("�");
	expect(await failure(producer.createTrack("\ud800"))).toBe("identity");
	// Its UTF-8 would be U+FFFD's, so claiming it would share that track's key and nonces.
	const aliased = netTrack(await generation.name("�"));
	expect(await failure(generation.produce(aliased, "\ud800"))).toBe("identity");
	expect(aliased.closed.peek()).toBeInstanceOf(Failure);
});

test("recovering a name claims nothing", async () => {
	const generation = credential().produce("meeting.hang");
	const name = await generation.name("video");
	expect(await generation.open(name)).toBe("video");
	// Opening a name neither claims it nor derives its payload keys.
	expect(generation.claims).toBe(0);
	// The same semantic name under another instance of the same credential does not open.
	const other = await credential().produce("meeting.hang").name("video");
	expect(await failure(generation.open(other))).toBe("authentication");
});

test("a new instance authenticates while the old one does not", async () => {
	const cred = credential();
	const old = consume(cred.produce("meeting.hang"));
	const fresh = cred.produce("meeting.hang");
	expect(await old.name("video")).not.toBe(await fresh.name("video"));

	const net = netTrack(await fresh.name("video"));
	const producer = await fresh.produce(net, "video");
	const group = await producer.appendGroup({ timestamp: ms(1), payload: text("fresh") });
	group.finish();

	const consumer = consume(fresh).consume(subscribe(net), "video");
	expect(await readText(await recvGroup(consumer))).toBe("fresh");

	// The old generation derives a different key for the same semantic name.
	const stale = old.consume(subscribe(net), "video");
	expect(await failure((await recvGroup(stale)).readFrame())).toBe("authentication");
});

test("refusals before AEAD derive nothing", async () => {
	expect(thrown(() => openNonce(0n, 0, 3, MAX_GROUPED_PAYLOAD))).toBe("oversize");
	expect(thrown(() => openNonce(0n, 2 ** 32, 32, MAX_GROUPED_PAYLOAD))).toBe("identity");
	// Identity is checked before size, as in every core.
	expect(thrown(() => sealNonce(2n ** 53n, 0, MAX_GROUPED_PAYLOAD, MAX_GROUPED_PAYLOAD))).toBe("identity");
	expect(thrown(() => keysOf(consume(credential().produce("meeting.hang")), "video", GROUP).key(2n ** 53n))).toBe(
		"identity",
	);
});

test("a grouped failure ends the track with its code", async () => {
	for (const [tamper, expected] of [
		[true, "authentication"],
		// Shorter than the tag: no group-level matching decides whether it ends the track.
		[false, "oversize"],
	] as const) {
		const p = await pair("video");
		const group = await p.producer.appendGroup({ timestamp: ms(1), payload: text("ok") });
		group.finish();

		// A bad second group, written straight to the net track.
		const payload = await sealed(p, GROUP, 2n, 0, "ok", tamper);
		p.net.appendGroup({ timestamp: ms(2), payload: tamper ? payload : payload.subarray(0, 15) }).finish();

		expect(await readText(await recvGroup(p.consumer))).toBe("ok");
		const forged = await recvGroup(p.consumer);
		expect(await failure(forged.readFrame())).toBe(expected);
		expect(await failure(p.consumer.recvGroup())).toBe(expected);
		await p.dg.producer.write({ timestamp: ms(3), payload: text("independent") });
		expect(datagramText(await p.dg.consumer.recv())).toBe("independent");
	}
});

test("grouped failure wakes pending reads and releases demand", async () => {
	const p = await pair("video");
	const demand = p.net.demand();
	expect(demand.wanted.peek()).toBe(true);

	// One authentic frame, then silence. The group and the track stay open.
	const open = p.net.appendGroup({ timestamp: ms(0), payload: await sealed(p, GROUP, 0n, 0, "ok") });
	const bad = p.net.appendGroup({ timestamp: ms(1), payload: await sealed(p, GROUP, 1n, 0, "nope", true) });
	const badDemand = bad.demand();

	const good = await recvGroup(p.consumer);
	expect(await readText(good)).toBe("ok");
	const forged = await recvGroup(p.consumer);
	expect(badDemand.wanted.peek()).toBe(true);

	// Sibling frame, next group, and datagram reads have nothing to return until the failure.
	const frame = good.readFrame();
	const nextGroup = p.consumer.recvGroup();
	const datagram = p.dg.consumer.recv();

	expect(await failure(forged.readFrame())).toBe("authentication");
	expect(await failure(frame)).toBe("authentication");
	expect(await failure(nextGroup)).toBe("authentication");
	await p.dg.producer.write({ timestamp: ms(3), payload: text("independent") });
	expect(datagramText(await datagram)).toBe("independent");

	expect(demand.wanted.peek()).toBe(false);
	expect(badDemand.wanted.peek()).toBe(false);
	expect(open.demand().wanted.peek()).toBe(false);
	expect(p.net.closed.peek()).toBeUndefined();
});

test("a grouped failure leaves the independent datagram track readable", async () => {
	const p = await pair("audio");
	p.net.appendGroup({ timestamp: ms(0), payload: await sealed(p, GROUP, 0n, 0, "nope", true) });
	p.dg.net.write({ timestamp: ms(0), payload: await sealed(p, DATAGRAM, 0n, 0, "late") });
	const forged = await recvGroup(p.consumer);

	const hold = holdFirstOpen();
	try {
		const read = forged.readFrame();
		await hold.opening;
		// The datagram track opens on its own while the forged grouped open is still held.
		expect(datagramText(await p.dg.consumer.recv())).toBe("late");
		hold.release();
		expect(await failure(read)).toBe("authentication");
	} finally {
		hold.restore();
	}
});

test("opens across a track's groups run one at a time", async () => {
	const p = await pair("video");
	await p.producer.appendGroup({ timestamp: ms(1), payload: text("a") });
	await p.producer.appendGroup({ timestamp: ms(2), payload: text("b") });
	const a = await recvGroup(p.consumer);
	const b = await recvGroup(p.consumer);

	const hold = holdFirstOpen();
	const admit = queued(2);
	try {
		const readA = readText(a);
		await hold.opening;
		const readB = readText(b);
		await admit.done;
		// B is queued but waits for A's open instead of starting its own.
		expect(hold.calls).toBe(1);
		hold.release();
		expect(await Promise.all([readA, readB])).toEqual(["a", "b"]);
		expect(hold.calls).toBe(2);
	} finally {
		hold.restore();
		admit.restore();
	}
});

test("closing the track consumer releases demand while a group is held", async () => {
	const p = await pair("video");
	const demand = p.net.demand();
	const open = await p.producer.appendGroup({ timestamp: ms(1), payload: text("ok") });

	const group = await recvGroup(p.consumer);
	p.consumer.close();
	// The unsubscribe lands on the next microtask.
	while (demand.wanted.peek()) await Promise.resolve();

	// The held group is not failed by the unsubscribe: it ends after what it holds, as in @moq/net.
	expect(await readText(group)).toBe("ok");
	await open.writeFrame({ timestamp: ms(2), payload: text("next") });
	expect(await group.readFrame()).toBeUndefined();
});

test("a bad datagram is dropped, counted, and keeps demand", async () => {
	const p = await pair("audio");
	const demand = p.net.demand();
	const open = await p.producer.appendGroup({ timestamp: ms(1), payload: text("ok") });
	p.dg.net.write({ timestamp: ms(1), payload: await sealed(p, DATAGRAM, 1n, 0, "nope", true) });

	const good = await recvGroup(p.consumer);
	expect(await readText(good)).toBe("ok");
	// The parked grouped read survives the bad datagram: it later resolves with a newer frame.
	const frame = good.readFrame();

	await p.dg.producer.write({ timestamp: ms(2), payload: text("next") });
	expect(datagramText(await p.dg.consumer.recv())).toBe("next");
	expect(p.dg.consumer.rejected).toBe(1);
	expect(demand.wanted.peek()).toBe(true);

	await open.writeFrame({ timestamp: ms(4), payload: text("still") });
	expect(decoder.decode((await frame)?.payload)).toBe("still");
});

test("a forged datagram does not burn the identity", async () => {
	const p = await pair("audio");
	await p.dg.producer.write({ timestamp: ms(0), payload: text("one") });
	p.dg.net.write({ timestamp: ms(1), payload: await sealed(p, DATAGRAM, 1n, 0, "two", true) });
	await p.dg.producer.write({ timestamp: ms(1), payload: text("two") });

	expect(datagramText(await p.dg.consumer.recv())).toBe("one");
	expect(datagramText(await p.dg.consumer.recv())).toBe("two");
	expect(p.dg.consumer.rejected).toBe(1);
});

// A forged datagram in another run derives that run's key but keeps the reader's cached one.
test("forged runs do not evict the key", async () => {
	const p = await pair("audio");
	const run = 2 ** DATAGRAM_KEY_SHIFT;
	await p.dg.producer.write({ timestamp: ms(1), payload: text("one") });
	p.dg.net.write({ timestamp: ms(5 * run), payload: new Uint8Array(32) });
	await p.dg.producer.write({ timestamp: ms(2), payload: text("two") });
	expect(datagramText(await p.dg.consumer.recv())).toBe("one");
	expect(datagramText(await p.dg.consumer.recv())).toBe("two");
	expect(p.dg.consumer.rejected).toBe(1);
});

test("a datagram no publisher could seal is dropped and counted", async () => {
	const p = await pair("audio", false);
	const key = (value: bigint) => Time.Timestamp.unscaled(value);
	const sealedAt = await sealed(p, DATAGRAM, 0n, 0, "x");
	p.dg.net.write({ timestamp: key(1n), payload: new Uint8Array(MAX_DATAGRAM_PAYLOAD + 1) });
	p.dg.net.write({ timestamp: key(2n), payload: sealedAt.subarray(0, 3) });
	await p.dg.producer.write({ timestamp: key(2n ** 53n - 1n), payload: text("last") });
	// A key past 2^53-1 has no unscaled timestamp in JavaScript, so it never reaches a seal.
	expect(() => key(2n ** 53n)).toThrow(RangeError);

	expect(datagramText(await p.dg.consumer.recv())).toBe("last");
	expect(p.dg.consumer.rejected).toBe(2);
});

test("duplicate datagrams are suppressed inside a bounded window", async () => {
	const p = await pair("audio");
	const replay = await sealed(p, DATAGRAM, 0n, 0, "once");
	p.dg.net.write({ timestamp: ms(0), payload: replay });
	p.dg.net.write({ timestamp: ms(0), payload: replay });
	p.dg.net.write({ timestamp: ms(1), payload: await sealed(p, DATAGRAM, 1n, 0, "x") });
	expect(datagramText(await p.dg.consumer.recv())).toBe("once");
	expect(datagramText(await p.dg.consumer.recv())).toBe("x");
	expect(p.dg.consumer.rejected).toBe(1);

	// Once the window slides past it, the same ciphertext opens again.
	for (let sequence = 2n; sequence <= BigInt(DATAGRAM_WINDOW); sequence++) {
		p.dg.net.write({
			timestamp: ms(Number(sequence)),
			payload: await sealed(p, DATAGRAM, sequence, 0, "x"),
		});
		expect(datagramText(await p.dg.consumer.recv())).toBe("x");
	}
	p.dg.net.write({ timestamp: ms(0), payload: replay });
	expect(datagramText(await p.dg.consumer.recv())).toBe("once");
});

test("releasing an unfinished producer cancels queued writes and held groups", async () => {
	const p = await pair("video");
	const group = await p.producer.appendGroup({ timestamp: ms(1), payload: text("first") });
	const received = await recvGroup(p.consumer);
	expect(await readText(received)).toBe("first");
	const tail = received.readFrame().catch((error) => error);
	const datagram = group.writeFrame({ timestamp: ms(2), payload: text("queued") });
	const pending = Promise.allSettled([datagram]);
	p.producer.close();
	const [result] = await pending;
	expect(result.status).toBe("rejected");
	const cancelled = p.net.closed.peek();
	expect(cancelled).toBeInstanceOf(NetError.Stream);
	expect(cancelled).toMatchObject({ code: StreamCode.Cancel });
	expect(await tail).toBe(cancelled);
	await expect(group.writeFrame({ timestamp: ms(3), payload: text("late") })).rejects.toBe(cancelled);
});

test("finish then release drains pending writes before the end", async () => {
	const p = await pair("video");
	const group = await p.producer.appendGroup({ timestamp: ms(1), payload: text("a") });
	const writes = [
		group.writeFrame({ timestamp: ms(2), payload: text("b") }),
		group.writeFrame({ timestamp: ms(3), payload: text("c") }),
	];
	group.finish();
	p.producer.finish();
	p.producer.close();
	await Promise.all(writes);

	const received = await recvGroup(p.consumer);
	expect(await readText(received)).toBe("a");
	expect(await readText(received)).toBe("b");
	expect(await readText(received)).toBe("c");
	expect(await received.readFrame()).toBeUndefined();
	expect(await p.consumer.recvGroup()).toBeUndefined();
	expect(await group.closed).toBeNull();
	expect(await p.producer.closed).toBeNull();
	expect(
		await failure(group.writeFrame({ timestamp: ms(4), payload: text("d") })).catch((err: Error) => err.message),
	).toBe("group is closed");
});

test("a declared track end leaves existing groups writable and abortable", async () => {
	const p = await pair("video");
	const group = await p.producer.appendGroup({ timestamp: ms(1), payload: text("first") });
	const received = await recvGroup(p.consumer);
	expect(await readText(received)).toBe("first");
	p.producer.finish();
	await group.writeFrame({ timestamp: ms(2), payload: text("last") });
	expect(await readText(received)).toBe("last");
	expect(p.producer.closed.peek()).toBeUndefined();
	await expect(p.producer.appendGroup({ timestamp: ms(3), payload: text("x") })).rejects.toThrow("track is closed");
	const aborted = new Error("unfinished group");
	p.producer.abort(aborted);
	expect(await p.producer.closed).toBe(aborted);
	expect(await group.closed).toBe(aborted);
	await expect(received.readFrame()).rejects.toBe(aborted);
});

test("abort after declaring an end stops an in-flight seal and its queued writes", async () => {
	const p = await pair("video");
	const group = await p.producer.appendGroup({ timestamp: ms(1), payload: text("first") });
	const encrypt = Key.prototype.encrypt;
	let release!: () => void;
	const gate = new Promise<void>((resolve) => {
		release = resolve;
	});
	let entered!: () => void;
	const sealing = new Promise<void>((resolve) => {
		entered = resolve;
	});
	let seals = 0;
	Key.prototype.encrypt = async function (this: Key, ...args: Parameters<Key["encrypt"]>) {
		seals++;
		entered();
		await gate;
		return encrypt.apply(this, args);
	};
	try {
		const frame = group.writeFrame({ timestamp: ms(2), payload: text("in flight") });
		await sealing;
		const datagram = group.writeFrame({ timestamp: ms(3), payload: text("queued") });
		const pending = Promise.allSettled([frame, datagram]);
		p.producer.finish();
		expect(p.producer.closed.peek()).toBeUndefined();
		const aborted = new Error("cancel during encryption");
		p.producer.abort(aborted);
		release();
		expect(await pending).toEqual([
			{ status: "rejected", reason: aborted },
			{ status: "rejected", reason: aborted },
		]);
		expect(seals).toBe(1);
		expect(await group.closed).toBe(aborted);
		expect(await p.producer.closed).toBe(aborted);
	} finally {
		Key.prototype.encrypt = encrypt;
		release();
	}
});

test("the pump keeps frame ordinals in submit order", async () => {
	const p = await pair("video");
	const writes: Promise<void>[] = [];
	const datagrams: Promise<void>[] = [];
	// Read datagrams live, as they are written: the net track holds one only for 20 ms, which
	// sealing and opening the frames below can outlast.
	const live = (async () => {
		const texts: string[] = [];
		for (let i = 2; i < 200; i += 50) texts.push(datagramText(await p.dg.consumer.recv()));
		return texts;
	})();
	const groups = await Promise.all(
		[0, 1].map((i) => p.producer.appendGroup({ timestamp: ms(i), payload: text(`frame-${i}`) })),
	);
	for (let i = 2; i < 200; i++) {
		writes.push(groups[i % 2].writeFrame({ timestamp: ms(i), payload: text(`frame-${i}`) }));
		if (i % 50 === 2) datagrams.push(p.dg.producer.write({ timestamp: ms(i), payload: text(`datagram-${i}`) }));
	}
	for (const group of groups) group.finish();
	await Promise.all(writes);
	await Promise.all(datagrams);

	for (let g = 0; g < 2; g++) {
		const received = await recvGroup(p.consumer);
		for (let i = g; i < 200; i += 2) expect(await readText(received)).toBe(`frame-${i}`);
		expect(await received.readFrame()).toBeUndefined();
	}
	expect(await live).toEqual([2, 52, 102, 152].map((i) => `datagram-${i}`));
});

test("concurrent reads open in transport order", async () => {
	const p = await pair("video");
	const group = await p.producer.appendGroup({ timestamp: ms(0), payload: text("frame-0") });
	for (let i = 1; i < 50; i++) void group.writeFrame({ timestamp: ms(i), payload: text(`frame-${i}`) });
	group.finish();
	const received = await recvGroup(p.consumer);
	const reads = Array.from({ length: 51 }, () => received.readFrame());
	const frames = await Promise.all(reads);
	expect(frames.slice(0, 50).map((frame) => decoder.decode(frame?.payload))).toEqual(
		Array.from({ length: 50 }, (_, i) => `frame-${i}`),
	);
	expect(frames[50]).toBeUndefined();
});

test("aborting a group rejects its pending writes", async () => {
	const p = await pair("video");
	const group = await p.producer.appendGroup({ timestamp: ms(1), payload: text("zero") });
	const first = group.writeFrame({ timestamp: ms(1), payload: text("a") });
	const second = group.writeFrame({ timestamp: ms(2), payload: text("b") });
	group.abort();
	const settled = await Promise.allSettled([first, second]);
	expect(settled.map((result) => result.status)).toEqual(["rejected", "rejected"]);
	const abort = (settled[0] as PromiseRejectedResult).reason;
	expect(abort).toBeInstanceOf(Error);
	expect((settled[1] as PromiseRejectedResult).reason).toBe(abort);
	await expect(group.writeFrame({ timestamp: ms(3), payload: text("c") })).rejects.toBe(abort);

	// Other groups on the track carry on.
	const next = await p.producer.appendGroup({ timestamp: ms(4), payload: text("next") });
	next.finish();
	const received = await recvGroup(p.consumer);
	expect(received.start).toBe(1n);
	expect(await readText(received)).toBe("zero");
	// A reader sees the net group's retryable abort.
	expect(await received.readFrame().catch((err) => err)).toMatchObject({ code: StreamCode.Cancel });
	expect(await readText(await recvGroup(p.consumer))).toBe("next");
});

test("aborting a track rejects pending writes on it and its groups", async () => {
	const p = await pair("video");
	const group = await p.producer.appendGroup({ timestamp: ms(1), payload: text("zero") });
	const frame = group.writeFrame({ timestamp: ms(1), payload: text("a") });
	const datagram = group.writeFrame({ timestamp: ms(2), payload: text("queued") });
	const opening = p.producer.appendGroup({ timestamp: ms(3), payload: text("queued") });
	const abort = new Error("cancelled");
	p.producer.abort(abort);
	expect(await Promise.allSettled([frame, datagram, opening])).toEqual([
		{ status: "rejected", reason: abort },
		{ status: "rejected", reason: abort },
		{ status: "rejected", reason: abort },
	]);
	await expect(p.producer.appendGroup({ timestamp: ms(4), payload: text("x") })).rejects.toBe(abort);
	expect(p.net.closed.peek()).toBe(abort);
});

test("an abort stops queued datagrams before they seal", async () => {
	const p = await pair("audio");
	const encrypt = Key.prototype.encrypt;
	let seals = 0;
	Key.prototype.encrypt = function (this: Key, ...args: Parameters<Key["encrypt"]>) {
		seals++;
		return encrypt.apply(this, args);
	};
	try {
		const abort = new Error("abort");
		const write = p.dg.producer.write({ timestamp: ms(1), payload: text("x") });
		p.dg.producer.abort(abort);
		await expect(write).rejects.toBe(abort);
		expect(seals).toBe(0);
	} finally {
		Key.prototype.encrypt = encrypt;
	}
});

test("a finished group and a released declared track keep their promised drain", async () => {
	const p = await pair("video");
	const group = await p.producer.appendGroup({ timestamp: ms(1), payload: text("zero") });
	const frame = group.writeFrame({ timestamp: ms(1), payload: text("frame") });
	group.finish();
	group.abort();
	const datagram = p.dg.producer.write({ timestamp: ms(2), payload: text("datagram") });
	p.producer.finish();
	p.producer.close();
	p.producer.abort(new Error("late"));
	await Promise.all([frame, datagram]);

	expect(await p.net.closed).toBeNull();
	const received = await recvGroup(p.consumer);
	expect(await readText(received)).toBe("zero");
	expect(await readText(received)).toBe("frame");
	expect(await received.readFrame()).toBeUndefined();
	expect(datagramText(await p.dg.consumer.recv())).toBe("datagram");
});

test("a refused timestamp does not burn the frame", async () => {
	const p = await pair("video");
	await p.net.info();
	const group = await p.producer.appendGroup({ timestamp: ms(1), payload: text("ok") });
	await expect(
		group.writeFrame({ timestamp: Time.Timestamp.unscaled(group.start), payload: text("untimed") }),
	).rejects.toThrow("timestamp");
	await group.writeFrame({ timestamp: ms(1), payload: text("next") });
	group.finish();
	const received = await recvGroup(p.consumer);
	expect(await readText(received)).toBe("ok");
	expect(await readText(received)).toBe("next");
});

test("produce waits for an unaccepted track's timescale", async () => {
	const generation = credential().produce("meeting.hang");
	const net = new NetTrack.Producer(await generation.name("audio"));
	const consumer = consume(generation).consume(subscribe(net), "audio");
	const producing = generation.produce(net, "audio");
	net.accept({ timescale: Time.Timescale.MILLI });
	const producer = await producing;

	// The timescale is known from the start, so mismatches spend neither a start nor a frame.
	await expect(
		producer.appendGroup({ timestamp: Time.Timestamp.unscaled(1n), payload: text("untimed") }),
	).rejects.toThrow("timestamp");
	const group = await producer.appendGroup({ timestamp: ms(1), payload: text("frame") });
	expect(group.start).toBe(1n);
	group.finish();
	expect(await readText(await recvGroup(consumer))).toBe("frame");

	// A track closed before it is accepted never produces.
	const closed = new NetTrack.Producer(await generation.name("video"));
	const refused = generation.produce(closed, "video");
	closed.abort(new Error("gone"));
	await expect(refused).rejects.toThrow("gone");
});

test("a timestamp out of range at the track's timescale spends nothing", async () => {
	const generation = credential().produce("meeting.hang");
	const net = defined(
		new Broadcast.Producer().createTrack(await generation.name("video"), {
			timescale: Time.Timescale.NANO,
		}),
	);
	const consumer = consume(generation).consume(subscribe(net), "video");
	const producer = await generation.produce(net, "video");
	const huge = new Time.Timestamp(Number.MAX_SAFE_INTEGER, Time.Timescale.MILLI);

	await expect(producer.appendGroup({ timestamp: huge, payload: text("x") })).rejects.toBeInstanceOf(
		NetError.TimestampMismatch,
	);
	const group = await producer.appendGroup({ timestamp: ms(1), payload: text("frame") });
	await expect(group.writeFrame({ timestamp: huge, payload: text("x") })).rejects.toBeInstanceOf(
		NetError.TimestampMismatch,
	);
	group.finish();
	expect(await readText(await recvGroup(consumer))).toBe("frame");
});

test("a grouped failure skips opens queued behind it", async () => {
	const p = await pair("video");
	p.net.appendGroup({ timestamp: ms(0), payload: await sealed(p, GROUP, 0n, 0, "nope", true) });
	p.net.appendGroup({ timestamp: ms(1), payload: await sealed(p, GROUP, 1n, 0, "ok") });
	p.dg.net.write({ timestamp: ms(0), payload: await sealed(p, DATAGRAM, 0n, 0, "late") });
	const forged = await recvGroup(p.consumer);
	const held = await recvGroup(p.consumer);

	const hold = holdFirstOpen();
	const admit = queued(2);
	try {
		const reads = [forged.readFrame(), held.readFrame()];
		await admit.done;
		hold.release();
		expect(await Promise.all(reads.map(failure))).toEqual(["authentication", "authentication"]);
		expect(hold.calls).toBe(1);
	} finally {
		hold.restore();
		admit.restore();
	}
});

test("a failed net write after encryption aborts the group", async () => {
	const p = await pair("video");
	const group = await p.producer.appendGroup({ timestamp: ms(0), payload: text("first") });
	const failure = new Error("net write failed");
	const write = spyOn(NetGroup.Producer.prototype, "writeFrame").mockImplementation(() => {
		throw failure;
	});
	try {
		// Encryption spent the identity, so a failed net write must end this group.
		await expect(group.writeFrame({ timestamp: ms(1), payload: text("over") })).rejects.toThrow(failure);
		await expect(group.writeFrame({ timestamp: ms(2), payload: text("after") })).rejects.toThrow(failure);
	} finally {
		write.mockRestore();
	}
});

test("a group read past the first frame opens at its transport index", async () => {
	const p = await pair("video");
	const group = await p.producer.appendGroup({ timestamp: ms(1), payload: text("zero") });
	await group.writeFrame({ timestamp: ms(2), payload: text("one") });
	group.finish();

	// Skip frame 0 on the net cursor before wrapping, as a resumed subscription would.
	const net = await subscribe(p.net).recvGroup();
	if (!net) throw new Error("expected a net group");
	expect(net.tryReadFrame()).toBeDefined();
	const keys = keysOf(p.consuming, p.semantic, GROUP);
	const wrapped = Group.Consumer.make(net, { pump: new Pump(), keys, terminal: new Terminal(subscribe(p.net)) });
	expect(await readText(wrapped)).toBe("one");
});

test("credentials take fresh or stable instances and consumers bind them", async () => {
	const cred = credential();
	const first = cred.produce("meeting.hang");
	const second = cred.produce("meeting.hang");
	expect(first.instance).not.toBe(second.instance);
	expect(await first.name("video")).not.toBe(await second.name("video"));
	const bound = consume(first);
	expect(bound.instance).toBe(first.instance);
	expect(bound.broadcast).toBe("meeting.hang");
	expect(await bound.name("video")).toBe(await first.name("video"));
	expect(bound.credential.kid).toBe(cred.kid);

	// A stable instance derives the same names and keys every time.
	const stable = Identity.parse("device-7");
	const again = [cred.produce("meeting.hang", stable), cred.produce("meeting.hang", stable)];
	expect(again[0].instance).toBe(stable);
	expect(await again[0].name("video")).toBe(await again[1].name("video"));
	expect(await keysOf(consume(again[0]), "video", GROUP).bytes(9n)).toEqual(
		await keysOf(consume(again[1]), "video", GROUP).bytes(9n),
	);
	// The two share claims, so neither can reuse a start the other wrote.
	const video = await again[0].produce(netTrack(await again[0].name("video")), "video");
	(await video.appendGroup({ timestamp: ms(5), payload: text("first") })).finish();
	const reopened = await again[1].produce(netTrack(await again[1].name("video")), "video");
	expect(await failure(reopened.appendGroup({ timestamp: ms(5), payload: text("second") }))).toBe("reuse");
	(await reopened.appendGroup({ timestamp: ms(6), payload: text("second") })).finish();
	// Another broadcast under the same instance has claims of its own.
	const lobby = cred.produce("lobby.hang", stable);
	const lobbyVideo = await lobby.produce(netTrack(await lobby.name("video")), "video");
	(await lobbyVideo.appendGroup({ timestamp: ms(5), payload: text("lobby") })).finish();

	// A session-minted identity names the announcement, not the publisher.
	expect(thrown(() => cred.consume("meeting.hang", mint("4f1c9a2e")))).toBe("identity");
	expect(thrown(() => cred.consume("meeting.hang", "" as Identity.Named))).toBe("identity");
});

test("the package surface builds generations only through a credential", () => {
	expect(Object.keys(E2EE)).not.toContain("Generation");
	const cred = credential();
	const producer = cred.produce("meeting.hang").constructor as unknown as Record<string, unknown>;
	expect(Object.getOwnPropertyNames(producer)).not.toContain("make");
	const consumer = consume(cred.produce("meeting.hang")).constructor as unknown as Record<string, unknown>;
	expect(Object.getOwnPropertyNames(consumer)).not.toContain("make");
});

test("credential bounds", async () => {
	const key = { kid: 0, secret: SECRET };
	const config: Credential.Config = { profile: "moq-e2ee-01", context: new Uint8Array(), key };
	expect(thrown(() => new Credential({ ...config, key: { ...key, secret: new Uint8Array(31) } }))).toBe(
		"invalid_secret",
	);
	expect(thrown(() => new Credential({ ...config, key: { ...key, kid: -1 } }))).toBe("identity");
	expect(thrown(() => new Credential({ ...config, key: { ...key, kid: 0.5 } }))).toBe("identity");
	expect(thrown(() => new Credential({ ...config, context: new Uint8Array(65536) }))).toBe("identity");
	// A credential names the profile it follows; another is another format.
	expect(new Credential(config).profile).toBe("moq-e2ee-01");
	for (const profile of ["moq-e2ee-00", "moq-e2ee-01-wip", "MOQ-E2EE-01"]) {
		expect(thrown(() => new Credential({ ...config, profile: profile as "moq-e2ee-01" }))).toBe("profile");
	}

	const aes = await crypto.subtle.generateKey({ name: "AES-GCM", length: 128 }, false, ["encrypt"]);
	expect(thrown(() => new Credential({ ...config, key: { ...key, secret: aes } }))).toBe("invalid_secret");
});

test("a nonextractable HKDF key derives the same names as its bytes", async () => {
	const secret = await crypto.subtle.importKey("raw", SECRET, "HKDF", false, ["deriveBits"]);
	const fromKey = new Credential({
		profile: "moq-e2ee-01",
		context: encoder.encode("example.com/meeting-123"),
		key: { kid: 7, secret },
	});
	expect(await fromKey.path("meeting.hang")).toBe(await credential().path("meeting.hang"));
	const generation = fromKey.produce("meeting.hang");
	expect(await generation.name("video")).toBe(
		await credential().consume("meeting.hang", generation.instance).name("video"),
	);
});

test("secrets stay out of serialization", async () => {
	const secret = SECRET.slice();
	const cred = new Credential({
		profile: "moq-e2ee-01",
		context: encoder.encode("example.com/meeting-123"),
		key: { kid: 7, secret },
	});
	const generation = cred.produce("meeting.hang");
	const net = netTrack(await generation.name("video"));
	const producer = await generation.produce(net, "video");
	const marker = "moq-e2ee-01 test secret";
	for (const value of [cred, generation, producer]) {
		expect(JSON.stringify(value) ?? "").not.toContain(marker);
		expect(Bun.inspect(value)).not.toContain(marker);
		expect(Bun.inspect(value)).not.toContain("6d6f712d");
	}
	// The caller's buffers are its own, and the context it reads back is a copy.
	secret.fill(0);
	cred.context.fill(0);
	expect(await cred.path("meeting.hang")).toBe(await credential().path("meeting.hang"));
});
