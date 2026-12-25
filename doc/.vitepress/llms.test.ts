import { afterEach, beforeEach, expect, test } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import type { DefaultTheme } from "vitepress";
import { writeLlms } from "./llms";

let dir: string;
beforeEach(() => {
	dir = mkdtempSync(join(tmpdir(), "moq-llms-"));
});
afterEach(() => rmSync(dir, { recursive: true, force: true }));

function build(pages: Record<string, string>, sidebar: DefaultTheme.Sidebar) {
	for (const [page, source] of Object.entries(pages)) {
		mkdirSync(dirname(join(dir, "src", page)), { recursive: true });
		writeFileSync(join(dir, "src", page), source);
	}
	const outDir = join(dir, "out");
	mkdirSync(outDir);
	writeLlms({
		pages: Object.keys(pages),
		rewrites: { map: {}, inv: {} },
		srcDir: join(dir, "src"),
		outDir,
		site: { title: "Site", description: "Tagline", themeConfig: { sidebar } } as Parameters<
			typeof writeLlms
		>[0]["site"],
	});
	return (file: string) => readFileSync(join(outDir, file), "utf8");
}

test("the index lists each page once in sidebar order, then lists the pages it misses", () => {
	const read = build(
		{
			"index.md": "---\nlayout: home\n---\n",
			"setup/index.md": "---\ntitle: Quick Start\ndescription: Run it\n---\n\n# Ignored\n",
			"setup/dev.md": "# Development\n",
			"bin/index.md": "# Applications\n",
			"bin/cli.md": "# CLI\n",
			"zebra.md": "# Zebra\n",
			"apple.md": "# Apple\n\n---\n\nNot frontmatter\n\n---\n",
		},
		{
			"/setup/": [
				{
					text: "Setup",
					link: "/setup/",
					items: [
						{ text: "Start", link: "/setup/" },
						{ text: "Contributing", items: [{ text: "Dev", link: "/setup/dev" }] },
					],
				},
			],
			"/bin/": [
				{ text: "Apps", link: "/bin/", items: [{ text: "CLI", link: "/bin/cli" }] },
				{ text: "Setup", link: "/setup/", items: [{ text: "Start", link: "/setup/" }] },
			],
		},
	);
	expect(read("llms.txt")).toBe(`# Site

> Tagline

## Table of Contents

### Setup

- [Quick Start](https://doc.moq.dev/setup.md): Run it

#### Contributing

- [Development](https://doc.moq.dev/setup/dev.md)

### Apps

- [Applications](https://doc.moq.dev/bin.md)
- [CLI](https://doc.moq.dev/bin/cli.md)

### Other

- [Apple](https://doc.moq.dev/apple.md)
- [Zebra](https://doc.moq.dev/zebra.md)

`);
	expect(read("index.md")).toBe(read("llms.txt"));
});

test("llms-full.txt inlines each page once in sidebar order, without the API reference", () => {
	const read = build(
		{
			"a.md": "# A\n",
			"b.md": "# B\n",
			"lib/js/api/index.md": "# API\n",
			"lib/js/api/net.md": "# Signatures\n",
		},
		[{ text: "All", items: ["/b", "/a", "/b", "/lib/js/api/", "/lib/js/api/net"].map((link) => ({ link })) }],
	);
	const page = (url: string, body: string) => `---\nurl: https://doc.moq.dev/${url}.md\n---\n\n# ${body}\n`;
	expect(read("llms-full.txt")).toBe([page("b", "B"), page("a", "A"), page("lib/js/api", "API")].join("\n---\n\n"));
	expect(read("llms.txt")).toContain("(https://doc.moq.dev/lib/js/api/net.md)");
	expect(read("lib/js/api/net.md")).toBe(page("lib/js/api/net", "Signatures"));
});

test("a twin keeps its text and code, without VitePress's own syntax", () => {
	const read = build(
		{
			"page/index.md": `---
title: Page
description: "Says: hi"
outline: deep
---

# Page

A stray \` here.

::: info
Kept, with \`<code>\` and Map\\<string\\>.
:::

::: tip Titled
Also kept, <https://example.com>.
:::

<a id="old"></a>Anchored a < b.

<!-- a
comment -->
\`\`\`html
<b>
::: raw
# Not a heading
\`\`\`
`,
		},
		[],
	);
	expect(read("page.md")).toBe(`---
url: https://doc.moq.dev/page.md
description: "Says: hi"
---

# Page

A stray \` here.

Kept, with \`<code>\` and Map\\<string\\>.

**Titled**

Also kept, <https://example.com>.

Anchored a < b.


\`\`\`html
<b>
::: raw
# Not a heading
\`\`\`
`);
	expect(existsSync(join(dir, "out/page/index.md"))).toBe(false);
});

test("an include fails the build rather than going missing", () => {
	expect(() => build({ "a.md": "<!--@include: ./b.md-->\n" }, [])).toThrow("includes");
});
