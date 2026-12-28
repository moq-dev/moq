import { expect, test } from "bun:test";
import { verify } from "./claims";

const payload = (grant: object, root = "compat") => JSON.stringify({ root, ...grant }, null, 2);

test("verifies the CLI's JSON payload", () => {
	expect(() => verify(payload({ publish: ["video/**"], subscribe: ["**"] }))).not.toThrow();
	expect(() => verify(payload({ publish: { path: ["video/**"], rate: 8000 }, subscribe: ["**"] }))).not.toThrow();
	expect(() => verify(payload({ publish: ["audio/**"], subscribe: ["**"] }))).toThrow("token scope changed");
	expect(() => verify(payload({ publish: ["video"], subscribe: [""] }))).not.toThrow();
	expect(() => verify(payload({ publish: ["video"], subscribe: ["**"] }))).not.toThrow();
	expect(() => verify(payload({ publish: ["video/child"], subscribe: [""] }))).toThrow("token scope changed");
	expect(() => verify(payload({ publish: ["video/**"], subscribe: ["private/**"] }))).toThrow("token scope changed");
	expect(() => verify(payload({ publish: ["video/**"], subscribe: ["**"] }, "other"))).toThrow("token scope changed");
	expect(() => verify(payload({ subscribe: ["**"] }))).toThrow("no publish");
});

test("verifies a scope given as lists", () => {
	const two = payload({ publish: ["audio/**", "video/**"], subscribe: ["**"] });
	expect(() => verify(two, "audio,video", "")).not.toThrow();
	expect(() => verify(two)).toThrow("token scope changed");
});

test("refuses a wildcard it cannot read as a prefix", () => {
	for (const value of ["*/video", "video/*/**", "/**"]) {
		expect(() => verify(payload({ publish: [value], subscribe: [""] }))).toThrow("a wildcard grant");
	}
});
