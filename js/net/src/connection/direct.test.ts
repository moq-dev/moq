import { expect, test } from "bun:test";
import { Producer } from "../broadcast.ts";
import * as Path from "../path.ts";
import { DirectBroadcasts } from "./direct.ts";

test("a direct broadcast refuses a path no publisher can use", () => {
	const direct = new DirectBroadcasts();
	const open = () => {
		throw new Error("opened");
	};
	for (const [path, reason] of [
		["pool/*", "contains a `*`"],
		["pool/./b", "navigation segment"],
		["pool/../b", "navigation segment"],
		["pool/a\nb", "control character"],
		// TEMPORARY MIGRATION (see `Path.check`): none a 0.22 relay refuses is asked for.
		[`${"a\\/".repeat(32)}a`, "exceeds 32 parts"],
		["pool/a\\/", "0.22 relays refuse"],
	] as const) {
		expect(() => direct.consume(Path.from(path), open)).toThrow(reason);
	}
	direct.end();
});

test("a direct broadcast opens at the depth limit", () => {
	const direct = new DirectBroadcasts();
	const path = Path.from(Array(32).fill("a").join("/"));
	expect(direct.consume(path, () => new Producer().consume()).path).toBe(path);
	direct.end();
});
