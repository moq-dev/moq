import { afterEach, beforeEach, expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration, type Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Net from "@moq/net";
import { Signal } from "@moq/signals";
import { accept } from "../../net/src/connection/index.ts";
import { AnnounceStream } from "../../net/src/lite/announce_stream.ts";
import { announceWriter } from "../../net/src/lite/announce_writer.test-util.ts";
import * as Lite from "../../net/src/lite/index.ts";
import { createMockTransportPair, waitFor } from "../../net/src/mock.ts";
import { defined } from "./defined.test-util.ts";
import type { Remote } from "./remote.ts";
import { Room } from "./room.ts";

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	// Finish the connection and its sessions on the clock that started them.
	onTestFinished(installed.close);
});

const bob = Net.Path.from("bob");
const eve = Net.Path.from("eve");

// Whether the remote still plays a member. Room closes the ones it drops, which ends theirs.
function playing(remote: Remote): boolean {
	return (remote.out.camera.peek() ?? remote.out.screen.peek()) !== undefined;
}

async function flush() {
	for (let i = 0; i < 30; i++) await Promise.resolve();
}

test("room restores the announce prefix and reconciles local identity changes", async () => {
	const relay = new Net.Origin.Producer();
	const origin = relay.consume();
	const announced = spyOn(origin, "announced");
	const identity = new Signal(Net.Path.from("alice"));
	const room = new Room({ origin, identity, prefix: Net.Path.from("room-a") });
	const { remotes } = room.out;
	try {
		relay.route(Net.Path.from("room-a/bob/camera.hang"));
		relay.route(Net.Path.from("room-b/eve/camera.hang"));
		await flush();
		expect([...remotes.peek().keys()]).toEqual([bob]);
		const remote = defined(remotes.peek().get(bob));
		expect(remote.in.camera.peek()).toBe(Net.Path.from("room-a/bob/camera.hang"));
		expect(remote.in.screen.peek()).toBeUndefined();
		identity.set(Net.Path.from("carol"));
		await flush();
		expect(remotes.peek().get(bob)).toBe(remote);
		expect(playing(remote)).toBe(true);
		identity.set(bob);
		await flush();
		expect(announced.mock.calls).toEqual([[Net.Path.from("room-a")]]);
		expect(remotes.peek().size).toBe(0);
		expect(playing(remote)).toBe(false);
		identity.set(Net.Path.from("alice"));
		await flush();
		expect(remotes.peek().has(bob)).toBe(true);
	} finally {
		room.close();
		relay.close();
	}
});

test("a returning identity gets a fresh remote and disconnect closes every member", async () => {
	const relay = new Net.Origin.Producer();
	const origin = new Signal<Net.Origin.Reader | undefined>(relay);
	const room = new Room({ origin });
	const path = Net.Path.from("bob/camera.hang");
	const next = async (change: () => void) => {
		const changed = room.out.remotes.changed();
		change();
		await changed;
		return room.out.remotes.peek();
	};
	try {
		const route = relay.route(path);
		await room.out.remotes.changed();
		await flush();
		const original = defined(room.out.remotes.peek().get(bob));
		expect(original.in.camera.peek()).toBe(path);
		expect(playing(original)).toBe(true);
		expect((await next(() => route.close())).has(bob)).toBe(false);
		expect(playing(original)).toBe(false);
		await next(() => relay.route(path));
		const replacement = defined(room.out.remotes.peek().get(bob));
		expect(replacement).not.toBe(original);
		expect(replacement.in.camera.peek()).toBe(path);
		await next(() => relay.route(Net.Path.from("eve/screen.hang")));
		const other = defined(room.out.remotes.peek().get(eve));
		expect(room.out.remotes.peek().size).toBe(2);
		await flush();
		expect([replacement, other].map(playing)).toEqual([true, true]);
		expect((await next(() => origin.set(undefined))).size).toBe(0);
		expect([replacement, other].map(playing)).toEqual([false, false]);
	} finally {
		room.close();
		relay.close();
	}
});
for (const kind of ["camera", "screen"] as const) {
	for (const suffix of ["", ".hang"]) {
		for (const withdrawFirst of [true, false]) {
			const first = Net.Path.from(`room/bob/${kind}${suffix}`);
			const second = Net.Path.from(`room/bob/${kind}${suffix ? "" : ".hang"}`);
			test(`announce ${first} then ${second}, withdraw ${withdrawFirst ? first : second} first`, async () => {
				const origin = new Net.Origin.Producer();
				const room = new Room({ origin: origin.consume(), prefix: Net.Path.from("room") });
				try {
					const a = origin.route(first).broadcast;
					await flush();
					const remote = defined(room.out.remotes.peek().get(bob));
					expect(remote.in[kind].peek()).toBe(first);

					const b = origin.route(second).broadcast;
					await flush();
					expect(remote.in[kind].peek()).toBe(first);

					(withdrawFirst ? a : b).close();
					await flush();
					expect(remote.in[kind].peek()).toBe(withdrawFirst ? second : first);
					expect(playing(remote)).toBe(true);
					expect(room.out.remotes.peek().get(bob)).toBe(remote);

					(withdrawFirst ? b : a).close();
					await flush();
					expect(playing(remote)).toBe(false);
					expect(room.out.remotes.peek().size).toBe(0);
				} finally {
					room.close();
					origin.close();
				}
			});
		}
	}
}

