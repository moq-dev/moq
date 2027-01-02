import { afterAll, expect, mock, onTestFinished, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { FakeVideoFrame } from "@moq/common/media.test";
import { FakeElement, Registry, stubGlobals } from "@moq/common/test";
import * as Catalog from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import { FakeConnection } from "../../net/src/connection/fake.test-util.ts";
import { accept } from "../../net/src/connection/index.ts";
import * as Lite from "../../net/src/lite/index.ts";
import { createMockTransportPair } from "../../net/src/mock.ts";
import { refusedIndicator } from "./ui/components/refused-indicator.ts";
import { fake, stubDocument } from "./ui/dom.test-util.ts";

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
		#attributes = new Map<string, string>();
		override getAttribute(name: string) {
			return this.#attributes.get(name) ?? null;
		}
		override setAttribute(name: string, value: string) {
			this.#attributes.set(name, value);
		}
		override removeAttribute(name: string) {
			this.#attributes.delete(name);
		}
		toggleAttribute(name: string, enabled: boolean) {
			if (enabled) this.setAttribute(name, "");
			else this.removeAttribute(name);
		}
		addEventListener() {}
		hasAttribute(_name: string): boolean {
			return false;
		}
		getBoundingClientRect() {
			return { width: 0, height: 0 };
		}
		appendChild(_node: unknown): void {}
		ownerDocument = {
			createElement: () => ({}),
			defaultView: {
				CSSStyleSheet: class {
					replaceSync() {}
				},
			},
		};
		attachShadow() {
			return { appendChild() {}, adoptedStyleSheets: [], addEventListener() {} };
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
	expect(registry.get("moq-sync")).toBeDefined();
});

// Deliver child changes like the browser, including replacements made by the element itself.
async function mountedCanvas(backend: "webgpu" | "2d", worksAt?: number) {
	onTestFinished(new Manual().install().close);
	const { default: MoqWatch } = await import("./element.ts");
	let changed = () => {};
	const dom = stubGlobals({
		MutationObserver: class extends Observer {
			constructor(callback: () => void) {
				super();
				changed = callback;
			}
		},
	});
	onTestFinished(() => dom[Symbol.dispose]());
	let swaps = 0;
	class Canvas {
		width = 320;
		height = 180;
		getContext() {
			if (swaps !== worksAt) return null;
			worksAt = undefined;
			return { canvas: this, save() {}, restore() {}, fillRect() {}, setTransform() {}, drawImage() {} };
		}
		cloneNode() {
			return new Canvas();
		}
		replaceWith(next: Canvas) {
			// Bound even a broken implementation so it fails instead of spinning forever.
			if (++swaps > 6) throw new Error("unbounded canvas replacement");
			current = next;
			queueMicrotask(changed);
		}
	}
	let current = new Canvas();
	const el = new MoqWatch();
	onTestFinished(() => el.close());
	Object.assign(el, { querySelector: (tag: string) => (tag === "canvas" ? current : null) });
	el.visible = "never";
	el.backend = backend;
	el.connectedCallback();
	await yieldNow();
	return {
		el,
		swaps: () => swaps,
		replace() {
			current = new Canvas();
			changed();
		},
	};
}

test("a permanently unusable canvas stops after three swaps and an external canvas gets a fresh budget", async () => {
	const { el, swaps, replace } = await mountedCanvas("2d");
	expect(swaps()).toBe(3);
	expect(el.renderer.out.error.peek()?.name).toBe("InvalidStateError");
	replace();
	await yieldNow();
	expect(swaps()).toBe(6);
	expect(el.renderer.out.error.peek()?.name).toBe("InvalidStateError");
});

test("an unsupported WebGPU backend does not replace the canvas", async () => {
	const { el, swaps } = await mountedCanvas("webgpu");
	expect(el.renderer.out.error.peek()?.name).toBe("NotSupportedError");
	expect(swaps()).toBe(0);
});

