import { afterEach, beforeEach, expect, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import { Device } from "./device.ts";
import { Microphone } from "./microphone.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

// Android's Chromium enumerates communication devices (output routes) as audioinput, and lists the
// earpiece first. The "default" alias carries a groupId of its own, matching nothing.
const ANDROID: MediaDeviceInfo[] = [
	info("default", "Default", "a6c0aec8"),
	info("a38808f8b6", "Headset earpiece", "187ba5af"),
	info("135f4a3918", "Speakerphone", "b09d1d01"),
];

// Desktop Chrome: the alias shares a groupId with the device it points at.
const DESKTOP: MediaDeviceInfo[] = [
	info("default", "Default - Studio Mic", "group-a"),
	info("aaa", "Studio Mic", "group-a"),
	info("bbb", "Webcam Mic", "group-b"),
];

function info(deviceId: string, label: string, groupId: string): MediaDeviceInfo {
	return { deviceId, label, groupId, kind: "audioinput", toJSON: () => ({}) };
}

// Enough of MediaDevices for Device and Microphone, recording what getUserMedia was asked for.
class FakeMediaDevices extends EventTarget {
	requests: MediaStreamConstraints[] = [];
	enumerations = 0;
	readonly devices: MediaDeviceInfo[];
	readonly settled: string;

	constructor(devices: MediaDeviceInfo[], settled = "default") {
		super();
		this.devices = devices;
		this.settled = settled;
	}

	async enumerateDevices(): Promise<MediaDeviceInfo[]> {
		this.enumerations++;
		return this.devices;
	}

	async getUserMedia(constraints: MediaStreamConstraints): Promise<MediaStream> {
		this.requests.push(constraints);

		// An EventTarget, since the source watches the track for "ended".
		const track = Object.assign(new EventTarget(), {
			readyState: "live",
			getSettings: () => ({ deviceId: this.settled }),
			stop: () => {},
		});

		return { getTracks: () => [track], getAudioTracks: () => [track] } as unknown as MediaStream;
	}
}

function install(devices: MediaDeviceInfo[], settled?: string): FakeMediaDevices & Disposable {
	const fake = new FakeMediaDevices(devices, settled);
	const original = Object.getOwnPropertyDescriptor(navigator, "mediaDevices");
	Object.defineProperty(navigator, "mediaDevices", {
		configurable: true,
		value: fake,
	});

	return Object.assign(fake, {
		[Symbol.dispose]() {
			if (original) Object.defineProperty(navigator, "mediaDevices", original);
			else Reflect.deleteProperty(navigator, "mediaDevices");
		},
	});
}

const flush = () => new Promise<void>((resolve) => queueMicrotask(resolve));
async function settle(times = 10): Promise<void> {
	for (let i = 0; i < times; i++) await flush();
}

test.each(["prompt", "granted"])("empty device inventory preserves %s permission", async (state) => {
	using media = install([]);
	const original = Object.getOwnPropertyDescriptor(navigator, "permissions");
	const status = Object.assign(new EventTarget(), { state });
	Object.defineProperty(navigator, "permissions", {
		configurable: true,
		value: { query: async () => status },
	});
	const device = new Device("audio");
	try {
		await settle();
		expect(device.out.available.peek()).toEqual([]);
		expect(device.out.permission.peek()).toBe(state === "granted");

		device.requestPermission();
		expect(media.requests).toEqual(state === "prompt" ? [{ audio: true }] : []);
	} finally {
		device.close();
		if (original) Object.defineProperty(navigator, "permissions", original);
		else Reflect.deleteProperty(navigator, "permissions");
	}
});

test("disabling discovery as enumeration resolves keeps the previous outputs", async () => {
	using media = install(DESKTOP);
	const inventory = Promise.withResolvers<MediaDeviceInfo[]>();
	media.enumerateDevices = () => {
		media.enumerations++;
		return inventory.promise;
	};
	const enabled = new Signal(true);
	const device = new Device("audio", { enabled });
	try {
		await settle();
		expect(media.enumerations).toBe(1);
		inventory.resolve(DESKTOP);
		enabled.set(false);
		await settle();

		expect(device.out.available.peek()).toBeUndefined();
		expect(device.out.default.peek()).toBeUndefined();
		expect(device.out.permission.peek()).toBe(false);
	} finally {
		device.close();
	}
});

test("an unresolvable default pins nothing", async () => {
	using _media = install(ANDROID);

	const device = new Device("audio");
	await settle();

	// The alias is dropped from the list but resolves no device, so there is nothing to pin.
	expect(device.out.available.peek()?.map((d) => d.label)).toEqual(["Headset earpiece", "Speakerphone"]);
	expect(device.out.default.peek()).toBeUndefined();
	expect(device.out.requested.peek()).toBeUndefined();

	device.close();
});

test("the platform default is reported but never pinned", async () => {
	using _media = install(DESKTOP);

	const device = new Device("audio");
	await settle();

	expect(device.out.default.peek()).toBe("aaa");
	expect(device.out.requested.peek()).toBeUndefined();

	device.close();
});

test("a preferred device is pinned once it is known to exist", async () => {
	using _media = install(DESKTOP);

	const device = new Device("audio", { preferred: "bbb" });
	expect(device.out.requested.peek()).toBeUndefined();
	await settle();
	expect(device.out.requested.peek()).toBe("bbb");

	// A device that isn't there is not pinned, rather than failing every capture.
	device.preferred.set("ccc");
	expect(device.out.requested.peek()).toBeUndefined();

	device.close();
});

test("choosing a device and enabling in one turn opens it once, even across unrelated churn", async () => {
	using media = install([...DESKTOP], "bbb");
	const enabled = new Signal(false);
	const mic = new Microphone({ enabled });
	const requested = mic.device.out.requested;
	const changes: (string | undefined)[] = [];
	const dispose = requested.subscribe((id) => changes.push(id));
	try {
		await settle();
		mic.device.preferred.set("bbb");
		expect(requested.peek()).toBe("bbb");
		enabled.set(true);
		await settle();
		expect(media.requests).toMatchObject([{ audio: { deviceId: { exact: "bbb" } } }]);

		media.devices.push(info("ccc", "USB Mic", "group-c"));
		media.dispatchEvent(new Event("devicechange"));
		await settle();
		expect(mic.device.out.available.peek()).toHaveLength(3);
		expect(changes).toEqual(["bbb"]);
		expect(media.requests).toHaveLength(1);
	} finally {
		dispose();
		mic.close();
	}
});

test("a capture without a preference stays unpinned", async () => {
	using media = install(ANDROID);

	const mic = new Microphone({ enabled: true });
	await settle();

	// No deviceId constraint, so the browser and OS keep the routing decision.
	expect(media.requests).toHaveLength(1);
	const audio = media.requests[0]?.audio as MediaTrackConstraints | undefined;
	expect(audio?.deviceId).toBeUndefined();

	// The settled device is reported as active, but must not become a preference: that would pin
	// every later capture to a device the app never chose.
	expect(mic.device.out.active.peek()).toBe("default");
	expect(mic.device.preferred.peek()).toBeUndefined();
	expect(mic.device.out.requested.peek()).toBeUndefined();

	mic.close();
});

test("a disabled device ignores device changes and rediscovers when enabled", async () => {
	using media = install(DESKTOP);

	const enabled = new Signal(true);
	const device = new Device("audio", { enabled });
	await settle();
	const discovered = media.enumerations;
	expect(discovered).toBeGreaterThan(0);

	enabled.set(false);
	await settle();
	media.dispatchEvent(new Event("devicechange"));
	await settle();
	expect(media.enumerations).toBe(discovered);

	enabled.set(true);
	await settle();
	expect(media.enumerations).toBeGreaterThan(discovered);

	device.close();
});
