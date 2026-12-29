import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import type { DefaultTheme, SiteConfig } from "vitepress";
import { parse, stringify } from "yaml";
import { linkedPage, type SidebarEntry, sidebarEntries } from "./sidebar";

const DOMAIN = "https://doc.moq.dev";

const ROUTER = `## Start Here (Decision Tree)

- Browser playback or capture? Start with \`<moq-watch>\` or \`<moq-publish>\`. For custom UI use \`@moq/watch\` or \`@moq/publish\`.
- Handling encoded media? Use \`hang\` or \`@moq/hang\` for catalogs and containers, and \`moq-mux\` for format conversion.
- Sending data? Use \`moq-json\` or \`@moq/json\` for JSON, or \`moq-net\` with \`moq-tokio\` or \`@moq/net\` for raw tracks.
- Running a relay? Read Operations. Implementing the wire protocol? Read Drafts.

## Scoped Bundles

- [Rust](${DOMAIN}/llms-rs.txt) - core concepts, auth, media and crates
- [TypeScript](${DOMAIN}/llms-js.txt) - the same concepts and guides, npm packages and public signatures
- [Operations](${DOMAIN}/llms-ops.txt) - installation, hosting, troubleshooting and command guides
- [Drafts](${DOMAIN}/llms-drafts.txt) - wire specifications
- [Full guides](${DOMAIN}/llms-full.txt) - across languages, excluding drafts and detailed TypeScript reference pages

## Retired / Wrong Names (Do NOT Use)

- \`moq-lite\` (crate) / \`@moq/lite\` → \`moq-net\` + \`moq-tokio\` / \`@moq/net\`
- \`moq-native\` → \`moq-tokio\`
- \`moq-token\` → \`moq-auth\`
- \`moq-karp\` → \`hang\` + \`moq-mux\`
- \`moq-rtc\` → \`moq-webrtc\`
- \`moq-sock\` → \`kuic-sock\`
- \`moq-pattern\` / \`@moq/pattern\` → \`moq_net::{Prefix, Prefixes}\` / \`@moq/net/prefix\`
- \`moq-flate\` / \`@moq/flate\` → \`track::Info::compression\` / \`compression\` on the track
- \`moq-loc\` / \`@moq/loc\` → \`moq-mux\` / \`@moq/hang\`
- \`moq-nvenc\`, \`moq-v4l\`, \`moq-vaapi\` → \`kodecs-nvenc\`, \`kodecs-v4l\`, \`kodecs-vaapi\`
- For MoQ clients, skip \`web-transport\`, \`web-transport-quinn\`, \`noq\` and \`@fails-components/webtransport\`. Use \`moq-tokio\` in Rust or \`@moq/web-transport\` for a JS WebTransport polyfill.`;

const CONCEPTS = new Set([
	"concept/moq-lite.md",
	"concept/hang.md",
	"concept/identity.md",
	"concept/time-addressing.md",
]);
const SETUP = new Set([
	"benchmarks.md",
	"setup/install.md",
	"setup/hosting.md",
	"setup/prod.md",
	"setup/redundancy.md",
	"setup/troubleshooting.md",
	"setup/upgrade.md",
]);

type Page = { title: string; description?: string; path: string; body: string };

/** Where a page's Markdown twin is served: `setup/index.md` is `setup.md`, as the URL reads. */
export function markdownPath(page: string): string {
	return page.replace(/\/index\.md$/, ".md");
}

