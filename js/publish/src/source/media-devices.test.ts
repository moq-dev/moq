import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { stubGlobals } from "@moq/common/test";
import { Camera } from "./camera.ts";
import { Device } from "./device.ts";
import { Microphone } from "./microphone.ts";
import { Screen } from "./screen.ts";

async function settle(times = 20): Promise<void> {
	for (let i = 0; i < times; i++) await new Promise<void>((resolve) => queueMicrotask(resolve));
}

// A page with `mediaDevices`, which a browser leaves undefined outside a secure context.
function setup(mediaDevices: unknown) {
	const clock = new Manual().install();
	const globals = stubGlobals({ navigator: { mediaDevices }, self: globalThis });
	// Effects report what they catch here, so a silent console means nothing threw past a source.
	const error = spyOn(console, "error").mockImplementation(() => {});
	onTestFinished(() => {
		error.mockRestore();
		globals[Symbol.dispose]();
		clock.close();
	});
	return { error };
}

test.each(["audio", "video"] as const)("an insecure page has no %s devices to discover", async (kind) => {
	const { error } = setup(undefined);
	const device = new Device(kind);
	try {
		await settle();
		device.requestPermission();
		await settle();
		expect(device.out.available.peek()).toBeUndefined();
		expect(device.out.permission.peek()).toBe(false);
		expect(error).not.toHaveBeenCalled();
	} finally {
		device.close();
	}
});

test.each([
	["camera", Camera],
	["microphone", Microphone],
	["screen", Screen],
] as const)("an insecure page ends the %s, naming the secure context it needs", async (kind, Source) => {
	const { error } = setup(undefined);
	const source = new Source();
	try {
		await settle();
		const state = source.out.state.peek();
		if (state.kind !== "ended" || state.reason !== "error") throw new Error(`expected an error: ${state.kind}`);
		expect(state.error.message).toContain(`${kind} capture`);
		expect(state.error.message).toContain("secure context");
		expect(source.out.source.peek()).toBeUndefined();
		expect(error).not.toHaveBeenCalled();
	} finally {
		source.close();
	}
});

test.each([
	["camera", Camera],
	["microphone", Microphone],
] as const)("a %s request that throws instead of rejecting ends the capture", async (_kind, Source) => {
	const failure = new TypeError("bad constraints");
	const devices = Object.assign(new EventTarget(), {
		enumerateDevices: async () => [],
		getUserMedia: () => {
			throw failure;
		},
	});
	const { error } = setup(devices);
	const source = new Source();
	try {
		await settle();
		expect(source.out.state.peek()).toEqual({ kind: "ended", reason: "error", error: failure });
		expect(error).not.toHaveBeenCalled();
	} finally {
		source.close();
	}
});
