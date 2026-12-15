import { expect, mock, test } from "bun:test";
import * as Net from "@moq/net";
import { type Getter, getter, Signal } from "@moq/signals";
import { defined } from "./defined.test-util.ts";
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
				close: () => {},
			};
			streams.push(stream);
			return stream as Net.Announce.Consumer;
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
