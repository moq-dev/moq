// Script to build and package a workspace for distribution
// This creates a dist/ folder with the correct paths and dependencies for publishing
// Split from release.ts to allow building packages without publishing

import { createHash } from "node:crypto";
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { publint } from "publint";
import { formatMessage } from "publint/utils";
import { bundleDeclarations, workspaceDir } from "./bundled.ts";
import { checkPackageConstructors } from "./constructors.ts";
import { specifiers } from "./deps.ts";
import { validatePackageMetadata } from "./package-metadata.ts";

checkPackageConstructors(process.cwd());

console.log("✍️  Rewriting package.json...");
const pkg = JSON.parse(readFileSync("package.json", "utf8"));

if (!pkg.private) validatePackageMetadata(".");

function rewritePath(p: string, ext: string): string {
	return p.replace(/^\.\/src/, ".").replace(/\.ts(x)?$/, `.${ext}`);
}

pkg.main &&= rewritePath(pkg.main, "js");
pkg.types &&= rewritePath(pkg.types, "d.ts");

if (pkg.exports) {
	for (const key in pkg.exports) {
		const val = pkg.exports[key];
		if (typeof val === "string") {
			if (val.endsWith(".css")) {
				// CSS exports are only needed for dev-time resolution;
				// consumers inline them at build time via @import.
				// We purposely do not copy them to the dist to help catch bugs.
				delete pkg.exports[key];
			} else {
				pkg.exports[key] = {
					types: rewritePath(val, "d.ts"),
					default: rewritePath(val, "js"),
				};
			}
		} else if (typeof val === "object") {
			for (const sub in val) {
				if (typeof val[sub] === "string") {
					val[sub] = rewritePath(val[sub], sub === "types" ? "d.ts" : "js");
				}
			}
		}
	}
}

// Worklets and workers that a page whose CSP refuses blob: hosts itself; see the package's assets().
if (existsSync("dist/assets")) {
	pkg.exports["./assets/*"] = "./assets/*";
}

if (pkg.sideEffects) {
	pkg.sideEffects = pkg.sideEffects.map((p: string) => rewritePath(p, "js"));
}

if (pkg.files) {
	pkg.files = pkg.files.map((p: string) => rewritePath(p, "js"));
}

// npm normalizes bin targets to drop the leading "./" and warns when it has to.
function rewriteBin(p: string): string {
	return rewritePath(p, "js").replace(/^\.\//, "");
}

if (pkg.bin) {
	if (typeof pkg.bin === "string") {
		pkg.bin = rewriteBin(pkg.bin);
	} else if (typeof pkg.bin === "object") {
		for (const key in pkg.bin) {
			pkg.bin[key] = rewriteBin(pkg.bin[key]);
		}
	}
}

function rewriteWorkspaceDependency(dependencies?: Record<string, string>) {
	if (!dependencies) return;
	for (const [name, version] of Object.entries(dependencies)) {
		if (typeof version === "string" && version.startsWith("workspace:")) {
			// Read the actual version from the workspace package
			const workspacePkg = JSON.parse(
				readFileSync(join(workspaceDir(process.cwd(), name), "package.json"), "utf8"),
			);
			if (workspacePkg.private && !pkg.private) {
				console.error(`${pkg.name} depends on the private ${name}; bundle it from devDependencies instead`);
				process.exit(1);
			}
			dependencies[name] = `^${workspacePkg.version}`;
			console.log(`🔗 Converted ${name}: ${version} → ^${workspacePkg.version}`);
		}
	}
}

// Convert workspace dependencies to published versions
rewriteWorkspaceDependency(pkg.dependencies);
rewriteWorkspaceDependency(pkg.peerDependencies);

function files(dir: string): string[] {
	return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
		const path = join(dir, entry.name);
		return entry.isDirectory() ? files(path) : [path];
	});
}

bundleDeclarations(process.cwd(), resolve("dist"), pkg.devDependencies);

pkg.devDependencies = undefined;
pkg.scripts = undefined;

