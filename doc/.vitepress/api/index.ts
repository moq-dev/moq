// Renders the JS API reference from the TSDoc in every published `@moq/*` package's source:
// one TypeDoc run over all of them, written as VitePress markdown with a sidebar.

import { createHash } from "node:crypto";
import {
	cpSync,
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	realpathSync,
	renameSync,
	rmSync,
	statSync,
	utimesSync,
	writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
	Application,
	type DeclarationReflection,
	type JSONOutput,
	normalizePath,
	type ParameterReflection,
	type ProjectReflection,
	type Reflection,
	type ReflectionGroup,
	ReflectionKind,
	ReflectionType,
	type SignatureReflection,
	type SomeType,
	type TypeDocOptions,
	TypeScript as ts,
	ValidatingFileRegistry,
} from "typedoc";
import { MarkdownPageEvent, type PluginOptions } from "typedoc-plugin-markdown";
import { dedupe } from "./dedupe";
import { fingerprints } from "./fingerprint";
import { EntrypointRouter } from "./router";
import { Sources } from "./sources";
import { finish, Theme } from "./theme";

/** What to document and where. */
export interface Reference {
	/** Directory each path below is relative to in the output, such as the repository root. */
	root: string;
	/** Package directories, each documented through its `exports`. */
	packages: string[];
	/** Output directory, replaced on every run. */
	out: string;
	/** The VitePress source directory, which sidebar links are rooted at. */
	docs: string;
}

/**
 * Render the reference, throwing on any TypeDoc warning, such as an unresolved link or an unexported type an export names.
 * With `models`, each package's fingerprint, reuse the cached model of each unchanged package and convert the
 * rest on `sources`, such as the ones the fingerprints parsed. Without, type-check every package, then convert
 * each on the files that check parsed.
 */