test("clearing an empty canvas leaves its swap budget exhausted", async () => {
	const { el, swaps } = await mountedCanvas("2d", 3);
	expect(swaps()).toBe(3);
	el.backend = "webgpu";
	await yieldNow();
	el.backend = "2d";
	await yieldNow();
	expect(swaps()).toBe(3);
	expect(el.renderer.out.error.peek()?.name).toBe("InvalidStateError");
});

test("painting a frame restores the exhausted canvas budget", async () => {
	const { el, swaps } = await mountedCanvas("2d", 3);
	expect(swaps()).toBe(3);
	const frame = el.video.out.frame;
	if (!(frame instanceof Signal)) throw new Error("expected the decoder's frame signal");
	frame.set(new FakeVideoFrame(42));
	await yieldNow();
	expect(el.renderer.out.timestamp.peek()).toEqual(Duration.micros(42));
	el.backend = "webgpu";
	await yieldNow();
	el.backend = "2d";
	await yieldNow();
	expect(swaps()).toBe(6);
	expect(el.renderer.out.error.peek()?.name).toBe("InvalidStateError");
});

test("catalog formats refuse unknown values rather than selecting detection", () => {
	const { parseCatalogFormat } = require("./element");
	for (const format of ["hang", "msf", "manual"]) expect(parseCatalogFormat(format)).toBe(format);
	expect(parseCatalogFormat(null)).toBeUndefined();
	for (const invalid of ["", "guess"]) expect(() => parseCatalogFormat(invalid)).toThrow("catalog-format");
});

test("replacing a manual catalog can change only which entries were skipped", async () => {
	onTestFinished(new Manual().install().close);
	const { default: MoqWatch } = await import("./element.ts");
	const el = new MoqWatch();
	onTestFinished(() => el.close());
	el.catalogFormat = "manual";
	el.connectedCallback();
	const skipped = Catalog.RootSchema.parse({ include: { next: { version: Catalog.VERSION + 1 } } });
	const empty = Catalog.RootSchema.parse({ include: {} });
	el.catalog = skipped;
	await yieldNow();
	expect(el.broadcast.out.status.peek()).toBe("unsupported");
	el.catalog = empty;
	await yieldNow();
	expect(el.broadcast.out.status.peek()).toBe("live");
	el.catalog = skipped;
	await yieldNow();
	expect(el.broadcast.out.status.peek()).toBe("unsupported");
});

test("only an explicit DVR mode starts in history", () => {
	const { parseMode } = require("./element");
	expect(parseMode(null)).toBe("live");
	expect(parseMode("live")).toBe("live");
	expect(parseMode("dvr")).toBe("dvr");
	expect(() => parseMode("")).toThrow("mode");
});

