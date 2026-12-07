import { afterAll, expect, mock, test } from "bun:test";
import { yieldNow } from "@moq/clock";

// The globals stubbed below, restored once this file is done: later test files share the process,
// and tell a worker by `document` being undefined.
const stubbed = ["HTMLElement", "customElements", "document", "ResizeObserver", "MutationObserver"] as const;
const originals = stubbed.map((name) => [name, Object.getOwnPropertyDescriptor(globalThis, name)] as const);
afterAll(() => {
	for (const [name, descriptor] of originals) {
		if (descriptor) Object.defineProperty(globalThis, name, descriptor);
		else Reflect.deleteProperty(globalThis, name);
	}
});

// Stand-ins for the DOM globals the module touches: the registry it writes to, and a base class
// with just enough of an element for one to be constructed and (dis)connected.
const registry = new Map<string, CustomElementConstructor>();
globalThis.HTMLElement = class {
	style = {};
	parentElement: unknown = null;
	#attributes = new Map<string, string>();
	getAttribute(name: string) {
		return this.#attributes.get(name) ?? null;
	}
	setAttribute(name: string, value: string) {
		this.#attributes.set(name, value);
	}
	removeAttribute(name: string) {
		this.#attributes.delete(name);
	}
	toggleAttribute(name: string, force: boolean) {
		if (force) this.setAttribute(name, "");
		else this.removeAttribute(name);
	}
	appendChild() {}
	querySelector() {
		return null;
	}
	querySelectorAll() {
		return [];
	}
	getBoundingClientRect() {
		return { width: 0, height: 0 };
	}
	get ownerDocument() {
		return document;
	}
	// A shadow root holds what is appended to it and the sheets it adopts; listeners are recorded.
	shadowRoot: { children: unknown[]; adoptedStyleSheets: unknown[] } | null = null;
	listeners = new Map<string, (event: unknown) => void>();
	addEventListener(type: string, listener: (event: unknown) => void) {
		this.listeners.set(type, listener);
	}
	attachShadow() {
		const children: unknown[] = [];
		this.shadowRoot = {
			children,
			adoptedStyleSheets: [],
			append: (node: unknown) => children.push(node),
			addEventListener: () => {},
		} as never;
		return this.shadowRoot;
	}
	// The document, unless a test puts the element in a shadow root.
	root: unknown;
	getRootNode() {
		return this.root ?? document;
	}
} as unknown as typeof HTMLElement;
globalThis.ResizeObserver = class {
	observe() {}
	disconnect() {}
} as unknown as typeof ResizeObserver;
globalThis.MutationObserver = class {
	observe() {}
	disconnect() {}
} as unknown as typeof MutationObserver;
// A constructed stylesheet holds its rules as text; a document or shadow root lists those it adopts.
class Sheet {
	text = "";
	replaceSync(text: string) {
		this.text = text;
	}
}
globalThis.document = {
	createElement: (tag: string) => ({ tag, style: {} }),
	defaultView: { CSSStyleSheet: Sheet },
} as unknown as Document;
globalThis.customElements = {
	define: (name: string, ctor: CustomElementConstructor) => {
		registry.set(name, ctor);
	},
	get: (name: string) => registry.get(name),
} as unknown as CustomElementRegistry;

// The audio worklet is inlined by a bundler plugin, which the test runner has no equivalent for.
mock.module("./audio/render-worklet.ts?worklet", () => ({ default: async () => "blob:worklet" }));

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

test("importing the entrypoint registers <moq-sync>, which refuses an instant delay", () => {
	require("./element");
	const MoqSync = registry.get("moq-sync") as unknown as new () => {
		attributeChangedCallback(name: string, oldValue: string | null, newValue: string | null): void;
		delay: unknown;
		cap: { asMillis(): number };
		timeline: { close(): void };
	};
	expect(MoqSync).toBeDefined();
	const group = new MoqSync();
	expect(group.delay).toBe("auto");
	expect(() => group.attributeChangedCallback("delay", null, "instant")).toThrow('delay="instant"');
	expect(() => group.attributeChangedCallback("delay", null, "soon")).toThrow('moq-sync: invalid delay="soon"');
	expect(() => {
		group.delay = 300;
	}).toThrow('moq-sync: invalid delay="300"');
	expect(group.delay).toBe("auto");
	group.attributeChangedCallback("cap", null, "2s");
	expect(group.cap.asMillis()).toBe(2000);
	expect(() => group.attributeChangedCallback("cap", null, "soon")).toThrow('cap="soon"');
	// Above zero and no longer than a lone player's longest delay.
	for (const out of ["0ms", "30s"]) expect(() => group.attributeChangedCallback("cap", null, out)).toThrow("at most");
	expect(group.cap.asMillis()).toBe(2000);
	group.timeline.close();
});

