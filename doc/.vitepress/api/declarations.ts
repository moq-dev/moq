// Local site checks only need declarations reachable through a published entrypoint.
// Keep the original text (including TSDoc), following aliases and namespace re-exports.
import { createHash } from "node:crypto";
import { readdirSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { TypeScript as ts } from "typedoc";

/** Hash the public declaration graph of a built workspace package. */
export function declarations(dist: string) {
	const manifest = JSON.parse(readFileSync(join(dist, "package.json"), "utf8"));
	const files = readdirSync(dist, { recursive: true, encoding: "utf8" })
		.filter((name) => name.endsWith(".d.ts"))
		.sort()
		.map((name) => resolve(dist, name));
	// All local declarations are roots. External packages have their own keys.
	const program = ts.createProgram(files, {
		noLib: true,
		types: [],
		noResolve: true,
		moduleResolution: ts.ModuleResolutionKind.Bundler,
	});
	const checker = program.getTypeChecker();
	const seen = new Set<ts.Symbol>();
	const statements = new Set<ts.Statement>();
	function visit(symbol: ts.Symbol | undefined) {
		if (!symbol || seen.has(symbol)) return;
		seen.add(symbol);
		if (symbol.flags & ts.SymbolFlags.Alias) visit(checker.getAliasedSymbol(symbol));
		for (const declaration of symbol.declarations ?? []) {
			if (ts.isSourceFile(declaration)) {
				for (const child of checker.getExportsOfModule(symbol)) visit(child);
				continue;
			}
			let node: ts.Node = declaration;
			while (node.parent && !ts.isSourceFile(node.parent)) node = node.parent;
			if (ts.isStatement(node)) include(node);
		}
	}
	function include(statement: ts.Statement) {
		if (statements.has(statement)) return;
		statements.add(statement);
		// Qualified references use only the named member. A bare namespace
		// (e.g. typeof import("./module")) exposes all of its exports.
		function walk(node: ts.Node) {
			if (ts.isQualifiedName(node) || ts.isPropertyAccessExpression(node)) {
				visit(checker.getSymbolAtLocation(node));
				return;
			}
			if (ts.isIdentifier(node) || ts.isImportTypeNode(node)) visit(checker.getSymbolAtLocation(node));
			ts.forEachChild(node, walk);
		}
		if (!ts.isImportDeclaration(statement) && !ts.isExportDeclaration(statement)) walk(statement);
	}
	// Bundled assets are exported as string globs alongside the typed entrypoints.
	const targets = Object.values<string | { types?: string }>(manifest.exports ?? {}).filter(
		(target) => typeof target !== "string",
	);
	if (!targets.length) throw new Error(`Missing exports in ${dist}/package.json`);
	for (const target of targets) {
		if (!target.types) throw new Error(`Missing declaration target in ${dist}/package.json`);
		const source = program.getSourceFile(resolve(dist, target.types));
		const symbol = source && checker.getSymbolAtLocation(source);
		if (!symbol) throw new Error(`Missing declaration entrypoint: ${dist}/${target.types}`);
		visit(symbol);
	}
	const hash = createHash("sha256");
	for (const file of program.getSourceFiles()) {
		hash.update(`${file.fileName}\0`);
		for (const statement of file.statements) {
			if (
				statements.has(statement) ||
				ts.isImportDeclaration(statement) ||
				ts.isExportDeclaration(statement) ||
				ts.isModuleDeclaration(statement)
			)
				hash.update(`${statement.getFullText(file)}\0`);
		}
	}
	return hash.digest("hex");
}

if (import.meta.main) for (const dir of process.argv.slice(2)) console.log(declarations(dir));
