import { expect, onTestFinished, test } from "bun:test";
import { type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Net from "@moq/net";
import { Signal } from "@moq/signals";
import { FakeConnection } from "../../net/src/connection/fake.test-util.ts";
import { waitFor } from "../../net/src/mock.ts";
import { defined } from "./defined.test-util.ts";
import { Member, Remote } from "./remote.ts";
import { Room, type RoomProps } from "./room.ts";
import { Roster } from "./roster.ts";

const camera = Net.Path.from("bob/camera.hang");
const bob = Net.Path.from("bob");

function manual(): Installed {
	const installed = new Manual().install();
	onTestFinished(installed.close);
	return installed;
}

test("everything that reads a room takes exactly one source", () => {
	manual();
	using connection = new FakeConnection();
	const origin = new Net.Origin.Producer();
	onTestFinished(() => origin.close());
	const readers = [
		(props: RoomProps) => new Room(props),
		(props: RoomProps) => new Roster(props),
		(props: RoomProps) => new Remote({ ...props, identity: bob }),
		(props: RoomProps) => new Member({ ...props, kind: "camera", path: camera }),
	];
	for (const open of readers) {
		expect(() => open({} as RoomProps)).toThrow("expected a connection or an origin");
		// @ts-expect-error A connection supplies its own origin.
		expect(() => open({ connection, origin })).toThrow("supplies its own origin");
		expect(() => open({ connection, viewers: undefined }).close()).not.toThrow();
		expect(() => open({ connection: undefined }).close()).not.toThrow();
		expect(() => open({ origin: undefined }).close()).not.toThrow();
	}
});

test("a room follows its connection to another, and members play over it", async () => {
	manual();
	using first = new FakeConnection();
	using second = new FakeConnection();
	const connection = new Signal<Net.Connection | undefined>(first);
	const room = new Room({ connection, identity: Net.Path.from("alice") });
	try {
		defined(first.origin.peek()).route(camera);
		const remote = defined((await waitFor(room.out.remotes, (remotes) => remotes.has(bob))).get(bob));
		const member = defined(await waitFor(remote.out.camera, (member) => member !== undefined));
		expect(member.player.in.connection.peek()).toBe(first);
		await waitFor(member.player.broadcast.out.active, (active) => active !== undefined);

		connection.set(second);
		await waitFor(room.out.remotes, (remotes) => remotes.size === 0);
		defined(second.origin.peek()).route(camera);
		const moved = defined((await waitFor(room.out.remotes, (remotes) => remotes.has(bob))).get(bob));
		expect(moved).not.toBe(remote);
	} finally {
		room.close();
	}
	await yieldNow();
	expect([first, second].map(({ closed }) => closed.peek())).toEqual([undefined, undefined]);
});

test("a member's video and audio are its player's own settings, seeded or shared", () => {
	manual();
	const volume = new Signal(0.25);
	const member = new Member({
		origin: undefined,
		kind: "screen",
		path: Net.Path.from("bob/screen.hang"),
		video: { visible: "always" },
		audio: { volume, pan: -1 },
	});
	try {
		expect(member.audio.volume).toBe(volume);
		expect(member.audio.pan.peek()).toBe(-1);
		member.audio.muted.set(true);
		expect(member.player.emitter.in.muted.peek()).toBe(true);
		expect(member.player.emitter.in.pan.peek()).toBe(-1);
		expect(member.player.renderer.in.visible.peek()).toBe("always");
		expect(member.video.canvas).toBe(member.player.controls.video.canvas);
	} finally {
		member.close();
	}
});
