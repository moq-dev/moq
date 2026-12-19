/**
 * Minting identities, which only a session does. Not exported from the package entrypoint, and
 * {@link Minted}'s constructor refuses anyone without this module's token, so the public API
 * builds only named identities.
 *
 * @module
 */

const TOKEN = Symbol("mint");

// Set by Minted's static block, which alone may call its private constructor.
let construct: (text: string) => Minted;

/**
 * An identity a session minted for a route whose wire (an older moq-lite, or moq-transport)
 * carries none. Interned by text while any copy is alive, so `===` and map keys compare minted
 * identities by value, and a named identity, being a string, never equals one.
 */
export class Minted {
	readonly #text: string;

	// The token refuses a caller that reaches the class through an identity's prototype.
	private constructor(token: symbol, text: string) {
		if (token !== TOKEN) throw new TypeError("only a session mints an identity");
		this.#text = text;
		Object.freeze(this);
	}

	static {
		construct = (text) => new Minted(TOKEN, text);
	}

	/** Whether `value` is a minted identity: a brand check no other object passes. */
	static is(value: unknown): value is Minted {
		return typeof value === "object" && value !== null && #text in value;
	}

	/** The identity's text, which alone does not tell it from a named identity. */
	get text(): string {
		return this.#text;
	}

	/** The identity's text, as {@link text} returns it. */
	toString(): string {
		return this.#text;
	}
}

/** Keep one object per key while anyone can compare it with another. @internal */
export function intern<T extends object>(create: (key: string) => T): (key: string) => T {
	const live = new Map<string, WeakRef<T>>();
	const released = new FinalizationRegistry<string>((key) => {
		if (live.get(key)?.deref() === undefined) live.delete(key);
	});
	return (key) => {
		const previous = live.get(key)?.deref();
		if (previous) return previous;
		const value = create(key);
		live.set(key, new WeakRef(value));
		released.register(value, key);
		return value;
	};
}

/** The minted identity with `text`. */
export const mint = intern((text) => construct(text));

/** 128 random bits as hex. */
export function hex(): string {
	const bytes = crypto.getRandomValues(new Uint8Array(16));
	return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

/** A fresh identity a session mints for a route its wire delivered without one. */
export function fresh(): Minted {
	return mint(hex());
}
