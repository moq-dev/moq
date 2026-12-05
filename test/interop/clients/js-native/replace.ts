/** Replace a claimed track while its relay is still reading, then subscribe immediately. @module */
import assert from "node:assert/strict";
import * as Moq from "@moq/net";
import { install } from "@moq/web-transport";

const [publishUrl, subscribeUrl, prefix, transport] = process.argv.slice(2);
assert(
	publishUrl && subscribeUrl && prefix && ["websocket", "webtransport"].includes(transport),
	"replace.ts PUBLISH_URL SUBSCRIBE_URL PREFIX TRANSPORT",
);
if (transport === "webtransport") install();
console.debug = console.error;
console.info = console.error;

function endpoint(address: string): URL {
	const url = new URL(address);
	if (transport === "websocket") url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
	return url;
}

const published = new Moq.Origin.Producer();
const received = [new Moq.Origin.Producer(), new Moq.Origin.Producer(), new Moq.Origin.Producer()];
const claim = published.claim(Moq.Path.from(prefix));
const broadcast = new Moq.Broadcast.Producer();
const path = Moq.Path.from(`${prefix}/entity`);
let track = replacement();
const serving = (async () => {
	for await (const request of claim.requested()) request.serve(broadcast);
})();

// The aborted track no longer holds the name, so its replacement takes it.
function replacement(): Moq.Track.Producer {
	const created = broadcast.createTrack("value", { maxAge: null });
	if (!created) throw new Error("the track already exists");
	return created;
}

// Through `requests` when a handle is open, so the keys below stay owed to it; otherwise
// appended, skipping them.
function write(sequence: bigint, requests?: Moq.Track.Requests): void {
	const frame = {
		payload: new TextEncoder().encode(String(sequence)),
		timestamp: Moq.Time.Timestamp.unscaled(sequence),
	};
	const group = requests ? requests.createGroup(frame) : track.appendGroup(frame);
	group.finish();
}

const options = { versions: ["moq-lite-07"], websocket: { enabled: transport === "websocket" } };
const publisher = await Moq.Connection.connect({ ...options, url: endpoint(publishUrl), publish: published.consume() });
const readers = await Promise.all(
	received.map((origin) => Moq.Connection.connect({ ...options, url: endpoint(subscribeUrl), consume: origin })),
);
const following = received.map((origin) => origin.follow(path));
let ordered: Moq.Track.Ordered | undefined;
try {
	assert.equal(publisher.transport, transport);
	for (const reader of readers) assert.equal(reader.transport, transport);
	const active = await Promise.all(
		following.map(async (request) => {
			let active = request.active.peek();
			while (!active) {
				const closed = request.closed.peek();
				if (closed !== undefined) throw closed ?? new Error("claim closed without a broadcast");
				await Moq.Signals.race([request.active.changed(), request.closed]);
				active = request.active.peek();
			}
			return active;
		}),
	);
	const subscribe = (index: number, sequence: bigint) =>
		active[index]
			.track("value")
			.subscribe({ ranges: [{ start: sequence, order: "ascending" }] })
			.ordered();
	const check = (frame: Awaited<ReturnType<Moq.Track.Ordered["readFrame"]>>, sequence: bigint) => {
		assert(frame, "track ended before its replacement");
		assert.equal(frame.group, sequence);
		assert.equal(new TextDecoder().decode(frame.payload), String(sequence));
	};
	// A time start begins at the group containing it: until the replacement's group reaches the
	// relay, that is the newest older group it still holds, so at most that one comes first.
	const reach = async (ordered: Moq.Track.Ordered, sequence: bigint) => {
		let frame = await ordered.readFrame();
		if (frame && frame.group < sequence) frame = await ordered.readFrame();
		check(frame, sequence);
	};
	write(0n);
	ordered = subscribe(0, 0n);
	check(await ordered.readFrame(), 0n);
	// Leave the old-group miss to the relay, as a failed live source does. This loop checks
	// only that each reader reaches the replacement; the explicit fetches below assert the codec.
	for (let sequence = 1n; sequence <= 64n; sequence++) {
		const continued = ordered.readFrame();
		track.abort(new Moq.Errors.Stream(Moq.StreamCode.Internal, { message: "source failed" }));
		track = replacement();
		write(sequence);
		check(await continued, sequence);
		ordered.close();
		ordered = subscribe(0, sequence);
		check(await ordered.readFrame(), sequence);
	}
	for (const [index, sequence] of [66n, 68n].entries()) {
		const continued: ReturnType<Moq.Track.Ordered["readFrame"]> = ordered.readFrame();
		track.abort(new Moq.Errors.Stream(Moq.StreamCode.Internal, { message: "source failed" }));
		track = replacement();
		const requests = track.requests();
		write(sequence, requests);
		const future = sequence + 1n;
		// Turn down every fill: a relay moving its range below the replacement's first group asks
		// for history the replacement no longer holds, and an unanswered fill holds back the
		// subscription that asked. A fetch of the group past the live edge reaching the publisher
		// before the relay's subscription does asks for it too: kept, as the group written answers it.
		const serving = (async () => {
			for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) {
				if (fill.start === future) continue;
				assert(fill.start < sequence, `asked to fill ${fill.start}, past the replacement's ${sequence}`);
				fill.close();
			}
		})();
		const next: Moq.Track.Ordered = subscribe(index + 1, sequence);
		try {
			// Explicitly fetch the group past the live edge so the viewer's leg always carries a
			// bounded SUBSCRIBE. The relay's subscription for `next` already covers the group, so
			// nothing bounded goes upstream here; the CLI FETCH history rounds fetch from each
			// publisher through the relay. It waits for the group, as any SUBSCRIBE does, so it is still
			// out when the publisher writes the group. Whether the relay or the viewer's own copy holds
			// it then depends on which the request reached first; the Rust
			// `relay_exact_position_fetch_past_live_edge_waits_for_the_group` pins the relay's wait.
			const fetching: Promise<Moq.Group.Consumer> = active[index + 1].track("value").fetchGroup(future);
			let settled = false;
			fetching.then(
				() => {
					settled = true;
				},
				() => {
					settled = true;
				},
			);
			const [resumed] = await Promise.all([continued, reach(next, sequence)]);
			check(resumed, sequence);
			assert(!settled, "a fetch past the live edge waits for its group");
			write(future, requests);
			const fetched = await fetching;
			try {
				assert.equal(fetched.start, future);
				assert.equal(
					await fetched.readFrame().then((frame) => frame && new TextDecoder().decode(frame.payload)),
					String(future),
				);
			} finally {
				fetched.close();
			}
			check(await next.readFrame(), future);
		} catch (err) {
			next.close();
			throw err;
		} finally {
			requests.close();
			await serving;
		}
		ordered.close();
		ordered = next;
	}
	for (const request of following) assert.equal(request.closed.peek(), undefined);
	console.log("replacement automatic=64 immediate=2 resumed=2 past-edge-fetch=2");
} finally {
	ordered?.close();
	for (const request of following) request.close();
	track.close();
	claim.close();
	broadcast.close();
	published.close();
	for (const origin of received) origin.close();
	await serving;
	await Promise.all([publisher.close(), ...readers.map((reader) => reader.close())]);
}
