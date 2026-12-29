import { afterEach, beforeEach, expect, onTestFinished, test } from "bun:test";
import { type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Catalog from "@moq/hang/catalog";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import { Derived, Effect, Signal } from "@moq/signals";
import { key } from "../../json/src/key.test-util.ts";
import { FakeConnection } from "../../net/src/connection/fake.test-util.ts";
import { wireOf } from "../../net/src/wire.ts";
import { Broadcast, type BroadcastProps } from "./broadcast.ts";
import { defined } from "./defined.test-util.ts";
import { Player, type PlayerProps } from "./player.ts";
import { waitFor } from "./wait-for.test-util.ts";
import { stubSupport } from "./webcodecs.test-util.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => installed.close());

const NAME = Moq.Path.from("room/live.hang");

// A fake connection that also has a receive estimate to share, as one with a session does.
class Connected extends FakeConnection {
	readonly registry = new Moq.Bandwidth.Viewers();
	override readonly viewers = new Signal(this.registry);
}

const video = (broadcast?: string) =>
	Catalog.VideoConfigSchema.parse({ codec: "avc1.64001f", container: { kind: "legacy" }, broadcast });

// The broadcast `origin` holds at `path`, as a caller that resolved it by itself has it.
async function hold(origin: Moq.Origin.Producer, path: Moq.Path.Valid): Promise<Moq.Broadcast.Consumer> {
	const request = origin.request(path);
	onTestFinished(() => request.close());
	const held = await waitFor(request.active, (active) => active !== undefined);
	if (!held) throw new Error("the origin does not hold the broadcast");
	return held;
}

test("every reader takes exactly one source", () => {
	using connection = new FakeConnection();
	const origin = new Moq.Origin.Producer();
	onTestFinished(() => origin.close());
	const broadcast = new Moq.Broadcast.Producer().consume();
	const readers = [
		(props: object) => new Broadcast(props as BroadcastProps),
		(props: object) => new Player(props as PlayerProps),
	];
	for (const open of readers) {
		for (const props of [{}, { name: NAME }]) expect(() => open(props)).toThrow("expected a source");
		expect(() => open({ connection, origin })).toThrow("connection and origin");
		expect(() => open({ origin, broadcast })).toThrow("origin and broadcast");
		expect(() => open({ connection, viewers: connection.viewers })).toThrow("supplies its own viewers");
		// A source that is not there yet is still one.
		open({ connection: undefined }).close();
		open({ origin: new Signal(undefined) }).close();
	}
});

test("a player reads over its connection, follows a swap, and closes neither", async () => {
	using first = new Connected();
	using second = new Connected();
	const connection = new Signal<Moq.Connection | undefined>(undefined);
	// Audio without a configured rendition still claims the ceiling it is given.
	const player = new Player({ connection, name: NAME, video: { visible: "never" }, viewer: { max: 1_000_000 } });
	try {
		expect(player.in.origin.peek()).toBeUndefined();
		expect(player.broadcast.out.status.peek()).toBe("connecting");

		connection.set(first);
		await waitFor(first.registry.target, (value) => value === 1_000_000);
		expect(player.in.origin.peek()).toBe(first.origin.peek());
		const route = first.origin.peek()?.route(NAME);
		route?.announce();
		expect((await waitFor(player.broadcast.out.active, (active) => active !== undefined))?.path).toBe(NAME);

		connection.set(second);
		await waitFor(second.registry.target, (value) => value === 1_000_000);
		expect(first.registry.target.peek()).toBe(0);
		expect(player.in.origin.peek()).toBe(second.origin.peek());
		await waitFor(player.broadcast.out.active, (active) => active === undefined);
	} finally {
		player.close();
	}
	await yieldNow();
	expect(second.registry.target.peek()).toBe(0);
	for (const connection of [first, second]) {
		expect(connection.closed.peek()).toBeUndefined();
		expect(connection.origin.peek()?.closed.peek()).toBeUndefined();
	}
});

test("a player reads a broadcast its caller holds, and leaves it open", async () => {
	using _decoder = stubSupport({ video: () => true });
	const origin = new Moq.Origin.Producer();
	onTestFinished(() => origin.close());
	// The origin serves the referenced broadcast too, which the held one says nothing about.
	wireOf(origin).attach(true);
	const catalog: Catalog.Root = {
		video: { renditions: { own: video(), self: video("./live.hang"), other: video("./other.hang") } },
		include: { more: { broadcast: "./other.hang" as Catalog.RelativeBroadcast } },
	};
	const publish = () => {
		const { broadcast } = origin.route(NAME);
		const track = defined(broadcast.createTrack(Catalog.TRACK));
		new Json.Snapshot.Producer<Catalog.Root>({ track, deltas: false }).update(catalog, key());
		return broadcast;
	};
	const published = publish();
	origin.route(Moq.Path.from("room/other.hang"));
	const broadcast = new Signal<Moq.Broadcast.Consumer | undefined>(undefined);
	const player = new Player({ broadcast });
	const effect = new Effect();
	try {
		await yieldNow();
		// Nobody else is asked for it, so there is nothing to wait on.
		expect(player.broadcast.out.status.peek()).toBe("offline");

		const held = await hold(origin, NAME);
		broadcast.set(held);
		await waitFor(player.broadcast.out.status, (status) => status === "live");
		expect(player.broadcast.out.active.peek()).toBe(held);
		expect(player.broadcast.path.peek()).toBe(NAME);
		// Only what the broadcast itself carries is reachable.
		expect(Object.keys(player.broadcast.out.catalog.peek()?.video?.renditions ?? {})).toEqual(["own", "self"]);
		const include = player.broadcast.include(effect, "more");
		await waitFor(include.out.status, (status) => status === "offline");
		expect(include.out.active.peek()).toBeUndefined();

		published.close();
		await waitFor(player.broadcast.out.status, (status) => status === "offline");
		expect(player.broadcast.out.active.peek()).toBeUndefined();

		const again = publish();
		broadcast.set(await hold(origin, NAME));
		await waitFor(player.broadcast.out.status, (status) => status === "live");
		player.close();
		await yieldNow();
		expect(broadcast.peek()?.closed.peek()).toBeUndefined();
		expect(again.closed.peek()).toBeUndefined();
	} finally {
		effect.close();
		player.close();
	}
});

test("settings are the caller's own signals, written from either side", async () => {
	const muted = new Signal(false);
	const mode = new Signal<"live" | "dvr">("live");
	const player = new Player({ origin: undefined, name: NAME, mode, audio: { muted }, video: { visible: "always" } });
	expect(player.controls.audio.muted).toBe(muted);
	expect(player.controls.mode).toBe(mode);
	// The live broadcast shares the player's settings too.
	expect(player.broadcast.name).toBe(player.controls.name);

	await waitFor(player.audio.in.enabled, (enabled) => enabled);
	player.controls.audio.muted.set(true);
	await waitFor(player.audio.in.enabled, (enabled) => !enabled);
	expect(muted.peek()).toBe(true);
	mode.set("dvr");
	expect(player.sync.mode.peek()).toBe("dvr");

	// Closing the player leaves a shared signal working.
	player.close();
	muted.set(false);
	expect(muted.peek()).toBe(false);

	// A read-only signal cannot be a setting, which something else writes.
	const derived = new Derived([muted], (muted) => !muted);
	// @ts-expect-error A setting takes a value or a writable Signal.
	expect(() => new Player({ origin: undefined, audio: { muted: derived } })).toThrow("read-only");
});