// Write the rewritten package.json
writeFileSync("dist/package.json", JSON.stringify(pkg, null, 2));

// A package that reports its own version keeps it in src/version.ts as "dev", since the
// workspace runs src/ unbuilt; the published build gets the real one.
if (existsSync("src/version.ts")) {
	console.log(`🏷️  Stamping version ${pkg.version}...`);
	const file = join("dist", "version.js");
	const body = readFileSync(file, "utf8");
	const placeholder = 'VERSION = "dev";';
	if (body.split(placeholder).length !== 2) {
		console.error(`${file} must contain exactly one \`${placeholder}\``);
		process.exit(1);
	}
	writeFileSync(file, body.replace(placeholder, `VERSION = ${JSON.stringify(pkg.version)};`));
}

// Copy static files, including the license and patent notices of any third-party code ported in,
// named like `<UPSTREAM>-LICENSE` and `<UPSTREAM>-PATENTS`.
console.log("📄 Copying README.md...");
copyFileSync("README.md", join("dist", "README.md"));
const dualLicense = (license: unknown) =>
	typeof license === "string" &&
	/(?:^|[^A-Za-z0-9])MIT(?:[^A-Za-z0-9]|$)/.test(license) &&
	/(?:^|[^A-Za-z0-9])Apache-2\.0(?:[^A-Za-z0-9]|$)/.test(license);
if (!pkg.private && dualLicense(pkg.license)) {
	for (const notice of ["LICENSE-APACHE", "LICENSE-MIT"]) {
		copyFileSync(resolve("../..", notice), join("dist", notice));
	}
}
for (const notice of readdirSync(".").filter((name) => /^[A-Z0-9]+-(LICENSE|PATENTS)$/.test(name))) {
	console.log(`📄 Copying ${notice}...`);
	copyFileSync(notice, join("dist", notice));
}

// A format change can leave both the manifest and file list intact. Reuse a successful
// import scan and publint only for byte-identical output under the same tools and rules.
const output = files("dist").sort();
const cache = resolve("../../node_modules/.cache/moq-package");
const stamp = join(cache, `${pkg.name.split("/").at(-1)}.sha256`);
const digest = createHash("sha256").update(Bun.version);
// Frozen installs also fingerprint patches and the build environment.
const install = "../../node_modules/.moq-install";
if (existsSync(install)) digest.update(readFileSync(install));
for (const path of [import.meta.path, join(import.meta.dir, "deps.ts"), "../../bun.lock", ...output]) {
	digest
		.update(path)
		.update("\0")
		.update(createHash("sha256").update(readFileSync(path)).digest());
}
const key = digest.digest("hex");
if (process.env.GITHUB_ACTIONS === "true" || !existsSync(stamp) || readFileSync(stamp, "utf8") !== key) {
	// What ships imports no @moq package it does not depend on, such as a private one left unbundled.
	const declared = new Set([
		pkg.name,
		...Object.keys(pkg.dependencies ?? {}),
		...Object.keys(pkg.peerDependencies ?? {}),
	]);
	for (const file of output) {
		if (!file.endsWith(".js") && !file.endsWith(".d.ts")) continue;
		for (const specifier of specifiers(readFileSync(file, "utf8"))) {
			const [scope, base] = specifier.split("/");
			if (scope === "@moq" && base && !declared.has(`${scope}/${base}`)) {
				console.error(`${file}: imports ${specifier}, which ${pkg.name} does not depend on`);
				process.exit(1);
			}
		}
	}

	// Lint the package to catch publishing issues
	console.log("🔍 Running publint...");
	const { messages, pkg: lintPkg } = await publint({
		pkgDir: resolve("dist"),
		level: "warning",
		pack: false,
	});

	if (messages.length > 0) {
		for (const message of messages) {
			console.error(formatMessage(message, lintPkg));
		}
		process.exit(1);
	}

	mkdirSync(cache, { recursive: true });
	const staging = `${stamp}.${process.pid}`;
	writeFileSync(staging, key);
	renameSync(staging, stamp);
}

console.log("📦 Package built successfully in dist/");
