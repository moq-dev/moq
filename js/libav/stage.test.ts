import { afterEach, beforeEach, expect, test } from "bun:test";
import {
	chmodSync,
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	rmSync,
	statSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { install, lock } from "./stage.ts";

let root: string;
let dist: string;
let tmp: string;

beforeEach(() => {
	root = mkdtempSync(join(tmpdir(), "libav-stage-test-"));
	dist = join(root, "dist");
	tmp = join(root, "tmp");
	mkdirSync(tmp);
});

afterEach(() => {
	rmSync(root, { recursive: true, force: true });
});

const writes = (content: string) => async (stage: string) => {
	writeFileSync(join(stage, "entry.mjs"), content);
	mkdirSync(join(stage, "sub"));
	writeFileSync(join(stage, "sub/file.txt"), content);
	// Mimics a copy out of the read-only Nix store.
	chmodSync(join(stage, "sub/file.txt"), 0o444);
	chmodSync(join(stage, "sub"), 0o555);
};

test("installs a writable dist and leaves only the stamp behind", async () => {
	expect(await install({ dist, tmp, key: "a", entry: "entry.mjs", populate: writes("a") })).toBe(true);

	expect(readFileSync(join(dist, "sub/file.txt"), "utf8")).toBe("a");
	// Windows reports no Unix permission bits.
	if (process.platform !== "win32") {
		expect(statSync(join(dist, "sub")).mode & 0o777).toBe(0o755);
		expect(statSync(join(dist, "sub/file.txt")).mode & 0o777).toBe(0o644);
	}
	expect(readdirSync(tmp)).toEqual(["libav-source"]);
});

test("leaves dist untouched for the same key", async () => {
	await install({ dist, tmp, key: "a", entry: "entry.mjs", populate: writes("a") });
	const before = statSync(dist).ino;

	const populated = await install({
		dist,
		tmp,
		key: "a",
		entry: "entry.mjs",
		populate: async () => {
			throw new Error("populated again");
		},
	});

	expect(populated).toBe(false);
	expect(statSync(dist).ino).toBe(before);
});

test("replaces dist for a new key", async () => {
	await install({ dist, tmp, key: "a", entry: "entry.mjs", populate: writes("a") });
	expect(await install({ dist, tmp, key: "b", entry: "entry.mjs", populate: writes("b") })).toBe(true);

	expect(readFileSync(join(dist, "sub/file.txt"), "utf8")).toBe("b");
	expect(readFileSync(join(tmp, "libav-source"), "utf8")).toBe("b");
	expect(readdirSync(tmp)).toEqual(["libav-source"]);
});

test("reinstalls a dist missing its entry even when the stamp matches", async () => {
	await install({ dist, tmp, key: "a", entry: "entry.mjs", populate: writes("a") });
	rmSync(join(dist, "entry.mjs"));

	expect(await install({ dist, tmp, key: "a", entry: "entry.mjs", populate: writes("a") })).toBe(true);
	expect(readFileSync(join(dist, "sub/file.txt"), "utf8")).toBe("a");
});

test("a failed populate keeps the previous dist and stamp", async () => {
	await install({ dist, tmp, key: "a", entry: "entry.mjs", populate: writes("a") });

	const failed = install({
		dist,
		tmp,
		key: "b",
		entry: "entry.mjs",
		populate: async (stage) => {
			await writes("b")(stage);
			throw new Error("download failed");
		},
	});

	await expect(failed).rejects.toThrow("download failed");
	expect(readFileSync(join(dist, "sub/file.txt"), "utf8")).toBe("a");
	expect(readdirSync(tmp)).toEqual(["libav-source"]);
	expect(readFileSync(join(tmp, "libav-source"), "utf8")).toBe("a");
});

// Native Windows takes no lock.
const unix = test.skipIf(process.platform === "win32");

unix("a second lock waits until the first is released", async () => {
	const path = join(tmp, "lock");
	const first = await lock(path);

	const { promise: waiting, resolve: onWait } = Promise.withResolvers<void>();
	let acquired = false;
	const second = lock(path, onWait).then((release) => {
		acquired = true;
		return release;
	});

	// The holder reports waiting only once flock has refused it, so it cannot hold the lock yet.
	await waiting;
	expect(acquired).toBe(false);

	await first();
	await (await second)();
	expect(acquired).toBe(true);
});

unix("a killed holder's lock is released", async () => {
	const path = join(tmp, "lock");
	const script = `
		import { lock } from ${JSON.stringify(join(import.meta.dir, "stage.ts"))};
		await lock(${JSON.stringify(path)});
		console.log("held");
		await Bun.stdin.text();
	`;
	const child = Bun.spawn([process.execPath, "-e", script], { stdin: "pipe", stdout: "pipe" });
	const reader = child.stdout.getReader();
	expect(new TextDecoder().decode((await reader.read()).value).trim()).toBe("held");

	child.kill("SIGKILL");
	await child.exited;

	await (await lock(path))();
	expect(existsSync(path)).toBe(true);
});
