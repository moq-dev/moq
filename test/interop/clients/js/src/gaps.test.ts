import { expect, test } from "bun:test";
import { gaps } from "./gaps";

test("a silence belongs to the phase it starts in, each phase keeping its longest", () => {
	const [early, handoff, spanning, late] = [
		{ at: 100, duration: 3, missing: 0 },
		{ at: 150, duration: 30, missing: 0 },
		{ at: 200, duration: 25, missing: 0 },
		{ at: 201, duration: 55, missing: 0 },
	];
	expect(gaps([early, handoff, spanning, late], 200)).toEqual({ handoff, steady: late });
	expect(gaps([spanning], 200)).toEqual({ handoff: spanning, steady: undefined });
	expect(gaps([late], 200)).toEqual({ handoff: undefined, steady: late });
	expect(gaps([], 200)).toEqual({ handoff: undefined, steady: undefined });
});
