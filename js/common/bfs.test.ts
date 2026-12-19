import { expect, test } from "bun:test";
import { explore } from "./bfs.ts";

test("canonical states merge but incoming edges are checked", () => {
	let edges = 0;
	expect(
		explore({
			initial: [{ a: 1, b: 2 }],
			*next() {
				yield ["reverse", { b: 2, a: 1 }];
			},
			check() {
				edges++;
			},
		}),
	).toBe(1);
	expect(edges).toBe(2);
});
test("a shorter route wins over a deep first branch", () => {
	expect(() =>
		explore({
			initial: [0],
			*next(n) {
				yield ["step", n + 1];
				if (!n) yield ["jump", 2];
			},
			check(n) {
				if (n === 3) throw new Error("unsafe");
			},
		}),
	).toThrow("initial 0\njump 2\nstep 3");
});
test("only declared terminals may stop", () => {
	const graph = { initial: [0], next: () => [], check: () => {} };
	expect(() => explore(graph)).toThrow("deadlock");
	expect(explore({ ...graph, terminal: () => true })).toBe(1);
	expect(() => explore({ ...graph, initial: [NaN] })).toThrow(TypeError);
});
