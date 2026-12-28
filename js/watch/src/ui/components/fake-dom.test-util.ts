import { Duration } from "@moq/clock";
import { type Getter, Signal } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import type { Delay, TimelineState } from "../../index.ts";

/** A joined player whose controls keep the viewer's own delay until it plays apart. */
export function delayControls(initial: Delay) {
	const timeline = new Signal<TimelineState>({ kind: "joined" });
	const delay = new Signal(initial);
	const out: { timeline: Getter<TimelineState>; delay: Getter<Duration> } = {
		timeline,
		delay: new Signal(Duration.millis(300)),
	};
	const watch = {
		controls: { delay },
		sync: { out },
		get delay() {
			return delay.peek();
		},
		set delay(value: Delay) {
			delay.set(value);
		},
	} as MoqWatch;
	return { watch, timeline };
}

/** The few element features the overlay components build their markup from, without a DOM. */
class FakeNode extends EventTarget {
	children: FakeNode[] = [];
	className = "";
	disabled = false;
	textContent = "";
	style: Record<string, string> = {};
	dataset: Record<string, string> = {};
	/** The fill of each shape drawn, on a canvas. */
	fills: string[] = [];
	classList = {
		add: (...names: string[]) => {
			this.className = [this.className, ...names].join(" ");
		},
		remove() {},
		toggle() {},
	};

	setAttribute() {}

	append(...nodes: FakeNode[]) {
		this.children.push(...nodes);
	}

	appendChild(node: FakeNode) {
		this.children.push(node);
	}

	replaceChildren(...nodes: FakeNode[]) {
		this.children = nodes;
	}

	getBoundingClientRect() {
		return { width: 400, height: 20 };
	}

	getContext() {
		const { fills } = this;
		return {
			fillStyle: "",
			setTransform() {},
			clearRect() {},
			fillRect() {
				fills.push(this.fillStyle);
			},
		};
	}

	/** The text shown by this node and everything under it. */
	get text(): string {
		return this.textContent + this.children.map((child) => child.text).join("");
	}
}

/** A `document` whose elements a test finds by class, oldest first. */
export function fakeDocument() {
	const created: FakeNode[] = [];
	return Object.assign(new EventTarget(), {
		createElement: () => {
			const node = new FakeNode();
			created.push(node);
			return node;
		},
		createTextNode: (textContent: string) => Object.assign(new FakeNode(), { textContent }),
		find: (className: string) => created.filter((node) => node.className.split(" ").includes(className)),
	});
}
