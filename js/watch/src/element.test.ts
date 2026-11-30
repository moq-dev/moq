import { afterAll, expect, mock, test } from "bun:test";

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
	parentElement: { closest(selector: string): unknown } | null = null;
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
	getBoundingClientRect() {
		return { width: 0, height: 0 };
	}
	get ownerDocument() {
		return document;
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
	createElement: () => ({ style: {} }),
	adoptedStyleSheets: [],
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
		sync: { close(): void };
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
	group.sync.close();
});

test("<moq-sync> lays out as its children by default, which the page's own CSS overrides", () => {
	require("./element");
	const MoqSync = registry.get("moq-sync") as unknown as new () => {
		style: { display?: string };
		root: unknown;
		connectedCallback(): void;
		sync: { close(): void };
	};
	const rule = ":where(moq-sync) { display: contents; }";
	const owner = document as unknown as { adoptedStyleSheets: Sheet[] };
	const adopted = (root: { adoptedStyleSheets: Sheet[] }) => root.adoptedStyleSheets.map((sheet) => sheet.text);
	const grid = new MoqSync();
	grid.style.display = "grid";
	grid.connectedCallback();
	expect(grid.style.display).toBe("grid");
	const plain = new MoqSync();
	plain.connectedCallback();
	expect(plain.style.display).toBeUndefined();
	// One default sheet per document, with no specificity for any page rule to beat.
	expect(adopted(owner)).toEqual([rule]);

	// The page drops it, as by replacing its adopted sheets: the next <moq-sync> puts it back.
	owner.adoptedStyleSheets = [];
	const again = new MoqSync();
	again.connectedCallback();
	expect(adopted(owner)).toEqual([rule]);

	// A document's styles can't reach into a shadow root, so a <moq-sync> there adopts the sheet too.
	const root = { host: {}, adoptedStyleSheets: [] as Sheet[] };
	const inside = [new MoqSync(), new MoqSync()];
	for (const group of inside) {
		group.root = root;
		group.connectedCallback();
	}
	expect(adopted(root)).toEqual([rule]);
	expect(root.adoptedStyleSheets[0]).toBe(owner.adoptedStyleSheets[0]);

	for (const group of [grid, plain, again, ...inside]) group.sync.close();
});

test("a delay refused inside <moq-sync> plays alone, reported, until the element leaves it", async () => {
	require("./element");
	const reported: unknown[] = [];
	const report = globalThis.reportError;
	globalThis.reportError = (error: unknown) => reported.push(error);
	const MoqSync = registry.get("moq-sync") as unknown as new () => { sync: { close(): void } };
	const MoqWatch = registry.get("moq-watch") as unknown as new () => {
		parentElement: { closest(selector: string): unknown } | null;
		connection: { enabled: { peek(): boolean } };
		sync: {
			in: { sync: { peek(): unknown } };
			out: { error: { peek(): Error | undefined }; outOfSync: { peek(): boolean } };
		};
		delay: unknown;
		attributeChangedCallback(name: string, oldValue: string | null, newValue: string | null): void;
		connectedCallback(): void;
		disconnectedCallback(): void;
		signals: { close(): void };
	};
	const group = new MoqSync();
	const watch = new MoqWatch();
	try {
		watch.parentElement = { closest: () => group };
		watch.connectedCallback();

		// Inside the group, "instant" is a valid delay the group can't honor: it plays alone and says why.
		watch.attributeChangedCallback("delay", null, "instant");
		for (let i = 0; i < 5; i++) await Promise.resolve();
		expect(watch.delay).toBe("instant");
		expect(watch.connection.enabled.peek()).toBe(true);
		expect(watch.sync.out.error.peek()?.message).toContain('"instant"');
		expect(watch.sync.out.outOfSync.peek()).toBe(true);
		expect(reported).toEqual([watch.sync.out.error.peek()]);

		// Rendered in a component's shadow root, inside the group: it still finds it.
		watch.disconnectedCallback();
		watch.parentElement = { closest: () => null };
		const host = { closest: () => group, getRootNode: () => document };
		(watch as unknown as { root: unknown }).root = { host };
		watch.connectedCallback();
		for (let i = 0; i < 5; i++) await Promise.resolve();
		expect(watch.sync.in.sync.peek()).toBe(group.sync);
		(watch as unknown as { root: unknown }).root = undefined;

		// Moved out of the group, nothing refuses it.
		watch.disconnectedCallback();
		watch.parentElement = null;
		watch.connectedCallback();
		for (let i = 0; i < 5; i++) await Promise.resolve();
		expect(watch.sync.out.error.peek()).toBeUndefined();
		expect(watch.sync.out.outOfSync.peek()).toBe(false);
	} finally {
		globalThis.reportError = report;
		watch.signals.close();
		group.sync.close();
	}
});
