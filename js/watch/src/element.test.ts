import { afterAll, expect, mock, onTestFinished, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { FakeElement, Registry, stubGlobals } from "@moq/common/test";
import { FakeConnection } from "../../net/src/connection/fake.test-util.ts";
import { accept } from "../../net/src/connection/index.ts";
import * as Lite from "../../net/src/lite/index.ts";
import { createMockTransportPair } from "../../net/src/mock.ts";
import { refusedIndicator } from "./ui/components/refused-indicator.ts";
import { fake, stubDocument } from "./ui/dom.test-util.ts";
import { observeIndicators } from "./ui/indicators.ts";

// Stand-ins for the DOM globals the element touches: the base class, the registry it writes to,
// and, once constructed, the observers it attaches and the nodes it creates.
class Observer {
	observe() {}
	disconnect() {}
}
const registry = new Registry();
const globals = stubGlobals({
	HTMLElement: class extends FakeElement {
		style = {};
		hasAttribute(_name: string): boolean {
			return false;
		}
		getBoundingClientRect() {
			return { width: 0, height: 0 };
		}
		appendChild(_node: unknown): void {}
		ownerDocument = {
			defaultView: {
				CSSStyleSheet: class {
					replaceSync() {}
				},
			},
		};
		attachShadow() {
			return { appendChild() {}, adoptedStyleSheets: [] };
		}
	},
	customElements: registry,
	document: { createElement: () => ({ style: {} }) },
	MutationObserver: Observer,
	ResizeObserver: Observer,
});
afterAll(() => globals[Symbol.dispose]());

// A framework binds the raw node (Svelte's `bind:this`, React's ref) and reads properties from it.
// Until the browser upgrades that node, every field the class sets is absent, so `el.broadcast` is
// undefined. Registering while the entrypoint evaluates is what makes the upgrade land first: any
// page that imports it before mounting can only ever see an upgraded element.
//
// `require` finishes the module graph synchronously, so a registration deferred to a microtask, an
// event, or a nested dynamic import leaves the registry empty here.
test("importing the entrypoint registers <moq-watch> before the import finishes", () => {
	require("./element");
	expect(registry.get("moq-watch")).toBeDefined();
});

test("catalog formats refuse unknown values rather than selecting detection", () => {
	const { parseCatalogFormat } = require("./element");
	for (const format of ["hang", "msf", "manual"]) expect(parseCatalogFormat(format)).toBe(format);
	expect(parseCatalogFormat(null)).toBeUndefined();
	for (const invalid of ["", "guess"]) expect(() => parseCatalogFormat(invalid)).toThrow("catalog-format");
});

test("only an explicit DVR mode starts in history", () => {
	const { parseMode } = require("./element");
	expect(parseMode(null)).toBe("live");
	expect(parseMode("live")).toBe("live");
	expect(parseMode("dvr")).toBe("dvr");
	expect(() => parseMode("")).toThrow("mode");
});

test("mode and archive are attributes like any other, shared with the controls", async () => {
	onTestFinished(new Manual().install().close);
	const { default: MoqWatch } = await import("./element.ts");
	expect(MoqWatch.observedAttributes).toContain("mode");
	expect(MoqWatch.observedAttributes).toContain("archive");
	const el = new MoqWatch();
	const reflected: [string, string | null][] = [];
	el.setAttribute = (name, value) => void reflected.push([name, value]);
	el.removeAttribute = (name) => void reflected.push([name, null]);
	try {
		el.attributeChangedCallback("mode", null, "dvr");
		expect([el.mode, el.controls.mode.peek(), el.sync.mode.peek()]).toEqual(["dvr", "dvr", "dvr"]);
		expect(() => el.attributeChangedCallback("mode", "dvr", "vod")).toThrow("mode");
		expect(el.mode).toBe("dvr");

		reflected.length = 0;
		el.controls.mode.set("live");
		el.archive = "room/.archive";
		await yieldNow();
		expect(reflected).toContainEqual(["archive", "room/.archive"]);
		// Refused markup stays put until corrected.
		expect(reflected.map(([name]) => name)).not.toContain("mode");
		el.mode = "live";
		expect(reflected).toContainEqual(["mode", null]);
	} finally {
		el.close();
	}
});

test("bounded delay properties and attributes use separate duration attributes", async () => {
	onTestFinished(new Manual().install().close);
	const { default: MoqWatch } = await import("./element.ts");
	const el = new MoqWatch();
	const attributes = new Map<string, string>();
	const reflected: [string, string | null][] = [];
	el.getAttribute = (name) => attributes.get(name) ?? null;
	el.setAttribute = (name, value) => {
		attributes.set(name, value);
		reflected.push([name, value]);
	};
	el.removeAttribute = (name) => {
		attributes.delete(name);
		reflected.push([name, null]);
	};
	try {
		const min = Duration.millis(100);
		const max = Duration.millis(500);
		el.delay = { min, max };
		expect(el.delay).toEqual({ min, max });
		await yieldNow();
		expect(reflected).toContainEqual(["delay", "auto"]);
		expect(reflected).toContainEqual(["delay-min", "100ms"]);
		expect(reflected).toContainEqual(["delay-max", "500ms"]);

		attributes.set("delay-min", "250ms");
		el.attributeChangedCallback("delay-min", "100ms", "250ms");
		expect(el.delay).toEqual({ min: Duration.millis(250), max });
		attributes.set("delay", "instant");
		el.attributeChangedCallback("delay", "auto", "instant");
		expect(el.delay as unknown).toBe("instant");
		await yieldNow();
		expect(reflected).toContainEqual(["delay-min", null]);
		expect(reflected).toContainEqual(["delay-max", null]);

		// A framework may update the two bounds in separate tasks. The valid final combination clears
		// the earlier invalid mark and resumes playback.
		attributes.set("delay", "auto");
		attributes.set("delay-min", "300ms");
		attributes.set("delay-max", "200ms");
		expect(() => el.attributeChangedCallback("delay-min", null, "300ms")).toThrow(
			"minimum must not exceed maximum",
		);
		attributes.set("delay-max", "500ms");
		el.attributeChangedCallback("delay-max", "200ms", "500ms");
		expect(el.delay).toEqual({ min: Duration.millis(300), max: Duration.millis(500) });

		// Plain automatic assignments and removing delay preserve separately reflected bounds.
		el.delay = "auto";
		const assigned = el.delay as unknown;
		expect(assigned).toEqual({ min: Duration.millis(300), max: Duration.millis(500) });
		attributes.delete("delay");
		el.attributeChangedCallback("delay", "auto", null);
		const removed = el.delay as unknown;
		expect(removed).toEqual({ min: Duration.millis(300), max: Duration.millis(500) });

		attributes.set("delay", "instant");
		el.attributeChangedCallback("delay", null, "instant");

		// Bounds written before a fixed delay switches to auto stay pending instead of being erased.
		attributes.set("delay", "300ms");
		el.attributeChangedCallback("delay", "instant", "300ms");
		attributes.set("delay-max", "250ms");
		expect(() => el.attributeChangedCallback("delay-max", null, "250ms")).toThrow('only when delay is "auto"');
		attributes.set("delay", "auto");
		el.attributeChangedCallback("delay", "300ms", "auto");
		expect(el.delay as unknown).toEqual({ max: Duration.millis(250) });

		// The property setter composes the same pending bound attributes.
		attributes.set("delay", "300ms");
		el.attributeChangedCallback("delay", "auto", "300ms");
		attributes.set("delay-max", "250ms");
		expect(() => el.attributeChangedCallback("delay-max", null, "250ms")).toThrow('only when delay is "auto"');
		el.delay = "auto";
		expect(el.delay as unknown).toEqual({ max: Duration.millis(250) });

		// Correcting an invalid delay must also re-evaluate a bound whose callback was marked invalid.
		attributes.set("delay", "bogus");
		expect(() => el.attributeChangedCallback("delay", "300ms", "bogus")).toThrow("invalid delay");
		attributes.set("delay-max", "250ms");
		expect(() => el.attributeChangedCallback("delay-max", null, "250ms")).toThrow("invalid delay");
		attributes.set("delay", "auto");
		el.attributeChangedCallback("delay", "bogus", "auto");
		expect(el.delay as unknown).toEqual({ max: Duration.millis(250) });
		expect(() => {
			el.delay = { min: Duration.millis(501), max: Duration.millis(500) };
		}).toThrow("minimum must not exceed maximum");
	} finally {
		el.close();
	}
});

test("a lent connection suspends the element's own and is followed, never configured or closed", async () => {
	onTestFinished(new Manual().install().close);
	const { default: MoqWatch } = await import("./element.ts");
	const el = new MoqWatch();
	const own = el.connection;
	const { connection } = el.out;
	expect(connection.peek()).toBe(own);
	using first = new FakeConnection();
	using second = new FakeConnection();
	const probe = spyOn(first.probe, "subscribe");
	const probeChanged = spyOn(first.probe, "changed");
	try {
		// Lent before the first mount.
		el.connection = first;
		el.url = "https://own.test/";
		el.connectedCallback();
		await yieldNow();
		expect(el.connection).toBe(first);
		expect(connection.peek()).toBe(first);
		expect(own.enabled.peek()).toBe(false);
		expect(own.status.peek()).toBe("disconnected");
		expect(el.broadcast.in.origin.peek()).toBe(first.origin.peek());
		expect(el.broadcast.enabled.peek()).toBe(true);
		// The URL configures the element's own connection, not the lent one.
		expect(own.url.peek()?.href).toBe("https://own.test/");
		expect(first.url.peek()).toBeUndefined();
		// No feedback is published, so nothing asks the lent connection for PROBE updates.
		expect(probe).not.toHaveBeenCalled();
		expect(probeChanged).not.toHaveBeenCalled();

		// Swapped while mounted.
		const changed = connection.changed();
		el.connection = second;
		expect(await changed).toBe(second);
		await yieldNow();
		expect(el.broadcast.in.origin.peek()).toBe(second.origin.peek());
		expect(own.enabled.peek()).toBe(false);

		// Released: the element's own connection resumes.
		el.url = undefined;
		el.connection = undefined;
		await yieldNow();
		expect(el.connection).toBe(own);
		expect(connection.peek()).toBe(own);
		expect(own.enabled.peek()).toBe(true);
		expect(el.broadcast.in.origin.peek()).toBe(own.origin.peek());

		// Lending again after mount, then tearing down, leaves the lent connection open.
		el.connection = first;
		await yieldNow();
		expect(own.enabled.peek()).toBe(false);
		el.disconnectedCallback();
		el.close();
		expect(own.closed.peek()).toBeNull();
		expect(first.closed.peek()).toBeUndefined();
		expect(second.closed.peek()).toBeUndefined();
		expect(first.enabled.peek()).toBe(true);
	} finally {
		el.close();
		probe.mockRestore();
		probeChanged.mockRestore();
	}
});

test("mounting leaves the inline style to the page", async () => {
	onTestFinished(new Manual().install().close);
	const { default: MoqWatch } = await import("./element.ts");
	const el = new MoqWatch();
	try {
		el.connectedCallback();
		expect(Object.keys(el.style)).toEqual([]);
	} finally {
		el.close();
	}
});

test("the rendered size steers selection only while the page sets no width or height", async () => {
	onTestFinished(new Manual().install().close);
	const { default: MoqWatch } = await import("./element.ts");
	let resize = (_width: number, _height: number) => {};
	using _dom = stubGlobals({
		window: { devicePixelRatio: 2 },
		ResizeObserver: class extends Observer {
			constructor(callback: (entries: unknown[]) => void) {
				super();
				resize = (width, height) => callback([{ contentRect: { width, height } }]);
			}
		},
	});
	const el = new MoqWatch();
	el.getBoundingClientRect = () => ({ width: 100, height: 50 }) as DOMRect;
	const { target } = el.controls.video;
	const selected = el.video.source.in.target;
	try {
		// Set before mount: neither mounting nor resizing touches it, and a partial cap stays partial.
		target.set({ width: 1280 });
		el.connectedCallback();
		await yieldNow();
		expect(selected.peek()).toEqual({ width: 1280 });
		resize(200, 100);
		await yieldNow();
		expect(selected.peek()).toEqual({ width: 1280 });

		// Cleared: the latest rendered size applies, without being written into the page's control.
		target.set(undefined);
		await yieldNow();
		expect(selected.peek()).toEqual({ width: 400, height: 200 });
		expect(target.peek()).toBeUndefined();

		// Set after mount.
		target.set({ height: 720 });
		resize(300, 150);
		await yieldNow();
		expect(selected.peek()).toEqual({ height: 720 });

		// Edited in place: selection still hears of it.
		const edited = mock(() => {});
		const unsubscribe = selected.subscribe(edited);
		target.mutate((prev) => {
			if (prev) prev.height = 360;
		});
		await yieldNow();
		expect(edited).toHaveBeenCalledTimes(1);
		expect(selected.peek()).toEqual({ height: 360 });
		unsubscribe();

		// Other budgets combine with the rendered size, notifying selection as it changes.
		target.set({ pixels: 1000 });
		await yieldNow();
		expect(selected.peek()).toEqual({ pixels: 1000, width: 600, height: 300 });
		const changed = selected.changed();
		resize(50, 100);
		expect(await changed).toEqual({ pixels: 1000, width: 100, height: 200 });

		// Pinning a rendition and returning to Auto, as the quality menu does, keeps tracking.
		target.set(undefined);
		target.update((prev) => ({ ...prev, name: "hd" }));
		target.update((prev) => ({ ...prev, name: undefined }));
		resize(10, 20);
		await yieldNow();
		expect(selected.peek()).toEqual({ name: undefined, width: 20, height: 40 });

		el.disconnectedCallback();
		await yieldNow();
		expect(selected.peek()).toEqual({ name: undefined });
	} finally {
		el.close();
	}
});

test("one lent connection drives several elements, and closing one leaves it to the rest", async () => {
	onTestFinished(new Manual().install().close);
	const { default: MoqWatch } = await import("./element.ts");
	using shared = new FakeConnection();
	const a = new MoqWatch();
	const b = new MoqWatch();
	try {
		a.connection = shared;
		b.connection = shared;
		a.connectedCallback();
		b.connectedCallback();
		await yieldNow();
		a.close();
		await yieldNow();
		expect(shared.closed.peek()).toBeUndefined();
		expect(b.connection).toBe(shared);
		expect(b.broadcast.in.origin.peek()).toBe(shared.origin.peek());
		expect(b.broadcast.enabled.peek()).toBe(true);
	} finally {
		a.close();
		b.close();
	}
});

test("the notice's Retry button redials the connection in use, the element's own or a lent one", async () => {
	const clock = new Manual();
	onTestFinished(clock.install().close);
	const settle = () => clock.advance(Duration.ZERO);
	const { default: MoqWatch } = await import("./element.ts");
	const { Connection } = await import("@moq/net");
	const { Effect } = await import("@moq/signals");
	const url = new URL("https://retry.test/");
	let up = false;
	const dials: string[] = [];
	using _transport = stubGlobals({
		WebSocket: undefined,
		WebTransport: function StubWebTransport(target: string | URL) {
			dials.push(new URL(target).pathname);
			const pair = createMockTransportPair(Lite.ALPN_06);
			if (up) void accept({ transport: pair.server, url });
			else pair.server.close({ closeCode: 0, reason: "unreachable" });
			return pair.client;
		},
	});
	using _document = stubDocument();

	const el = new MoqWatch();
	const lent = new Connection({ url: new URL("/lent", url), share: false });
	const effect = new Effect();
	try {
		const notice = fake(refusedIndicator(effect, el, observeIndicators(effect, el)));
		el.url = new URL("/own", url).href;
		el.connectedCallback();
		for (const path of ["/own", "/lent"]) {
			up = false;
			if (path === "/lent") el.connection = lent;
			await settle();
			expect(notice.shown("span")?.textContent).toBe("Could not connect");
			dials.length = 0;

			// Still down: one attempt, and the notice returns.
			notice.shown("button")?.dispatchEvent(new Event("click"));
			await settle();
			expect(dials).toEqual([path]);
			expect(notice.shown("button")).toBeDefined();

			up = true;
			notice.shown("button")?.dispatchEvent(new Event("click"));
			await settle();
			expect(dials).toEqual([path, path]);
			expect(el.connection.status.peek()).toBe("connected");
			expect(notice.style.display).toBe("none");
		}
	} finally {
		effect.close();
		el.close();
		lent.close();
	}
});
