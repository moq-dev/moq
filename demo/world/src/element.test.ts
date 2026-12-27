import { afterEach, beforeEach, expect, mock, test } from "bun:test";
import { type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import type * as Moq from "@moq/net";
import type { World } from "./world.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

// The UI renders into a shadow root, which the test runner has no DOM for, so stand in for the canvas.
const worlds: World[] = [];
mock.module("./view.ts", () => ({
	mount: (_root: ShadowRoot, _connection: Moq.Connection, open: (canvas?: HTMLCanvasElement) => World) => {
		const world = open(undefined);
		worlds.push(world);
		return () => world.close();
	},
}));

const registry = new Map<string, CustomElementConstructor>();
Object.assign(globalThis, {
	HTMLElement: class {
		shadowRoot: unknown = null;
		attachShadow() {
			if (this.shadowRoot) throw new Error("already has a shadow root");
			this.shadowRoot = {};
			return this.shadowRoot;
		}
	},
	customElements: { define: (name: string, ctor: CustomElementConstructor) => registry.set(name, ctor) },
});

const { default: MoqWorld } = await import("./element.ts");

test("the element registers and observes its attributes", () => {
	expect(registry.get("moq-world")).toBe(MoqWorld);
	expect([...MoqWorld.observedAttributes]).toEqual(["url", "broadcast", "viewer-prefix", "single-viewer"]);
});

test("the connection is open only while the element is in a document", async () => {
	const el = new MoqWorld();
	el.attributeChangedCallback("url", null, "https://relay.example.com/anon");
	expect(el.url?.href).toBe("https://relay.example.com/anon");
	el.attributeChangedCallback("url", "https://relay.example.com/anon", null);
	expect(el.url).toBeUndefined();
	expect(el.connection.enabled.peek()).toBe(false);

	// Moving the element disconnects and reconnects it.
	for (let round = 0; round < 2; round += 1) {
		el.connectedCallback();
		await yieldNow();
		expect(el.connection.enabled.peek()).toBe(true);
		el.disconnectedCallback();
		await yieldNow();
		expect(el.connection.enabled.peek()).toBe(false);
	}
	el.disconnectedCallback();
});

for (const [attribute, fallback] of [
	["broadcast", "world.hang"],
	["viewer-prefix", "viewer/world"],
] as const) {
	test(`an invalid ${attribute} idles the element until a valid one arrives`, async () => {
		const el = new MoqWorld();
		try {
			expect(() => el.attributeChangedCallback(attribute, null, "/world")).toThrow();
			el.connectedCallback();
			await yieldNow();
			expect(el.connection.enabled.peek()).toBe(false);

			el.attributeChangedCallback(attribute, "/world", "world/gpu1");
			await yieldNow();
			expect(el.connection.enabled.peek()).toBe(true);
			if (attribute === "broadcast") expect(name()).toBe("world/gpu1");

			el.attributeChangedCallback(attribute, "world/gpu1", null);
			await yieldNow();
			if (attribute === "broadcast") expect(name()).toBe(fallback);
			expect(el.connection.enabled.peek()).toBe(true);
		} finally {
			el.disconnectedCallback();
		}
	});
}

// The broadcast the newest world plays.
function name(): string | undefined {
	return worlds.at(-1)?.player.broadcast.in.name.peek();
}
