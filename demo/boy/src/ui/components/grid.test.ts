import { expect, mock, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { stubGlobals } from "@moq/common/test";
import * as Moq from "@moq/net";
import { Effect, Signal } from "@moq/signals";

// Bun cannot load the blob-URL worklet import used by the audio decoder, and nothing here plays audio.
mock.module("../../../../../js/watch/src/audio/render-worklet.ts?worklet", () => ({
	default: async () => "blob:fake-render",
}));

/** The element features the card builds its markup from. */
class FakeNode extends EventTarget {
	readonly tag: string;
	parent?: FakeNode;
	children: FakeNode[] = [];
	className = "";
	textContent = "";
	hidden = false;
	dataset: Record<string, string> = {};
	style = { setProperty() {} };
	classList = {
		toggle: (name: string, on: boolean) => {
			const names = new Set(this.className.split(" ").filter(Boolean));
			if (on) names.add(name);
			else names.delete(name);
			this.className = [...names].join(" ");
		},
	};

	constructor(tag = "") {
		super();
		this.tag = tag;
	}

	/** Refuses the canvas a context, so the game renders nothing. */
	getContext() {
		return null;
	}

	setAttribute() {}
	removeAttribute() {}

	appendChild(node: FakeNode) {
		node.parent = this;
		this.children.push(node);
	}

	append(...nodes: FakeNode[]) {
		for (const node of nodes) this.appendChild(node);
	}

	replaceChildren(...nodes: FakeNode[]) {
		this.children = [];
		this.append(...nodes);
	}

	removeChild(node: FakeNode) {
		this.children = this.children.filter((child) => child !== node);
	}

	/** Every node under this one with the class, in document order. */
	find(className: string): FakeNode[] {
		return this.children.flatMap((child) => [
			...(child.className.split(" ").includes(className) ? [child] : []),
			...child.find(className),
		]);
	}
}

const { Game } = await import("../../game.ts");
const { grid } = await import("./grid.ts");

const settle = async () => {
	for (let i = 0; i < 20; i++) await new Promise<void>((resolve) => queueMicrotask(resolve));
};

test("a card keeps its nodes while other games come and go, and releases its buttons on close", async () => {
	const clock = new Manual().install();
	onTestFinished(() => clock.close());
	using _dom = stubGlobals({
		Node: FakeNode,
		DocumentFragment: class {},
		IntersectionObserver: class {
			observe() {}
			disconnect() {}
		},
		window: new EventTarget(),
		document: Object.assign(new EventTarget(), {
			createElement: (tag: string) => new FakeNode(tag),
			createTextNode: (textContent: string) => Object.assign(new FakeNode(), { textContent }),
		}),
	});

	const connection = new Moq.Connection({ enabled: false });
	const origin = new Moq.Origin.Producer();
	const expanded = new Signal<string | undefined>(undefined);
	const create = (sessionId: string) =>
		new Game({ sessionId, connection, origin, expanded, gamePrefix: "game", viewerPrefix: "viewer" });
	const [a, b, c] = [create("a"), create("b"), create("c")];

	const games = new Signal<ReadonlyMap<string, InstanceType<typeof Game>>>(new Map());
	const effect = new Effect();
	try {
		const element: unknown = grid(effect, {
			games,
			expanded,
			connection: { status: new Signal<"connected">("connected") },
		});
		if (!(element instanceof FakeNode)) throw new Error("not built on the fake document");
		const names = () => element.find("boy__name").map((name) => name.children[0]?.textContent);

		await settle();
		expect(element.find("boy__empty")).toHaveLength(1);

		games.set(new Map(Object.entries({ a, b })));
		await settle();
		expect(element.find("boy__empty")).toHaveLength(0);
		expect(names()).toEqual(["a", "b"]);

		// Expand b, then hold a button on it.
		const card = element.find("boy__card")[1];
		element.find("boy__video")[1].dispatchEvent(new Event("click"));
		await settle();
		expect(element.find("boy__controls")).toHaveLength(1);
		// Keyboard input reaches the expanded card alone and releases on key-up.
		for (const [key, button] of Object.entries({ w: "up", a: "left", s: "down", d: "right" })) {
			for (const alias of [key, key.toUpperCase(), `Arrow${button[0].toUpperCase()}${button.slice(1)}`]) {
				document.dispatchEvent(Object.assign(new Event("keydown"), { key: alias }));
				expect(b.localButtons.peek()).toEqual([button]);
				expect(a.localButtons.peek()).toEqual([]);
				document.dispatchEvent(Object.assign(new Event("keyup"), { key: alias }));
				expect(b.localButtons.peek()).toEqual([]);
			}
		}
		for (const modifier of ["ctrlKey", "metaKey", "altKey"]) {
			const shortcut = Object.assign(new Event("keydown", { cancelable: true }), { key: "s", [modifier]: true });
			expect(document.dispatchEvent(shortcut)).toBe(true);
			expect(b.localButtons.peek()).toEqual([]);
		}
		document.dispatchEvent(Object.assign(new Event("keydown"), { key: "ArrowUp" }));
		document.dispatchEvent(Object.assign(new Event("keydown"), { key: "w" }));
		document.dispatchEvent(Object.assign(new Event("keyup"), { key: "W", ctrlKey: true }));
		expect(b.localButtons.peek()).toEqual(["up"]);
		document.dispatchEvent(Object.assign(new Event("keyup"), { key: "ArrowUp" }));
		expect(b.localButtons.peek()).toEqual([]);

		const press = element.find("boy__ab-btn")[0];
		press.dispatchEvent(new Event("mousedown"));
		await settle();
		expect(b.localButtons.peek()).toEqual(["b"]);
		expect(press.className).toContain("boy__btn--active");

		games.set(new Map(Object.entries({ b, c })));
		await settle();
		expect(names()).toEqual(["b", "c"]);
		expect(element.find("boy__card")[0]).toBe(card);
		expect(element.find("boy__ab-btn")[0]).toBe(press);

		// Closing drops the panels and lets go of the button, whose mouse-up will never arrive.
		element.find("boy__back-btn")[0].dispatchEvent(new Event("click"));
		await settle();
		expect(element.find("boy__controls")).toHaveLength(0);
		expect(b.localButtons.peek()).toEqual([]);

		effect.close();
		expect(element.children).toHaveLength(0);
	} finally {
		effect.close();
		for (const game of [a, b, c]) game.close();
		origin.close();
		connection.close();
	}
});
