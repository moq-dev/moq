import { expect, mock, test } from "bun:test";
import * as Net from "@moq/net";
import { type Getter, getter, Signal } from "@moq/signals";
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
	const connection = {
		origin: new Signal({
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
		}),
	} as unknown as Net.Connection;
	const identity = new Signal(Net.Path.from("alice"));
	const room = new Room({ connection, identity, prefix: Net.Path.from("room-a") });
	try {
		await flush();
		expect(room.remotes.peek().has(Net.Path.from("bob"))).toBe(true);
		const [bob] = FakeRemote.created;
		expect(bob.camera.peek()).toBe(Net.Path.from("room-a/bob/camera.hang"));
		expect(bob.screen.peek()).toBeUndefined();
		identity.set(Net.Path.from("carol"));
		await flush();
		expect(Object.is(room.remotes.peek().get(Net.Path.from("bob")), bob)).toBe(true);
		identity.set(Net.Path.from("bob"));
		await flush();
		expect(streams).toHaveLength(1);
		expect(room.remotes.peek().size).toBe(0);
		expect(bob.closed).toBe(true);
		identity.set(Net.Path.from("alice"));
		await flush();
		expect(room.remotes.peek().has(Net.Path.from("bob"))).toBe(true);
	} finally {
		room.close();
	}
});
