import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration, type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import { Controls } from "./controls.ts";
import { Latency } from "./latency.ts";
import type { Control } from "./schemas.ts";

const PREFIX = Moq.Path.from("viewer/world");

let clock: Manual;
let installed: Installed;
let origin: Moq.Origin.Producer;
let connected: Moq.Signals.Signal<Moq.Origin.Producer | undefined>;
let viewerPrefix: Moq.Signals.Signal<Moq.Path.Valid>;
let controls: Controls;

beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
	origin = new Moq.Origin.Producer();
	connected = new Moq.Signals.Signal<Moq.Origin.Producer | undefined>(origin);
	viewerPrefix = new Moq.Signals.Signal(PREFIX);
	const latency = new Latency(new Moq.Signals.Signal(false));
	controls = new Controls({ origin: connected, viewerPrefix, latency });
});
afterEach(() => {
	controls.close();
	origin.close();
	installed.close();
});

// The newest control this viewer published.
async function latest(prefix = PREFIX): Promise<Control | undefined> {
	const viewer = controls.viewer.peek();
	if (!viewer) throw new Error("not publishing");
	const broadcast = await origin.request(Moq.Path.from(prefix, viewer)).broadcast();
	const consumer = new Json.Snapshot.Consumer<Control>({ track: broadcast.track("control") });
	try {
		return (await consumer.next())?.value;
	} finally {
		consumer.close();
	}
}

test("a spectator publishes nothing until it interacts", async () => {
	await yieldNow();
	expect(controls.viewer.peek()).toBeUndefined();
	controls.release("KeyW");
	controls.releaseAll();
	expect(controls.press("KeyQ", 0)).toBe(false);
	expect(controls.viewer.peek()).toBeUndefined();

	controls.start();
	expect(controls.viewer.peek()).toMatch(/^[0-9a-z]{6}$/);
	expect(await latest()).toEqual({ sequence: 1, keys: [], pointer: [0, 0] });
});

test("keys and drags accumulate into each snapshot", async () => {
	controls.press("KeyW", 0);
	controls.press("KeyW", 0);
	controls.press("ArrowUp", 0);
	controls.drag(3, -2, 0);
	controls.drag(4, -5, 0);
	expect(await latest()).toEqual({ sequence: 5, keys: ["KeyW", "ArrowUp"], pointer: [7, -7] });
	controls.releaseAll();
	expect(await latest()).toEqual({ sequence: 6, keys: [], pointer: [7, -7] });
});

test("an idle viewer stops publishing, then returns afresh", async () => {
	controls.drag(10, 10, 0);
	const viewer = controls.viewer.peek();
	await yieldNow();
	await clock.advance(Duration.secs(59));
	expect(controls.viewer.peek()).toBe(viewer);
	await clock.advance(Duration.secs(2));
	expect(controls.viewer.peek()).toBeUndefined();

	controls.start();
	expect(controls.viewer.peek()).not.toBe(viewer);
	expect(await latest()).toEqual({ sequence: 3, keys: [], pointer: [0, 0] });
});

test("a held key keeps an idle viewer publishing", async () => {
	controls.press("KeyW", 0);
	await yieldNow();
	await clock.advance(Duration.secs(600));
	expect(controls.viewer.peek()).toBeDefined();
	controls.release("KeyW");
	await yieldNow();
	await clock.advance(Duration.secs(61));
	expect(controls.viewer.peek()).toBeUndefined();
});

test("losing the relay or changing worlds ends the broadcast without replaying it", async () => {
	controls.press("KeyW", 0);
	await yieldNow();
	connected.set(undefined);
	await yieldNow();
	expect(controls.viewer.peek()).toBeUndefined();
	// Input while disconnected is dropped.
	expect(controls.press("KeyA", 0)).toBe(true);
	controls.drag(5, 5, 0);
	expect(controls.viewer.peek()).toBeUndefined();

	connected.set(origin);
	await yieldNow();
	controls.start();
	expect(await latest()).toEqual({ sequence: 3, keys: [], pointer: [0, 0] });

	const other = Moq.Path.from("viewer/world/gpu1");
	viewerPrefix.set(other);
	await yieldNow();
	expect(controls.viewer.peek()).toBeUndefined();
	controls.start();
	expect(await latest(other)).toEqual({ sequence: 4, keys: [], pointer: [0, 0] });
});
