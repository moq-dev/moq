import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { FakeObs, type FakeOptions } from "./fake.test-util.ts";
import { type Config, ConnectError, connect, type Ignored, RequestError } from "./index.ts";

let clock: Manual;
let installed: { close(): void };
let fake: FakeObs;
let restore: Disposable;

beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});

afterEach(() => {
	restore?.[Symbol.dispose]();
	installed.close();
});

function obs(options: FakeOptions = {}) {
	fake = new FakeObs(options);
	restore = fake.install();
	return fake;
}

async function reason(promise: Promise<unknown>): Promise<string> {
	const error = await promise.then(
		() => undefined,
		(error: unknown) => error,
	);
	if (!(error instanceof ConnectError)) throw new Error(`expected a ConnectError, got ${String(error)}`);
	return error.reason;
}

const MOQ: Config = {
	destination: { kind: "moq", url: "https://relay.example/anon", broadcast: "me.hang", renditions: 3 },
};

const RTMP: Config["destination"] = { kind: "rtmp", server: "rtmps://live.example/app", key: "key" };

test("authenticates with the password", async () => {
	obs({ password: "secret" });
	const client = await connect({ password: "secret" });
	expect(client.version).toEqual({ obs: "32.2.2", websocket: "5.7.4" });
	expect(client.plugin).toBe(true);
	expect(client.stream.peek()).toBe("stopped");
	client.close();
	expect(await client.closed).toBeNull();
});

test("tells each connect failure apart", async () => {
	obs({ password: "secret" });
	expect(await reason(connect({ password: "wrong" }))).toBe("refused");
	expect(await reason(connect())).toBe("refused");

	restore[Symbol.dispose]();
	obs({ refuse: "unreachable" });
	expect(await reason(connect())).toBe("unreachable");

	restore[Symbol.dispose]();
	obs({ refuse: "throw" });
	expect(await reason(connect())).toBe("blocked");
});

test("reports a loopback prompt the user refused or left unanswered as denied", async () => {
	obs({ refuse: "unreachable" });
	const permissions = Object.getOwnPropertyDescriptor(globalThis.navigator, "permissions");
	const location = Object.getOwnPropertyDescriptor(globalThis, "location");
	let state: PermissionState = "denied";
	Object.defineProperty(globalThis.navigator, "permissions", {
		configurable: true,
		value: {
			query: async ({ name }: { name: string }) => {
				if (name !== "loopback-network") throw new TypeError("unknown permission");
				return { state };
			},
		},
	});
	Object.defineProperty(globalThis, "location", { configurable: true, value: new URL("https://site.example/") });
	try {
		expect(await reason(connect())).toBe("denied");
		state = "prompt";
		expect(await reason(connect())).toBe("denied");
		state = "granted";
		expect(await reason(connect())).toBe("unreachable");

		// A page served from loopback needs no permission, so a prompt state means nothing there.
		state = "prompt";
		Object.defineProperty(globalThis, "location", { configurable: true, value: new URL("http://localhost:5173/") });
		expect(await reason(connect())).toBe("unreachable");
	} finally {
		if (permissions) Object.defineProperty(globalThis.navigator, "permissions", permissions);
		else delete (globalThis.navigator as { permissions?: unknown }).permissions;
		if (location) Object.defineProperty(globalThis, "location", location);
		else delete (globalThis as { location?: unknown }).location;
	}
});

test("aborting a silent connection releases the handshake", async () => {
	obs({ silent: true });
	const abort = new AbortController();
	const pending = connect({ signal: abort.signal });
	await Promise.resolve();
	abort.abort(new Error("cancel connection"));
	await expect(pending).rejects.toThrow("cancel connection");
	await expect(connect({ signal: abort.signal })).rejects.toThrow("cancel connection");
});

test("gives up on a server that never says Hello", async () => {
	obs({ silent: true });
	const pending = reason(connect());
	await clock.advance(Duration.secs(5));
	expect(await pending).toBe("unsupported");
});

