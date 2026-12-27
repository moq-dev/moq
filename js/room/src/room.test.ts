import { afterEach, beforeEach, expect, mock, onTestFinished, test } from "bun:test";
import { Duration, type Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Net from "@moq/net";
import { type Getter, getter, Signal } from "@moq/signals";
import { accept } from "../../net/src/connection/index.ts";
import { AnnounceStream } from "../../net/src/lite/announce_stream.ts";
import { announceWriter } from "../../net/src/lite/announce_writer.test-util.ts";
import * as Lite from "../../net/src/lite/index.ts";
import { createMockTransportPair, waitFor } from "../../net/src/mock.ts";
import { defined } from "./defined.test-util.ts";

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

import type { RemoteProps } from "./remote.ts";

// Stands in for a Remote, which would start a player on each path, and records what Room feeds it.
class FakeRemote {
	static created: FakeRemote[] = [];
	readonly camera: Getter<Net.Path.Valid | undefined>;
	readonly screen: Getter<Net.Path.Valid | undefined>;
	closed = false;

	constructor(props: RemoteProps) {
		this.camera = getter(props.camera);
		this.screen = getter(props.screen);
		FakeRemote.created.push(this);
	}

	close() {
		this.closed = true;
	}
}
mock.module("./remote.ts", () => ({ Remote: FakeRemote }));
const { Room } = await import("./room.ts");

async function flush() {
	for (let i = 0; i < 30; i++) await Promise.resolve();
}

test("room restores the announce prefix and reconciles local identity changes", async () => {
	const streams: object[] = [];
	const origin = new Signal({
		announced(prefix: Net.Path.Valid) {
			expect(prefix).toBe(Net.Path.from("room-a"));
			let update: Net.Announce.Event | undefined = {
				prefix: Net.Path.from("room-a/bob/camera.hang"),
				kind: "present",
				route: { identity: Net.Identity.random(), cost: 0n, available: true, draining: false },
			};
			const stream = {
				next: async () => {
					const current = update;
					update = undefined;
					return current;
				},
				synced: new Signal(true),
				close: () => {},
			};
			streams.push(stream);
			return stream as unknown as Net.Announce.Consumer;
		},
	} as unknown as Net.Origin.Reader);
	const identity = new Signal(Net.Path.from("alice"));
	const room = new Room({ origin, identity, prefix: Net.Path.from("room-a") });
	try {
		await flush();
		expect(room.out.remotes.peek().has(Net.Path.from("bob"))).toBe(true);
		const bob = defined(FakeRemote.created.at(-1));
		expect(bob.camera.peek()).toBe(Net.Path.from("room-a/bob/camera.hang"));
		expect(bob.screen.peek()).toBeUndefined();
		identity.set(Net.Path.from("carol"));
		await flush();
		expect(Object.is(room.out.remotes.peek().get(Net.Path.from("bob")), bob)).toBe(true);
		identity.set(Net.Path.from("bob"));
		await flush();
		expect(streams).toHaveLength(1);
		expect(room.out.remotes.peek().size).toBe(0);
		expect(bob.closed).toBe(true);
		identity.set(Net.Path.from("alice"));
		await flush();
		expect(room.out.remotes.peek().has(Net.Path.from("bob"))).toBe(true);
	} finally {
		room.close();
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
		const bob = Net.Path.from("bob");
		const route = relay.route(path);
		await room.out.remotes.changed();
		const original = FakeRemote.created.at(-1);
		expect(original?.camera.peek()).toBe(path);
		expect((await next(() => route.close())).has(bob)).toBe(false);
		expect(original?.closed).toBe(true);
		await next(() => relay.route(path));
		const replacement = FakeRemote.created.at(-1);
		expect(replacement).not.toBe(original);
		expect(replacement?.camera.peek()).toBe(path);
		await next(() => relay.route(Net.Path.from("eve/screen.hang")));
		const other = FakeRemote.created.at(-1);
		expect(room.out.remotes.peek().size).toBe(2);
		expect((await next(() => origin.set(undefined))).size).toBe(0);
		expect(replacement?.closed).toBe(true);
		expect(other?.closed).toBe(true);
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
					const bob = defined(FakeRemote.created.at(-1));
					expect(bob[kind].peek()).toBe(first);

					const b = origin.route(second).broadcast;
					await flush();
					expect(bob[kind].peek()).toBe(first);

					(withdrawFirst ? a : b).close();
					await flush();
					expect(bob[kind].peek()).toBe(withdrawFirst ? second : first);
					expect(bob.closed).toBe(false);
					expect(Object.is(room.out.remotes.peek().get(Net.Path.from("bob")), bob)).toBe(true);

					(withdrawFirst ? b : a).close();
					await flush();
					expect(bob.closed).toBe(true);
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
		const old = defined(FakeRemote.created.at(-1));
		const path = Net.Path.from("bob/camera.hang");
		after.route(path);
		origin.set(after.consume());
		expect((await room.out.remotes.changed()).size).toBe(0);
		expect(old.closed).toBe(true);
		await room.out.remotes.changed();
		const current = defined(FakeRemote.created.at(-1));
		expect(current.camera.peek()).toBe(path);
		room.close();
		expect(current.closed).toBe(true);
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
		const room = new Room({ origin: connection.origin, identity: Net.Path.from("alice") });
		const bob = Net.Path.from("bob");
		const eve = Net.Path.from("eve");
		const camera = Net.Path.from("bob/camera.hang");
		const routes = [relay.route(camera), relay.route(Net.Path.from("bob/camera"))];
		const leaving = relay.route(Net.Path.from("eve/screen.hang"));
		try {
			const before = await clock.drive(waitFor(room.out.remotes, (m) => m.has(bob) && m.has(eve)));
			const remote = defined(before.get(bob)) as unknown as FakeRemote;
			const gone = defined(before.get(eve)) as unknown as FakeRemote;
			await clock.drive(waitFor(connection.status, (s) => s === "connected"));
			const created = FakeRemote.created.length;

			const session = defined(sessions.at(-1));
			if (drop === "close") {
				session.announce.reset();
				await flush();
			}
			if (drop === "finish") await clock.drive(AnnounceStream.of(session.quic, Lite.Version.DRAFT_07).finish());
			expect(remote.closed).toBe(false);
			if (drop !== "finish") session.abort();
			await clock.drive(waitFor(connection.status, (s) => s !== "connected"));
			leaving.close();
			await clock.drive(waitFor(connection.status, (s) => s === "connected"));
			const after = await clock.drive(waitFor(room.out.remotes, (m) => !m.has(eve)));

			expect(gone.closed).toBe(true);
			expect(Object.is(after.get(bob), remote)).toBe(true);
			expect(remote.closed).toBe(false);
			expect(remote.camera.peek()).toBe(camera);
			expect(FakeRemote.created.length).toBe(created);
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
	const room = new Room({ origin: connection.origin, identity: Net.Path.from("alice") });
	const route = relay.route(Net.Path.from("bob/camera.hang"));
	const bob = Net.Path.from("bob");
	try {
		const before = await clock.drive(waitFor(room.out.remotes, (m) => m.has(bob)));
		const remote = defined(before.get(bob)) as unknown as FakeRemote;
		await clock.drive(waitFor(connection.status, (s) => s === "connected"));
		route.close();
		await clock.drive(waitFor(room.out.remotes, (m) => !m.has(bob)));
		expect(remote.closed).toBe(true);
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
	const room = new Room({ origin: connection.origin, identity: Net.Path.from("alice") });
	const bob = Net.Path.from("bob");
	const eve = Net.Path.from("eve");
	const route = relay.route(Net.Path.from("bob/camera.hang"));
	const leaving = relay.route(Net.Path.from("eve/screen.hang"));
	try {
		const before = await clock.drive(waitFor(room.out.remotes, (m) => m.has(bob) && m.has(eve)));
		const remote = defined(before.get(bob)) as unknown as FakeRemote;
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
		expect(remote.closed).toBe(false);

		defined(sessions.at(-1)).abort();
		const after = await clock.drive(waitFor(room.out.remotes, (m) => !m.has(eve)));
		expect(sessions).toHaveLength(3);
		expect(Object.is(after.get(bob), remote)).toBe(true);
		expect(remote.closed).toBe(false);
	} finally {
		room.close();
		route.close();
		leaving.close();
		relay.close();
	}
});
