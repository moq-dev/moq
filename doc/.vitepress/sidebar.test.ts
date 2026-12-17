import { expect, test } from "bun:test";
import type { DefaultTheme } from "vitepress";
import { deadSidebarLinks } from "./sidebar";

const site = (sidebar: DefaultTheme.Sidebar) => ({
	pages: ["index.md", "setup/index.md", "setup/install.md", "lib/js/api/net.md", "renamed/source.md"],
	rewrites: { map: { "renamed/source.md": "renamed/page.md" }, inv: { "renamed/page.md": "renamed/source.md" } },
	site: { themeConfig: { sidebar } } as never,
});

test("sidebar links resolve to pages, through bases and rewrites", () => {
	expect(
		deadSidebarLinks(
			site({
				"/setup/": [
					{ text: "Setup", link: "/setup/", items: [{ text: "Install", link: "/setup/install.html#nix" }] },
					{ text: "Home", link: "/" },
					{ text: "Renamed", link: "/renamed/page" },
					{ text: "Index", link: "/llms.txt" },
					{ text: "Elsewhere", link: "https://moq.dev/blog" },
					{ text: "Group", items: [{ text: "Net", link: "net" }], base: "/lib/js/api/" },
				],
				"/other/": { base: "/setup/", items: [{ text: "Install", link: "install" }] },
				"/own/": [{ text: "Own base", base: "/lib/js/api/", link: "net" }],
			}),
		),
	).toEqual([]);
});

test("a sidebar link to a missing page is dead", () => {
	expect(
		deadSidebarLinks(
			site([
				{ text: "Old", link: "/setup/old" },
				{ text: "Group", base: "/lib/js/api/", items: [{ text: "Gone", link: "gone.md" }] },
				{ text: "Source path", link: "/renamed/source" },
				{ text: "Python", link: "/lib/py/api/" },
			]),
		),
	).toEqual(["/setup/old", "/lib/js/api/gone.md", "/renamed/source", "/lib/py/api/"]);
});