test("boolean attributes accept only explicit true and false forms and recover after invalid markup", async () => {
	onTestFinished(new Manual().install().close);
	const { default: MoqWatch } = await import("./element.ts");
	const el = new MoqWatch();
	el.connectedCallback();
	try {
		const attributes = [
			["paused", () => el.paused],
			["muted", () => el.muted],
			["follow", () => el.follow],
		] as const;
		for (const [name, read] of attributes) {
			const valid: [string, boolean][] = [
				["", true],
				[name, true],
				[name.toUpperCase(), true],
				["TRUE", true],
				["1", true],
				["false", false],
				["0", false],
			];
			for (const [value, expected] of valid) {
				el.attributeChangedCallback(name, `old-${name}-${value}`, value);
				expect(read()).toBe(expected);
			}
			for (const value of ["no", "off", "yes", "flase"]) {
				expect(() => el.attributeChangedCallback(name, "0", value)).toThrow(`invalid ${name}`);
				expect(el.connection.enabled.peek()).toBe(false);
				el.attributeChangedCallback(name, value, "0");
				expect(el.connection.enabled.peek()).toBe(true);
			}
		}
	} finally {
		el.close();
	}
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

		// Element-reflected bounds may be cleared when markup switches to a fixed delay.
		attributes.set("delay", "instant");
		el.attributeChangedCallback("delay", "auto", "instant");
		expect(el.delay as unknown).toBe("instant");
		expect(reflected).toContainEqual(["delay-min", null]);
		expect(reflected).toContainEqual(["delay-max", null]);
		el.delay = { min, max };
		await yieldNow();

		attributes.set("delay-min", "250ms");
		el.attributeChangedCallback("delay-min", "100ms", "250ms");
		expect(el.delay).toEqual({ min: Duration.millis(250), max });
		attributes.set("delay", "instant");
		expect(() => el.attributeChangedCallback("delay", "auto", "instant")).toThrow('only when delay is "auto"');
		attributes.delete("delay-min");
		el.attributeChangedCallback("delay-min", "250ms", null);
		attributes.delete("delay-max");
		el.attributeChangedCallback("delay-max", "500ms", null);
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
		expect(() => el.attributeChangedCallback("delay", null, "instant")).toThrow('only when delay is "auto"');
		attributes.delete("delay-min");
		expect(() => el.attributeChangedCallback("delay-min", "300ms", null)).toThrow('only when delay is "auto"');
		attributes.delete("delay-max");
		el.attributeChangedCallback("delay-max", "500ms", null);

		// Author-written bounds conflict with a fixed delay regardless of attribute order.
		for (const [delay, bound] of [["200ms", "delay-min"] as const, ["instant", "delay-max"] as const]) {
			const first = new MoqWatch();
			const firstAttributes = new Map<string, string>();
			first.getAttribute = (name) => firstAttributes.get(name) ?? null;
			first.setAttribute = (name, value) => void firstAttributes.set(name, value);
			first.removeAttribute = (name) => void firstAttributes.delete(name);
			try {
				firstAttributes.set(bound, bound === "delay-min" ? "100ms" : "300ms");
				firstAttributes.set("delay", delay);
				const firstValue = firstAttributes.get(bound);
				expect(firstValue).toBeDefined();
				expect(() => first.attributeChangedCallback(bound, null, firstValue ?? "")).toThrow(
					'only when delay is "auto"',
				);
			} finally {
				first.close();
			}

			const second = new MoqWatch();
			const secondAttributes = new Map<string, string>();
			second.getAttribute = (name) => secondAttributes.get(name) ?? null;
			second.setAttribute = (name, value) => void secondAttributes.set(name, value);
			second.removeAttribute = (name) => void secondAttributes.delete(name);
			try {
				secondAttributes.set("delay", delay);
				second.attributeChangedCallback("delay", null, delay);
				secondAttributes.set(bound, bound === "delay-min" ? "100ms" : "300ms");
				const secondValue = secondAttributes.get(bound);
				expect(secondValue).toBeDefined();
				expect(() => second.attributeChangedCallback(bound, null, secondValue ?? "")).toThrow(
					'only when delay is "auto"',
				);
			} finally {
				second.close();
			}
		}

		// Canonicalizing a page-written seconds bound must not turn it into reflected state.
		const seconds = new MoqWatch();
		const secondsAttributes = new Map<string, string>();
		seconds.getAttribute = (name) => secondsAttributes.get(name) ?? null;
		seconds.setAttribute = (name, value) => void secondsAttributes.set(name, value);
		seconds.removeAttribute = (name) => void secondsAttributes.delete(name);
		try {
			secondsAttributes.set("delay-max", "2s");
			seconds.attributeChangedCallback("delay-max", null, "2s");
			expect(secondsAttributes.get("delay-max")).toBe("2000ms");
			secondsAttributes.set("delay", "200ms");
			expect(() => seconds.attributeChangedCallback("delay", null, "200ms")).toThrow('only when delay is "auto"');
		} finally {
			seconds.close();
		}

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
		expect(() => el.attributeChangedCallback("delay", "auto", "300ms")).toThrow('only when delay is "auto"');
		attributes.delete("delay-max");
		el.attributeChangedCallback("delay-max", "250ms", null);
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

test("speed is an attribute shared with the controls, positive and finite", async () => {
	onTestFinished(new Manual().install().close);
	const { default: MoqWatch } = await import("./element.ts");
	expect(MoqWatch.observedAttributes).toContain("speed");
	const el = new MoqWatch();
	const reflected: [string, string | null][] = [];
	el.setAttribute = (name, value) => void reflected.push([name, value]);
	el.removeAttribute = (name) => void reflected.push([name, null]);
	try {
		expect(el.speed).toBe(1);
		for (const value of [0, -1, Number.NaN, Number.POSITIVE_INFINITY]) {
			expect(() => (el.speed = value)).toThrow("speed");
		}
		el.attributeChangedCallback("speed", null, "2.5");
		expect([el.speed, el.controls.speed.peek()]).toEqual([2.5, 2.5]);
		for (const value of ["", "fast", "0", "-1", "Infinity", "2x"]) {
			expect(() => el.attributeChangedCallback("speed", "2.5", value)).toThrow("speed");
			expect(el.speed).toBe(2.5);
		}
		// Correcting the markup accepts it again.
		el.attributeChangedCallback("speed", "2x", null);
		expect(el.speed).toBe(1);
		el.controls.speed.set(8);
		await yieldNow();
		expect(reflected).toContainEqual(["speed", "8"]);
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
		const notice = fake(refusedIndicator(effect, el));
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

test("<moq-sync> validates and reflects the shared delay and cap", async () => {
	const { MoqSync } = await import("./element.ts");
	const group = new MoqSync();
	try {
		expect(group.delay).toBe("auto");
		expect(() => group.attributeChangedCallback("delay", null, "instant")).toThrow('delay="instant"');
		for (const cap of ["0ms", "30s", "2"]) {
			expect(() => group.attributeChangedCallback("cap", null, cap)).toThrow("cap");
		}
		group.attributeChangedCallback("cap", null, "2s");
		group.setAttribute("delay", "instant");
		group.connectedCallback();
		await yieldNow();
		expect(group.getAttribute("delay")).toBe("instant");
		expect(group.cap).toEqual(Duration.secs(2));
		group.delay = "auto";
		await yieldNow();
		expect(group.getAttribute("delay")).toBe("auto");
		group.controls.delay.set(Duration.millis(450));
		group.cap = Duration.secs(5);
		await yieldNow();
		expect(group.getAttribute("delay")).toBe("450ms");
		expect(group.getAttribute("cap")).toBe("5000ms");
	} finally {
		group.close();
	}
});

test("a refused member plays apart until corrected, and rejoins on remount", async () => {
	onTestFinished(new Manual().install().close);
	const { default: MoqWatch, MoqSync } = await import("./element.ts");
	const errors: unknown[] = [];
	using _globals = stubGlobals({ reportError: (error: unknown) => errors.push(error) });
	const group = new MoqSync();
	const watch = new MoqWatch();
	try {
		group.connectedCallback();
		Object.assign(watch, { parentElement: group });
		watch.delay = "instant";
		watch.connectedCallback();
		await yieldNow();
		const state = watch.sync.out.timeline.peek();
		expect(state.kind).toBe("apart");
		expect(watch.getAttribute("out-of-sync")).toBe("");
		expect(errors).toEqual([state.kind === "apart" && state.error]);
		watch.delay = "auto";
		await yieldNow();
		expect(watch.getAttribute("out-of-sync")).toBeNull();
		expect(watch.sync.out.timeline.peek().kind).toBe("joined");
		const first = group.timeline;
		group.close();
		await yieldNow();
		expect(watch.sync.out.timeline.peek().kind).toBe("none");
		group.connectedCallback();
		await yieldNow();
		expect(group.timeline).not.toBe(first);
		expect(watch.sync.in.timeline.peek()).toBe(group.timeline);
		watch.disconnectedCallback();
		await yieldNow();
		expect(watch.sync.in.timeline.peek()).toBeUndefined();
	} finally {
		watch.close();
		group.close();
	}
});