export async function generate(
	{ root, packages, out, docs }: Reference,
	models?: Map<string, string>,
	sources = new Sources(),
) {
	// TypeScript reports sources by real path, so compare against real paths, such as macOS's `/var` -> `/private/var`.
	root = realpathSync(root);
	packages = packages.map((dir) => realpathSync(dir));
	const plugin = (name: string) => fileURLToPath(import.meta.resolve(name));
	// typedoc-vitepress-theme declares `docsRoot` without typing it.
	const options: TypeDocOptions & PluginOptions & { docsRoot: string } = {
		entryPointStrategy: "packages",
		// Globs, so `/` separators even on Windows.
		entryPoints: packages.map(normalizePath),
		// Each package converts with these alone.
		packageOptions: {
			// `@internal` is how the workspace hides a symbol (`stripInternal`).
			excludeInternal: true,
			readme: "none",
			displayBasePath: root,
			// The site is built from main, so its source links point there without asking git.
			disableGit: true,
			sourceLinkTemplate: "https://github.com/moq-dev/moq/blob/main/{path}#L{line}",
			// TypeDoc type-checks a package's whole program before converting it, which orders the types it
			// renders, such as a union's members, by that check. `typecheck` checks programs of their own, so
			// a render that skips it, as a local one does, orders them the same.
			skipErrorChecking: true,
		},
		name: "JavaScript API",
		readme: "none",
		plugin: [
			plugin("typedoc-plugin-markdown"),
			plugin("typedoc-vitepress-theme"),
			// Platform types such as `HTMLElement` link to MDN.
			plugin("typedoc-plugin-mdn-links"),
		],
		router: "entrypoint",
		theme: "moq",
		out,
		// Inherited lib.dom comments carry raw HTML that Vue refuses to compile.
		sanitizeComments: true,
		useCustomAnchors: true,
		// A parameter or type declaration member as a heading takes VitePress's own anchor, which
		// can collide with a symbol's, such as a `sync` property and the `Sync` class.
		parametersFormat: "table",
		typeDeclarationFormat: "table",
		hideBreadcrumbs: true,
		logLevel: "Warn",
		docsRoot: docs,
	};
	const app = await Application.bootstrapWithPlugins(options);
	app.renderer.defineRouter("entrypoint", EntrypointRouter);
	app.renderer.defineTheme("moq", Theme);
	app.renderer.on(MarkdownPageEvent.END, finish);

	const dirs = new Map<string, string>();
	for (const dir of packages) dirs.set(manifest(dir).name, normalizePath(relative(root, dir)));
	app.on(Application.EVENT_PROJECT_REVIVE, (project) => {
		// Packages mode names a package's `.` entrypoint "" and the rest by subpath; name each by its import specifier.
		for (const pkg of project.children ?? []) {
			for (const entry of pkg.children ?? []) {
				if (entry.kindOf(ReflectionKind.Module))
					entry.name = entry.name ? `${pkg.name}/${entry.name}` : pkg.name;
			}
		}

		// A custom element inherits hundreds of members from `HTMLElement`, which MDN documents.
		const removed = new Set<Reflection>();
		for (const reflection of Object.values(project.reflections)) {
			const external =
				reflection.isDeclaration() && reflection.sources?.every((s) => s.fileName.includes("node_modules/"));
			if (reflection.isDeclaration() && reflection.inheritedFrom && external) {
				project.removeReflection(reflection);
				removed.add(reflection);
			}
		}
		// Removal leaves the groups built before the merge listing them.
		for (const reflection of Object.values(project.reflections)) {
			if (!reflection.isDeclaration() && !reflection.isProject()) continue;
			const keep = (children: ReflectionGroup["children"]) => children.filter((child) => !removed.has(child));
			reflection.groups = reflection.groups?.filter((group) => {
				group.children = keep(group.children);
				for (const category of group.categories ?? []) category.children = keep(category.children);
				return group.children.length > 0;
			});
		}
	});
	dedupe(app, dirs);

	// The CLI's `treatWarningsAsErrors`: a warning from conversion through rendering fails the run.
	const check = () => {
		if (app.logger.hasErrors() || app.logger.hasWarnings()) {
			throw new Error(`TypeDoc: ${app.logger.errorCount} errors and ${app.logger.warningCount} warnings`);
		}
	};
	// TypeDoc packages mode serializes each program before resolving cross-package links.
	// Keep that boundary and the original package order. Even an unchanged package can
	// acquire different links when another package adds or removes a re-export.
	if (!models) await typecheck(app, packages, sources);
	check();
	const project = await merge(app, root, packages, models, sources, check);
	if (!project) throw new Error("TypeDoc: conversion failed");
	app.validate(project);
	check();
	const missing = undocumented(project);
	if (missing.length) throw new Error(`TypeDoc: ${missing.length} undocumented:\n${missing.join("\n")}`);
	await app.generateOutputs(project);
	check();
	// Cached with the rendered API. VitePress excludes this Markdown summary from HTML routes.
	writeFileSync(join(out, "summary.md"), signatures(project));
}

