import { expect, test } from "bun:test";
import { stubGlobals } from "@moq/common/test";

test("browser helpers load without browser globals", async () => {
	using globals = stubGlobals({
		navigator: undefined,
		document: undefined,
		location: undefined,
		HTMLElement: undefined,
		customElements: undefined,
	});
	void globals;
	const hacks = await import("./hacks.ts");
	expect(hacks.isChrome).toBe(false);
	expect(hacks.isFirefox).toBe(false);
	expect(hacks.isSafari).toBe(false);

	const { Directory } = await import("./assets.ts");
	const directory = new Directory();
	directory.set("/moq/");
	expect(directory.url).toBeUndefined();
	for (const invalid of ["", "moq", "/moq/?", "/moq/#", "/moq/?cache=1", "/moq/#fragment"]) {
		expect(() => directory.set(invalid)).toThrow("no query or fragment");
	}

	const document = { baseURI: "https://example.test/app/" };
	using browser = stubGlobals({ document });
	void browser;
	expect(directory.url?.href).toBe("https://example.test/moq/");
	document.baseURI = "https://other.test/";
	expect(directory.url?.href).toBe("https://example.test/moq/");
});

test("absolute asset URLs validate without a document", async () => {
	using globals = stubGlobals({ document: undefined, location: undefined });
	void globals;
	const { Directory } = await import("./assets.ts");
	const directory = new Directory();
	directory.set("https://assets.example/cdn/");
	expect(directory.url?.href).toBe("https://assets.example/cdn/");
	directory.set(new URL("https://assets.example/moq/"));
	expect(directory.url?.href).toBe("https://assets.example/moq/");
	expect(() => directory.set("https://assets.example/moq/?cache=1")).toThrow("no query or fragment");
});

test("a worker resolves relative assets against its own location", async () => {
	using globals = stubGlobals({ document: undefined, location: { href: "https://worker.test/app/worker.js" } });
	void globals;
	const { Directory } = await import("./assets.ts");
	const directory = new Directory();
	directory.set("moq/");
	expect(directory.url?.href).toBe("https://worker.test/app/moq/");
});
