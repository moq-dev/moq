/**
 * A publisher that reconnects, ends its track and leaves, while the session it left stays silent:
 * the reader learns the end from the new session, never from the old one timing out.
 */

import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import { useManualClock } from "./clock.test-util.ts";
import { accept, connect } from "./connection/index.ts";
import { defined } from "./defined.test-util.ts";
import type { Producer as GroupProducer } from "./group.ts";
import * as Lite from "./lite/index.ts";
import { createMockTransportPair, frameText, textFrame } from "./mock.ts";
import { Producer as OriginProducer } from "./origin.ts";
import * as Path from "./path.ts";
import { Timescale, Timestamp } from "./time.ts";
import type { Producer as TrackProducer } from "./track.ts";

const manual = useManualClock();
const url = new URL("https://localhost:4443/test");
const LATENCY = Duration.millis(20);
const CALLER = Path.from("caller.hang");

/** Let `clock` run for `n` one-way trips. */
const trips = (clock: Manual, n: number) => clock.advance(Duration.millis(LATENCY.asMillis() * n));

/** A session carrying `caller`'s broadcasts to `server`, after `settle` trips. */
async function dial(clock: Manual, caller: OriginProducer, server: OriginProducer, settle = 5) {
	const pair = createMockTransportPair(Lite.ALPN_07, { latency: LATENCY });
	const sessions = Promise.all([
		connect({ url, transport: pair.client, publish: caller.consume() }),
		accept({ transport: pair.server, url, consume: server }),
	]);
	await trips(clock, settle);
	const [client, remote] = await sessions;
	return {
		/** Deliver nothing more either way without closing, as when the caller's address changes. */
		silence: () => {
			pair.client.hold();
			pair.server.hold();
		},
		/** Time out. */
		die: () => {
			client.abort();
			remote.abort();
		},
	};
}

type Session = Awaited<ReturnType<typeof dial>>;

/** A caller streaming one track, and everything a reader on the server got from it. */
class Call implements Disposable {
	readonly #caller = new OriginProducer();
	readonly #server = new OriginProducer();
	readonly #route = this.#caller.route(CALLER);
	readonly #following = this.#server.follow(CALLER);
	readonly track: TrackProducer = defined(
		this.#route.broadcast.createTrack("audio", { timescale: Timescale.MILLI, maxAge: null }),
	);
	readonly #sessions: Session[] = [];
	#written = 0;
	group?: GroupProducer;
	/** The frames read, then how the read ended. */
	readonly log: string[] = [];

	readonly clock: Manual;

	constructor(clock: Manual) {
		this.clock = clock;
	}

