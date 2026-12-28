import { stubGlobals } from "@moq/common/test";

/** The little of an element the center notices touch, with the nodes it was given. */
class FakeNode extends EventTarget {
	style: { display?: string } = {};
	dataset: Record<string, string> = {};
	textContent = "";
	className = "";
	type = "";
	title = "";
	readonly tag: string;
	children: FakeNode[] = [];

	constructor(tag: string) {
		super();
		this.tag = tag;
	}

	setAttribute(): void {}

	append(...nodes: FakeNode[]): void {
		this.children.push(...nodes);
	}

	replaceChildren(...nodes: FakeNode[]): void {
		this.children = nodes;
	}

	appendChild(node: FakeNode): void {
		this.append(node);
	}

	/** Its shown child of `tag`, or undefined while either is hidden. */
	shown(tag: string): FakeNode | undefined {
		if (this.style.display === "none") return undefined;
		return this.children.find((child) => child.tag === tag && child.style.display !== "none");
	}
}

/** A document that makes {@link FakeNode}s and dispatches page events. */
class FakeDocument extends EventTarget {
	hidden = false;

	createElement(tag: string): FakeNode {
		return new FakeNode(tag);
	}
}

/** Install a {@link FakeDocument} as the global `document` until disposed. */
export function stubDocument(): FakeDocument & Disposable {
	const page = new FakeDocument();
	const installed = stubGlobals({ document: page });
	return Object.assign(page, { [Symbol.dispose]: () => installed[Symbol.dispose]() });
}

/** The {@link FakeNode} behind an element a component built on the fake document. */
export function fake(element: HTMLElement): FakeNode {
	const node: unknown = element;
	if (!(node instanceof FakeNode)) throw new Error("not built on the fake document");
	return node;
}
