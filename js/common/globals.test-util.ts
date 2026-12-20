// Stand-ins for the browser globals a test reaches without a DOM, installed without claiming the
// full browser type: a stub that drifts from what the code under test calls fails that test.

/** Install `values` as globals until disposed, then restore each prior descriptor, or its absence. */
export function stubGlobals(values: Record<string, unknown>): Disposable {
	const saved = new Map<string, PropertyDescriptor | undefined>();
	for (const [name, value] of Object.entries(values)) {
		saved.set(name, Object.getOwnPropertyDescriptor(globalThis, name));
		Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
	}
	return {
		[Symbol.dispose]() {
			for (const [name, descriptor] of saved) {
				if (descriptor) Object.defineProperty(globalThis, name, descriptor);
				else Reflect.deleteProperty(globalThis, name);
			}
		},
	};
}

/** A `customElements` that records each definition, so an element module can register without a DOM. */
export class Registry implements Pick<CustomElementRegistry, "define" | "get"> {
	readonly #defined = new Map<string, CustomElementConstructor>();

	define(name: string, ctor: CustomElementConstructor): void {
		this.#defined.set(name, ctor);
	}

	get(name: string): CustomElementConstructor | undefined {
		return this.#defined.get(name);
	}
}

/**
 * An `HTMLElement` base for importing and constructing an element without a DOM: no attributes, no
 * children, and a root that is neither a document nor a shadow root.
 */
export class FakeElement
	implements Pick<HTMLElement, "getAttribute" | "setAttribute" | "removeAttribute" | "querySelector">
{
	getAttribute(_name: string): string | null {
		return null;
	}

	setAttribute(_name: string, _value: string): void {}

	removeAttribute(_name: string): void {}

	querySelector(_selectors: string): null {
		return null;
	}

	// Narrower than Node's: an element reads its root only to look for a document or shadow root.
	getRootNode(): object {
		return {};
	}
}