test("rejects a port outside the valid range", async () => {
	obs();
	await expect(connect({ port: 0 })).rejects.toThrow(RangeError);
	await expect(connect({ port: 65536 })).rejects.toThrow(RangeError);
});

test("puts a MoQ destination in a new profile and reloads it for the layers", async () => {
	obs();
	const client = await connect();
	const configured = await client.configure({
		...MOQ,
		destination: { ...MOQ.destination, kind: "moq", token: "jwt" } as Config["destination"],
		video: { size: { width: 1280, height: 720 }, fps: 60, bitrate: 3_000_000 },
		audio: { bitrate: 128_000 },
	});

	expect(configured).toEqual({ profile: "MoQ", encoder: "x264", ignored: [] });
	expect(fake.current).toBe("MoQ");
	expect(fake.profiles.get("Untitled")?.size).toBe(0);
	expect(fake.service).toEqual({
		type: "moq_service",
		settings: { server: "https://relay.example/anon", key: "me.hang", bearer_token: "jwt" },
	});
	expect(fake.video).toMatchObject({ outputWidth: 1280, outputHeight: 720, fpsNumerator: 60, fpsDenominator: 1 });
	// The canvas stays the one the scenes were laid out on, not the monitor's.
	expect(fake.video).toMatchObject({ baseWidth: 1080, baseHeight: 1920 });
	expect(fake.param("Stream1", "WHIPSimulcastTotalLayers")).toBe("3");
	expect(fake.param("SimpleOutput", "VBitrate")).toBe("3000");
	expect(fake.param("SimpleOutput", "ABitrate")).toBe("128");
	// x264 reads these after the service's keyframe interval, so they follow the new fps.
	expect(fake.param("SimpleOutput", "x264Settings")).toContain("bframes=0");
	expect(fake.param("SimpleOutput", "x264Settings")).toContain("keyint=120");
	expect(fake.param("Output", "DelayEnable")).toBe("false");

	// The reload went through the other profile, after every write.
	const types = fake.log.map((entry) => entry.type);
	const switches = fake.log
		.filter((entry) => entry.type === "SetCurrentProfile")
		.map((entry) => entry.data?.profileName);
	expect(switches).toEqual(["Untitled", "MoQ"]);
	const settings = fake.log.filter((entry) => entry.type === "SetProfileParameter" && entry.data?.parameterValue);
	expect(fake.log.indexOf(settings[settings.length - 1])).toBeLessThan(types.indexOf("SetCurrentProfile"));
	expect(fake.layersFresh).toBe(true);
	// The marker is cleared once the reload is done.
	const cleared = fake.log.findIndex(
		(entry) => entry.data?.parameterName === "PendingReload" && entry.data.parameterValue === null,
	);
	expect(cleared).toBeGreaterThan(types.lastIndexOf("SetCurrentProfile"));
	expect(fake.param("MoQ", "PendingReload")).toBeNull();
	client.close();
});

test("a new profile starts from the current profile's video", async () => {
	obs();
	const before = { ...fake.video };
	const client = await connect();
	await client.configure(MOQ);
	expect(fake.current).toBe("MoQ");
	expect(fake.video).toEqual(before);
	client.close();
});

test("a retry keeps the copied video when creation dropped before setting it", async () => {
	obs({ quitAfter: (type) => type === "CreateProfile" });
	const before = { ...fake.video };
	const first = await connect();
	await expect(first.configure(MOQ)).rejects.toThrow();
	expect(fake.profiles.has("MoQ")).toBe(true);

	fake.options.quitAfter = undefined;
	const client = await connect();
	await client.configure(MOQ);
	expect(fake.current).toBe("MoQ");
	expect(fake.video).toEqual(before);
	expect(fake.persistent.get("moq.inherited")).toEqual({});
	client.close();
});

