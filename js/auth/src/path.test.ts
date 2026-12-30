import { expect, test } from "bun:test";
import { Path as NetPath, Origin } from "@moq/net";
import { Path as PublicPath } from "./index.ts";
import * as InternalPath from "./path.ts";

// The signer and `@moq/net`'s origin agree on every root spelled with `a`, `/`, and `\` up to
// seven characters, so a token is never minted for a root nothing can be published at, nor
// refused for one it can. Reading one takes whatever `Path.from` does.
test("signable matches what an origin publishes", () => {
	let roots = [""];
	const all = [""];
	for (let length = 1; length <= 7; length++) {
		roots = roots.flatMap((root) => ["a", "/", "\\"].map((c) => root + c));
		all.push(...roots);
	}
	expect(all.length).toBe(3280);
	const accepts = (check: () => unknown) => {
		try {
			check();
			return true;
		} catch {
			return false;
		}
	};
	const origin = new Origin.Producer();
	for (const root of all) {
		const publishes = accepts(() => origin.claim(NetPath.from(root)).close());
		expect([root, accepts(() => InternalPath.signable(root))]).toEqual([root, publishes]);
		expect([root, accepts(() => InternalPath.validate(root))]).toEqual([root, accepts(() => NetPath.from(root))]);
	}
	origin.close();
});

test("the public path namespace exposes only normalize", async () => {
	expect(Object.keys(PublicPath)).toEqual(["normalize"]);
	const cases: [string, string][] = await Bun.file(
		new URL("../../../rs/moq-auth/tests/normalize.json", import.meta.url),
	).json();
	for (const [input, expected] of cases) {
		expect(PublicPath.normalize(input)).toBe(expected);
	}
});

// Every ordered pair of `path-parts.json`, which `moq-auth`, `kixel-net`, and `@moq/net` replay
// too. Joining the parts left over loses a lone empty one, as `stripPrefix` does.
test("stripPrefix matches the Rust parity fixture", async () => {
	const cases: [string, string[]][] = await Bun.file(
		new URL("../../../rs/moq-auth/tests/path-parts.json", import.meta.url),
	).json();
	expect(cases).not.toBeEmpty();
	for (const [path, pathParts] of cases) {
		for (const [prefix, prefixParts] of cases) {
			const matches = prefixParts.every((part, i) => part === pathParts[i]);
			const want = matches ? pathParts.slice(prefixParts.length).join("/") : undefined;
			expect(InternalPath.stripPrefix(path, prefix), JSON.stringify({ path, prefix })).toBe(want);
		}
	}
});
