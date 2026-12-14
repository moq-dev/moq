import { describe, expect, test } from "bun:test";
import {
	chmodSync,
	cpSync,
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
import { materializeDist } from "./build.ts";

function makeReadOnlySource(root: string, content: string): string {
	const src = join(root, "store");
	mkdirSync(join(src, "nested"), { recursive: true });
	writeFileSync(join(src, "libav-opus-aac-af.mjs"), content);
	writeFileSync(join(src, "nested", "libav.wasm"), `wasm:${content}`);
	// Mirror /nix/store permissions: read-only files and directories.
	chmodSync(join(src, "libav-opus-aac-af.mjs"), 0o444);
	chmodSync(join(src, "nested", "libav.wasm"), 0o444);
	chmodSync(join(src, "nested"), 0o555);
	chmodSync(src, 0o555);
	return src;
}

function cleanupTemp(root: string): void {
	try {
		for (const entry of readdirSync(root, { recursive: true, withFileTypes: true })) {
			chmodSync(join(entry.parentPath, entry.name), entry.isDirectory() ? 0o755 : 0o644);
		}
		chmodSync(root, 0o755);
	} catch {
		// Best-effort chmod before recursive delete.
	}
	rmSync(root, { recursive: true, force: true });
}

describe("materializeDist", () => {
	test("overlapping builds from a read-only source leave a complete writable dist", async () => {
		const root = mkdtempSync(join(tmpdir(), "moq-libav-build-"));
		try {
			const src = makeReadOnlySource(root, "v1");
			const dir = join(root, "pkg");
			mkdirSync(dir);

			let active = 0;
			let maxActive = 0;
			let calls = 0;
			let releaseFirst!: () => void;
			const firstHold = new Promise<void>((resolve) => {
				releaseFirst = resolve;
			});
			let firstEntered!: () => void;
			const enteredFirst = new Promise<void>((resolve) => {
				firstEntered = resolve;
			});

			const populate = async (stage: string) => {
				active += 1;
				calls += 1;
				const current = calls;
				maxActive = Math.max(maxActive, active);
				try {
					cpSync(src, stage, { recursive: true, dereference: true });
					if (current === 1) {
						firstEntered();
						await firstHold;
					}
				} finally {
					active -= 1;
				}
			};

			const first = materializeDist(dir, populate);
			await enteredFirst;
			const second = materializeDist(dir, populate);
			const third = materializeDist(dir, populate);
			releaseFirst();
			await Promise.all([first, second, third]);

			expect(maxActive).toBe(1);
			expect(readFileSync(join(dir, "dist", "libav-opus-aac-af.mjs"), "utf8")).toBe("v1");
			expect(readFileSync(join(dir, "dist", "nested", "libav.wasm"), "utf8")).toBe("wasm:v1");
			expect(statSync(join(dir, "dist", "libav-opus-aac-af.mjs")).mode & 0o200).toBe(0o200);
			expect(readdirSync(dir)).toEqual(["dist"]);
		} finally {
			cleanupTemp(root);
		}
	});

	test("re-running with identical output keeps dist in place without a disappearance window", async () => {
		const root = mkdtempSync(join(tmpdir(), "moq-libav-build-"));
		try {
			const src = makeReadOnlySource(root, "stable");
			const dir = join(root, "pkg");
			mkdirSync(dir);

			const copy = (stage: string) => cpSync(src, stage, { recursive: true, dereference: true });
			await materializeDist(dir, copy);
			const initialIno = statSync(join(dir, "dist", "libav-opus-aac-af.mjs")).ino;

			await materializeDist(dir, copy);
			expect(statSync(join(dir, "dist", "libav-opus-aac-af.mjs")).ino).toBe(initialIno);
			expect(readdirSync(dir)).toEqual(["dist"]);
		} finally {
			cleanupTemp(root);
		}
	});

	test("replaces changed output and preserves existing dist if staging fails", async () => {
		const root = mkdtempSync(join(tmpdir(), "moq-libav-build-"));
		try {
			const srcV1 = makeReadOnlySource(join(root, "s1"), "v1");
			const srcV2 = makeReadOnlySource(join(root, "s2"), "v2");
			const dir = join(root, "pkg");
			mkdirSync(dir);

			await materializeDist(dir, (stage) => cpSync(srcV1, stage, { recursive: true, dereference: true }));
			expect(readFileSync(join(dir, "dist", "libav-opus-aac-af.mjs"), "utf8")).toBe("v1");

			await expect(
				materializeDist(dir, (stage) => {
					writeFileSync(join(stage, "partial"), "broken");
					throw new Error("boom");
				}),
			).rejects.toThrow("boom");
			expect(readFileSync(join(dir, "dist", "libav-opus-aac-af.mjs"), "utf8")).toBe("v1");
			expect(readdirSync(dir)).toEqual(["dist"]);

			await materializeDist(dir, (stage) => cpSync(srcV2, stage, { recursive: true, dereference: true }));
			expect(readFileSync(join(dir, "dist", "libav-opus-aac-af.mjs"), "utf8")).toBe("v2");
			expect(readdirSync(dir)).toEqual(["dist"]);
		} finally {
			cleanupTemp(root);
		}
	});

	test("recovers a stale lock left behind by a dead process", async () => {
		const root = mkdtempSync(join(tmpdir(), "moq-libav-build-"));
		try {
			const src = makeReadOnlySource(root, "recovered");
			const dir = join(root, "pkg");
			mkdirSync(join(dir, ".build.lock"), { recursive: true });
			// Spawn and wait on a short-lived process to get a guaranteed dead PID.
			const exited = Bun.spawnSync([process.execPath, "-e", ""]);
			writeFileSync(join(dir, ".build.lock", "pid"), `${exited.pid}\n`);

			await materializeDist(dir, (stage) => cpSync(src, stage, { recursive: true, dereference: true }));
			expect(readFileSync(join(dir, "dist", "libav-opus-aac-af.mjs"), "utf8")).toBe("recovered");
			expect(readdirSync(dir)).toEqual(["dist"]);
		} finally {
			cleanupTemp(root);
		}
	});
});
