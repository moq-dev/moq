// Claims and the jobs answering them, across lite-07 links with latency. Mirrors the Rust
// integration tests `claim_jobs` and `claim_refused_exact_route`.
import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import { useManualClock } from "./clock.test-util.ts";
import { accept, connect } from "./connection/index.ts";
import { defined } from "./defined.test-util.ts";
import { NotFound, StreamCode, StreamError } from "./error.ts";
import * as Lite from "./lite/index.ts";
import { createMockTransportPair, frameText, textFrame } from "./mock.ts";
import { Producer as OriginProducer, type Route } from "./origin.ts";
import * as Path from "./path.ts";
import { Timescale, Timestamp } from "./time.ts";

const manual = useManualClock();

const url = new URL("https://localhost:4443/test");

/** One way across a link: long enough for a request to overtake an announcement. */
const LATENCY = Duration.millis(100);

function after(clock: Manual, lengths: number): Promise<void> {
	return clock.advance(Duration.millis(LATENCY.asMillis() * lengths));
}

/** Have `to` pull everything `from` publishes over a lite-07 link with {@link LATENCY}. */
async function link(clock: Manual, from: OriginProducer, to: OriginProducer): Promise<() => void> {
	const pair = createMockTransportPair(Lite.ALPN_07, { latency: LATENCY });
	const sessions = Promise.all([
		connect({ url, transport: pair.client, consume: to }),
		accept({ transport: pair.server, url, publish: from.consume() }),
	]);
	await after(clock, 5);
	const [client, server] = await sessions;
	return () => {
		client.abort();
		server.abort();
	};
}

/** The outcome of `promise`, which may settle while the clock runs. */
function outcome<T>(promise: Promise<T>): Promise<{ value: T } | { error: unknown }> {
	return promise.then(
		(value) => ({ value }),
		(error: unknown) => ({ error }),
	);
}

function unroutable(): StreamError {
	return new StreamError(StreamCode.Unroutable, { message: "unroutable" });
}

const PATH = Path.from("mesh/B/renew/.client");

/** Announce the exact route at {@link PATH} on `node`, whose `video` track holds one frame. */
function announce(node: OriginProducer) {
	const route = node.route(PATH, { hidden: true });
	defined(route.broadcast.createTrack("video", { timescale: Timescale.MILLI })).writeFrame(
		textFrame("x", Timestamp.fromMillis(0)),
	);
	route.announce();
	return route;
}

// A viewer subscribes through a claim, which refuses it `Unroutable`; an exact route of another
// identity then wins the path. Whichever reaches the viewer first, the
// refusal or the announcement, the track ends rather than asking the claim again, and a new
// request reads the winner.
test.each(["refusal", "announcement"] as const)(
	"a track a claim refused ends once the exact route wins, the %s first",
	async (first) => {
		using clock = manual();
		const viewer = new OriginProducer();
		const node = new OriginProducer();
		const claim = node.claim(Path.from("mesh/B"));
		let asked = 0;
		void (async () => {
			for await (const request of claim.requested()) {
				asked++;
				request.reject(unroutable());
			}
		})();
		const close = await link(clock, node, viewer);
		// Watched ahead, so the claim is at the viewer when it asks.
		const listing = viewer.announced(Path.from("mesh"));
		await after(clock, 5);

		const request = viewer.request(PATH);
		// A lite-07 claim certifies the path with its peer before it serves it.
		await after(clock, 3);
		const broadcast = request.active.peek();
		if (!broadcast) throw new Error("the claim did not resolve the path");
		const track = broadcast.track("video").subscribe().ordered();
		const read = outcome(track.readFrame().then(frameText));
		// The subscription reaches the node after one latency and its refusal the viewer after two,
		// so an announcement made half a latency after the refusal left lands after it.
		await after(clock, first === "refusal" ? 1.5 : 0.5);
		const exact = announce(node);
		const before = asked;
		await after(clock, 20);
		const ended = await Promise.race([read, Promise.resolve(undefined)]);
		expect(ended).toBeDefined();
		expect(ended && "error" in ended && (ended.error as StreamError).code).toBe(StreamCode.Unroutable);
		// Never asked again once its identity lost the path.
		expect(asked).toBe(before);

		// The requester resolves the winner anew.
		const again = viewer.request(PATH);
		await after(clock, 3);
		const winner = again.active.peek();
		expect(winner?.identity).toBe(exact.identity);
		const reader = winner?.track("video").subscribe().ordered();
		const value = outcome(reader?.readFrame().then(frameText) ?? Promise.resolve(undefined));
		await after(clock, 5);
		expect(await value).toEqual({ value: "x" });

		reader?.close();
		track.close();
		again.close();
		request.close();
		listing.close();
		exact.close();
		claim.close();
		close();
		viewer.close();
		node.close();
	},
);

