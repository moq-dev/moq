import type { DefaultTheme, SiteConfig } from "vitepress";

/** A sidebar item with its link resolved against the `base` it inherits. */
export type SidebarEntry = { text?: string; link?: string; items: SidebarEntry[] };

/** Every group of a sidebar, in order, with links resolved as the theme does. */
export function sidebarEntries(sidebar: DefaultTheme.Sidebar = []): SidebarEntry[] {
	// An item's own base, else its parent's, prefixes its link and its children's.
	const resolve = (items: DefaultTheme.SidebarItem[], parent: string): SidebarEntry[] =>
		items.map((item) => {
			const base = item.base || parent;
			return { text: item.text, link: item.link && base + item.link, items: resolve(item.items ?? [], base) };
		});
	if (Array.isArray(sidebar)) return resolve(sidebar, "");
	return Object.values(sidebar).flatMap((group) =>
		Array.isArray(group) ? resolve(group, "") : resolve(group.items, group.base),
	);
}

/** The page a site link names: `/setup/` is `setup/index.md`. */
export function linkedPage(link: string): string {
	const { pathname } = new URL(link, "http://site/");
	return `${decodeURIComponent(pathname.slice(1).replace(/\.(html|md)$/, "")).replace(/(^|\/)$/, "$1index")}.md`;
}

/**
 * The sidebar links that name no page of the site.
 *
 * VitePress's dead-link check reads only Markdown, so a sidebar entry left behind by a renamed page
 * would link to a missing page in every build.
 */
export function deadSidebarLinks(site: Pick<SiteConfig<DefaultTheme.Config>, "pages" | "rewrites" | "site">): string[] {
	// Each page's URL, after any rewrite.
	const pages = new Set(site.pages.map((page) => site.rewrites.map[page] ?? page));
	// Another site, or a static file such as llms.txt.
	const elsewhere = (link: string) =>
		/^[a-z][a-z\d+.-]*:/i.test(link) || /\.(?!html$|md$)[^/.]+$/.test(new URL(link, "http://site/").pathname);
	const dead = ({ link, items }: SidebarEntry): string[] => [
		...(link && !elsewhere(link) && !pages.has(linkedPage(link)) ? [link] : []),
		...items.flatMap(dead),
	];
	return sidebarEntries(site.site.themeConfig.sidebar).flatMap(dead);
}
