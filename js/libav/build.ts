// Materializes dist/, the publishable @moq/libav package that the workspace resolves.
//
// With Nix, dist/ is a copy of the `moq-libav` build: a copy, since Vite refuses to serve
// /nix/store, while the `result` out-link keeps the build from being garbage collected.
// Without Nix (Windows), it is the published npm tarball of this exact version instead,
// which lags package.nix until the next release.
import {
	chmodSync,
	cpSync,
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	renameSync,
	rmSync,
	statSync,
	writeFileSync,
} from "node:fs";
import { join, relative, resolve, sep } from "node:path";

const LOCK_RETRY_MS = 25;
// Grace window before a lock directory without a pid file is treated as a crash mid-acquire.
const LOCK_NO_PID_STALE_MS = 5_000;

function isPidAlive(pid: number): boolean {
	try {
		process.kill(pid, 0);
		return true;
	} catch (error) {
		const code = (error as NodeJS.ErrnoException).code;
		// EPERM means the process exists under another user; ESRCH means it is gone.
		return code === "EPERM";
	}
}

function tryRemoveStaleLock(lockDir: string): boolean {
	let stale = false;
	const pidFile = join(lockDir, "pid");
	try {
		const raw = readFileSync(pidFile, "utf8").trim();
		const pid = Number.parseInt(raw, 10);
		stale = !Number.isInteger(pid) || pid <= 0 || !isPidAlive(pid);
	} catch (error) {
		if ((error as NodeJS.ErrnoException).code !== "ENOENT") return false;
		try {
			stale = Date.now() - statSync(lockDir).mtimeMs >= LOCK_NO_PID_STALE_MS;
		} catch {
			return false;
		}
	}
	if (!stale) return false;

	// Rename before removing so two waiters recovering a stale lock cannot delete a fresh lock.
	const claimed = `${lockDir}.stale-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`;
	try {
		renameSync(lockDir, claimed);
	} catch {
		return false;
	}
	rmSync(claimed, { recursive: true, force: true });
	return true;
}

async function acquireLock(lockDir: string): Promise<() => void> {
	for (;;) {
		try {
			mkdirSync(lockDir);
			writeFileSync(join(lockDir, "pid"), `${process.pid}\n`);
			return () => {
				rmSync(lockDir, { recursive: true, force: true });
			};
		} catch (error) {
			if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error;
			if (!tryRemoveStaleLock(lockDir)) {
				await Bun.sleep(LOCK_RETRY_MS);
			}
		}
	}
}

function makeWritable(root: string): void {
	chmodSync(root, 0o755);
	for (const entry of readdirSync(root, { recursive: true, withFileTypes: true })) {
		chmodSync(join(entry.parentPath, entry.name), entry.isDirectory() ? 0o755 : 0o644);
	}
}

function listTree(root: string): Map<string, "dir" | "file"> {
	const entries = new Map<string, "dir" | "file">();
	for (const entry of readdirSync(root, { recursive: true, withFileTypes: true })) {
		const rel = relative(root, join(entry.parentPath, entry.name));
		entries.set(rel, entry.isDirectory() ? "dir" : "file");
	}
	return entries;
}

function treesEqual(a: string, b: string): boolean {
	if (!existsSync(a) || !existsSync(b)) return false;
	const entriesA = listTree(a);
	const entriesB = listTree(b);
	if (entriesA.size !== entriesB.size) return false;
	for (const [rel, kind] of entriesA) {
		if (entriesB.get(rel) !== kind) return false;
		if (kind === "file") {
			const bufA = readFileSync(join(a, rel));
			const bufB = readFileSync(join(b, rel));
			if (!bufA.equals(bufB)) return false;
		}
	}
	return true;
}

/**
 * Populate `dist/` inside `dir` safely under concurrent invocations by serializing writers,
 * staging into a private sibling directory, and swapping only once complete and writable.
 */
export async function materializeDist(dir: string, populate: (stage: string) => Promise<void> | void): Promise<void> {
	const dist = join(dir, "dist");
	const lockDir = join(dir, ".build.lock");
	const release = await acquireLock(lockDir);
	try {
		const stage = mkdtempSync(join(dir, ".dist-stage-"));
		let moved = false;
		try {
			await populate(stage);
			makeWritable(stage);

			// Keep an identical dist/ in place so concurrent readers never see a swap window.
			if (treesEqual(stage, dist)) {
				return;
			}

			if (!existsSync(dist)) {
				renameSync(stage, dist);
				moved = true;
				return;
			}

			// Ensure any leftover read-only dist/ from an older checkout can be removed after swap.
			makeWritable(dist);
			const backup = join(dir, `.dist-old-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`);
			renameSync(dist, backup);
			try {
				renameSync(stage, dist);
				moved = true;
			} catch (error) {
				renameSync(backup, dist);
				throw error;
			}
			rmSync(backup, { recursive: true, force: true });
		} finally {
			if (!moved) {
				rmSync(stage, { recursive: true, force: true });
			}
		}
	} finally {
		release();
	}
}

async function populateFromNix(dir: string, stage: string): Promise<void> {
	const nix = Bun.spawnSync(["nix", "build", "../..#moq-libav", "--out-link", "result", "--print-out-paths"], {
		cwd: dir,
		stdio: ["inherit", "pipe", "inherit"],
	});
	if (nix.exitCode !== 0) process.exit(nix.exitCode || 1);

	const storePath = nix.stdout.toString().trim().split("\n").pop()?.trim();
	if (!storePath) {
		throw new Error("nix build returned no output path for moq-libav");
	}
	cpSync(storePath, stage, { recursive: true, dereference: true });
}

async function populateFromNpm(dir: string, stage: string): Promise<void> {
	const { name, version } = (await Bun.file(join(dir, "package.json")).json()) as { name: string; version: string };
	const url = `https://registry.npmjs.org/${name}/${version}`;

	const meta = await fetch(url);
	if (meta.status === 404) {
		throw new Error(
			`${name}@${version} is not published to npm yet, and building it needs Nix, which is not on PATH. Install on a host with Nix until that version is released.`,
		);
	}
	if (!meta.ok) throw new Error(`failed to fetch ${url}: ${meta.status} ${meta.statusText}`);
	const { tarball, integrity } = ((await meta.json()) as { dist: { tarball: string; integrity: string } }).dist;

	const response = await fetch(tarball);
	if (!response.ok) throw new Error(`failed to fetch ${tarball}: ${response.status} ${response.statusText}`);
	const bytes = new Uint8Array(await response.arrayBuffer());

	const [algorithm, expected] = integrity.split("-", 2);
	if (algorithm !== "sha512") throw new Error(`unsupported integrity for ${tarball}: ${integrity}`);
	const actual = new Bun.CryptoHasher("sha512").update(bytes).digest("base64");
	if (actual !== expected) throw new Error(`integrity mismatch for ${tarball}: expected ${expected}, got ${actual}`);

	// npm tarballs nest everything under package/.
	for (const [path, file] of await new Bun.Archive(bytes).files()) {
		const out = resolve(stage, path.replace(/^package\//, ""));
		if (!path.startsWith("package/") || !out.startsWith(stage + sep)) {
			throw new Error(`unexpected path in ${tarball}: ${path}`);
		}
		await Bun.write(out, file);
	}
	console.log(`unpacked ${name}@${version} from npm into dist/; Nix is not on PATH`);
}

if (import.meta.main) {
	const dir = import.meta.dir;
	if (Bun.which("nix")) {
		await materializeDist(dir, (stage) => populateFromNix(dir, stage));
	} else {
		await materializeDist(dir, (stage) => populateFromNpm(dir, stage));
	}
}
