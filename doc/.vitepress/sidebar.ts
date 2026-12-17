import type { DefaultTheme, SiteConfig } from "vitepress";

/**
 * The sidebar links that name no page of the site.
 *
 * VitePress's dead-link check reads only Markdown, so a sidebar entry left behind by a renamed page
 * would link to a missing page in every build.
 */
export function deadSidebarLinks(site: Pick<SiteConfig<DefaultTheme.Config>, "pages" | "rewrites" | "site">): string[] {
	// Each page's URL, after any rewrite.
	const pages = new Set(site.pages.map((page) => site.rewrites.map[page] ?? page));
	const sidebar = site.site.themeConfig.sidebar ?? [];
	const groups = Array.isArray(sidebar)
		? [{ items: sidebar, base: "" }]
		: Object.values(sidebar).map((group) => (Array.isArray(group) ? { items: group, base: "" } : group));
	const dead: string[] = [];
	// As the theme resolves them: an item's own base, else its parent's, prefixes its link and its children's.
	const visit = (items: DefaultTheme.SidebarItem[], parent: string) => {
		for (const item of items) {
			const base = item.base || parent;
			if (item.link && !resolves(base + item.link)) dead.push(base + item.link);
			if (item.items) visit(item.items, base);
		}
	};
	const resolves = (link: string) => {
		const { pathname } = new URL(link, "http://site/");
		// Another site, or a static file such as llms.txt.
		if (/^[a-z][a-z\d+.-]*:/i.test(link) || /\.(?!html$|md$)[^/.]+$/.test(pathname)) return true;
		const path = decodeURIComponent(pathname.slice(1).replace(/\.(html|md)$/, "")).replace(/(^|\/)$/, "$1index");
		return pages.has(`${path}.md`);
	};
	for (const group of groups) visit(group.items, group.base);
	return dead;
}