test("<moq-sync> reflects its delay and cap to its attributes, however they are set, so markup never goes stale", async () => {
	require("./element");
	const { Duration } = require("@moq/clock");
	const MoqSync = registry.get("moq-sync") as unknown as new () => {
		attributeChangedCallback(name: string, oldValue: string | null, newValue: string | null): void;
		connectedCallback(): void;
		getAttribute(name: string): string | null;
		delay: unknown;
		cap: unknown;
		controls: { delay: { set(value: unknown): void } };
		close(): void;
	};
	const group = new MoqSync();
	group.attributeChangedCallback("delay", null, "300ms");
	group.connectedCallback();
	await yieldNow();
	expect(group.getAttribute("delay")).toBe("300ms");
	group.delay = "auto";
	await yieldNow();
	expect(group.getAttribute("delay")).toBe("auto");
	// Setting the attribute back to what the markup showed before applies again.
	group.attributeChangedCallback("delay", "auto", "300ms");
	expect((group.delay as { asMillis(): number }).asMillis()).toBe(300);
	// Written straight to the controls, the attribute follows too.
	group.controls.delay.set(Duration.millis(450));
	await yieldNow();
	expect(group.getAttribute("delay")).toBe("450ms");
	group.cap = Duration.secs(5);
	await yieldNow();
	expect(group.getAttribute("cap")).toBe("5000ms");
	group.close();
});

test("<moq-sync> keeps refused markup visible until it is corrected", async () => {
	require("./element");
	const MoqSync = registry.get("moq-sync") as unknown as new () => {
		attributeChangedCallback(name: string, oldValue: string | null, newValue: string | null): void;
		connectedCallback(): void;
		getAttribute(name: string): string | null;
		setAttribute(name: string, value: string): void;
		delay: unknown;
		controls: { delay: { set(value: unknown): void } };
		close(): void;
	};
	const group = new MoqSync();
	group.setAttribute("delay", "instant");
	expect(() => group.attributeChangedCallback("delay", null, "instant")).toThrow('delay="instant"');
	group.connectedCallback();
	await yieldNow();
	expect(group.getAttribute("delay")).toBe("instant");
	expect(group.delay).toBe("auto");
	// A valid value set as a property corrects it, and the markup follows, even when that value is
	// the one already in force.
	group.delay = "auto";
	await yieldNow();
	expect(group.getAttribute("delay")).toBe("auto");
	group.close();
});

test("<moq-sync> lays out as its children by default, which any page CSS overrides", () => {
	require("./element");
	const MoqSync = registry.get("moq-sync") as unknown as new () => {
		style: { display?: string };
		shadowRoot: { children: { tag?: string }[]; adoptedStyleSheets: Sheet[] };
		timeline: { close(): void };
	};
	// Its children render through a slot, under a `:host` default that any rule the page sets on
	// `<moq-sync>` beats, in any cascade layer, so nothing is written to the page's own styles.
	const grid = new MoqSync();
	const plain = new MoqSync();
	for (const group of [grid, plain]) {
		expect(group.shadowRoot.children.map((child) => child.tag)).toEqual(["slot"]);
		expect(group.shadowRoot.adoptedStyleSheets.map((sheet) => sheet.text)).toEqual([
			":host { display: contents; }",
		]);
		expect(group.style.display).toBeUndefined();
	}
	// One sheet per document, shared by every `<moq-sync>` in it.
	expect(grid.shadowRoot.adoptedStyleSheets[0]).toBe(plain.shadowRoot.adoptedStyleSheets[0]);

	for (const group of [grid, plain]) group.timeline.close();
});

