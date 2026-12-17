// Serializes builds sharing a checkout and swaps a finished stage into dist/ so readers never see a partial copy.
import {
	chmodSync,
	existsSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	renameSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { join } from "node:path";

// The child holds the flock until our end of its stdin closes, which the OS does when we exit or crash.
const HOLDER = `
import fcntl, sys
lock = open(sys.argv[1], "ab")
try:
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    print("waiting for another @moq/libav build", file=sys.stderr, flush=True)
    fcntl.flock(lock, fcntl.LOCK_EX)
print("locked", flush=True)
sys.stdin.read()
`;

/** Blocks until this process exclusively holds the file lock at `path`, returning its release; a no-op on Windows. */
export async function lock(path: string, onWait?: () => void): Promise<() => Promise<void>> {
	// Native Windows runs recipes sequentially, as sh/js/install.py assumes.
	if (process.platform === "win32") return async () => {};

	const holder = Bun.spawn(["python3", "-c", HOLDER, path], { stdin: "pipe", stdout: "pipe", stderr: "pipe" });
	void (async () => {
		for await (const chunk of holder.stderr) {
			process.stderr.write(chunk);
			onWait?.();
		}
	})();

	const reader = holder.stdout.getReader();
	const { value } = await reader.read();
	reader.releaseLock();
	if (new TextDecoder().decode(value).trim() !== "locked") {
		holder.kill();
		throw new Error(`failed to lock ${path}: holder exited with ${await holder.exited}`);
	}

	return async () => {
		await holder.stdin.end();
		await holder.exited;
	};
}

export interface Install {
	/** The finished package directory, replaced only as a whole. */
	dist: string;
	/** A directory on dist's filesystem for stage, backup, and stamp files. */
	tmp: string;
	/** Identifies the source; a dist/ installed from the same key that still has `entry` is left untouched. */
	key: string;
	/** The file, relative to dist/, whose presence marks it as populated. */
	entry: string;
	/** Writes the package into the empty `stage` directory. */
	populate: (stage: string) => Promise<void>;
}

/** Installs `key` into `dist` unless it is already there, returning whether dist/ changed. Call under `lock`. */
export async function install({ dist, tmp, key, entry, populate }: Install): Promise<boolean> {
	const stamp = join(tmp, "libav-source");
	if (existsSync(stamp) && readFileSync(stamp, "utf8") === key && existsSync(join(dist, entry))) {
		return false;
	}

	const stage = mkdtempSync(join(tmp, "libav-stage-"));
	try {
		await populate(stage);
		writable(stage);
		// Drop the stamp first so a crash mid-swap can't leave it naming a dist/ it doesn't describe.
		rmSync(stamp, { force: true });
		swap(stage, dist, tmp);
		writeFileSync(stamp, key);
	} finally {
		// A copy interrupted before writable() keeps read-only directories that rmSync can't empty.
		if (existsSync(stage)) {
			writable(stage);
			rmSync(stage, { recursive: true, force: true });
		}
	}
	return true;
}

// Copies out of the Nix store are read-only, which the next swap couldn't remove.
function writable(dir: string) {
	chmodSync(dir, 0o755);
	for (const entry of readdirSync(dir, { recursive: true, withFileTypes: true })) {
		chmodSync(join(entry.parentPath, entry.name), entry.isDirectory() ? 0o755 : 0o644);
	}
}

// Two renames bound the window without dist/ to an instant, restoring the old one if the second fails.
function swap(stage: string, dist: string, tmp: string) {
	if (!existsSync(dist)) {
		renameSync(stage, dist);
		return;
	}

	const backup = mkdtempSync(join(tmp, "libav-old-"));
	const old = join(backup, "dist");
	renameSync(dist, old);
	try {
		renameSync(stage, dist);
	} catch (err) {
		renameSync(old, dist);
		rmSync(backup, { recursive: true, force: true });
		throw err;
	}
	rmSync(backup, { recursive: true, force: true });
}