/** A worker claiming `pool`, answering each request with a job whose `video` track names its path. */
function worker(origin: OriginProducer) {
	const claim = origin.claim(Path.from("pool"));
	const asked: Path.Valid[] = [];
	const jobs = new Map<Path.Valid, Route>();
	void (async () => {
		for await (const request of claim.requested()) {
			asked.push(request.path);
			const job = request.route({ hidden: true });
			defined(job.broadcast.createTrack("video", { timescale: Timescale.MILLI })).writeFrame(
				textFrame(request.path, Timestamp.fromMillis(0)),
			);
			job.announce();
			jobs.set(request.path, job);
		}
	})();
	return { claim, asked, jobs };
}

// The race moq-dev/moq#10443 reported: a job beneath the claim ends while a request for a sibling
// path, resolved through the claim before the end, is on its way to the worker. The end touches
// only the job's path, so the sibling still routes through the claim's identity and its request
// reaches the worker rather than being refused. A JS origin forwards no peer's routes, so one
// latency-bearing lite-07 link carries the race here, as the Rust test's relays do.
test("a sibling request survives a job's end on its way to the worker", async () => {
	using clock = manual();
	const edge = new OriginProducer();
	const origin = new OriginProducer();
	const { claim, asked, jobs } = worker(origin);
	const routing = claim.identity;
	const close = await link(clock, origin, edge);
	const listing = edge.announced(Path.from("pool"));
	await after(clock, 5);

	// A job at `pool/a`, started by the worker's own reader.
	const local = origin.request(Path.from("pool/a"));
	await after(clock, 1);
	expect(asked).toEqual([Path.from("pool/a")]);

	// Resolved through the claim, under its identity, before the job's end leaves the worker.
	const sibling = edge.request(Path.from("pool/b"));
	await after(clock, 3);
	const resolved = sibling.active.peek();
	expect(resolved?.identity).toBe(routing);
	const track = resolved?.track("video").subscribe().ordered();
	const read = outcome(track?.readFrame().then(frameText) ?? Promise.resolve(undefined));
	await after(clock, 0.5);
	defined(jobs.get(Path.from("pool/a"))).close();
	local.close();
	await after(clock, 20);

	// The request reached the worker, and the claim kept its identity.
	expect(asked).toEqual([Path.from("pool/a"), Path.from("pool/b")]);
	expect(claim.identity).toBe(routing);
	// Its job, a stream of its own, reset that first subscription, as any first reader's.
	expect(await read).toMatchObject({ error: { code: StreamCode.Unroutable } });
	const again = edge.request(Path.from("pool/b"));
	await after(clock, 3);
	expect(again.active.peek()?.identity).toBe(defined(jobs.get(Path.from("pool/b"))).identity);
	const reader = again.active.peek()?.track("video").subscribe().ordered();
	const value = outcome(reader?.readFrame().then(frameText) ?? Promise.resolve(undefined));
	await after(clock, 5);
	expect(await value).toEqual({ value: "pool/b" });
	expect(asked).toHaveLength(2);

	reader?.close();
	track?.close();
	again.close();
	sibling.close();
	listing.close();
	for (const job of jobs.values()) job.close();
	claim.close();
	close();
	edge.close();
	origin.close();
});

// Only `cam.hang` is published, so its claim covers the nested path but nothing serves it there. Every
// request kind ends at once with the publisher's answer instead of waiting for the routes to move, and
// the broadcast above it serves on. Mirrors the Rust `an_unserved_path_beneath_a_broadcast_is_not_found`.
test("an unserved path beneath a broadcast is NotFound", async () => {
	using clock = manual();
	const viewer = new OriginProducer();
	const node = new OriginProducer();
	const source = node.route(Path.from("cam.hang"));
	defined(source.broadcast.createTrack("video", { timescale: Timescale.MILLI })).writeFrame(
		textFrame("x", Timestamp.fromMillis(0)),
	);
	const close = await link(clock, node, viewer);
	const listing = viewer.announced(Path.empty());
	await after(clock, 5);

	const request = viewer.request(Path.from("cam.hang/transcode.hang"));
	await after(clock, 3);
	const broadcast = defined(request.active.peek());
	const video = broadcast.track("video").subscribe().ordered();
	const chat = broadcast.datagrams("chat");
	// A listing asks nothing: a path beneath the claim it resolved through lists no tracks.
	expect(() => broadcast.tracks()).toThrow(NotFound);
	const answers = {
		TRACK: outcome(broadcast.track("video").info()),
		SUBSCRIBE: outcome(video.readFrame()),
		DATAGRAMS: outcome(chat.recv()),
	};
	// One round trip, and some slack for the streams behind one another.
	await after(clock, 5);
	for (const [kind, answer] of Object.entries(answers)) {
		const ended = await Promise.race([answer, Promise.resolve("pending")]);
		expect({ kind, ended }).toMatchObject({ kind, ended: { error: { code: StreamCode.NotFound } } });
	}

	const above = viewer.request(Path.from("cam.hang"));
	await after(clock, 3);
	const reader = defined(above.active.peek()).track("video").subscribe().ordered();
	const value = outcome(reader.readFrame().then(frameText));
	await after(clock, 5);
	expect(await value).toEqual({ value: "x" });

	reader.close();
	video.close();
	chat.close();
	above.close();
	request.close();
	listing.close();
	close();
	viewer.close();
	node.close();
});
