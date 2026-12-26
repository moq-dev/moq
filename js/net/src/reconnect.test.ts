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

/** Control over the group streams a session's publisher side opens. */
interface Unis {
	/** Stall the group streams written from here on. */
	stall(): void;
	/** Deliver the newest stalled group, ahead of the older ones. */
	overtake(): void;
	/** Deliver every stalled group. */
	release(): void;
}

/** What runs the clock while a session connects: so many trips, or what else happens meanwhile. */
type Settle = number | ((unis: Unis) => Promise<void>);

/** A session carrying `caller`'s broadcasts to `server`, after `settle`. */
async function dial(clock: Manual, caller: OriginProducer, server: OriginProducer, settle: Settle = 5) {
	const pair = createMockTransportPair(Lite.ALPN_07, { latency: LATENCY });
	const unis: Unis = {
		stall: () => pair.client.holdUnis(),
		overtake: () => pair.client.releaseNewestUni(),
		release: () => pair.client.release(),
	};
	const sessions = Promise.all([
		connect({ url, transport: pair.client, publish: caller.consume() }),
		accept({ transport: pair.server, url, consume: server }),
	]);
	await (typeof settle === "number" ? trips(clock, settle) : settle(unis));
	const [client, remote] = await sessions;
	return {
		...unis,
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
	/** The frames {@link follow} read. */
	readonly heard = new Set<number>();
	#over = false;
	/** The frames read, then how the read ended. */
	readonly log: string[] = [];

	readonly clock: Manual;

	constructor(clock: Manual) {
		this.clock = clock;
	}

	/** Connect and read, awaiting `behind` after the first frame. */
	static async start(clock: Manual, behind?: Promise<void>): Promise<Call> {
		const call = new Call(clock);
		await call.dial();
		call.#route.announce();
		await trips(clock, 5);
		const reader = defined(call.#following.active.peek())
			.track("audio")
			// Skips nothing, so every frame written is read.
			.subscribe({ ranges: [{ start: { live: { min: null, max: null } } }] })
			.ordered();
		void (async () => {
			for (;;) {
				const frame = await reader.readFrame();
				call.log.push(frameText(frame) ?? "end");
				if (!frame) return;
				if (call.log.length === 1) await behind;
			}
		})().catch(() => call.log.push("error"));
		await trips(clock, 5);
		return call;
	}

	/**
	 * Read the track in order as a voice agent does, giving up on a missing group past `max` and
	 * joining within it again whenever the read ends, into `heard`.
	 */
	async follow(max: Duration): Promise<void> {
		for (;;) {
			let broadcast = this.#following.active.peek();
			while (!broadcast) {
				await this.#following.active.changed();
				broadcast = this.#following.active.peek();
			}
			const reader = broadcast
				.track("audio")
				.subscribe({ ranges: [{ start: { live: { min: null, max } }, order: "ascending" }] })
				.ordered();
			try {
				for (let item = await reader.nextItem(); item; item = await reader.nextItem()) {
					if (item.kind === "gap") continue;
					for (let frame = await item.group.readFrame(); frame; frame = await item.group.readFrame())
						this.heard.add(Number(frameText(frame)));
				}
				return;
			} catch {
				if (this.#over) return;
			}
			await broadcast.closed;
		}
	}

	async dial(settle?: Settle): Promise<Session> {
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

	/** How many frames were written. */
	get written(): number {
		return this.#written;
	}

	[Symbol.dispose](): void {
		this.#over = true;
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

// As over one session: a reset still delivers every frame that arrived before it.
for (const paused of [false, true]) {
	for (const closed of [false, true]) {
		for (const held of [1, 2, 3]) {
			const reader = paused ? "a lagging" : "a";
			test(`${reader} reader gets a group reset across a reconnect (held=${held} closed=${closed})`, async () => {
				for (const redial of [false, true]) {
					using clock = manual();
					const { promise: behind, resolve: catchUp } = Promise.withResolvers<void>();
					using call = await Call.start(clock, paused ? behind : undefined);
					for (let i = 0; i < held; i++) call.write();
					await trips(clock, 5);
					if (redial) {
						call.session.silence();
						await call.dial();
						await trips(clock, 10);
					}
					call.write();
					await trips(clock, 5);
					call.track.finish();
					call.track.close();
					if (closed) call.hangUp();
					await trips(clock, 20);
					catchUp();
					await trips(clock, 20);
					expect({ redial, log: call.log }).toEqual({ redial, log: frames(held + 1, "end") });
				}
			});
		}
	}
}

// Whatever the publisher wrote and however late it lands or is read, the reader gets what it would
// over one session. The groups lag their session's control streams, as loss does, so they arrive
// after the broadcast was withdrawn and the front fell back to the silent session.
for (const paused of [false, true]) {
	for (const stalled of [false, true]) {
		for (const whole of [false, true]) {
			const reader = paused ? "a lagging" : "a";
			const groups = stalled ? "groups landing after the withdrawal" : "every group";
			const last = whole ? "finished" : "left open";
			test(`${reader} reader gets ${groups} past a silent session, the last one ${last}`, async () => {
				const run = async (redial: boolean, before: number, during: number, apart: number, lag: number) => {
					using clock = manual();
					const { promise: behind, resolve: catchUp } = Promise.withResolvers<void>();
					using call = await Call.start(clock, paused ? behind : undefined);
					for (let i = 0; i < before; i++) call.write();
					await trips(clock, 5);
					let session = call.session;
					if (redial) {
						session.silence();
						session = await call.dial(15);
					}
					for (let i = 0; i < during; i++) {
						call.write();
						await trips(clock, 1);
					}
					await trips(clock, 5);
					if (stalled) session.stall();
					for (let i = 0; i < 7; i++) call.write();
					await trips(clock, 5);
					if (whole) defined(call.group).finish();
					call.track.finish();
					call.track.close();
					await trips(clock, apart);
					call.hangUp();
					await trips(clock, lag);
					session.release();
					await trips(clock, 5);
					catchUp();
					await trips(clock, 20);
					// The first session is still silent: nothing said it died.
					const log = [...call.log];
					call.session.die();
					await trips(clock, 20);
					expect(call.log).toEqual(log);
					return log;
				};
				for (const before of [0, 2, 7]) {
					for (const during of [0, 1, 13]) {
						for (const apart of [0, 2]) {
							for (const lag of stalled ? [1, 10] : [0]) {
								const at = { before, during, apart, lag };
								const one = await run(false, before, during, apart, lag);
								// A group reset before any of it was read is lost however many sessions there are.
								expect(one.at(-1)).toMatch(/end|error/);
								if (whole) expect(one).toEqual(frames(before + during + 7, "end"));
								expect({ ...at, log: await run(true, before, during, apart, lag) }).toEqual({
									...at,
									log: one,
								});
							}
						}
					}
				}
			});
		}
	}
}

// A caller speaks a frame every 20 ms and its address changes mid-call: the session goes silent with
// a group still in flight that a later one overtook, and it dials again. An agent waiting 750 ms
// hears every frame, whether the old session dies before the new one serves, after it, or never.
for (const dies of ["before", "after", "never"] as const) {
	for (const away of [100, 400]) {
		test(`a rebind mid-call loses no speech (away=${away} dies=${dies})`, async () => {
			const clock = manual();
			using call = await Call.start(clock);
			void call.follow(Duration.millis(750));
			const speak = async (ms: number) => {
				for (let at = 0; at < ms; at += 20) {
					call.write();
					await clock.advance(Duration.millis(20));
				}
			};
			await speak(500);
			// The group before last is still on its way as the last one arrives whole.
			call.session.stall();
			await speak(200);
			call.session.overtake();
			await trips(clock, 2);
			call.session.silence();
			await speak(away);
			if (dies === "before") call.session.die();
			await call.dial(() => speak(300));
			if (dies === "after") call.session.die();
			await speak(1000);
			await clock.advance(Duration.millis(1000));
			const missed = Array.from({ length: call.written }, (_, frame) => frame).filter(
				(frame) => !call.heard.has(frame),
			);
			expect(missed).toEqual([]);
		});
	}
}