test("room closes the old remote and binds fresh paths on origin replacement", async () => {
	const before = new Net.Origin.Producer();
	const after = new Net.Origin.Producer();
	const origin = new Signal(before.consume());
	const room = new Room({ origin });
	try {
		before.route(Net.Path.from("bob/camera"));
		await room.out.remotes.changed();
		await flush();
		const old = defined(room.out.remotes.peek().get(bob));
		expect(playing(old)).toBe(true);
		const path = Net.Path.from("bob/camera.hang");
		after.route(path);
		origin.set(after.consume());
		expect((await room.out.remotes.changed()).size).toBe(0);
		expect(playing(old)).toBe(false);
		await room.out.remotes.changed();
		await flush();
		const current = defined(room.out.remotes.peek().get(bob));
		expect(current.in.camera.peek()).toBe(path);
		expect(playing(current)).toBe(true);
		room.close();
		expect(playing(current)).toBe(false);
	} finally {
		room.close();
		before.close();
		after.close();
	}
});

const url = new URL("https://relay.example/room");

// A private connection whose every dial reaches `relay` over lite-07, and the relay's side of each.
// The dials numbered in `leaving` reset their Announce Stream before announcing anything.
function dial(relay: Net.Origin.Producer, leaving: number[] = []) {
	const sessions: { abort: () => void; announce: ReturnType<typeof announceWriter>; quic: WebTransport }[] = [];
	const realTransport = globalThis.WebTransport;
	let dials = 0;
	globalThis.WebTransport = function Relay() {
		const pair = createMockTransportPair(Lite.ALPN_07);
		const announce = announceWriter(pair.server, { resetOnOpen: leaving.includes(dials++) });
		void accept({ transport: pair.server, url, publish: relay.consume() }).then((s) =>
			sessions.push(Object.assign(s, { announce, quic: pair.server })),
		);
		return pair.client;
	} as unknown as typeof WebTransport;
	onTestFinished(() => {
		globalThis.WebTransport = realTransport;
		for (const session of sessions) session.abort();
	});
	const connection = new Net.Connection({
		url,
		share: false,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10) },
	});
	onTestFinished(() => connection.close());
	return { connection, sessions };
}