test("a delay refused inside <moq-sync> plays alone, reported, until the element leaves it", async () => {
	require("./element");
	const reported: unknown[] = [];
	const report = globalThis.reportError;
	globalThis.reportError = (error: unknown) => reported.push(error);
	const MoqSync = registry.get("moq-sync") as unknown as new () => { timeline: { close(): void } };
	const MoqWatch = registry.get("moq-watch") as unknown as new () => {
		parentElement: unknown;
		assignedSlot?: unknown;
		connection: { enabled: { peek(): boolean } };
		sync: {
			in: { timeline: { peek(): unknown } };
			out: { timeline: { peek(): { kind: string; error?: Error } } };
		};
		delay: unknown;
		getAttribute(name: string): string | null;
		attributeChangedCallback(name: string, oldValue: string | null, newValue: string | null): void;
		connectedCallback(): void;
		disconnectedCallback(): void;
		signals: { close(): void };
	};
	const group = new MoqSync();
	const watch = new MoqWatch();
	try {
		watch.parentElement = group;
		watch.connectedCallback();

		// Inside the group, "instant" is a valid delay the group can't honor: it plays alone and says why.
		watch.attributeChangedCallback("delay", null, "instant");
		await yieldNow();
		expect(watch.delay).toBe("instant");
		expect(watch.connection.enabled.peek()).toBe(true);
		expect(watch.sync.out.timeline.peek().error?.message).toContain('"instant"');
		expect(watch.sync.out.timeline.peek().kind).toBe("apart");
		// The page styles the attribute, so that is what must say so.
		expect(watch.getAttribute("out-of-sync")).toBe("");
		expect(reported).toEqual([watch.sync.out.timeline.peek().error]);

		// Rendered in a component's shadow root, inside the group: it still finds it.
		const outside = { parentElement: null, getRootNode: () => document };
		watch.disconnectedCallback();
		watch.parentElement = null;
		const host = { parentElement: group, getRootNode: () => document };
		(watch as unknown as { root: unknown }).root = { host };
		watch.connectedCallback();
		await yieldNow();
		expect(watch.sync.in.timeline.peek()).toBe(group.timeline);
		(watch as unknown as { root: unknown }).root = undefined;

		// Slotted into a component whose shadow root holds the group: it finds it through its slot,
		// though its own ancestors hold none.
		watch.disconnectedCallback();
		watch.parentElement = { parentElement: null, getRootNode: () => document };
		watch.assignedSlot = { parentElement: group, getRootNode: () => ({ host: outside }) };
		watch.connectedCallback();
		await yieldNow();
		expect(watch.sync.in.timeline.peek()).toBe(group.timeline);
		watch.assignedSlot = undefined;

		// Moved out of the group, nothing refuses it.
		watch.disconnectedCallback();
		watch.parentElement = null;
		watch.connectedCallback();
		await yieldNow();
		expect(watch.sync.out.timeline.peek().error).toBeUndefined();
		expect(watch.sync.out.timeline.peek().kind).toBe("none");
		expect(watch.getAttribute("out-of-sync")).toBeNull();
	} finally {
		globalThis.reportError = report;
		watch.disconnectedCallback();
		watch.signals.close();
		group.timeline.close();
	}
});

test("a <moq-watch> joins its <moq-sync> when the slot it is assigned to renders after it connected", async () => {
	require("./element");
	const MoqSync = registry.get("moq-sync") as unknown as new () => {
		timeline: { close(): void };
		listeners: Map<string, (event: unknown) => void>;
	};
	const MoqWatch = registry.get("moq-watch") as unknown as new () => {
		parentElement: unknown;
		assignedSlot?: unknown;
		sync: { in: { timeline: { peek(): unknown } } };
		connectedCallback(): void;
		disconnectedCallback(): void;
		signals: { close(): void };
	};
	const group = new MoqSync();
	const watch = new MoqWatch();
	try {
		// Its component hasn't rendered yet: no slot, no group above it.
		watch.parentElement = { parentElement: null, getRootNode: () => document };
		watch.connectedCallback();
		await yieldNow();
		expect(watch.sync.in.timeline.peek()).toBeUndefined();

		// The component renders `<moq-sync><slot>`: the slot's assignment changes, and the group hears it.
		watch.assignedSlot = { parentElement: group, getRootNode: () => document };
		group.listeners.get("slotchange")?.({ target: { assignedElements: () => [watch] } });
		await yieldNow();
		expect(watch.sync.in.timeline.peek()).toBe(group.timeline);
	} finally {
		watch.disconnectedCallback();
		watch.signals.close();
		group.timeline.close();
	}
});

