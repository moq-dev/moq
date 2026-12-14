import { expect, mock, test } from "bun:test";

// The browser loads SVGs through Vite.
mock.module("../icons.ts", () => ({ camera: "", cameraOff: "", file: "", icon: mock(), screen: "" }));
const { sourceOptions } = await import("./center.ts");

test("the picker offers Screen only when display capture is available", () => {
	const original = Object.getOwnPropertyDescriptor(globalThis, "navigator");
	try {
		const mediaDevices = {};
		Object.defineProperty(globalThis, "navigator", { configurable: true, value: { mediaDevices } });
		expect(sourceOptions().map((option) => option.label)).toEqual(["Camera", "File"]);

		Object.assign(mediaDevices, { getDisplayMedia: mock() });
		expect(sourceOptions().map((option) => option.label)).toEqual(["Camera", "Screen", "File"]);
	} finally {
		if (original) Object.defineProperty(globalThis, "navigator", original);
		else Reflect.deleteProperty(globalThis, "navigator");
	}
});
