import { expect, onTestFinished, spyOn, test } from "bun:test";
import { performance } from "node:perf_hooks";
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

async function waitForParticipants(roster: Roster, size: number): Promise<void> {
	const deadline = performance.now() + 1_000;
	for (let attempts = 0; attempts < 1_000; attempts++) {
		if (roster.out.participants.peek().size === size) return;
		if (performance.now() >= deadline) break;
		await new Promise<void>((resolve) => setImmediate(resolve));
	}
	throw new Error(`timed out waiting for ${size} participants`);
}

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

test("promotes a bounded overflow participant after a slot is freed", async () => {
	const origin = new Net.Origin.Producer();
	const roster = new Roster({ origin: origin.consume(), prefix });
	try {
		const routes = Array.from({ length: 1_025 }, (_, index) =>
			origin.route(Net.Path.from(`room/p${index}/camera`)),
		);
		await waitForParticipants(roster, 1_024);
		const extra = Net.Path.from("p1024");
		expect(roster.out.participants.peek().has(extra)).toBe(false);
		routes[0]?.close();
		await roster.out.participants.changed();
		expect(roster.out.participants.peek().has(extra)).toBe(true);
		for (const route of routes.slice(1)) route.close();
	} finally {
		roster.close();
		origin.close();
	}
});

test("keeps both queued camera aliases when overflow is promoted", async () => {
	const origin = new Net.Origin.Producer();
	const roster = new Roster({ origin: origin.consume(), prefix });
	const routes = Array.from({ length: 1_024 }, (_, index) => origin.route(Net.Path.from(`room/p${index}/camera`)));
	const first = origin.route(camera);
	const second = origin.route(alias);
	try {
		await waitForParticipants(roster, 1_024);
		expect(roster.out.participants.peek().has(bob)).toBe(false);
		routes[0]?.close();
		const paths = defined((await roster.out.participants.changed()).get(bob));
		expect(paths.camera.peek()).toBe(camera);
		first.close();
		expect(await paths.camera.changed()).toBe(alias);
	} finally {
		second.close();
		for (const route of routes.slice(1)) route.close();
		roster.close();
		origin.close();
	}
});

test("does not count the local participant against remote capacity", async () => {
	const origin = new Net.Origin.Producer();
	const identity = new Signal<Net.Path.Valid | undefined>(Net.Path.from("me"));
	const roster = new Roster({ origin: origin.consume(), prefix, identity });
	const routes = Array.from({ length: 1_023 }, (_, index) => origin.route(Net.Path.from(`room/p${index}/camera`)));
	const local = origin.route(Net.Path.from("room/me/camera"));
	const extra = origin.route(Net.Path.from("room/extra/camera"));
	try {
		await waitForParticipants(roster, 1_024);
		expect(roster.out.participants.peek().has(Net.Path.from("extra"))).toBe(true);
		expect(roster.out.participants.peek().has(Net.Path.from("me"))).toBe(false);
	} finally {
		extra.close();
		local.close();
		for (const route of routes) route.close();
		roster.close();
		origin.close();
	}
});

test("promotes the former local participant after a remote slot opens", async () => {
	const origin = new Net.Origin.Producer();
	const identity = new Signal<Net.Path.Valid | undefined>(Net.Path.from("me"));
	const roster = new Roster({ origin: origin.consume(), prefix, identity });
	const routes = Array.from({ length: 1_024 }, (_, index) => origin.route(Net.Path.from(`room/p${index}/camera`)));
	const local = origin.route(Net.Path.from("room/me/camera"));
	try {
		await waitForParticipants(roster, 1_024);
		identity.set(Net.Path.from("other"));
		await new Promise<void>((resolve) => setImmediate(resolve));
		await new Promise<void>((resolve) => setImmediate(resolve));
		expect(roster.out.participants.peek().has(Net.Path.from("me"))).toBe(false);
		routes[0]?.close();
		await roster.out.participants.changed();
		expect(roster.out.participants.peek().has(Net.Path.from("me"))).toBe(true);
	} finally {
		local.close();
		for (const route of routes.slice(1)) route.close();
		roster.close();
		origin.close();
	}
});