test("a <moq-watch> in a slotted component's shadow root joins late, and leaves when its <moq-sync> goes", async () => {
	require("./element");
	const MoqSync = registry.get("moq-sync") as unknown as new () => {
		timeline: { close(): void };
		listeners: Map<string, (event: unknown) => void>;
		disconnectedCallback(): void;
	};
	const MoqWatch = registry.get("moq-watch") as unknown as new () => {
		parentElement: unknown;
		sync: { in: { timeline: { peek(): unknown } } };
		connectedCallback(): void;
		disconnectedCallback(): void;
		signals: { close(): void };
	};
	const group = new MoqSync();
	const watch = new MoqWatch();
	// `<x-tile>` renders the player in its own shadow root; the slot holds `<x-tile>`, not the player.
	const tile: { parentElement: unknown; assignedSlot?: unknown; getRootNode(): unknown } = {
		parentElement: null,
		getRootNode: () => document,
	};
	const shadow = { host: tile };
	try {
		watch.parentElement = null;
		(watch as unknown as { getRootNode(): unknown }).getRootNode = () => shadow;
		watch.connectedCallback();
		await yieldNow();
		expect(watch.sync.in.timeline.peek()).toBeUndefined();

		// The wall renders `<moq-sync><slot>` later: the slot it hears about holds only `<x-tile>`.
		tile.assignedSlot = { parentElement: group, getRootNode: () => document };
		group.listeners.get("slotchange")?.({ target: { assignedElements: () => [tile] } });
		await yieldNow();
		expect(watch.sync.in.timeline.peek()).toBe(group.timeline);

		// The wall drops its `<moq-sync>` for a bare slot, the player staying connected: it plays alone.
		tile.assignedSlot = undefined;
		group.disconnectedCallback();
		await yieldNow();
		expect(watch.sync.in.timeline.peek()).toBeUndefined();
	} finally {
		watch.disconnectedCallback();
		watch.signals.close();
		group.timeline.close();
	}
});

test("a <moq-watch> under a detached <a href> isn't mistaken for one in a shadow root", async () => {
	require("./element");
	const MoqSync = registry.get("moq-sync") as unknown as new () => {
		timeline: { close(): void };
		disconnectedCallback(): void;
	};
	const MoqWatch = registry.get("moq-watch") as unknown as new () => {
		parentElement: unknown;
		sync: { in: { timeline: { peek(): unknown } } };
		connectedCallback(): void;
		disconnectedCallback(): void;
		signals: { close(): void };
	};
	const group = new MoqSync();
	const watch = new MoqWatch();
	try {
		watch.parentElement = { parentElement: null, getRootNode: () => document };
		watch.connectedCallback();
		// `<a href>` was removed with both inside: it is its own root, and its `host` is a string.
		const link: { parentElement: null; host: string; getRootNode(): unknown } = {
			parentElement: null,
			host: "example.com",
			getRootNode: () => link,
		};
		watch.parentElement = link;
		expect(() => group.disconnectedCallback()).not.toThrow();
		await yieldNow();
		expect(watch.sync.in.timeline.peek()).toBeUndefined();
	} finally {
		watch.disconnectedCallback();
		watch.signals.close();
		group.timeline.close();
	}
});

test("a <moq-sync> closed and then connected again holds its players in a fresh group", async () => {
	require("./element");
	const MoqSync = registry.get("moq-sync") as unknown as new () => {
		timeline: { close(): void };
		connectedCallback(): void;
		close(): void;
	};
	const MoqWatch = registry.get("moq-watch") as unknown as new () => {
		parentElement: unknown;
		sync: { in: { timeline: { peek(): unknown } } };
		connectedCallback(): void;
		disconnectedCallback(): void;
		signals: { close(): void };
	};
	const group = new MoqSync();
	const watch = new MoqWatch();
	try {
		group.connectedCallback();
		watch.parentElement = group;
		watch.connectedCallback();
		await yieldNow();
		const first = group.timeline;
		expect(watch.sync.in.timeline.peek()).toBe(first);

		// A framework's cleanup closes it, then mounts the same node again.
		group.close();
		group.connectedCallback();
		await yieldNow();
		expect(group.timeline).not.toBe(first);
		expect(watch.sync.in.timeline.peek()).toBe(group.timeline);
	} finally {
		watch.disconnectedCallback();
		watch.signals.close();
		group.close();
	}
});