	static async start(clock: Manual): Promise<Call> {
		const call = new Call(clock);
		await call.dial();
		call.#route.announce();
		await trips(clock, 5);
		const reader = defined(call.#following.active.peek())
			.track("audio")
			// Skips nothing, so every frame written is read.
			.subscribe({ ranges: [{ start: { live: { min: Duration.ZERO, max: null } } }] })
			.ordered();
		void (async () => {
			for (;;) {
				const frame = await reader.readFrame();
				call.log.push(frameText(frame) ?? "end");
				if (!frame) return;
			}
		})().catch(() => call.log.push("error"));
		await trips(clock, 5);
		return call;
	}

	async dial(settle = 5): Promise<Session> {
		const session = await dial(this.clock, this.#caller, this.#server, settle);
		this.#sessions.push(session);
		return session;
	}

	get session(): Session {
		return defined(this.#sessions[0]);
	}

	/** Write the next frame, starting a group with every fifth. */
	write(): void {
		const timestamp = Timestamp.fromMillis(20 * this.#written);
		const frame = textFrame(String(this.#written), timestamp);
		if (this.#written++ % 5 === 0) {
			this.group?.finish();
			this.group = this.track.appendGroup(frame);
		} else defined(this.group).writeFrame(frame);
	}

	/** Close the broadcast. */
	hangUp(): void {
		this.#route.broadcast.close();
	}

	[Symbol.dispose](): void {
		for (const session of this.#sessions) session.die();
		this.#following.close();
		this.#server.close();
		this.#caller.close();
	}
}

/** The first `n` frames, then `end`. */
const frames = (n: number, ...end: string[]) => [...Array.from({ length: n }, (_, i) => String(i)), ...end];

/** Stream 7 frames, lose the session without a close, and reconnect. */
async function reconnected(clock: Manual): Promise<Call> {
	const call = await Call.start(clock);
	for (let i = 0; i < 7; i++) call.write();
	await trips(clock, 5);
	call.session.silence();
	await call.dial();
	await trips(clock, 10);
	return call;
}

// Closing the track resets a group left open, though every frame arrived, as `@moq/publish` hangs up.
for (const whole of [false, true]) {
	// The broadcast's withdrawal overtakes the reader's fetch at 0 and 1 trips, and follows it at 5.
	for (const lag of [0, 1, 5]) {
		const last = whole ? "finished" : "left open";
		test(`a track finished after a reconnect ends with its last group ${last}, broadcast closed ${lag} trips later`, async () => {
			using clock = manual();
			using call = await reconnected(clock);
			for (let i = 0; i < 5; i++) call.write();
			await trips(clock, 5);
			if (whole) defined(call.group).finish();
			call.track.finish();
			call.track.close();
			await trips(clock, lag);
			call.hangUp();
			await trips(clock, 20);
			// The first session is still silent: nothing said it died.
			expect(call.log).toEqual(frames(12, "end"));

			call.session.die();
			await trips(clock, 20);
			expect(call.log).toEqual(frames(12, "end"));
		});
	}
}

test("a track finished before the reconnect ends once the new session says so", async () => {
	using clock = manual();
	using call = await Call.start(clock);
	for (let i = 0; i < 7; i++) call.write();
	await trips(clock, 5);
	call.session.silence();
	// Sent into the silent session, so only the next one can tell the reader.
	call.track.finish();
	await trips(clock, 5);
	expect(call.log).toEqual(frames(7));

	await call.dial();
	await trips(clock, 10);
	call.track.close();
	call.hangUp();
	await trips(clock, 20);
	expect(call.log).toEqual(frames(7, "end"));
});

test("a track finished before its session went silent ends without a reconnect", async () => {
	using clock = manual();
	using call = await Call.start(clock);
	for (let i = 0; i < 7; i++) call.write();
	defined(call.group).finish();
	call.track.finish();
	await trips(clock, 5);
	call.session.silence();
	await trips(clock, 20);
	expect(call.log).toEqual(frames(7, "end"));
});

test("a broadcast closed after its old session died ends the same", async () => {
	using clock = manual();
	using call = await reconnected(clock);
	for (let i = 0; i < 5; i++) call.write();
	await trips(clock, 5);
	call.session.die();
	await trips(clock, 5);
	call.track.finish();
	call.track.close();
	call.hangUp();
	await trips(clock, 20);
	expect(call.log).toEqual(frames(12, "end"));
});

test("a track aborted after a reconnect is never read as finished", async () => {
	using clock = manual();
	using call = await reconnected(clock);
	for (let i = 0; i < 5; i++) call.write();
	await trips(clock, 5);
	// Closed without finishing, which aborts it.
	call.track.close();
	call.hangUp();
	await trips(clock, 20);
	expect(call.log.slice(0, 12)).toEqual(frames(12));
	expect(call.log).not.toContain("end");

	call.session.die();
	await trips(clock, 20);
	expect(call.log).toEqual(frames(12, "error"));
});

test("a track ends past a newer session that announced and went silent", async () => {
	using clock = manual();
	using call = await reconnected(clock);
	call.write();
	await trips(clock, 5);
	// Long enough to announce, but not to answer for the track.
	const third = await call.dial(3);
	third.silence();
	call.write();
	defined(call.group).finish();
	call.track.finish();
	call.track.close();
	call.hangUp();
	await trips(clock, 20);
	expect(call.log).toEqual(frames(9, "end"));
});

test("a group left open ends from the next session when the one that finished the track goes silent", async () => {
	using clock = manual();
	using call = await Call.start(clock);
	for (let i = 0; i < 7; i++) call.write();
	await trips(clock, 5);
	call.track.finish();
	call.track.close();
	// The reset has landed, but not the answer to the reader's fetch.
	await trips(clock, 1);
	call.session.silence();
	await trips(clock, 5);
	expect(call.log).toEqual(frames(7));
	await call.dial();
	await trips(clock, 20);
	expect(call.log).toEqual(frames(7, "end"));
});
