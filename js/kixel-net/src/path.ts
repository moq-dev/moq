// Paths and the sets of prefixes that grant them, mirroring rs/kixel-net/src/path.
//
// A path is `/`-separated non-empty segments with one spelling: a `\` escapes the `\` or `/`
// after it, and the empty path is the root, which covers every other.

const MAX_PARTS = 32;
const MAX_BYTES = 4096;

const utf8 = new TextEncoder();

/** The UTF-8 bytes of `text`. */
export function byteLength(text: string): number {
	return utf8.encode(text).length;
}

/** The segments of a valid path, split only at a `/` that no `\` escapes. */
export function parts(path: string): string[] {
	return path.match(/(?:\\.|[^/\\])+/gsu) ?? [];
}

/** Why `path` is not a path, or undefined when it is. */
export function invalid(path: string): string | undefined {
	// UTF-8 is at least a byte for each UTF-16 unit, so a hostile string is refused before it is walked.
	if (path.length > MAX_BYTES || byteLength(path) > MAX_BYTES) return `a path past ${MAX_BYTES} bytes`;
	if (!path.isWellFormed()) return "a path with a lone surrogate";
	// Pairs of `\` are escaped backslashes, so any `\` left must escape a `/`.
	if (/\\(?!\/)/.test(path.replaceAll("\\\\", ""))) return "a path with a `\\` that escapes nothing";
	if (path === "") return undefined;
	// An escaped `/` is content, so only a bare one can leave a segment empty.
	if (/^\/|\/\/|\/$/.test(path.replace(/\\./g, "x"))) return "a path with an empty segment";
	if (parts(path).length > MAX_PARTS) return `a path past ${MAX_PARTS} segments`;
	return undefined;
}

/** `path`, or a throw when it is none. */
export function check(path: string): string {
	const why = invalid(path);
	if (why !== undefined) throw new TypeError(`${why}: ${JSON.stringify(path.slice(0, 64))}`);
	return path;
}

/** `prefix`, or a throw when no grant or claim can name it. */
export function checkPrefix(prefix: string): string {
	if (prefix.includes("*")) throw new TypeError(`a prefix takes no wildcard: ${JSON.stringify(prefix.slice(0, 64))}`);
	return check(prefix);
}

/** Whether `path` is `prefix` or beneath it. */
export function covers(prefix: string, path: string): boolean {
	return prefix === "" || path === prefix || (path.startsWith(prefix) && path[prefix.length] === "/");
}

/** Whether any of `prefixes` covers `path`. */
export function anyCovers(prefixes: readonly string[], path: string): boolean {
	return prefixes.some((prefix) => covers(prefix, path));
}

/** `prefixes` without those another covers. */
export function minimal(prefixes: Iterable<string>): string[] {
	// Shortest first, so whatever covers a prefix is kept before it comes up.
	const kept = new Set<string>();
	for (const prefix of [...new Set(prefixes)].sort((a, b) => a.length - b.length || (a < b ? -1 : 1))) {
		if (!heads(prefix).some((head) => kept.has(head))) kept.add(prefix);
	}
	return [...kept];
}

/** What both sets cover. */
export function intersect(a: readonly string[], b: readonly string[]): string[] {
	const both = a.flatMap((x) => b.flatMap((y) => (covers(x, y) ? [y] : covers(y, x) ? [x] : [])));
	return minimal(both);
}

/** Every prefix of `path`, the root first and itself last. */
export function heads(path: string): string[] {
	const heads = [""];
	for (const part of parts(path)) heads.push(heads.length === 1 ? part : `${heads[heads.length - 1]}/${part}`);
	return heads;
}

/** Whether discovery of `prefix` leaves out `path` beneath it, below a segment starting with `.`. */
export function hidden(prefix: string, path: string): boolean {
	return parts(path)
		.slice(parts(prefix).length)
		.some((part) => part.startsWith("."));
}
