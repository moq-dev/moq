import { expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { createMarkdownRenderer } from "vitepress";
import { brokenFragments } from "./fragments";

// Render through VitePress's own Markdown pipeline, so heading IDs and link
// rewrites match what a site build emits.
async function build(pages: Record<string, string>): Promise<string[]> {
	const dir = mkdtempSync(join(tmpdir(), "moq-fragments-"));
	try {
		const md = await createMarkdownRenderer(dir);
		for (const [relativePath, source] of Object.entries(pages)) {
			const html = md.render(source, { relativePath, cleanUrls: false });
			const out = join(dir, relativePath.replace(/\.md$/, ".html"));
			mkdirSync(dirname(out), { recursive: true });
			writeFileSync(out, `<!doctype html><html><body>${html}</body></html>`);
		}
		return brokenFragments(dir);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

test("a link to a renamed heading is reported with its referring page", async () => {
	const broken = await build({
		"concept/session.md": "# Session\n\n## Closing a session\n",
		"setup/index.md": "# Setup\n\nSee [closing](../concept/session.md#closing).\n",
	});
	expect(broken).toEqual(["setup/index.html: ./../concept/session.html#closing"]);
});

test("punctuation in a heading becomes a hyphen", async () => {
	const broken = await build({
		"concept/audio.md":
			"# Audio\n\n## Why audio can't wait\n\n[ok](#why-audio-can-t-wait) [stale](#why-audio-cant-wait)\n",
	});
	expect(broken).toEqual(["concept/audio.html: #why-audio-cant-wait"]);
});

test("a retained anchor keeps an old link working", async () => {
	const broken = await build({
		"concept/session.md": '# Session\n\n<a id="closing"></a>\n\n## Ending a session\n\n## Renamed {#old-name}\n',
		"index.md":
			"[a](./concept/session.md#closing) [b](/concept/session.md#old-name) [c](/concept/session#ending-a-session)\n",
	});
	expect(broken).toEqual([]);
});

test("directory indexes, root paths, and percent escapes resolve", async () => {
	const broken = await build({
		"setup/index.md": "# Setup\n\n## Über {#über}\n\n## Über\n",
		"index.md": [
			"[a](/setup/#%C3%BCber)",
			"[b](./setup/index.md#über)",
			"[c](/setup/#missing)",
			"[d](https://example.com/#nowhere)",
			"[e](/setup/#)",
			"[f](/setup/#uber)",
			"[g](/setup/#:~:text=Setup)",
			"[h](/setup/#uber:~:text=x)",
			'<a href="/setup/#&#x110000;">i</a>',
		].join(" "),
	});
	expect(broken).toEqual(["index.html: /setup/#&#x110000;", "index.html: /setup/#missing"]);
});
