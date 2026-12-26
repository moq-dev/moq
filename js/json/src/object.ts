/** A JSON object. */
export type Obj = Record<string, unknown>;

export function isObject(value: unknown): value is Obj {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Set a member. Assigning `__proto__` invokes an inherited setter, but JSON requires an own data field. */
export function set(object: Obj, key: string, value: unknown): void {
	if (key === "__proto__") {
		Object.defineProperty(object, key, { value, enumerable: true, configurable: true, writable: true });
	} else {
		object[key] = value;
	}
}