/** A compact outline of the merged public model. Keep namespace paths, e.g. Track.Consumer vs Group.Consumer. */
function signatures(project: ProjectReflection): string {
	const lines = [
		"# TypeScript public signatures",
		"",
		"> Compact public classes, constructor options, and primary methods. Check exact types and overloads against the installed version.",
		"> Prefer dedicated entry points where available. Shared signatures point to where the declaration is documented.",
	];
	function describe(item: DeclarationReflection, name: string) {
		if (item.flags.isPrivate || item.flags.isProtected || item.inheritedFrom) return;
		if (item.kindOf(ReflectionKind.Namespace)) {
			// A deprecated namespace can own the declarations for its replacement entry point.
			const deprecated = item.comment?.getTag("@deprecated");
			if (deprecated) {
				const guidance = compact(deprecated.content.map((part) => part.text).join(""));
				lines.push(`// ${name} is deprecated. ${guidance}`.trimEnd());
			}
			if (item.name === "Signals" && item.children?.some((child) => child.name === "Signal")) {
				lines.push(`${name} // same exports as @moq/signals`);
				return;
			}
			for (const child of item.children ?? []) describe(child, `${name}.${child.name}`);
		} else if (item.kindOf(ReflectionKind.Class)) {
			lines.push(`class ${name}${generics(item)}${brief(item)}`);
			for (const member of (item.children ?? []).filter(callable))
				describe(member, `  ${member.flags.isStatic ? "static " : ""}${member.name}`);
		} else if (
			item.kindOf(ReflectionKind.Interface | ReflectionKind.TypeAlias) &&
			/(?:Props|Config|Options|Input|Init|Subscription|Info)$/.test(item.name)
		) {
			const fields = item.getChildrenByKind(ReflectionKind.Property).map(parameter);
			const shape = item.type ? typeName(item.type) : `{ ${fields.join("; ")} }`;
			lines.push(`type ${name}${generics(item)} = ${shape}${brief(item)}`);
		} else if (item.isReference()) {
			const target = item.getTargetReflectionDeep();
			if (
				target.kindOf(ReflectionKind.Class | ReflectionKind.SomeModule | ReflectionKind.Function) ||
				item.name.endsWith("Props")
			) {
				lines.push(`${name} // same signature as ${qualified(target, true)}`);
			}
		} else {
			// A public const can wrap an object of callable methods, such as the auth
			// Key and Claims helpers. Preserve those names in the summary.
			if (item.type instanceof ReflectionType) {
				for (const child of item.type.declaration.children ?? []) {
					if (child.signatures?.length || child.type instanceof ReflectionType)
						describe(child, `${name}.${child.name}`);
				}
			}
			// Static helpers like Connection.connect are callable properties.
			const calls =
				item.signatures ?? (item.type instanceof ReflectionType ? item.type.declaration.signatures : undefined);
			for (const call of calls ?? []) {
				const params = (call.parameters ?? []).map(parameter).join(", ");
				const isConstructor = item.kindOf(ReflectionKind.Constructor);
				const result = isConstructor ? "" : `: ${typeName(call.type)}`;
				lines.push(
					`${name}${isConstructor ? "" : generics(call)}(${params})${result}${brief(item.comment ? item : call)}`,
				);
			}
			if (!calls && item.name === "default" && item.type) lines.push(`default: ${item.type}${brief(item)}`);
		}
	}

	for (const pkg of project.children ?? []) {
		const modules = pkg.getChildrenByKind(ReflectionKind.Module);
		for (const entry of modules.length ? modules : [pkg]) {
			lines.push("", `## ${entry.name}`, "", "```ts");
			for (const child of entry.children ?? []) describe(child, child.name);
			lines.push("```");
		}
	}
	return `${lines.join("\n")}\n`;
}

function callable(item: DeclarationReflection): boolean {
	return (
		!item.flags.isPrivate &&
		!item.flags.isProtected &&
		!item.inheritedFrom &&
		(!!item.signatures?.length || item.type instanceof ReflectionType)
	);
}

function brief(item: Reflection): string {
	const text = item.comment
		?.getShortSummary(true)
		.map((part) => part.text)
		.join("")
		.replace(/\s+/g, " ")
		.trim();
	return text ? ` // ${compact(text.split(/(?<=[.!?]) /, 1)[0], 140)}` : "";
}

function qualified(item: Reflection, includeModule = false): string {
	if (item.kindOf(ReflectionKind.Module)) return includeModule ? item.name : "";
	const prefix = item.parent && !item.parent.isProject() ? qualified(item.parent, includeModule) : "";
	return prefix ? `${prefix}.${item.name}` : item.name;
}

function typeName(type?: SomeType): string {
	if (type?.type === "union") return compact(type.types.map(typeName).join(" | "));
	if (type?.type === "intersection") return compact(type.types.map(typeName).join(" & "));
	if (
		type?.type === "reflection" &&
		type.declaration.children?.every((field) => field.kindOf(ReflectionKind.Property))
	) {
		return compact(`{ ${type.declaration.children.map(parameter).join("; ")} }`);
	}
	if (type?.type !== "reference") return compact(type?.toString() ?? "unknown");
	const name = type.reflection && !type.refersToTypeParameter ? qualified(type.reflection) : type.name;
	return compact(type.typeArguments?.length ? `${name}<${type.typeArguments.map(typeName).join(", ")}>` : name);
}

function compact(value: string, limit = 180): string {
	const text = value.replace(/\s+/g, " ").trim();
	return text.length > limit ? `${text.slice(0, limit - 1)}…` : text;
}

function parameter(item: DeclarationReflection | ParameterReflection): string {
	const optional = item.flags.isOptional || (item.isParameter() && item.defaultValue !== undefined);
	return `${item.flags.isRest ? "..." : ""}${item.name}${optional ? "?" : ""}: ${typeName(item.type)}`;
}

function generics(item: DeclarationReflection | SignatureReflection): string {
	const params = item.typeParameters?.map(({ name, type, default: value }) =>
		compact(`${name}${type ? ` extends ${type}` : ""}${value ? ` = ${value}` : ""}`, 100),
	);
	return params?.length ? `<${params.join(", ")}>` : "";
}