test("runs concurrent configures one after another", async () => {
	obs();
	fake.profiles.set("A", new Map());
	fake.profiles.set("B", new Map());
	const client = await connect();
	const a = client.configure({ ...MOQ, profile: "A", video: { bitrate: 1_000_000 } });
	const b = client.configure({ ...MOQ, profile: "B", video: { bitrate: 2_000_000 } });
	expect((await a).profile).toBe("A");
	expect((await b).profile).toBe("B");
	expect(fake.profiles.get("A")?.get("SimpleOutput.VBitrate")).toBe("1000");
	expect(fake.profiles.get("B")?.get("SimpleOutput.VBitrate")).toBe("2000");
	expect(fake.current).toBe("B");
	client.close();
});

test("changes only the video settings that differ", async () => {
	obs();
	const client = await connect();
	await client.configure(MOQ);
	// A canvas obs-websocket can't set must not ride along with a frame rate change.
	fake.video.baseWidth = 5120;
	fake.log = [];
	await client.configure({ ...MOQ, video: { fps: 60 } });
	const set = fake.log.find((entry) => entry.type === "SetVideoSettings");
	expect(set?.data).toEqual({ fpsNumerator: 60, fpsDenominator: 1 });
	client.close();
});

test("refuses a new profile for a canvas obs-websocket can't copy", async () => {
	obs();
	fake.video.baseWidth = 5120;
	const client = await connect();
	await expect(client.configure(MOQ)).rejects.toThrow("larger than obs-websocket can copy");
	expect(fake.profiles.has("MoQ")).toBe(false);
	client.close();
});

test("a retry finishes a reload the connection dropped before", async () => {
	obs({
		quitAfter: (type, data) => type === "SetProfileParameter" && data?.parameterName === "DelayEnable",
	});
	const first = await connect();
	await expect(first.configure(MOQ)).rejects.toThrow();
	expect(fake.layersFresh).toBe(false);

	// Every setting is already written, so only the marker shows the reload is owed.
	fake.options.quitAfter = undefined;
	const client = await connect();
	fake.log = [];
	await client.configure(MOQ);
	expect(fake.log.map((entry) => entry.type)).not.toContain("SetVideoSettings");
	expect(fake.layersFresh).toBe(true);
	expect(fake.param("MoQ", "PendingReload")).toBeNull();
	client.close();
});

test("leaves an up-to-date profile alone", async () => {
	obs();
	const client = await connect();
	const publish = { ...MOQ, video: { size: { width: 1280, height: 720 }, fps: 30 } };
	await client.configure(publish);
	fake.log = [];

	// A token change rewrites the service but needs no reload or video reset.
	await client.configure({
		...publish,
		destination: { ...MOQ.destination, kind: "moq", token: "new" } as Config["destination"],
	});
	const types = fake.log.map((entry) => entry.type);
	expect(types).not.toContain("SetCurrentProfile");
	expect(types).not.toContain("SetVideoSettings");
	expect(types).not.toContain("CreateProfile");
	expect(fake.service.settings.bearer_token).toBe("new");

	// Dropping the token clears the one OBS would otherwise keep.
	await client.configure(publish);
	expect(fake.service.settings.bearer_token).toBe("");
	client.close();
});

test("a video change with layers reloads the profile so the layers follow it", async () => {
	obs();
	const client = await connect();
	await client.configure(MOQ);
	fake.log = [];

	await client.configure({ ...MOQ, video: { size: { width: 640, height: 360 } } });
	const types = fake.log.map((entry) => entry.type);
	expect(types.indexOf("SetVideoSettings")).toBeLessThan(types.indexOf("SetCurrentProfile"));
	expect(fake.layersFresh).toBe(true);

	// One layer has nothing to go stale, so it skips the reload.
	await client.configure({
		...MOQ,
		destination: { ...MOQ.destination, kind: "moq", renditions: 1 } as Config["destination"],
	});
	fake.log = [];
	await client.configure({
		...MOQ,
		destination: { ...MOQ.destination, kind: "moq", renditions: 1 } as Config["destination"],
		video: { fps: 60 },
	});
	expect(fake.log.map((entry) => entry.type)).not.toContain("SetCurrentProfile");
	client.close();
});