/** Write the index, bundles and Markdown twin of each page in sidebar order. */
export function writeLlms({
	pages: files,
	rewrites,
	srcDir,
	outDir,
	site,
}: Pick<SiteConfig<DefaultTheme.Config>, "pages" | "rewrites" | "srcDir" | "outDir" | "site">) {
	const pages = new Map<string, Page>();
	for (const file of files) {
		const page = rewrites.map[file] ?? file;
		if (page !== "index.md") pages.set(page, read(join(srcDir, file), markdownPath(page)));
	}

	const sidebar = sidebarEntries(site.themeConfig.sidebar);
	const listed = new Set(linkedPages(sidebar));
	const unlisted = [...pages.keys()]
		.filter((page) => !listed.has(page))
		.sort((a, b) => title(pages, a).localeCompare(title(pages, b)));

	// A group's own page leads it, unless some section already lists the page.
	const nested = new Set(linkedPages(sidebar.flatMap(({ items }) => items)));
	const groups = sidebar.map((group) =>
		group.link && !nested.has(linkedPage(group.link))
			? { ...group, items: [{ link: group.link, items: [] }, ...group.items] }
			: group,
	);
	// Indexing takes a page from here, so one that several sidebars repeat is listed once.
	const left = new Map(pages);
	const sections = groups.map((group) => section(group, 3, left)).filter(Boolean);
	// A page the sidebar misses is still indexed.
	if (unlisted.length) sections.push(`### Other\n\n${unlisted.map((page) => index(left, page)).join("")}`);
	const llms = `# ${site.title}\n\n> ${site.description}\n\n${ROUTER}\n\n## Table of Contents\n\n${sections.join("\n")}\n`;
	writeFileSync(join(outDir, "llms.txt"), llms);
	writeFileSync(join(outDir, "index.md"), llms);

	const bundles: Record<string, string[]> = { full: [], rs: [], js: [], ops: [], drafts: [] };
	for (const page of new Set([...listed, ...unlisted])) {
		const found = pages.get(page);
		if (!found) continue;
		const { path, description, body } = found;
		const twin = `---\n${stringify({ url: `${DOMAIN}/${path}`, description })}---\n\n${body}\n`;
		mkdirSync(dirname(join(outDir, path)), { recursive: true });
		writeFileSync(join(outDir, path), twin);

		// Match the page before collapsing index.md so directory indexes travel with their siblings.
		if (page.startsWith("draft/")) {
			bundles.drafts.push(twin);
			continue;
		}
		// Keep the API landing page in full, with individual signatures available by URL.
		if (!path.startsWith("lib/js/api/")) bundles.full.push(twin);
		const guide = page === "guide/auth.md" || page === "guide/media.md";
		const shared = guide || CONCEPTS.has(page);
		if (shared || dirname(page) === "lib/rs") bundles.rs.push(twin);
		if (shared || dirname(page) === "lib/js") bundles.js.push(twin);
		if (guide || SETUP.has(page) || page.startsWith("bin/")) bundles.ops.push(twin);
	}

	const summary = join(srcDir, "lib/js/api/summary.md");
	if (existsSync(summary)) bundles.js.push(readFileSync(summary, "utf8"));
	for (const [name, contents] of Object.entries(bundles)) {
		writeFileSync(join(outDir, `llms-${name}.txt`), contents.join("\n---\n\n"));
	}
}

function read(file: string, path: string): Page {
	const source = readFileSync(file, "utf8").replaceAll("\r\n", "\n");
	const [matter = "", yaml = ""] = /^---\n(.*?\n)??---\n/s.exec(source) ?? [];
	const { title, description } = (parse(yaml) ?? {}) as { title?: string; description?: string };
	const body = plain(source.slice(matter.length), file);
	const heading = /^# (.+)$/m.exec(body)?.[1];
	return { title: title ?? heading ?? path, description: description?.trim(), path, body };
}

// Drops what only VitePress renders, leaving code as written: raw HTML tags, and the `:::` fences
// around a container's text.
function plain(markdown: string, file: string): string {
	// An inline span ends within its paragraph, so a stray backtick cannot pair with a later one.
	const code = /^( *)(`{3,}|~{3,}).*?^ *\2[`~]*$|(?<!`)(`+)(?!`)(?:(?!\n\s*\n).)*?(?<!`)\3(?!`)/gms;
	let text = "";
	let end = 0;
	const strip = (prose: string) => {
		if (/<!--\s*@include:|^<<</m.test(prose)) throw new Error(`${file}: includes are not copied to llms.txt`);
		return prose
			.replace(/^ *:{3,} *(?:[\w-]+ *(.*))?\n/gm, (_, title) => (title ? `**${title}**\n\n` : ""))
			.replace(/<!--.*?-->|(?<!\\)<\/?[a-z][\w-]*(?:\s[^<>]*)?\/?>/gis, "");
	};
	for (const match of markdown.matchAll(code)) {
		text += strip(markdown.slice(end, match.index)) + match[0];
		end = match.index + match[0].length;
	}
	text += strip(markdown.slice(end));
	return text.trim();
}

function title(pages: Map<string, Page>, page: string): string {
	return pages.get(page)?.title ?? page;
}

function linkedPages(entries: SidebarEntry[]): string[] {
	return entries.flatMap(({ link, items }) => [...(link ? [linkedPage(link)] : []), ...linkedPages(items)]);
}

function index(left: Map<string, Page>, link: string): string {
	const page = left.get(link);
	if (!page) return "";
	left.delete(link);
	return `- [${page.title}](${DOMAIN}/${page.path})${page.description ? `: ${page.description}` : ""}\n`;
}

// A section lists its own links, then its subsections.
function section({ text, items }: SidebarEntry, depth: number, left: Map<string, Page>): string {
	const links = items.map(({ link }) => (link ? index(left, linkedPage(link)) : "")).join("");
	const nested = items.map((item) => section(item, depth + 1, left));
	const parts = [links, ...nested].filter(Boolean);
	return parts.length ? `${"#".repeat(depth)} ${text}\n\n${parts.join("\n")}` : "";
}