/** Each public declaration in a package's own source without a comment, as `path:line:character name`. */
function undocumented(project: ProjectReflection): string[] {
	const documented = new Map<string, boolean>();
	for (const reflection of Object.values(project.reflections)) {
		if (!reflection.isDeclaration() || reflection.inheritedFrom || reflection.flags.isPrivate) continue;
		if (reflection.kindOf(SKIPPED)) continue;
		// A comment on any signature documents the declaration, as TypeDoc renders it there.
		const signatures = [
			...reflection.getAllSignatures(),
			...(reflection.type instanceof ReflectionType ? reflection.type.declaration.getAllSignatures() : []),
		];
		const has = reflection.hasComment() || signatures.some((signature) => signature.hasComment());
		for (const { fileName, line, character } of reflection.sources ?? []) {
			if (fileName.includes("node_modules/")) continue;
			const key = `${fileName}:${line}:${character + 1} ${reflection.name}`;
			documented.set(key, has || documented.get(key) === true);
		}
	}
	return [...documented]
		.filter(([, has]) => !has)
		.map(([key]) => key)
		.sort((a, b) => a.localeCompare(b, "en", { numeric: true }));
}

/** Kinds documented elsewhere: a module by its `@module` block, a constructor by its class, a type literal by its owner. */
const SKIPPED =
	ReflectionKind.Module | ReflectionKind.Reference | ReflectionKind.Constructor | ReflectionKind.TypeLiteral;

/**
 * Convert each package on its own, as TypeDoc's packages strategy does, then revive them as one project.
 * With `models`, reuse each package's cached model while its key matches, and cache what converts.
 */
async function merge(
	app: Application,
	root: string,
	packages: string[],
	models: Map<string, string> | undefined,
	sources: Sources,
	check: () => void,
) {
	const { options, files } = app;
	const projectRoot = normalizePath(root);
	const projects: JSONOutput.ProjectReflection[] = [];
	for (const dir of packages) {
		const key = models?.get(dir);
		const path = join(root, "node_modules/.cache/moq-models", `${manifest(dir).name}.json`);
		const cached = key && existsSync(path) ? JSON.parse(readFileSync(path, "utf8")) : undefined;
		if (cached && cached.key === key) {
			projects.push(cached.model);
			continue;
		}
		const opts = options.copyForPackage(dir);
		await opts.read(app.logger, dir);
		// As in TypeDoc's packages strategy, defer link validation until all targets exist.
		opts.setValue("validation", { invalidLink: false, unusedMergeModuleWith: false });
		// Packages share most of their files, such as `@moq/net`'s sources and the DOM library, so each is
		// parsed and bound once (patches/typedoc@0.28.20.patch).
		opts.compilerHost = (compilerOptions) => sources.host(compilerOptions);
		app.options = opts;
		app.files = new ValidatingFileRegistry(opts.getValue("basePath"));
		const project = await app.convert();
		if (!project) throw new Error(`TypeDoc: conversion failed for ${dir}`);
		app.validate(project);
		check();
		const model = app.serializer.projectToObject(project, projectRoot);
		projects.push(model);
		if (!key) continue;
		mkdirSync(dirname(path), { recursive: true });
		const temp = `${path}.${process.pid}`;
		writeFileSync(temp, JSON.stringify({ key, model }));
		renameSync(temp, path);
	}
	app.options = options;
	app.files = files;
	const result = app.deserializer.reviveProjects(options.getValue("name"), projects, {
		projectRoot,
		registry: files,
		alwaysCreateEntryPointModule: options.getValue("alwaysCreateEntryPointModule"),
	});
	app.converter.addProjectDocuments(result);
	app.trigger(Application.EVENT_PROJECT_REVIVE, result);
	return result;
}

/**
 * Type-check each package's program as TypeDoc would before converting it, logging every diagnostic.
 * A render with models skips it: each program re-checks the sources of every workspace package it
 * imports, and a local check type-checks each selected package with its own `check` script.
 */