test("refuses to reload without another profile to go through", async () => {
	obs();
	fake.profiles = new Map([["MoQ", new Map()]]);
	fake.current = "MoQ";
	const client = await connect();
	fake.log = [];
	await expect(client.configure(MOQ)).rejects.toThrow(
		'applying Stream1.WHIPSimulcastTotalLayers needs another profile to reload "MoQ" through',
	);
	// Nothing is written that a later configure could mistake for applied.
	const writes = fake.log.filter((entry) => entry.type.startsWith("Set"));
	expect(writes).toEqual([]);
	client.close();
});

test("puts an RTMP destination in the profile with one rendition", async () => {
	obs({ plugin: false });
	const client = await connect();
	await client.configure({ destination: { kind: "rtmp", server: "rtmps://live.example/app", key: "key" } });
	expect(fake.service).toEqual({
		type: "rtmp_custom",
		settings: { server: "rtmps://live.example/app", key: "key", use_auth: false },
	});
	expect(fake.param("Stream1", "WHIPSimulcastTotalLayers")).toBe("1");
	// Over RTMP the profile is the only way to tune x264.
	expect(fake.param("SimpleOutput", "x264Settings")).toContain("bframes=0");
	expect(fake.param("SimpleOutput", "x264Settings")).toContain("keyint=60");
	client.close();
});

test("names the low-latency settings an encoder keeps", async () => {
	const cases: [Config["destination"], string, Ignored[]][] = [
		[MOQ.destination, "nvenc_hevc", []],
		[MOQ.destination, "qsv_av1", []],
		[MOQ.destination, "amd", []],
		[MOQ.destination, "apple_h264", ["lookahead"]],
		[MOQ.destination, "third_party", ["bframes", "keyint", "lookahead"]],
		[RTMP, "x264", []],
		[RTMP, "nvenc", ["bframes", "keyint", "lookahead"]],
	];
	for (const [destination, encoder, ignored] of cases) {
		restore?.[Symbol.dispose]();
		obs({ plugin: destination.kind === "moq" });
		fake.profiles.set("MoQ", new Map([["SimpleOutput.StreamEncoder", encoder]]));
		const client = await connect();
		const configured = await client.configure({ destination });
		expect(configured).toEqual({ profile: "MoQ", encoder, ignored });
		client.close();
	}
});

test("refuses while an output runs", async () => {
	obs();
	fake.outputs.push({ outputName: "virtualcam_output", outputActive: true });
	const client = await connect();
	await expect(client.configure(MOQ)).rejects.toThrow("stop OBS's running outputs first: virtualcam_output");
	expect(fake.log.map((entry) => entry.type)).not.toContain("CreateProfile");
	client.close();
});

test("refuses MoQ without the plugin, naming the OBS it needs", async () => {
	obs({ plugin: false, obsVersion: "31.1.0" });
	const client = await connect();
	expect(client.plugin).toBe(false);
	await expect(client.configure(MOQ)).rejects.toThrow("it needs OBS 32.2.2 or newer, and this is OBS 31.1.0");
	await expect(client.addSource({ url: "https://relay.example", broadcast: "bbb.hang" })).rejects.toThrow(
		"not loaded",
	);
	client.close();

	restore[Symbol.dispose]();
	obs({ plugin: false, obsVersion: "32.3.0" });
	const current = await connect();
	await expect(current.configure(MOQ)).rejects.toThrow("install it");
	current.close();
});