// `abort`: the session dies outright. `close`: the relay closes it, which resets its Announce
// Stream before the close arrives, so the client retracts its routes while still connected.
// `finish`: the relay finishes its Announce Stream and keeps the session up, so the client
// closes it and reconnects.
for (const drop of ["abort", "close", "finish"] as const) {
	test(`remotes still live survive a reconnect after a session ${drop}; one withdrawn meanwhile leaves`, async () => {
		const relay = new Net.Origin.Producer();
		const { connection, sessions } = dial(relay);
		const room = new Room({ connection, identity: Net.Path.from("alice") });
		const camera = Net.Path.from("bob/camera.hang");
		const routes = [relay.route(camera), relay.route(Net.Path.from("bob/camera"))];
		const leaving = relay.route(Net.Path.from("eve/screen.hang"));
		try {
			const before = await clock.drive(waitFor(room.out.remotes, (m) => m.has(bob) && m.has(eve)));
			const remote = defined(before.get(bob));
			const gone = defined(before.get(eve));
			await clock.drive(waitFor(connection.status, (s) => s === "connected"));

			const session = defined(sessions.at(-1));
			if (drop === "close") {
				session.announce.reset();
				await flush();
			}
			if (drop === "finish") await clock.drive(AnnounceStream.of(session.quic, Lite.Version.DRAFT_07).finish());
			expect(playing(remote)).toBe(true);
			if (drop !== "finish") session.abort();
			await clock.drive(waitFor(connection.status, (s) => s !== "connected"));
			leaving.close();
			await clock.drive(waitFor(connection.status, (s) => s === "connected"));
			const after = await clock.drive(waitFor(room.out.remotes, (m) => !m.has(eve)));

			expect(playing(gone)).toBe(false);
			expect(Object.is(after.get(bob), remote)).toBe(true);
			expect(playing(remote)).toBe(true);
			expect(remote.in.camera.peek()).toBe(camera);
		} finally {
			room.close();
			for (const route of routes) route.close();
			leaving.close();
			relay.close();
		}
	});
}

test("a remote withdrawn while the local connection stays up leaves at once", async () => {
	const relay = new Net.Origin.Producer();
	const { connection } = dial(relay);
	const room = new Room({ connection, identity: Net.Path.from("alice") });
	const route = relay.route(Net.Path.from("bob/camera.hang"));
	try {
		const before = await clock.drive(waitFor(room.out.remotes, (m) => m.has(bob)));
		const remote = defined(before.get(bob));
		await clock.drive(waitFor(connection.status, (s) => s === "connected"));
		route.close();
		await clock.drive(waitFor(room.out.remotes, (m) => !m.has(bob)));
		expect(playing(remote)).toBe(false);
		expect(connection.status.peek()).toBe("connected");
	} finally {
		room.close();
		route.close();
		relay.close();
	}
});

test("remotes survive a replacement session whose relay leaves before announcing anything", async () => {
	const relay = new Net.Origin.Producer();
	const { connection, sessions } = dial(relay, [1]);
	const room = new Room({ connection, identity: Net.Path.from("alice") });
	const route = relay.route(Net.Path.from("bob/camera.hang"));
	const leaving = relay.route(Net.Path.from("eve/screen.hang"));
	try {
		const before = await clock.drive(waitFor(room.out.remotes, (m) => m.has(bob) && m.has(eve)));
		const remote = defined(before.get(bob));
		await clock.drive(waitFor(connection.status, (s) => s === "connected"));

		defined(sessions.at(-1)).abort();
		await clock.drive(waitFor(connection.status, (s) => s !== "connected"));
		leaving.close();
		// The replacement connects, then its relay leaves without announcing anything: that says
		// nothing of who is still live, so nobody leaves yet.
		await clock.drive(waitFor(connection.status, (s) => s === "connected"));
		await clock.advance(Duration.millis(1));
		await flush();
		expect(sessions).toHaveLength(2);
		expect(room.out.remotes.peek().has(eve)).toBe(true);
		expect(playing(remote)).toBe(true);

		defined(sessions.at(-1)).abort();
		const after = await clock.drive(waitFor(room.out.remotes, (m) => !m.has(eve)));
		expect(sessions).toHaveLength(3);
		expect(Object.is(after.get(bob), remote)).toBe(true);
		expect(playing(remote)).toBe(true);
	} finally {
		room.close();
		route.close();
		leaving.close();
		relay.close();
	}
});