async function typecheck(app: Application, packages: string[], sources: Sources) {
	const host = {
		getCanonicalFileName: (name: string) => name,
		getCurrentDirectory: () => process.cwd(),
		getNewLine: () => "\n",
	};
	for (const dir of packages) {
		const options = app.options.copyForPackage(dir);
		await options.read(app.logger, dir);
		const compilerOptions = options.getCompilerOptions(app.logger);
		const program = ts.createProgram({
			rootNames: options.getFileNames(),
			options: compilerOptions,
			projectReferences: options.getProjectReferences(),
			host: sources.host(compilerOptions),
		});
		// As TypeDoc's own check, any diagnostic fails the render.
		for (const diagnostic of ts.getPreEmitDiagnostics(program)) {
			const text = ts.formatDiagnosticsWithColorAndContext([diagnostic], host);
			if (diagnostic.category === ts.DiagnosticCategory.Error) app.logger.error(text);
			else app.logger.warn(text);
		}
	}
}

interface Manifest {
	name: string;
	workspaces?: string[];
	scripts?: Record<string, string>;
	devDependencies?: Record<string, string>;
}

function manifest(dir: string): Manifest {
	return JSON.parse(readFileSync(join(dir, "package.json"), "utf8"));
}

if (import.meta.main) {
	const here = dirname(fileURLToPath(import.meta.url));
	const root = resolve(here, "../../..");
	// Every published package, which this workspace must declare so changing one checks the site.
	const published = new Map<string, string>();
	for (const dir of manifest(root).workspaces ?? []) {
		const pkg = manifest(join(root, dir));
		if (pkg.name.startsWith("@moq/") && pkg.scripts?.release) published.set(pkg.name, join(root, dir));
	}
	const declared = Object.keys(manifest(here).devDependencies ?? {}).filter((name) => name.startsWith("@moq/"));
	const missing = [...published.keys()].filter((name) => !declared.includes(name));
	const extra = declared.filter((name) => !published.has(name));
	if (missing.length || extra.length) {
		throw new Error(
			`${here}/package.json must declare exactly the published packages: missing [${missing}], extra [${extra}]`,
		);
	}
	const out = join(here, "../../lib/js/api");
	const reference = { root, packages: [...published.values()], out, docs: join(here, "../..") };
	await local(reference, here);
}

async function local(reference: Reference, here: string) {
	const { root, out, packages } = reference;
	// Shared by every checkout on the machine, so a fresh worktree reuses what another rendered.
	const cache = join(process.env.XDG_CACHE_HOME || join(homedir(), ".cache"), "moq/api-reference");
	// The fingerprints parse every package's files, which the conversions of changed ones reuse.
	const sources = new Sources();
	const keys = fingerprints(
		reference,
		[here, join(root, "bun.lock"), join(root, "patches"), join(root, "flake.nix"), join(root, "flake.lock")],
		sources,
	);
	const entry = join(
		cache,
		createHash("sha256")
			.update([...keys.values()].join(""))
			.digest("hex"),
	);
	if (existsSync(entry)) {
		// The modification time orders entries by last use for pruning.
		const now = new Date();
		utimesSync(entry, now, now);
		rmSync(out, { recursive: true, force: true });
		cpSync(entry, out, { recursive: true });
		console.log(`API reference: inputs unchanged, reusing ${entry}`);
	} else {
		const started = performance.now();
		await generate(reference, keys, sources);
		console.log(
			`API reference: ${packages.length} packages in ${((performance.now() - started) / 1000).toFixed(1)}s`,
		);
		// Staged then renamed, so a concurrent reader never sees a partial entry.
		mkdirSync(cache, { recursive: true });
		const staging = mkdtempSync(join(cache, ".staging-"));
		cpSync(out, staging, { recursive: true });
		try {
			renameSync(staging, entry);
		} catch (error) {
			// Another checkout stored the same inputs first.
			if (!existsSync(entry)) throw error;
			rmSync(staging, { recursive: true });
		}
		// Each entry is about 1.3 MB; keep enough for every worktree a busy machine has open,
		// tolerating another checkout pruning the same entries.
		const entries = readdirSync(cache)
			.map((name) => ({ path: join(cache, name), used: statSync(join(cache, name), { throwIfNoEntry: false }) }))
			.sort((a, b) => (b.used?.mtimeMs ?? 0) - (a.used?.mtimeMs ?? 0));
		for (const { path } of entries.slice(32)) rmSync(path, { recursive: true, force: true });
	}
}
