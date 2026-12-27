// Renders small packages through the real pipeline, so each case covers conversion, the
// dedupe plugin, the router, and VitePress's markdown together.
import { afterAll, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { createMarkdownRenderer } from "vitepress";
import { fingerprints } from "./fingerprint";
import { generate } from "./index";

const md = await createMarkdownRenderer(join(dirname(fileURLToPath(import.meta.url)), "../.."));
const roots: string[] = [];
afterAll(() => {
	for (const root of roots) rmSync(root, { recursive: true, force: true });
});

const tsconfig = JSON.stringify({
	compilerOptions: {
		strict: true,
		target: "ES2022",
		module: "ESNext",
		moduleResolution: "Bundler",
		skipLibCheck: true,
		lib: ["ES2022", "DOM"],
	},
	include: ["src"],
});

interface Package {
	exports?: Record<string, string>;
	files: Record<string, string>;
}

/** Write each package into a fresh workspace and render it, returning the page reader. */
async function render(packages: Record<string, Package>) {
	const root = mkdtempSync(join(tmpdir(), "moq-doc-api-"));
	roots.push(root);
	const write = (path: string, text: string) => {
		mkdirSync(dirname(join(root, path)), { recursive: true });
		writeFileSync(join(root, path), text);
	};
	for (const [name, pkg] of Object.entries(packages)) {
		const exports = pkg.exports ?? { ".": "./src/index.ts" };
		write(`${name}/package.json`, JSON.stringify({ name: `@test/${name}`, version: "0.0.0", exports }));
		write(`${name}/tsconfig.json`, tsconfig);
		for (const [path, text] of Object.entries(pkg.files)) write(`${name}/${path}`, text);
		// Each package can import the others, as workspace links allow.
		for (const other of Object.keys(packages)) {
			if (other === name) continue;
			mkdirSync(join(root, name, "node_modules/@test"), { recursive: true });
			symlinkSync(join(root, other), join(root, name, "node_modules/@test", other), "junction");
		}
	}
	const out = join(root, "out");
	// Exercise the same real-path boundary as macOS's /var -> /private/var.
	const checkout = join(root, "checkout");
	symlinkSync(root, checkout, "junction");
	const reference = {
		root: checkout,
		packages: Object.keys(packages).map((name) => join(checkout, name)),
		out,
		docs: root,
	};
	if (packages.user) {
		await generate(reference, fingerprints(reference, []));
		// A fresh user of a cached owner must still resolve re-exports to the owner.
		write("user/src/added.ts", "export const added = 1;");
		await generate(reference, fingerprints(reference, []));
	} else {
		await generate(reference);
	}
	return (page: string) => {
		const text = readFileSync(join(out, page), "utf8");
		// VitePress refuses a page whose anchors collide, which the build would hit.
		md.render(text);
		return text;
	};
}

describe("a rendered workspace", async () => {
	const page = await render({
		owner: {
			exports: { ".": "./src/index.ts", "./sub": "./src/sub.ts" },
			files: {
				"src/index.ts": `/** A thing the owner defines. */
export class Thing {}
`,
				"src/sub.ts": `/** A value only the subpath exports. */
export const sub = 1;
/** Player settings. */
export interface PlayerProps {
	/** Initial gain. */
	gain?: number;
}
/** Video playback.
 * @deprecated Import from \`@test/video\` instead.
 */
export namespace Video {
	/** A media player. */
	export class Player extends HTMLElement {
		constructor(props?: PlayerProps) { super(); }
		/** Play a clip. Extra detail belongs in the reference. */
		play(id: string, ...flags: boolean[]): Promise<void> { return Promise.resolve(); }
		/** Create a player. */
		static create = (props: PlayerProps) => new Player(props);
		/** @internal */
		debugState() {}
		/** Only subclasses can use this. */
		protected reload() {}
	}
}
`,
			},
		},
		user: {
			files: {
				"src/index.ts": `export { Thing } from "@test/owner";
export { Thing as First, Thing as Second } from "dep";
export * as Error from "./errors";
export * from "./value";
`,
				"src/errors.ts": `/**
 * Errors.
 *
 * @module
 */

/** Return the builtin error. */
export function fail(): Error {
	return new Error("fail");
}
`,
				"src/value.ts": `/** The declaration. */
interface Value {
	/** Its text. */
	text: string;
}
/** The public name of a hidden declaration. @reexport */
export type Named = Value;
/** A second name for it. */
export type Renamed = Named;
/** Read by the hidden name. */
export function read(input: Value): Renamed {
	return input;
}

/** Plays against a clock, rendered before it, so its \`sync\` option must not take the clock's anchor. */
export class Player {
	constructor(options: {
		/** The clock to play against. */
		sync: Sync;
	}) {
		void options;
	}
}
/** A clock. */
export class Sync {}

/** A wrapper, as a schema library types its schemas. */
export interface Box<T> {
	/** The wrapped value. */
	value: T;
}
/** A schema whose fields appear only in its type argument. */
export const Shape: Box<{
	/** The width in pixels. */
	width: number;
}> = { value: { width: 1 } };

/** Constructors for {@link Read}, whose default is {@link Read.make}. */
export const Read: {
	/** Make one. */
	make(): Value;
	/** Make one or two. */
	pair(): Value;
	pair(both: true): [Value, Value];
} = {
	make: () => ({ text: "" }),
	pair: (() => ({ text: "" })) as never,
};

/** A setting. */
export const Setting: {
	/** Its value. */
	get value(): string;
	set value(next: string);
} = { value: "" };
`,
				"node_modules/dep/package.json": JSON.stringify({ name: "dep", version: "1.0.0", types: "index.d.ts" }),
				"node_modules/dep/index.d.ts": `/** A dependency's public value. */
export declare class Thing {}
`,
			},
		},
	});

	test("each entrypoint gets a page named by its import specifier", () => {
		expect(page("owner.md")).toContain("# @test/owner");
		expect(page("owner/sub.md")).toContain("# @test/owner/sub");
		expect(page("owner/sub.md")).toContain("A value only the subpath exports.");
	});

	test("the summary follows cached subpaths and namespaces and keeps public calls and options", () => {
		const summary = page("summary.md");
		expect(summary).toContain("## @test/owner\n");
		expect(summary).toContain("class Thing // A thing the owner defines.");
		const sub = summary.split("## @test/owner/sub\n")[1].split("## ")[0];
		expect(sub).toContain("// Video is deprecated. Import from `@test/video` instead.");
		expect(sub).toContain("class Video.Player // A media player.");
		expect(sub).toContain("constructor(props?: PlayerProps)");
		expect(sub).toContain("type PlayerProps = { gain?: number } // Player settings.");
		expect(sub).toContain("play(id: string, ...flags: boolean[]): Promise<void> // Play a clip.");
		expect(sub).toContain("static create(props: PlayerProps): Video.Player");
		expect(summary).toContain("Thing // same signature as @test/owner.Thing");
		expect(summary).toContain("Error.fail(): Error");
		expect(summary).toContain("Read.make(): Named");
		expect(summary).toContain("Read.pair(both: true): [Named, Named]");
		expect(summary).not.toMatch(/Extra detail|addEventListener|debugState|reload|## Parameters/);
	});

	test("a re-export from another workspace package links to its owner", () => {
		expect(page("user.md")).toMatch(/Re-exports \[Thing\]\(owner\.md#thing\)/);
		expect(page("user.md")).not.toContain("A thing the owner defines.");
	});

	test("an external re-export is documented under each public name", () => {
		const user = page("user.md");
		expect(user).toContain("### First {#first}");
		expect(user).toContain("A dependency's public value.");
		expect(user).toMatch(/### Second \{#second\}\n\nRenames and re-exports \[First\]\(#first\)/);
	});

	test("a link to a method in a type declaration table lands on its row", () => {
		const user = page("user.md");
		const anchor = /\[Read\.make\]\(#([^)]+)\)/.exec(user)?.[1];
		expect(anchor).toBeDefined();
		expect(user).toContain(`<a id="${anchor}"></a> \`make()\``);
		// Each overload is its own row; only the first carries the method's anchor.
		expect(user.match(/<a id="[^"]*pair"><\/a>/g)).toHaveLength(1);
		// An accessor's getter and setter rows stand apart from the accessor's anchor.
		expect(user.match(/<a id="[^"]*value"><\/a>/g)).toBeNull();
	});

	test("a namespace export keeps its public name", () => {
		const user = page("user.md");
		expect(user).toContain("### Error {#error}");
		expect(user).toContain("Return the builtin error.");
		expect(user).not.toContain("Error_2");
	});

	test("a variable lists the documented fields its type wraps", () => {
		const user = page("user.md");
		const shape = user.slice(
			user.indexOf("### Shape {#shape}"),
			user.indexOf("\n## Functions", user.indexOf("### Shape")),
		);
		expect(shape).toContain("#### Type Declaration");
		expect(shape).toMatch(/^\| `width` \| `number` \| The width in pixels\. \|/m);
	});

	test("a hidden declaration is documented under the alias that re-exports it", () => {
		const user = page("user.md");
		expect(user).toMatch(/### Named \{#named\}\n\n.*\n\nThe declaration\./);
		expect(user).toContain("Its text.");
		expect(user).toContain("[`Named`](#named)");
		expect(user).not.toContain("Value");
	});
});

// Rendered at module load, which bun does not time out, so TypeDoc's run never races the test timeout.
const [hidden, broken, bare, mistyped] = await Promise.all([
	settle(
		render({
			hidden: {
				files: {
					"src/index.ts": `export { read } from "./access";
/** A public value. */
export interface Value {
	/** Its text. */
	text: string;
}
`,
					"src/access.ts": `/** A hidden value sharing the public one's name. */
interface Value {
	/** Its count. */
	count: number;
}
/** Read the hidden value. */
export function read(): Value {
	return { count: 0 };
}
`,
				},
			},
		}),
	),
	settle(render({ broken: { files: { "src/index.ts": "/** See {@link Missing}. */\nexport const value = 1;\n" } } })),
	settle(
		render({
			bare: {
				files: {
					"src/index.ts": `/** A documented record. */
export interface Record {
	text: string;
	/** Documented. */
	count: number;
}
/** A documented class. */
export class Reader {
	#hidden = 1;
	private secret = 2;
	constructor() {}
	read(): number {
		return this.#hidden + this.secret;
	}
	/** Documented. */
	get size(): number {
		return 0;
	}
}
`,
				},
			},
		}),
	),
	// An error inside a body, which no rendered declaration shows.
	settle(
		render({
			mistyped: {
				files: {
					"src/index.ts":
						'/** A number. */\nexport function value(): number {\n\tconst one: number = "one";\n\treturn one;\n}\n',
				},
			},
			// A second package, so the workspace renders as one would without the error.
			other: { files: { "src/index.ts": "/** Another number. */\nexport const other = 2;\n" } },
		}),
	),
]);

/** Resolve to the error a run rejects with, or undefined when it succeeds. */
function settle(run: Promise<unknown>): Promise<unknown> {
	return run.then(
		() => undefined,
		(err: unknown) => err,
	);
}

test("an unexported declaration that a public one names fails the run", () => {
	expect(hidden).toBeInstanceOf(Error);
	expect((hidden as Error).message).toMatch(/^TypeDoc: 0 errors and \d+ warnings$/);
});

test("a link that does not resolve fails the run", () => {
	expect(broken).toBeInstanceOf(Error);
	expect((broken as Error).message).toMatch(/^TypeDoc: 0 errors and \d+ warnings$/);
});

test("an undocumented public member fails the run with its source location", () => {
	expect(bare).toBeInstanceOf(Error);
	// Private members and the constructor are documented by their class, so only these two count.
	expect((bare as Error).message).toBe(
		"TypeDoc: 2 undocumented:\nbare/src/index.ts:3:2 text\nbare/src/index.ts:12:2 read",
	);
});

test("a type error fails the run", () => {
	expect(mistyped).toBeInstanceOf(Error);
	expect((mistyped as Error).message).toMatch(/^TypeDoc: [1-9]\d* errors and 0 warnings$/);
});
