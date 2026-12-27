// Materializes dist/, the publishable @moq/libav package that the workspace resolves.
//
// With Nix, dist/ is a copy of the `moq-libav` build: a copy, since Vite refuses to serve
// /nix/store, while the `result` out-link keeps the build from being garbage collected.
// Without Nix (Windows), it is the published npm tarball of this exact version instead,
// which lags package.nix until the next release.
//
// Concurrent builds in one checkout take turns under a lock, and each stages under the root .tmp/
// before swapping into dist/, so readers never see a partial or read-only dist/.
import { cpSync, mkdirSync, realpathSync } from "node:fs";
import { join, resolve, sep } from "node:path";
import { validatePackageMetadata } from "../common/package-metadata.ts";
import { install, lock } from "./stage.ts";

const dir = import.meta.dir;
const tmp = join(dir, "..", "..", ".tmp");
mkdirSync(tmp, { recursive: true });

const release = await lock(join(tmp, "libav-build.lock"));
try {
	process.exitCode = await build();
} finally {
	await release();
}

// Returns the process exit code, nonzero when `nix build` failed.
async function build(): Promise<number> {
	validatePackageMetadata(dir);
	const dist = join(dir, "dist");
	const entry = "libav-opus-aac-af.mjs";

	if (Bun.which("nix")) {
		const nix = Bun.spawnSync(["nix", "build", "../..#moq-libav", "--out-link", "result"], {
			cwd: dir,
			stdio: ["inherit", "inherit", "inherit"],
		});
		if (nix.exitCode !== 0) return nix.exitCode || 1;

		const result = realpathSync(join(dir, "result"));
		await install({
			dist,
			tmp,
			key: result,
			entry,
			populate: async (stage) => cpSync(result, stage, { recursive: true, dereference: true }),
		});
		validatePackageMetadata(dist);
		return 0;
	}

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

	const changed = await install({
		dist,
		tmp,
		key: integrity,
		entry,
		populate: async (stage) => {
			const response = await fetch(tarball);
			if (!response.ok) throw new Error(`failed to fetch ${tarball}: ${response.status} ${response.statusText}`);
			const bytes = new Uint8Array(await response.arrayBuffer());

			const [algorithm, expected] = integrity.split("-", 2);
			if (algorithm !== "sha512") throw new Error(`unsupported integrity for ${tarball}: ${integrity}`);
			const actual = new Bun.CryptoHasher("sha512").update(bytes).digest("base64");
			if (actual !== expected) {
				throw new Error(`integrity mismatch for ${tarball}: expected ${expected}, got ${actual}`);
			}

			// npm tarballs nest everything under package/.
			for (const [path, file] of await new Bun.Archive(bytes).files()) {
				const out = resolve(stage, path.replace(/^package\//, ""));
				if (!path.startsWith("package/") || !out.startsWith(stage + sep)) {
					throw new Error(`unexpected path in ${tarball}: ${path}`);
				}
				await Bun.write(out, file);
			}
		},
	});
	if (changed) console.log(`unpacked ${name}@${version} from npm into dist/; Nix is not on PATH`);
	return 0;
}