test("rejects invalid settings before touching OBS", async () => {
	obs();
	const client = await connect();
	fake.log = [];
	const renditions = (renditions: number) => ({ destination: { ...MOQ.destination, renditions } }) as Config;
	await expect(client.configure(renditions(0))).rejects.toThrow(RangeError);
	await expect(client.configure(renditions(1.5))).rejects.toThrow(RangeError);
	// libobs holds 10 video encoders per output.
	await expect(client.configure(renditions(11))).rejects.toThrow(RangeError);
	await expect(client.configure({ ...MOQ, video: { fps: 29.97 } })).rejects.toThrow(RangeError);
	await expect(client.configure({ ...MOQ, audio: { bitrate: -1 } })).rejects.toThrow(RangeError);
	// Values below the floors are kbps, which would stream at a thousandth of the rate.
	await expect(client.configure({ ...MOQ, audio: { bitrate: 128 } })).rejects.toThrow(RangeError);
	await expect(client.configure({ ...MOQ, audio: { bitrate: 5_999 } })).rejects.toThrow(RangeError);
	await expect(client.configure({ ...MOQ, video: { bitrate: 6000 } })).rejects.toThrow(RangeError);
	await expect(client.configure({ ...MOQ, video: { size: { width: 8192, height: 4320 } } })).rejects.toThrow(
		RangeError,
	);
	expect(fake.log).toEqual([]);
	client.close();
});

test("starts, follows the state, and stops", async () => {
	obs();
	const client = await connect();
	await client.start();
	expect(client.stream.peek()).toBe("live");
	await client.stop();
	expect(client.stream.peek()).toBe("stopped");
	await expect(client.stop()).rejects.toBeInstanceOf(RequestError);
	client.close();
});

test("a start the output abandons rejects", async () => {
	obs({ failStart: "stopped" });
	const client = await connect();
	await expect(client.start()).rejects.toThrow("OBS stopped the stream before it went live");
	client.close();
});

test("a start that stops before OBS replies rejects without an unhandled rejection", async () => {
	obs({ failStart: "stopped", replyLate: (type) => type === "StartStream" });
	const unhandled: unknown[] = [];
	const record = (error: unknown) => unhandled.push(error);
	process.on("unhandledRejection", record);
	try {
		const client = await connect();
		await expect(client.start()).rejects.toThrow("OBS stopped the stream before it went live");
		client.close();
		await clock.advance(Duration.ZERO);
		expect(unhandled).toEqual([]);
	} finally {
		process.off("unhandledRejection", record);
	}
});

test("a start OBS fails without an event rejects at the deadline", async () => {
	obs({ failStart: "silent" });
	const client = await connect();
	const failed = client.start().then(
		() => undefined,
		(error: unknown) => error,
	);
	await clock.advance(Duration.secs(30));
	expect(String(await failed)).toContain("OBS did not go live within 30 s");
	expect(client.stream.peek()).toBe("stopped");

	// An output capturing ahead of its connection, as a stream delay does, waits for the event.
	let settled = false;
	const delayed = client.start().finally(() => {
		settled = true;
	});
	await clock.advance(Duration.ZERO);
	fake.streaming = true;
	await clock.advance(Duration.secs(60));
	expect(settled).toBe(false);
	fake.stream("STARTED", true);
	await delayed;
	expect(client.stream.peek()).toBe("live");
	client.close();
});

test("polls stats only while live", async () => {
	obs();
	const client = await connect();
	fake.bytes = 1000;
	fake.frames = 30;
	fake.skipped = 5;
	await client.start();
	await clock.advance(Duration.ZERO);
	expect(client.stats.peek()).toEqual({
		bytes: 1000,
		congestion: 0.25,
		frames: { total: 30, dropped: 2, skipped: 0 },
	});
	// Absent, not `undefined`, so `"bitrate" in stats` narrows it to a number.
	expect(Object.hasOwn(client.stats.peek() ?? {}, "bitrate")).toBe(false);

	fake.bytes = 2000;
	fake.skipped = 7;
	await clock.advance(Duration.secs(1));
	expect(client.stats.peek()).toMatchObject({ bytes: 2000, bitrate: 8000, frames: { skipped: 2 } });

	// Skipped frames still count from going live through a reconnect.
	fake.stream("RECONNECTING", true);
	await clock.advance(Duration.secs(1));
	expect(client.stats.peek()?.frames.skipped).toBe(2);
	fake.stream("RECONNECTED", true);
	await clock.advance(Duration.secs(1));
	expect(client.stats.peek()?.frames.skipped).toBe(2);

	// The count restarts when OBS reconnects the output; that sample has no rate.
	fake.bytes = 100;
	await clock.advance(Duration.secs(1));
	expect(client.stats.peek()?.bitrate).toBeUndefined();

	await client.stop();
	await clock.advance(Duration.ZERO);
	expect(client.stats.peek()).toBeUndefined();
	const polls = fake.log.filter((entry) => entry.type === "GetStats").length;
	await clock.advance(Duration.secs(5));
	expect(fake.log.filter((entry) => entry.type === "GetStats").length).toBe(polls);
	client.close();
});

