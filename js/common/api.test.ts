import { afterEach, expect, test } from "bun:test";
import {
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	realpathSync,
	rmSync,
	symlinkSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { baseline, cached, checkReports } from "./api.ts";
import { bundleDeclarations } from "./bundled.ts";

const directories: string[] = [];
const previousMode = process.env.MOQ_API_REPORT;

afterEach(() => {
	for (const directory of directories.splice(0)) rmSync(directory, { recursive: true, force: true });
	if (previousMode === undefined) delete process.env.MOQ_API_REPORT;
	else process.env.MOQ_API_REPORT = previousMode;
});

function fixture(files: Record<string, string>, manifest: Record<string, unknown> = {}): string {
	const directory = mkdtempSync(join(tmpdir(), "moq-api-test-"));
	directories.push(directory);
	const all: Record<string, string> = {
		"dist/package.json": JSON.stringify({
			name: "@moq/example",
			version: "0.0.0",
			exports: { ".": { types: "./index.d.ts" } },
			...manifest,
		}),
		...files,
	};
	for (const [path, body] of Object.entries(all)) {
		mkdirSync(dirname(join(directory, path)), { recursive: true });
		writeFileSync(join(directory, path), body);
	}
	process.env.MOQ_API_REPORT = "update";
	return directory;
}

/** The declarations in a report, without its heading and fence. */
function report(directory: string, file = "index.api.md"): string {
	return (
		readFileSync(join(directory, "api", file), "utf8")
			.split("```ts\n")[1]
			?.split("```")[0] ?? ""
	);
}

// A dependency named `dep`, installed beside the package and declared by it.
const dep = {
	"node_modules/dep/package.json": JSON.stringify({
		name: "dep",
		version: "0.0.0",
		exports: { ".": { types: "./index.d.ts" } },
	}),
	"node_modules/dep/index.d.ts": "/** A value. */\nexport interface Value {\n\tvalue: string;\n}\n",
};

test("a report spells each declaration as TypeScript, one member per line", async () => {
	const directory = fixture({
		"dist/index.d.ts": `/** Make a value. */
export declare const Value: ((text: string) => Value) & {
	readonly zero: Value;
};
/** A value. */
export type Value = string | (() => string)[];
/** Reads values. */
export declare class Reader<T extends Value = Value> {
	/** Read one. */
	read(options?: { signal?: AbortSignal }): Promise<T>;
	/** Start reading. */
	constructor(source: Value);
	/** How many were read. */
	get count(): number;
	/** Read each, in turn. */
	[Symbol.asyncIterator](): AsyncIterator<T>;
}
declare const _default: Reader;
export default _default;
`,
	});
	await checkReports(directory);
	expect(report(directory)).toBe(`export class Reader<T extends Value = Value> {
	constructor(source: Value);
	[Symbol.asyncIterator](): AsyncIterator<T>;
	get count(): number;
	read(options?: {
		signal?: AbortSignal;
	}): Promise<T>;
}

export const Value: ((text: string) => Value) & {
	readonly zero: Value;
};

export type Value = (() => string)[] | string;

declare const _default: Reader;
export default _default;
`);
});

test("a signature cannot depend on a declaration no entrypoint exports", async () => {
	const directory = fixture({
		"dist/index.d.ts": `export { read } from "./access";\n`,
		"dist/access.d.ts": `/** Input to a read. */
export interface AccessInput {
	/** The path to read. */
	path: string;
}
/** Read a value. */
export declare function read(input: AccessInput): string;
`,
	});
	await expect(checkReports(directory)).rejects.toThrow("AccessInput, used by read, is not exported");
});

test("a signature may use a declaration another entrypoint exports, or an alias re-exports", async () => {
	const directory = fixture(
		{
			"dist/index.d.ts": `export { type AccessInput } from "./access";\n`,
			"dist/access.d.ts": `/** Options for a read. */
interface Options {
	/** Whether to wait. */
	wait: boolean;
}
/** Options for a read. @reexport */
export type ReadOptions = Options;
/** Input to a read. */
export interface AccessInput {
	/** The path to read. */
	path: string;
}
/** Reads values. */
export declare class Reader {
	/** Read a value. */
	read(input: AccessInput, options: Options): string;
	/** Read a value without waiting. */
	peek(options: ReadOptions): string;
}
`,
			"dist/reader.d.ts": `export { Reader, type ReadOptions } from "./access";\n`,
		},
		{ exports: { ".": { types: "./index.d.ts" }, "./reader": { types: "./reader.d.ts" } } },
	);
	await checkReports(directory);
	expect(report(directory, "reader.api.md")).toBe(`import { AccessInput } from "@moq/example";

export interface ReadOptions {
	wait: boolean;
}

export class Reader {
	constructor();
	peek(options: ReadOptions): string;
	read(input: AccessInput, options: ReadOptions): string;
}
`);
});

test("a subpath re-exporting a namespace member imports its qualifier", async () => {
	const directory = fixture(
		{
			"dist/index.d.ts": `/** @primaryExport */
export * as Audio from "./audio";`,
			"dist/audio.d.ts": "export declare class Decoder {}",
			"dist/sub.d.ts": 'export * from "./audio";',
		},
		{ exports: { ".": { types: "./index.d.ts" }, "./sub": { types: "./sub.d.ts" } } },
	);
	await checkReports(directory);
	expect(report(directory, "sub.api.md")).toBe(`import { Audio } from "@moq/example";

export import Decoder = Audio.Decoder;
`);
});

test("each namespace an entrypoint declares has a report of its own", async () => {
	const directory = fixture(
		{
			...dep,
			"dist/index.d.ts": `export * as Dep from "dep";
export * as Track from "./track";
import type { Value } from "dep";
import type { Track } from "./track";
/** Reads values. */
export declare class Reader {
	/** The track. */
	track: Track;
}
export declare namespace Reader {
	/** Options for a read. */
	interface Options {
		/** Where to start. */
		from: Value;
	}
}
`,
			"dist/track.d.ts": `/** A track. */
export interface Track {
	/** Its name. */
	name: string;
}
`,
			"dist/sub.d.ts": `export * as Track from "./track";\n`,
		},
		{
			dependencies: { dep: "^0.0.0" },
			exports: { ".": { types: "./index.d.ts" }, "./sub": { types: "./sub.d.ts" } },
		},
	);
	// A report no declaration backs anymore is removed.
	mkdirSync(join(directory, "api"));
	writeFileSync(join(directory, "api/index.Gone.api.md"), "stale\n");
	await checkReports(directory);
	expect(readdirSync(join(directory, "api")).sort()).toEqual([
		"index.Reader.api.md",
		"index.Track.api.md",
		"index.api.md",
		"sub.api.md",
	]);
	// Another entrypoint only names the namespace it re-exports.
	expect(report(directory, "sub.api.md")).toBe(`export { Track } from "@moq/example";\n`);

	// A class merged with a namespace stays with the entrypoint, as does another package's namespace.
	expect(report(directory)).toBe(`export * as Dep from "dep";

export class Reader {
	constructor();
	track: Track.Track;
}
`);
	expect(readFileSync(join(directory, "api/index.Reader.api.md"), "utf8")).toBe(`# \`@moq/example\` \`Reader\`

\`\`\`ts
import { Value } from "dep";

export namespace Reader {
	export interface Options {
		from: Value;
	}
}
\`\`\`
`);

	// Changing one namespace makes its report alone stale.
	process.env.MOQ_API_REPORT = "check";
	expect(await checkReports(directory)).toEqual([]);
	writeFileSync(
		join(directory, "dist/track.d.ts"),
		"/** A track. */\nexport interface Track {\n\t/** Its name. */\n\tname: number;\n}\n",
	);
	expect(await checkReports(directory)).toEqual([join(directory, "api/index.Track.api.md")]);
	writeFileSync(join(directory, "api/index.Gone.api.md"), "stale\n");
	expect(await checkReports(directory)).toContain(join(directory, "api/index.Gone.api.md"));
});

test("a baseline has the same reports as a check of the same declarations", async () => {
	const declarations = `/** Reads values. */
export declare class Reader {
	/** Its options. */
	options: Reader.Options;
}
export declare namespace Reader {
	/** Options for a read. */
	interface Options {
		/** Where to start. */
		from: number;
	}
}
`;
	const manifest = JSON.stringify({
		name: "@moq/example",
		version: "0.0.0",
		exports: { ".": { types: "./index.d.ts" } },
		scripts: { release: "release" },
	});
	// A checkout from before reports were split by namespace, whose own reports the baseline never reads.
	const checkout = fixture({
		"js/example/package.json": manifest,
		"js/example/index.d.ts": declarations,
		"js/example/api/index.api.md": "one report\n",
	});
	await baseline(checkout, join(checkout, "out"));
	const current = fixture({ "dist/package.json": manifest, "dist/index.d.ts": declarations });
	await checkReports(current);

	const read = (folder: string) =>
		Object.fromEntries(
			readdirSync(folder)
				.sort()
				.map((file) => [file, readFileSync(join(folder, file), "utf8")]),
		);
	const rendered = read(join(checkout, "out/@moq/example"));
	expect(Object.keys(rendered)).toEqual(["index.Reader.api.md", "index.api.md"]);
	expect(rendered).toEqual(read(join(current, "api")));
});

test("namespaces that differ only by case fail, since a filesystem may not tell their reports apart", async () => {
	const directory = fixture({
		"dist/index.d.ts": `export * as Track from "./track";\nexport * as track from "./other";\n`,
		"dist/track.d.ts": "/** A name. */\nexport type Name = string;\n",
		"dist/other.d.ts": "/** A name. */\nexport type Name = number;\n",
	});
	await expect(checkReports(directory)).rejects.toThrow("two reports named");
});

test("another package's declarations are reported as the re-export that brings them", async () => {
	const directory = fixture(
		{
			...dep,
			"dist/index.d.ts": `export * as Dep from "dep";\nexport { type Value as Thing } from "dep";\n`,
		},
		{ dependencies: { dep: "^0.0.0" } },
	);
	await checkReports(directory);
	expect(report(directory)).toBe(`export * as Dep from "dep";

export { Value as Thing } from "dep";
`);
});

test("a reference names its declaration by where its package exports it", async () => {
	const directory = fixture(
		{
			"node_modules/dep/package.json": JSON.stringify({
				name: "dep",
				version: "0.0.0",
				exports: { ".": { types: "./index.d.ts" } },
			}),
			"node_modules/dep/index.d.ts": `export * as Audio from "./audio";\nexport * as Video from "./video";\n`,
			"node_modules/dep/audio.d.ts": "export interface Decoder {\n\trate: number;\n}\n",
			"node_modules/dep/video.d.ts": "export interface Decoder {\n\tframe: number;\n}\n",
			"dist/index.d.ts": `import type { Audio as A, Video } from "dep";
/** An audio track. */
export interface Audio {
	/** Decodes it. */
	decoder: A.Decoder;
}
/** A member. */
export interface Member {
	/** Its audio. */
	audio: A.Decoder;
	/** Its video. */
	video: Video.Decoder;
}
`,
		},
		{ dependencies: { dep: "^0.0.0" } },
	);
	await checkReports(directory);
	// \`Audio\` is declared here too, so the other one cannot be imported by that name.
	expect(report(directory)).toBe(`import { Video } from "dep";

export interface Audio {
	decoder: import("dep").Audio.Decoder;
}

export interface Member {
	audio: import("dep").Audio.Decoder;
	video: Video.Decoder;
}
`);
});

test("re-exporting a dependency leaves references to its declarations unchanged", async () => {
	// `dep` publishes `Probe` only through a nested `@reexport` alias of an unexported interface.
	const files = {
		...dep,
		"node_modules/dep/index.d.ts":
			'/** A value. */\nexport interface Value {\n\tvalue: string;\n}\nexport * as Conn from "./conn";\n',
		"node_modules/dep/conn.d.ts": `import type { Probe as ProbeType } from "./probe";
/** A connection. */
export declare namespace Connection {
	/** Its probe. @reexport */
	type Probe = ProbeType;
}
`,
		"node_modules/dep/probe.d.ts": "/** A probe. */\nexport interface Probe {\n\trate: number;\n}\n",
	};
	const signature = `import type { Conn, Value } from "dep";
/** Reads it. */
export declare function read(value: Value, probe: Conn.Connection.Probe): void;
`;
	const render = async (reexports: string) => {
		const directory = fixture(
			{ ...files, "dist/index.d.ts": `${reexports}${signature}` },
			{ dependencies: { dep: "^0.0.0" } },
		);
		await checkReports(directory);
		return report(directory);
	};
	const before = await render("");
	expect(before).toBe(`import { Conn } from "dep";
import { Value } from "dep";

export function read(value: Value, probe: Conn.Connection.Probe): void;
`);
	expect(await render(`export * as Dep from "dep";\n`)).toBe(`import { Conn } from "dep";
import { Value } from "dep";

export * as Dep from "dep";

export function read(value: Value, probe: Conn.Connection.Probe): void;
`);
	expect(await render(`export type { Value } from "dep";\n`)).toBe(`import { Conn } from "dep";
import { Value } from "dep";

export { Value } from "dep";

export function read(value: Value, probe: Conn.Connection.Probe): void;
`);
});

test("a type is reported as written, not as the checker restates it", async () => {
	const directory = fixture({
		"dist/index.d.ts": `/** Reads every value. */
export declare function all<S extends readonly unknown[]>(values: [...S]): { [K in keyof S]: S[K] | undefined };
/** A value and its fallback. */
export interface Pair<T> {
	/** Both, in order. */
	both: [...T[], T];
}
/** Pairs of strings, as the compiler writes an inferred type. */
export declare const strings: import("./index").Pair<string>[];
`,
	});
	await checkReports(directory);
	expect(report(directory)).toBe(`export interface Pair<T> {
	both: [...T[], T];
}

export function all<S extends readonly unknown[]>(values: [...S]): { [K in keyof S]: S[K] | undefined };

export const strings: Pair<string>[];
`);
});

test("an optional member keeps an `undefined` it writes, which exactOptionalPropertyTypes tells apart", async () => {
	const directory = fixture({
		"dist/index.d.ts": `/** Options. */
export declare const options: {
	one?: number | undefined;
	two?: (string | number | undefined);
	three?: (undefined) | number;
	inner?: undefined | {
		bare?: number;
		deeper?: { last?: boolean | undefined };
	};
};
`,
	});
	await checkReports(directory);
	expect(report(directory)).toBe(`export const options: {
	inner?: undefined | {
		bare?: number;
		deeper?: {
			last?: boolean | undefined;
		};
	};
	one?: number | undefined;
	three?: number | undefined;
	two?: number | string | undefined;
};
`);
});

test("an interface reports its own index signatures, not inherited ones", async () => {
	const directory = fixture({
		"dist/index.d.ts": `/** A nested list. */
export interface List extends Array<string | List> {}
/** Counts by name. */
export interface Counts {
	/** One count. */
	[name: string]: number;
}
`,
	});
	await checkReports(directory);
	expect(report(directory)).toBe(`export interface Counts {
	[name: string]: number;
}

export interface List extends Array<List | string> {}
`);
});

test("a union sorts its members, an object variant by its shared discriminator, then by text", async () => {
	const directory = fixture({
		"dist/index.d.ts": `/** A state. */
export type State = { discontinuity?: boolean; kind: "group" } | { kind: "gap" };
/** Variants sharing a discriminator, one with another literal. */
export type Tie = { a: "x"; kind: "c"; y: string } | { kind: "c"; x: number } | { kind: "b" };
/** A name. */
export type Name = "show" | "details";
/** A function beside tagged variants. */
export type Mixed = (() => void) | { kind: "b"; a?: number } | { kind: "a" };
`,
	});
	await checkReports(directory);
	expect(report(directory)).toBe(`export type Mixed = (() => void) | {
	kind: "a";
} | {
	a?: number;
	kind: "b";
};

export type Name = "details" | "show";

export type State = {
	kind: "gap";
} | {
	discontinuity?: boolean;
	kind: "group";
};

export type Tie = {
	kind: "b";
} | {
	a: "x";
	kind: "c";
	y: string;
} | {
	kind: "c";
	x: number;
};
`);
});

test("a deeply nested type is reported in full", async () => {
	// Past TypeDoc's default limit of 10 levels, and deep enough that converting a level's type more
	// than once, doubling the work per level, would outlast the test's deadline.
	const depth = 15;
	const type = `${"{ a: ".repeat(depth)}number${" }".repeat(depth)}`;
	const directory = fixture({ "dist/index.d.ts": `/** A nested value. */\nexport declare const nested: ${type};\n` });
	await checkReports(directory);
	expect(report(directory)).toContain(`${"\t".repeat(depth)}a: number;`);
});

test("a reference is spelled so it resolves where it is written", async () => {
	const directory = fixture({
		"dist/hop.d.ts": `/** A cost. */
export type Cost = bigint;
/** Costs. */
export declare const Cost: { zero: bigint };
`,
		"dist/rendition.d.ts": `/** A rendition. */
export declare class Rendition<T> {
	/** Its value. */
	value: T;
}
`,
		"dist/session.d.ts": `/** A session. */
export default class {
	/** Accept one. */
	static accept(cost: Cost): Session;
}
import type { Cost } from "./hop";
import type Session from "./session";
`,
		"dist/shape.d.ts": `/** A shape. */
export interface Shape {
	/** Its area. */
	area: number;
}
`,
		"dist/index.d.ts": `import { Rendition as Base } from "./rendition";
import Session from "./session";
import { Shape as Outer } from "./shape";
export type { Cost } from "./hop";
export { Rendition } from "./rendition";
export { Shape } from "./shape";
export default Session;
/** Audio. */
export declare namespace Audio {
	/** An audio rendition. */
	type Rendition = Base<string>;
	/** Audio, which is no namespace to hide this one. */
	type Audio = File[];
	/** An audio file. */
	interface File {
		/** The global one. */
		file: globalThis.File;
	}
	/** An audio shape. */
	class Shape implements Outer {
		/** Its area. */
		area: number;
	}
	/** A name the alias for the outer shape must not take. */
	interface Shape_1 {
		/** Another member. */
		different: string;
	}
}
`,
	});
	await checkReports(directory);
	expect(report(directory, "index.Audio.api.md")).toBe(`import { Shape as Shape_2 } from "@moq/example";

export namespace Audio {
	export type Audio = Audio.File[];
	export interface File {
		file: globalThis.File;
	}
	export type Rendition = import("@moq/example").Rendition<string>;
	export class Shape implements Shape_2 {
		constructor();
		area: number;
	}
	export interface Shape_1 {
		different: string;
	}
}
`);
	expect(report(directory)).toBe(`export type Cost = bigint;

export class Rendition<T> {
	constructor();
	value: T;
}

export interface Shape {
	area: number;
}

export default class {
	constructor();
	static accept(cost: Cost): import("@moq/example").default;
}
`);
});

test("a declaration resolves types from declared dependencies only", async () => {
	const files = {
		...dep,
		"dist/index.d.ts": `import type { Value } from "dep";\n/** Read a value. */\nexport declare function read(): Value;\n`,
	};
	await checkReports(fixture(files, { dependencies: { dep: "^0.0.0" } }));
	await expect(checkReports(fixture(files))).rejects.toThrow("Cannot find module 'dep'");
});

test("bundling a private package that emits no declarations fails", () => {
	const root = mkdtempSync(join(tmpdir(), "moq-bundle-test-"));
	directories.push(root);
	const files: Record<string, string> = {
		"pkg/dist/index.d.ts": 'export type { Thing } from "@moq/private";\n',
		"private/package.json": JSON.stringify({
			name: "@moq/private",
			private: true,
			exports: { ".": "./src/index.ts" },
		}),
		"private/tsconfig.build.json": JSON.stringify({ files: [] }),
	};
	for (const [path, body] of Object.entries(files)) {
		mkdirSync(dirname(join(root, path)), { recursive: true });
		writeFileSync(join(root, path), body);
	}
	// A baseline tolerates a tsc failure, so nothing but the check stands between it and a dangling import.
	expect(() =>
		bundleDeclarations(join(root, "pkg"), join(root, "pkg/dist"), { "@moq/private": "workspace:*" }, false),
	).toThrow("emitted no declarations");
});

test("a cached report is reused until a file its render loaded changes", async () => {
	const directory = fixture(
		{
			"dep/package.json": JSON.stringify({ name: "dep", exports: { ".": { types: "./index.d.ts" } } }),
			"dep/index.d.ts": "export interface Value {\n\tvalue: string;\n}\n",
			"dist/index.d.ts": `import type { Value } from "dep";\n/** Read a value. */\nexport declare function read(): Value;\n`,
		},
		{ dependencies: { dep: "workspace:*" } },
	);
	// A workspace dependency, linked from outside node_modules.
	mkdirSync(join(directory, "node_modules"));
	symlinkSync(join(directory, "dep"), join(directory, "node_modules/dep"), "junction");
	const cache = join(directory, ".cache");
	const rendered = await cached(directory, cache);
	expect([...rendered.keys()]).toEqual(["index.api.md"]);

	// Only a hit returns what the entry stores.
	const [name] = readdirSync(cache);
	const path = join(cache, name as string);
	const stored = () => {
		const entry = JSON.parse(readFileSync(path, "utf8"));
		writeFileSync(path, JSON.stringify({ ...entry, reports: { "index.api.md": "stored" } }));
	};
	stored();
	expect(await cached(directory, cache)).toEqual(new Map([["index.api.md", "stored"]]));

	for (const [file, body] of [
		["dep/index.d.ts", "export interface Value {\n\tvalue: number;\n}\n"],
		["dep/package.json", JSON.stringify({ name: "dep", exports: { ".": { types: "./index.d.ts" }, "./x": {} } })],
		[
			"dist/index.d.ts",
			`import type { Value } from "dep";\n/** Read the value. */\nexport declare function read(): Value;\n`,
		],
	] as const) {
		stored();
		writeFileSync(join(directory, file), body);
		expect(await cached(directory, cache)).toEqual(rendered);
	}
});

// A workspace dependency `dep` with an `@internal` re-export its build stripped, and the package that
// reads it; `sub` is a dependency of `dep` the package does not declare.
function staged(own = `import type { Ns } from "dep";\nexport declare function read(): Ns.Value;\n`) {
	const ns = "export interface Value {\n\tvalue: string;\n}\n";
	const manifest = (name: string, types: string, dependencies = {}, prefix?: string) =>
		JSON.stringify({
			name,
			exports: { ".": { types }, ...(prefix && { "./prefix": { types: prefix } }) },
			dependencies,
		});
	const directory = fixture(
		{
			"dep/package.json": manifest("dep", "./src/index.ts", { sub: "workspace:*" }, "./src/prefix.ts"),
			"dep/src/prefix.ts": "export type Prefix = string;\n",
			"dep/dist/prefix.d.ts": "export type Prefix = string;\n",
			"dep/src/ns.ts": ns,
			"dep/src/index.ts": `export * as Ns from "./ns.ts";\n/** @internal */\nexport type { Value } from "./ns.ts";\nexport type { Sub } from "sub";\n`,
			"dep/dist/package.json": manifest("dep", "./index.d.ts", { sub: "^0.0.0" }, "./prefix.d.ts"),
			"dep/dist/ns.d.ts": ns,
			"dep/dist/index.d.ts": `export * as Ns from "./ns.ts";\nexport type { Sub } from "sub";\n`,
			"sub/package.json": manifest("sub", "./src/index.ts"),
			"sub/src/index.ts": "export type Sub = number;\n",
			"sub/dist/package.json": manifest("sub", "./index.d.ts"),
			"sub/dist/index.d.ts": "export type Sub = number;\n",
			"dist/index.d.ts": own,
		},
		{ dependencies: { dep: "workspace:*" } },
	);
	// Workspace packages, linked from outside node_modules.
	for (const name of ["dep", "sub"]) {
		mkdirSync(join(directory, "node_modules"), { recursive: true });
		mkdirSync(join(directory, name, "node_modules"), { recursive: true });
		symlinkSync(join(directory, name), join(directory, "node_modules", name), "junction");
	}
	symlinkSync(join(directory, "sub"), join(directory, "dep/node_modules/sub"), "junction");
	const real = realpathSync(directory);
	const built = new Map(["dep", "sub"].map((name) => [join(real, name), join(real, name, "dist")]));
	return { directory, built, cache: join(directory, ".cache") };
}

test("a dependency built this run is read as its build emitted it", async () => {
	const { directory, built, cache } = staged();
	const rendered = await cached(directory, cache, built);
	// Its build stripped the `@internal` re-export, so the report names the type as a consumer does.
	expect(rendered.get("index.api.md")).toContain("Ns.Value");
	// From source, the shorter internal export names it.
	expect((await cached(directory, cache)).get("index.api.md")).toContain("import { Value }");

	const ns = join("dist", "ns.d.ts");
	const [path] = readdirSync(cache)
		.map((name) => join(cache, name))
		.filter((path) => Object.keys(JSON.parse(readFileSync(path, "utf8")).inputs).some((at) => at.endsWith(ns)));
	const mark = () => {
		const entry = JSON.parse(readFileSync(path as string, "utf8"));
		writeFileSync(path as string, JSON.stringify({ ...entry, reports: { "index.api.md": "stored" } }));
	};
	mark();
	// A source edit its build emitted nothing new for keeps the report.
	writeFileSync(join(directory, "dep/src/ns.ts"), "export interface Value {\n\tvalue: string;\n}\nconst x = 1;\n");
	expect(await cached(directory, cache, built)).toEqual(new Map([["index.api.md", "stored"]]));
	// A change to the declarations it emitted, even a transitive dependency's, renders again.
	for (const [file, body] of [
		["dep/dist/ns.d.ts", "export interface Value {\n\tvalue: number;\n}\n"],
		["sub/dist/index.d.ts", "export type Sub = string;\n"],
	] as const) {
		mark();
		writeFileSync(join(directory, file), body);
		expect(await cached(directory, cache, built)).toEqual(rendered);
	}
});

test("a built dependency's own dependencies stay undeclared for the package", async () => {
	const { directory, built, cache } = staged(
		`import type { Sub } from "sub";\nexport declare function read(): Sub;\n`,
	);
	await expect(cached(directory, cache, built)).rejects.toThrow("not consumable");
});

test("a built dependency's entrypoints name its modules as its emitted manifest lists them", async () => {
	const { directory, built, cache } = staged(`export * as Pre from "dep/prefix";\n`);
	expect((await cached(directory, cache, built)).get("index.api.md")).toContain('export * as Pre from "dep/prefix";');
});
