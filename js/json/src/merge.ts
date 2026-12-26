import { isObject, type Obj, set } from "./object.ts";

const utf8 = new TextEncoder();

// The bytes a value takes as compact JSON.
function measure(value: unknown): number {
	return utf8.encode(JSON.stringify(value)).byteLength;
}

/**
 * A JSON value patched in place, and its exact size as compact UTF-8 JSON.
 *
 * Owns the value it is given and every patch applied to it. Applying a patch costs the patch and
 * whatever it replaces, not the whole value: only the members it touches are measured.
 */
export class Merged {
	#value: unknown;
	#size: number;
	// Members of each object patched so far. Counting them, even just to tell whether there are any,
	// walks the object, so it happens once per object rather than once per patch.
	#members = new WeakMap<Obj, number>();

	constructor(value: unknown) {
		this.#value = value;
		this.#size = measure(value);
	}

	/** The value itself, which later patches change. */
	get value(): unknown {
		return this.#value;
	}

	/** The bytes of the value as compact JSON. */
	get size(): number {
		return this.#size;
	}

	/**
	 * Apply an RFC 7396 merge patch.
	 *
	 * Objects merge recursively; a null patch value deletes that key; any other patch value
	 * (scalar or array) replaces the target wholesale.
	 */
	merge(patch: unknown): void {
		this.#value = this.#merge(this.#value, patch);
	}

	// Patch `target`, which the size counts, and return its replacement, counted instead.
	#merge(target: unknown, patch: unknown): unknown {
		if (!isObject(patch)) {
			this.#size += measure(patch) - measure(target);
			return patch;
		}
		if (isObject(target)) {
			this.#mergeObject(target, patch);
			return target;
		}
		this.#size -= measure(target);
		return this.#create(patch);
	}

	// Build and count what a patch makes of an absent or non-object target.
	#create(patch: unknown): unknown {
		if (!isObject(patch)) {
			this.#size += measure(patch);
			return patch;
		}
		const object: Obj = {};
		this.#size += 2;
		this.#members.set(object, 0);
		this.#mergeObject(object, patch);
		return object;
	}

	#mergeObject(object: Obj, patch: Obj): void {
		let members = this.#members.get(object) ?? Object.keys(object).length;
		for (const [key, value] of Object.entries(patch)) {
			const held = Object.hasOwn(object, key);
			if (value === null) {
				if (!held) continue;
				this.#size -= measure(object[key]);
				delete object[key];
				members--;
				this.#size -= overhead(key, members);
			} else if (held) {
				const target = object[key];
				const merged = this.#merge(target, value);
				if (merged !== target) set(object, key, merged);
			} else {
				set(object, key, this.#create(value));
				this.#size += overhead(key, members);
				members++;
			}
		}
		this.#members.set(object, members);
	}
}

// What a member takes besides its value: the key, a colon, and a comma beside any `others`.
function overhead(key: string, others: number): number {
	return measure(key) + 1 + (others > 0 ? 1 : 0);
}
