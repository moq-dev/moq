import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import {
	chmodSync,
	closeSync,
	existsSync,
	linkSync,
	lstatSync,
	mkdtempSync,
	openSync,
	readdirSync,
	readFileSync,
	rmSync,
	statSync,
	symlinkSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { extname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { wall } from "@moq/clock";

const CLI = join(import.meta.dir, `cli${extname(fileURLToPath(import.meta.url))}`);

function run(...args: string[]) {
	const result = Bun.spawnSync(["bun", CLI, ...args]);
	expect(result.stderr.toString()).toBe("");
	expect(result.exitCode).toBe(0);
}

function mode(path: string): number {
	return statSync(path).mode & 0o777;
}

// The mode bits don't exist on Windows, where the file inherits the directory's ACL instead.
describe.skipIf(process.platform === "win32")("generate permissions", () => {
	let dir: string;

	beforeEach(() => {
		dir = mkdtempSync(join(tmpdir(), "moq-auth-cli-"));
	});

	afterEach(() => {
		rmSync(dir, { recursive: true, force: true });
	});

	test("private key is owner-only", () => {
		const key = join(dir, "private.jwk");
		run("generate", "--out", key);
		expect(mode(key)).toBe(0o600);
	});

	test("private key tightens an existing file", async () => {
		const key = join(dir, "existing.jwk");
		writeFileSync(key, "stale");
		chmodSync(key, 0o644);

		run("generate", "--out", key);
		expect(mode(key)).toBe(0o600);

		// The old contents are gone, not just hidden behind the new mode.
		expect(await Bun.file(key).text()).not.toContain("stale");
	});

	test("public key keeps default permissions", () => {
		const key = join(dir, "private.jwk");
		const pub = join(dir, "public.jwk");
		writeFileSync(pub, "");
		chmodSync(pub, 0o644);

		run("generate", "--out", key, "--algorithm", "ES256", "--public", pub);
		expect(mode(pub)).toBe(0o644);
	});
});

describe("sign", () => {
	let dir: string;
	let key: string;

	beforeEach(() => {
		dir = mkdtempSync(join(tmpdir(), "moq-auth-cli-"));
		key = join(dir, "key.jwk");
		run("generate", "--out", key);
	});

	afterEach(() => {
		rmSync(dir, { recursive: true, force: true });
	});

	function payload(...args: string[]) {
		const result = Bun.spawnSync(["bun", CLI, "sign", "--key", key, "--publish", "", ...args]);
		expect(result.exitCode).toBe(0);
		const encoded = result.stdout.toString().trim().split(".")[1];
		return JSON.parse(Buffer.from(encoded, "base64url").toString());
	}

	function exp(...args: string[]): number | undefined {
		return payload(...args).exp;
	}

	/** The `exp` `args` write, with the wall seconds bracketing the subprocess that wrote it. */
	function bracketed(...args: string[]) {
		const before = Math.floor(wall().asUnixMillis() / 1000);
		const value = exp(...args) ?? 0;
		const after = Math.floor(wall().asUnixMillis() / 1000);
		return { before, value, after };
	}

	test("writes an hour of exp by default", () => {
		const { before, value, after } = bracketed();
		expect(value).toBeGreaterThanOrEqual(before + 3600);
		expect(value).toBeLessThanOrEqual(after + 3600);
	});

	test("--ttl, --expires, and --unbounded pick the exp", () => {
		const { before, value, after } = bracketed("--ttl", "1d");
		expect(value).toBeGreaterThanOrEqual(before + 86400);
		expect(value).toBeLessThanOrEqual(after + 86400);
		expect(exp("--expires", "4102444800")).toBe(4102444800);
		expect(exp("--unbounded")).toBeUndefined();
		const conflict = Bun.spawnSync(["bun", CLI, "sign", "--key", key, "--unbounded", "--ttl", "1d"]);
		expect(conflict.exitCode).not.toBe(0);
	});

	test("preserves an issued time of zero and rejects partial timestamps", () => {
		expect(payload("--issued", "0").iat).toBe(0);
		for (const value of ["1day", "1.5", "1e2"]) {
			expect(Bun.spawnSync(["bun", CLI, "sign", "--key", key, "--issued", value]).exitCode).not.toBe(0);
		}
	});

	test("writes a jti only when --id gives one", () => {
		expect(payload()).not.toHaveProperty("jti");
		expect(payload("--id", "t-1").jti).toBe("t-1");
		const invalid = Bun.spawnSync(["bun", CLI, "sign", "--key", key, "--publish", "", "--id", "a b"]);
		expect(invalid.exitCode).not.toBe(0);
	});
});

// The same formats `moq auth generate` and `moq auth verify` write.
describe("output", () => {
	let dir: string;

	beforeEach(() => {
		dir = mkdtempSync(join(tmpdir(), "moq-auth-cli-"));
	});

	afterEach(() => {
		rmSync(dir, { recursive: true, force: true });
	});

	function stdout(...args: string[]): string {
		const result = Bun.spawnSync(["bun", CLI, ...args]);
		expect(result.stderr.toString()).toBe("");
		expect(result.exitCode).toBe(0);
		return result.stdout.toString();
	}

	test("generate writes base64url JSON with a random kid, to stdout by default", async () => {
		const printed = stdout("generate").trim();
		expect(printed).toMatch(/^[A-Za-z0-9_-]+$/);
		expect(JSON.parse(Buffer.from(printed, "base64url").toString()).kid).toMatch(/^[0-9a-f]{16}$/);

		const key = join(dir, "key.jwk");
		run("generate", "--out", key, "--id", "chosen");
		expect(JSON.parse(Buffer.from(await Bun.file(key).text(), "base64url").toString()).kid).toBe("chosen");

		// Both keys in one place would leave the private key where the public one is published.
		const shared = join(dir, "shared.jwk");
		const alias = join(dir, "alias");
		// One existing file under two names.
		const linked = join(dir, "linked.jwk");
		writeFileSync(linked, "");
		linkSync(linked, join(dir, "link.jwk"));
		const cases = [
			["--public", "-"],
			["--out", shared, "--public", shared],
			["--out", shared, "--public", join(dir, ".", "shared.jwk")],
			["--out", linked, "--public", join(dir, "link.jwk")],
		];
		// The same new file through a symlinked directory, and through a dangling symlink whose
		// target the refusal creates but whose link it keeps, since the operator made it.
		const dangling = join(dir, "dangling.jwk");
		const target = join(dir, "target.jwk");
		if (process.platform !== "win32") {
			symlinkSync(dir, alias);
			symlinkSync(target, dangling);
			cases.push(["--out", shared, "--public", join(alias, "shared.jwk")]);
			cases.push(["--out", target, "--public", dangling]);
		}
		// The same new file under a case-folded name, where the filesystem folds case.
		if (existsSync(join(dir, "LINKED.JWK"))) cases.push(["--out", join(dir, "Shared.jwk"), "--public", shared]);
		for (const args of cases) {
			const both = Bun.spawnSync(["bun", CLI, "generate", "--algorithm", "ES256", ...args]);
			expect(both.exitCode, args.join(" ")).not.toBe(0);
			expect(both.stderr.toString()).toContain("same destination");
		}
		// Stdout, where the private key goes by default, redirected into the public key's file.
		const redirected = join(dir, "redirected.jwk");
		const fd = openSync(redirected, "w");
		const into = Bun.spawnSync(["bun", CLI, "generate", "--algorithm", "ES256", "--public", redirected], {
			stdout: fd,
		});
		closeSync(fd);
		expect(into.exitCode).not.toBe(0);
		expect(into.stderr.toString()).toContain("same destination");
		expect(readFileSync(redirected, "utf-8")).toBe("");

		const left = readdirSync(dir).filter((name) => !["alias", "dangling.jwk", "target.jwk"].includes(name));
		expect(left.sort()).toEqual(["key.jwk", "link.jwk", "linked.jwk", "redirected.jwk"]);
		expect(readFileSync(linked, "utf-8")).toBe("");
		if (process.platform !== "win32") {
			expect(lstatSync(dangling).isSymbolicLink()).toBe(true);
			expect(readFileSync(target, "utf-8")).toBe("");
		}
		const symmetric = Bun.spawnSync(["bun", CLI, "generate", "--out", key, "--public", join(dir, "public.jwk")]);
		expect(symmetric.exitCode).not.toBe(0);
	});

	test("generate writes a public key into a pipe", () => {
		if (process.platform === "win32") return;
		const key = join(dir, "key.jwk");
		// Through `| cat`, since Bun's own stdout pipe is a socket that `/dev/stdout` cannot open.
		const piped = Bun.spawnSync([
			"sh",
			"-c",
			'bun "$0" generate --algorithm ES256 --out "$1" --public /dev/stdout | cat',
			CLI,
			key,
		]);
		expect(piped.stderr.toString()).toBe("");
		expect(piped.exitCode).toBe(0);
		const printed = piped.stdout.toString().trim();
		expect(JSON.parse(Buffer.from(printed, "base64url").toString()).d).toBeUndefined();
		expect(JSON.parse(Buffer.from(readFileSync(key, "utf-8"), "base64url").toString()).d).toBeDefined();
	});

	test("verify writes the verified claims as normalized JSON", () => {
		const key = join(dir, "key.jwk");
		const token = join(dir, "token.jwt");
		run("generate", "--out", key);
		writeFileSync(token, stdout("sign", "--key", key, "--publish", "room", "--subscribe", "", "--unbounded"));
		expect(stdout("verify", "--key", key, "--in", token)).toBe(
			`${JSON.stringify({ publish: ["room/**"], subscribe: ["**"] }, null, 2)}\n`,
		);
	});
});

describe("grants", () => {
	let dir: string;

	beforeEach(() => {
		dir = mkdtempSync(join(tmpdir(), "moq-auth-cli-"));
	});

	afterEach(() => {
		rmSync(dir, { recursive: true, force: true });
	});

	test("flags take prefixes alone", () => {
		const key = join(dir, "key.jwk");
		run("generate", "--out", key);
		for (const args of [
			["generate", "--out", join(dir, "scoped.jwk"), "--publish", "room/**"],
			["generate", "--out", join(dir, "scoped.jwk"), "--subscribe", "**"],
			["sign", "--key", key, "--publish", "room/**"],
			["sign", "--key", key, "--subscribe", "**"],
		]) {
			const result = Bun.spawnSync(["bun", CLI, ...args]);
			expect(result.exitCode, args.join(" ")).not.toBe(0);
			expect(result.stderr.toString(), args.join(" ")).toContain("wildcard");
		}
	});

	// TEMPORARY MIGRATION (see `readPrefix` in wire.ts): the scope a release before 0.22 reads.
	test("a key scope is written as the subtree patterns every release reads", async () => {
		const key = join(dir, "scoped.jwk");
		run("generate", "--out", key, "--root", "demo", "--publish", "room", "--subscribe", "");
		expect(JSON.parse(Buffer.from(await Bun.file(key).text(), "base64url").toString()).scope).toEqual({
			root: "demo",
			publish: ["room/**"],
			subscribe: ["**"],
		});
	});
});
