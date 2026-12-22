import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import * as Net from "@moq/net";
import { Signal } from "@moq/signals";
import { wireOf } from "../../net/src/wire.ts";
import { defined } from "./defined.test-util.ts";
import { Roster } from "./roster.ts";

const bob = Net.Path.from("bob");
const camera = Net.Path.from("room/bob/camera");
const alias = Net.Path.from("room/bob/camera.hang");
const screen = Net.Path.from("room/bob/screen.hang");
const prefix = Net.Path.from("room");

test("roster keeps the first live alias per kind without opening players", async () => {
	const origin = new Net.Origin.Producer();
	const reader = origin.consume();
	const request = spyOn(reader, "request");
	const follow = spyOn(reader, "follow");
	const roster = new Roster({ origin: reader, prefix });
	const { participants } = roster.out;
	try {
		const first = origin.route(camera).broadcast;
		const paths = defined((await participants.changed()).get(bob));
		expect(paths.camera.peek()).toBe(camera);
		expect(paths.screen.peek()).toBeUndefined();

		const second = origin.route(alias).broadcast;
		const share = origin.route(screen).broadcast;
		expect(await paths.screen.changed()).toBe(screen);
		expect(paths.camera.peek()).toBe(camera);
		first.close();
		expect(await paths.camera.changed()).toBe(alias);
		second.close();
		expect(await paths.camera.changed()).toBeUndefined();
		expect(participants.peek().get(bob)).toBe(paths);
		expect(request).not.toHaveBeenCalled();
		expect(follow).not.toHaveBeenCalled();
		share.close();
		expect((await participants.changed()).size).toBe(0);
	} finally {
		roster.close();
		request.mockRestore();
		follow.mockRestore();
		origin.close();
	}
});

test("roster discovers the same identity afresh on a replaced origin", async () => {
	onTestFinished(new Manual().install().close);
	const before = new Net.Origin.Producer();
	const after = new Net.Origin.Producer();
	const origin = new Signal<Net.Origin.Reader | undefined>(before.consume());
	const roster = new Roster({ origin, prefix });
	const { participants } = roster.out;
	try {
		before.route(camera);
		const old = defined((await participants.changed()).get(bob));
		origin.set(undefined);
		expect((await participants.changed()).size).toBe(0);
		after.route(alias);
		origin.set(after.consume());
		const current = defined((await participants.changed()).get(bob));
		expect(current).not.toBe(old);
		expect(current.camera.peek()).toBe(alias);
		roster.close();
		expect(participants.peek().size).toBe(0);
	} finally {
		roster.close();
		before.close();
		after.close();
	}
});

test("unsynced, a participant live before stays until sync while one discovered since leaves at once", async () => {
	const relay = new Net.Origin.Producer();
	const roster = new Roster({ origin: relay.consume(), prefix });
	const { participants } = roster.out;
	const eve = Net.Path.from("eve");
	let release: (() => void) | undefined;
	try {
		const route = relay.route(camera);
		const paths = defined((await participants.changed()).get(bob));

		// The connection drops: as `Reload` does, an offline hold takes the listing's sync back
		// before the lost session retracts bob.
		release = wireOf(relay).snapshot(Net.Path.empty(), "offline");
		route.close();
		// Eve shows up and leaves again before the new initial set lands.
		const visit = relay.route(Net.Path.from("room/eve/camera"));
		expect((await participants.changed()).has(eve)).toBe(true);
		visit.close();
		expect((await participants.changed()).has(eve)).toBe(false);
		expect(participants.peek().get(bob)).toBe(paths);
		expect(paths.camera.peek()).toBe(camera);

		// The new initial set never confirms bob.
		release();
		expect((await participants.changed()).size).toBe(0);
	} finally {
		release?.();
		roster.close();
		relay.close();
	}
});
