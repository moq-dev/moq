import { readdirSync, readFileSync } from "node:fs";
import { join, posix } from "node:path";

const ENTITIES: Record<string, string> = { amp: "&", lt: "<", gt: ">", quot: '"', apos: "'" };

function decodeEntities(text: string): string {
	return text.replace(/&(#[xX][0-9a-fA-F]+|#\d+|[a-zA-Z]+);/g, (match, entity: string) => {
		if (entity[0] !== "#") return ENTITIES[entity.toLowerCase()] ?? match;
		const hex = entity[1] === "x" || entity[1] === "X";
		const code = Number.parseInt(entity.slice(hex ? 2 : 1), hex ? 16 : 10);
		return code <= 0x10ffff ? String.fromCodePoint(code) : match;
	});
}

// Quoted values may hold `>`, so a tag ends at the first one outside quotes.
const TAG = /<([a-zA-Z][\w-]*)((?:[^>"']|"[^"]*"|'[^']*')*)>/g;
const ATTRIBUTE = /([^\s=/]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+))/g;

interface Page {
	ids: Set<string>;
	hrefs: string[];
}

function parse(html: string): Page {
	const page: Page = { ids: new Set(), hrefs: [] };
	// Markup inside these is text, not elements.
	const markup = html.replace(/<!--[\s\S]*?-->|<(script|style|template)\b[\s\S]*?<\/\1\s*>/gi, "");
	for (const [, tag, attributes] of markup.matchAll(TAG)) {
		const anchor = tag.toLowerCase() === "a";
		for (const [, name, ...values] of attributes.matchAll(ATTRIBUTE)) {
			const key = name.toLowerCase();
			const value = decodeEntities(values.find((value) => value !== undefined) ?? "");
			if (key === "id" || (anchor && key === "name")) page.ids.add(value);
			else if (anchor && key === "href") page.hrefs.push(value);
		}
	}
	return page;
}

function pages(outDir: string): Map<string, Page> {
	const found = new Map<string, Page>();
	for (const entry of readdirSync(outDir, { recursive: true, withFileTypes: true })) {
		if (!entry.isFile() || !entry.name.endsWith(".html")) continue;
		const path = join(entry.parentPath, entry.name);
		found.set(
			posix.normalize(path.slice(outDir.length + 1).replaceAll("\\", "/")),
			parse(readFileSync(path, "utf8")),
		);
	}
	return found;
}

function decodeUri(text: string): string | undefined {
	try {
		return decodeURIComponent(text);
	} catch {
		return undefined;
	}
}

/**
 * Every link in the built site to a fragment its destination page lacks, as
 * `<referring page>: <href>`. Links leaving the site, or to files that are not
 * built pages, are VitePress's dead-link check or nobody's to judge.
 */
export function brokenFragments(outDir: string): string[] {
	const site = pages(outDir);
	const broken: string[] = [];
	for (const [from, page] of site) {
		for (const href of page.hrefs) {
			// Absolute and protocol-relative URLs leave the site.
			if (/^[a-zA-Z][\w+.-]*:|^\/\//.test(href)) continue;
			const hash = href.indexOf("#");
			if (hash < 0) continue;
			// A text directive (`:~:text=`) names text, not an element.
			const fragment = href.slice(hash + 1).replace(/:~:.*$/, "");
			// An empty fragment or `#top` scrolls to the top of any page.
			if (fragment === "" || fragment.toLowerCase() === "top") continue;

			let target: Page | undefined = page;
			const raw = href.slice(0, hash).replace(/\?.*$/, "");
			if (raw) {
				const path = decodeUri(raw);
				if (path === undefined) {
					broken.push(`${from}: ${href}`);
					continue;
				}
				const resolved = path.startsWith("/")
					? posix.normalize(path.slice(1))
					: posix.join(posix.dirname(from), path);
				const candidates = resolved.endsWith("/")
					? [`${resolved}index.html`]
					: [resolved, `${resolved}.html`, `${resolved}/index.html`];
				target = candidates.map((candidate) => site.get(posix.normalize(candidate))).find(Boolean);
				if (!target) continue;
			}
			// Browsers try the fragment as written, then percent-decoded.
			const decoded = decodeUri(fragment);
			if (!target.ids.has(fragment) && (decoded === undefined || !target.ids.has(decoded))) {
				broken.push(`${from}: ${href}`);
			}
		}
	}
	return broken.sort();
}
