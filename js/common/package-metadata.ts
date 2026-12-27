import { readFileSync } from "node:fs";
import { join } from "node:path";

export function validatePackageMetadata(directory: string): void {
	const pkg = JSON.parse(readFileSync(join(directory, "package.json"), "utf8"));
	if (pkg.private) return;

	const readme = readFileSync(join(directory, "README.md"), "utf8");
	for (const field of ["keywords", "homepage", "bugs"] as const) {
		const value = pkg[field];
		if (
			(Array.isArray(value) && value.length === 0) ||
			(typeof value === "string" && !value.trim()) ||
			value == null
		) {
			throw new Error(`${pkg.name} must declare non-empty ${field}`);
		}
	}
	if (!/\S/.test(readme)) throw new Error(`${pkg.name} must include a non-empty README.md`);
	const relative = /\]\(\s*(?!https?:\/\/|mailto:|#|<)[^)]+\)/;
	if (relative.test(readme)) throw new Error(`${pkg.name} README.md contains a relative Markdown link`);
	if (/<img\b[^>]*\bsrc=["']https?:\/\/github\.com\/[^"']*\/blob\//i.test(readme)) {
		throw new Error(`${pkg.name} README.md contains a GitHub blob image URL`);
	}
}