test.each(["GetStreamStatus", "GetStats"])("stats recover after a failed %s request", async (failed) => {
	const server = obs();
	const client = await connect();
	try {
		server.bytes = 1000;
		await client.start();
		await clock.advance(Duration.ZERO);
		expect(client.stats.peek()?.bytes).toBe(1000);

		const handle = server.handle.bind(server);
		server.handle = (type, data) => {
			if (type === failed) throw [500, "sample unavailable"];
			return handle(type, data);
		};
		await clock.advance(Duration.secs(1));
		expect(client.stats.peek()).toBeUndefined();

		server.handle = handle;
		server.bytes = 3000;
		await clock.advance(Duration.secs(1));
		expect(client.stats.peek()?.bytes).toBe(3000);
		expect(Object.hasOwn(client.stats.peek() ?? {}, "bitrate")).toBe(false);

		server.bytes = 4000;
		await clock.advance(Duration.secs(1));
		expect(client.stats.peek()?.bitrate).toBe(8000);
	} finally {
		client.close();
	}
});

test("an empty URL credential conflicts with a separate token", async () => {
	obs();
	const client = await connect();
	for (const url of ["https://relay.example/?jwt=", "unix:///relay?path=%2F%3Fa%3Db%23c%26jwt%3D"]) {
		await expect(client.addSource({ url, broadcast: "guest", token: "token" })).rejects.toThrow(
			"Remove the jwt parameter",
		);
	}
	expect(fake.log.some((entry) => entry.type === "CreateInput")).toBe(false);
	client.close();
});

test("an older plugin cannot create an authenticated source", async () => {
	obs({ sourceToken: false });
	const client = await connect();
	await expect(
		client.addSource({ url: "https://relay.example", broadcast: "guest", token: "token" }),
	).rejects.toThrow("Update the MoQ Source plugin");
	expect(fake.log.some((entry) => entry.type === "CreateInput")).toBe(false);
	client.close();
});

test("adds a MoQ Source to the program scene", async () => {
	obs();
	const client = await connect();
	await client.addSource({ url: "https://relay.example", broadcast: "bbb.hang" });
	await client.addSource({
		url: new URL("https://relay.example"),
		broadcast: "x",
		token: "secret",
		name: "Guest",
		scene: "Other",
	});
	const created = fake.log.filter((entry) => entry.type === "CreateInput").map((entry) => entry.data);
	expect(created).toEqual([
		{
			sceneName: "Scene",
			inputName: "MoQ bbb.hang",
			inputKind: "moq_source",
			inputSettings: { url: "https://relay.example", broadcast: "bbb.hang" },
			sceneItemEnabled: true,
		},
		{
			sceneName: "Other",
			inputName: "Guest",
			inputKind: "moq_source",
			inputSettings: { url: "https://relay.example/", broadcast: "x", bearer_token: "secret" },
			sceneItemEnabled: true,
		},
	]);
	client.close();
});

test("closes with an error when OBS goes away", async () => {
	obs();
	const client = await connect();
	fake.quit();
	const error = await client.closed;
	expect(error?.message).toContain("OBS closed the connection (code 1001)");
	await expect(client.start()).rejects.toThrow("code 1001");
});

test("closes with an error on a malformed message", async () => {
	obs();
	const client = await connect();
	fake.sockets[0]?.raw("not json");
	expect((await client.closed)?.message).toBe("OBS sent a malformed message");
});
