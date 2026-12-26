import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import type { DefaultTheme, SiteConfig } from "vitepress";
import { parse, stringify } from "yaml";
import { linkedPage, type SidebarEntry, sidebarEntries } from "./sidebar";

const DOMAIN = "https://doc.moq.dev";

// Inlining the API reference's 1.2 MB of signatures would more than double llms-full.txt.
const API = "lib/js/api/";

type Page = { title: string; description?: string; path: string; body: string };

/** Where a page's Markdown twin is served: `setup/index.md` is `setup.md`, as the URL reads. */
export function markdownPath(page: string): string {
	return page.replace(/\/index\.md$/, ".md");
}

/**
 * Writes the Markdown copies agents read: `llms.txt` (an index in sidebar order), `llms-full.txt`
 * (every page inline), and a `.md` twin of each page. The home page is a Vue layout, so its twin
 * is the index.
 */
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
	const llms = `# ${site.title}\n\n> ${site.description}\n\n## Table of Contents\n\n${sections.join("\n")}\n`;
	writeFileSync(join(outDir, "llms.txt"), llms);
	writeFileSync(join(outDir, "index.md"), llms);

	const full: string[] = [];
	for (const page of new Set([...listed, ...unlisted])) {
		const found = pages.get(page);
		if (!found) continue;
		const { path, description, body } = found;
		const twin = `---\n${stringify({ url: `${DOMAIN}/${path}`, description })}---\n\n${body}\n`;
		mkdirSync(dirname(join(outDir, path)), { recursive: true });
		writeFileSync(join(outDir, path), twin);
		if (!path.startsWith(API)) full.push(twin);
	}
	writeFileSync(join(outDir, "llms-full.txt"), full.join("\n---\n\n"));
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
