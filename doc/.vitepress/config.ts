import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { type DefaultTheme, defineConfig, type HeadConfig } from "vitepress";
import { syncDrafts } from "./drafts";
import { brokenFragments } from "./fragments";
import { markdownPath, writeLlms } from "./llms";
import { deadSidebarLinks } from "./sidebar";
import { publishSkill } from "./skill";

// The JS API reference under lib/js/api/, generated before VitePress enumerates
// routes from the packages' TSDoc. TypeDoc runs in its own process, since it
// holds the whole program in memory and needs its own TypeScript. It reuses a
// cached reference while none of its inputs has changed.
const generatorPath = fileURLToPath(new URL("./api/index.ts", import.meta.url));
const generator = spawn("bun", [generatorPath], { stdio: "inherit" });
const generated = new Promise<void>((resolve, reject) => {
	generator.on("error", reject);
	generator.on("close", (code) => (code === 0 ? resolve() : reject(new Error("JS API reference failed"))));
});

// Generated the same way while TypeDoc runs, so the pages and this sidebar
// list stay in sync with the kramdown-rfc sources under drafts/.
const drafts = (() => {
	try {
		return syncDrafts();
	} catch (error) {
		// A failed load stops the reference it no longer waits for.
		generator.kill();
		generated.catch(() => {});
		throw error;
	}
})();
await generated;
const reference = (items: DefaultTheme.SidebarItem[], parent?: string): DefaultTheme.SidebarItem[] =>
	items
		// A package with several entrypoints lists its main one again under itself.
		.filter((item) => item.link !== parent)
		.map((item) => {
			const link = item.link?.replace(/\.md$/, "");
			return { ...item, link, items: item.items && reference(item.items, item.link) };
		});
const api = reference(JSON.parse(readFileSync(new URL("../lib/js/api/typedoc-sidebar.json", import.meta.url), "utf8")));

const pythonGenerator = fileURLToPath(new URL("../lib/py/build-api.sh", import.meta.url));
const root = fileURLToPath(new URL("../../", import.meta.url));

// Vite cleans outDir during bundling, and the dev server may be serving its
// own copy. Render elsewhere and install only after both builds succeed.
async function pythonReference() {
	const cache = join(root, "node_modules/.cache/moq-sphinx");
	const hash = createHash("sha256");
	const files = execFileSync(
		"git",
		[
			"ls-files",
			"-co",
			"--exclude-standard",
			"-z",
			"--",
			"py",
			"uv.lock",
			"pyproject.toml",
			"doc/lib/py/build-api.sh",
			"flake.nix",
			"flake.lock",
		],
		{ cwd: root, encoding: "utf8" },
	);
	for (const file of files.split("\0").filter(Boolean).sort()) {
		const path = join(root, file);
		if (existsSync(path)) hash.update(`${file}\0`).update(createHash("sha256").update(readFileSync(path)).digest());
	}
	const entry = join(cache, hash.digest("hex"));
	if (entry && existsSync(join(entry, "index.html"))) {
		console.log("Python API reference: inputs unchanged");
		return entry;
	}
	mkdirSync(cache, { recursive: true });
	const staging = mkdtempSync(join(cache, ".staging-"));
	process.once("exit", () => rmSync(staging, { recursive: true, force: true }));
	await new Promise<void>((resolve, reject) => {
		const child = spawn("bash", [pythonGenerator, staging], { stdio: "inherit" });
		child.on("error", reject);
		child.on("close", (code) => (code === 0 ? resolve() : reject(new Error("Python API reference failed"))));
	});
	if (!entry) return staging;
	try {
		renameSync(staging, entry);
	} catch (error) {
		if (!existsSync(join(entry, "index.html"))) throw error;
	}
	return entry;
}

function installPythonReference(source: string, output: string) {
	rmSync(output, { recursive: true, force: true });
	cpSync(source, output, { recursive: true });
	// Keep just this checkout's latest successful render. Concurrent staging
	// directories belong to other builds and have a different name.
	for (const name of readdirSync(dirname(source))) {
		if (/^[a-f0-9]{64}$/.test(name) && name !== basename(source))
			rmSync(join(dirname(source), name), { recursive: true, force: true });
	}
}

let python: Promise<string> | undefined;

export default defineConfig({
	title: "Media over QUIC",
	description: "Real-time latency at massive scale",
	base: "/",

	head: [
		["link", { rel: "icon", href: "/favicon.svg", type: "image/svg+xml" }],
		["meta", { property: "og:type", content: "website" }],
		["meta", { property: "og:title", content: "Media over QUIC" }],
		[
			"meta",
			{
				property: "og:description",
				content: "Real-time latency at massive scale",
			},
		],
		["meta", { property: "og:image", content: "https://doc.moq.dev/og.png" }],
		["meta", { property: "og:image:width", content: "2400" }],
		["meta", { property: "og:image:height", content: "1350" }],
		["meta", { property: "og:url", content: "https://doc.moq.dev" }],
		["meta", { property: "og:site_name", content: "Media over QUIC" }],
		["meta", { name: "twitter:card", content: "summary_large_image" }],
		["meta", { name: "twitter:title", content: "Media over QUIC" }],
		[
			"meta",
			{
				name: "twitter:description",
				content: "Real-time latency at massive scale",
			},
		],
		["meta", { name: "twitter:image", content: "https://doc.moq.dev/og.png" }],
		["meta", { name: "theme-color", content: "#0f172a" }],
	],

	// Serves /sitemap.xml, which public/robots.txt names. It lists the clean URLs,
	// since the host redirects `.html` ones.
	sitemap: {
		hostname: "https://doc.moq.dev",
		transformItems: (items) => items.map((item) => ({ ...item, url: item.url.replace(/\.html$/, "") })),
	},

	appearance: "force-dark",

	themeConfig: {
		logo: "/favicon.svg",

		nav: [
			{ text: "Setup", link: "/setup/" },
			{ text: "Concepts", link: "/concept/" },
			{ text: "Apps", link: "/bin/" },
			{
				text: "Libraries",
				link: "/lib/",
				items: [
					{ text: "Choose a library", link: "/lib/" },
					{ text: "Examples", link: "/setup/examples" },
					{ text: "Rust", link: "/lib/rs/" },
					{ text: "TypeScript", link: "/lib/js/" },
					{ text: "Swift", link: "/lib/swift/" },
					{ text: "Kotlin", link: "/lib/kt/" },
					{ text: "Python", link: "/lib/py/" },
					{ text: "Go", link: "/lib/go/" },
					{ text: "C++", link: "/lib/cpp/" },
					{ text: "C", link: "/lib/c/" },
				],
			},
			{ text: "Drafts", link: "/draft/" },
		],

		sidebar: {
			"/setup/": [
				{
					text: "Setup",
					link: "/setup/",
					items: [
						{ text: "Quick start", link: "/setup/" },
						{ text: "Examples", link: "/setup/examples" },
						{ text: "Install", link: "/setup/install" },
						{ text: "Hosting & proxies", link: "/setup/hosting" },
						{ text: "Production", link: "/setup/prod" },
						{ text: "Benchmarks", link: "/benchmarks" },
						{ text: "Redundant ingest", link: "/setup/redundancy" },
						{ text: "Upgrade", link: "/setup/upgrade" },
						{ text: "Troubleshooting", link: "/setup/troubleshooting" },
						{ text: "Coding agents", link: "/setup/agent" },
					],
				},
				{
					text: "Guides",
					items: [
						{ text: "Authentication", link: "/guide/auth" },
						{ text: "Media & latency", link: "/guide/media" },
					],
				},
				{
					text: "Contributing",
					collapsed: true,
					items: [
						{ text: "Development", link: "/setup/dev" },
						{ text: "Repository map", link: "/setup/repository" },
					],
				},
			],

			"/guide/": [
				{
					text: "Guides",
					items: [
						{ text: "Authentication", link: "/guide/auth" },
						{ text: "Media & latency", link: "/guide/media" },
					],
				},
				{
					text: "Setup",
					link: "/setup/",
					items: [
						{ text: "Quick start", link: "/setup/" },
						{ text: "Examples", link: "/setup/examples" },
						{ text: "Install", link: "/setup/install" },
						{ text: "Hosting & proxies", link: "/setup/hosting" },
						{ text: "Production", link: "/setup/prod" },
						{ text: "Benchmarks", link: "/benchmarks" },
						{ text: "Redundant ingest", link: "/setup/redundancy" },
						{ text: "Upgrade", link: "/setup/upgrade" },
						{ text: "Troubleshooting", link: "/setup/troubleshooting" },
						{ text: "Coding agents", link: "/setup/agent" },
					],
				},
				{
					text: "Contributing",
					collapsed: true,
					items: [
						{ text: "Development", link: "/setup/dev" },
						{ text: "Repository map", link: "/setup/repository" },
					],
				},
			],

			"/concept/": [
				{
					text: "Concepts",
					link: "/concept/",
					items: [
						{ text: "Overview", link: "/concept/" },
						{ text: "Benchmarks", link: "/benchmarks" },
						{ text: "Transport", link: "/concept/transport" },
						{ text: "moq-lite", link: "/concept/moq-lite" },
						{ text: "hang", link: "/concept/hang" },
						{
							text: "Use cases",
							link: "/concept/use-case/",
							items: [
								{ text: "Distribution (vs HLS/DASH)", link: "/concept/use-case/distribution" },
								{ text: "Conferencing (vs WebRTC)", link: "/concept/use-case/conferencing" },
								{ text: "Contribution (vs RTMP/SRT)", link: "/concept/use-case/contribution" },
								{ text: "Interactive live video", link: "/concept/use-case/interactive" },
								{ text: "IP camera dashboards", link: "/concept/use-case/cameras" },
								{ text: "Voice and video AI", link: "/concept/use-case/ai" },
								{ text: "MoQ, WebRTC, or LL-HLS?", link: "/concept/use-case/compare" },
							],
						},
						{
							text: "Deep dives",
							collapsed: true,
							items: [
								{ text: "Addressing by time", link: "/concept/time-addressing" },
								{ text: "Identity and recovery", link: "/concept/identity" },
								{ text: "Routing and federation", link: "/concept/routing" },
								{ text: "Archives", link: "/concept/archives" },
								{ text: "Audio jitter", link: "/concept/audio-jitter" },
								{ text: "Compressed tracks", link: "/concept/compression" },
								{ text: "Stats", link: "/concept/stats" },
								{ text: "Standards", link: "/concept/standard" },
							],
						},
					],
				},
			],

			"/draft/": [
				{
					text: "Internet-Drafts",
					link: "/draft/",
					items: drafts.map((draft) => ({ text: draft.title, link: draft.link })),
				},
			],

			"/migrate/": [
				{
					text: "Migrate",
					link: "/migrate/",
					items: [
						{ text: "Overview", link: "/migrate/" },
						{ text: "LiveKit and WebRTC", link: "/migrate/livekit" },
						{ text: "HLS and LL-HLS", link: "/migrate/hls" },
						{ text: "WebSockets", link: "/migrate/websockets" },
						{ text: "RTMP, SRT, and RTSP", link: "/migrate/ingest" },
					],
				},
			],

			"/bin/": [
				{
					text: "Applications",
					link: "/bin/",
					items: [
						{
							text: "moq-relay",
							link: "/bin/relay/",
							items: [
								{ text: "Configuration", link: "/bin/relay/config" },
								{ text: "Authentication", link: "/bin/relay/auth" },
								{ text: "Clustering", link: "/bin/relay/cluster" },
								{ text: "HTTP", link: "/bin/relay/http" },
								{ text: "Deployment", link: "/setup/prod" },
							],
						},
						{
							text: "moq-cli",
							link: "/bin/cli",
							items: [
								{ text: "Import", link: "/bin/cli/import" },
								{ text: "Capture", link: "/bin/cli/capture" },
								{ text: "Export", link: "/bin/cli/export" },
								{ text: "Play", link: "/bin/cli/play" },
								{ text: "Transcode", link: "/bin/cli/transcode" },
								{ text: "Archive", link: "/bin/cli/archive" },
								{ text: "Announced and fetch", link: "/bin/cli/inspect" },
								{ text: "Reports and feedback", link: "/bin/cli/reports" },
								{ text: "Auth", link: "/bin/cli/auth" },
								{ text: "MPEG-TS", link: "/bin/ts" },
								{ text: "Inspect a relay", link: "/bin/inspect" },
							],
						},
						{ text: "moq-studio", link: "/bin/studio" },
						{
							text: "Gateways",
							items: [
								{ text: "RTMP", link: "/bin/rtmp" },
								{ text: "SRT", link: "/bin/srt" },
								{ text: "WebRTC", link: "/bin/webrtc" },
								{ text: "HLS", link: "/bin/hls" },
							],
						},
						{
							text: "Plugins",
							items: [
								{ text: "OBS Studio", link: "/bin/obs" },
								{ text: "GStreamer", link: "/bin/gstreamer" },
							],
						},
						{ text: "Demos", link: "/bin/demo" },
					],
				},
			],

			"/lib/": [
				{
					text: "Libraries",
					link: "/lib/",
					items: [
						{ text: "Choose a library", link: "/lib/" },
						{ text: "Examples", link: "/setup/examples" },
						{
							text: "Rust",
							link: "/lib/rs/",
							items: [
								{ text: "moq-net", link: "/lib/rs/moq-net" },
								{ text: "moq-tokio", link: "/lib/rs/moq-tokio" },
								{ text: "hang", link: "/lib/rs/hang" },
								{ text: "moq-mux", link: "/lib/rs/moq-mux" },
								{ text: "moq-video", link: "/lib/rs/moq-video" },
								{ text: "moq-audio", link: "/lib/rs/moq-audio" },
								{ text: "moq-auth", link: "/lib/rs/moq-auth" },
								{ text: "moq-json", link: "/lib/rs/moq-json" },
								{ text: "kio", link: "/lib/rs/kio" },
							],
						},
						{
							text: "TypeScript",
							link: "/lib/js/",
							items: [
								{ text: "@moq/net", link: "/lib/js/net" },
								{ text: "@moq/hang", link: "/lib/js/hang" },
								{ text: "@moq/watch", link: "/lib/js/watch" },
								{ text: "@moq/publish", link: "/lib/js/publish" },
								{ text: "@moq/room", link: "/lib/js/room" },
								{ text: "@moq/auth", link: "/lib/js/auth" },
								{ text: "@moq/signals", link: "/lib/js/signals" },
								{ text: "@moq/clock", link: "/lib/js/clock" },
								{ text: "@moq/json", link: "/lib/js/json" },
								{ text: "Frameworks", link: "/lib/js/frameworks" },
								{ text: "API reference", link: "/lib/js/api/" },
							],
						},
						{ text: "Swift", link: "/lib/swift/" },
						{ text: "Kotlin", link: "/lib/kt/" },
						{ text: "Python", link: "/lib/py/" },
						{ text: "Go", link: "/lib/go/" },
						{ text: "C++", link: "/lib/cpp/" },
						{ text: "C", link: "/lib/c/" },
						{ text: "Layers", link: "/lib/layers" },
					],
				},
			],

			"/lib/js/api/": [
				{ text: "TypeScript", link: "/lib/js/" },
				{ text: "API reference", link: "/lib/js/api/", items: api },
			],
		},

		// GitHub and Discord stay here so the mobile overlay still has them.
		// theme/Community.vue is the desktop pair, with live counts and the
		// hand-drawn icons from moq.dev; custom.css hides these two in the
		// navbar so they do not duplicate.
		socialLinks: [
			{ icon: "github", link: "https://github.com/moq-dev/moq" },
			{ icon: "discord", link: "https://discord.gg/FCYF3p99mr" },
			{ icon: "x", link: "https://x.com/kixelated" },
			{ icon: "bluesky", link: "https://bsky.app/profile/kixel.me" },
			{ icon: "linkedin", link: "https://www.linkedin.com/in/luke-curley-635a457/" },
		],

		editLink: {
			// /draft/ pages are generated, so edits go to the kramdown-rfc source
			// instead. VitePress ships this function to the browser by stringifying
			// it, so it has to stay closure-free: no imports, no outer variables.
			// The inverse of `slug()` in drafts.ts.
			pattern: ({ filePath }) => {
				const generated = filePath.startsWith("draft/") && filePath !== "draft/index.md";
				const slug = filePath.slice("draft/".length);
				const path = generated
					? `drafts/${slug.startsWith("draft-") ? slug : `draft-lcurley-${slug}`}`
					: `doc/${filePath}`;
				return `https://github.com/moq-dev/moq/edit/main/${path}`;
			},
			text: "Edit this page on GitHub",
		},

		// A server-only build (`vitepress build --mpa`, which local checks run) ships no client app
		// to load a search index, so it skips building one.
		search: process.argv.includes("--mpa") ? undefined : { provider: "local" },

		lastUpdated: {
			text: "Last updated",
		},

		footer: {
			message: "Licensed under MIT or Apache-2.0",
			copyright: "Copyright © 2026-present moq.dev",
		},
	},

	markdown: {
		theme: "github-dark",
		lineNumbers: true,
	},

	vite: {
		plugins: [
			{
				name: "moq-python-reference",
				async config(_, { command }) {
					// Client and SSR builds load this plugin separately.
					python ??= pythonReference();
					if (command === "serve") {
						installPythonReference(
							await python,
							fileURLToPath(new URL("../public/lib/py/api/", import.meta.url)),
						);
					} else {
						// Observe an early failure immediately. buildEnd propagates it.
						void python.catch(() => {});
					}
				},
			},
		],
	},

	// Keep instructions, contributor specs, and verbatim public assets out of the page tree.
	srcExclude: ["AGENTS.md", "public/**", "concept/audio-jitter/SPEC.md", "lib/js/api/summary.md"],

	// Points agents at each page's Markdown twin and the index of them, which buildEnd writes.
	transformHead: ({ page }) => [
		...(page === "404.md"
			? []
			: [
					[
						"link",
						{ rel: "alternate", type: "text/markdown", href: `/${markdownPath(page)}` },
					] satisfies HeadConfig,
				]),
		["link", { rel: "describedby", href: "/llms.txt" }],
	],

	// A build writes into its own output so a running dev server keeps its reference.
	async buildEnd(site) {
		const { outDir } = site;
		const dead = deadSidebarLinks(site);
		if (dead.length) throw new Error(`sidebar links name no page: ${dead.join(", ")}`);
		if (!process.argv.includes("--mpa")) writeLlms(site);
		publishSkill(outDir);
		installPythonReference(await (python ?? pythonReference()), join(outDir, "lib/py/api"));
		// VitePress checks that a linked page exists, not the section within it.
		const broken = brokenFragments(outDir);
		if (broken.length > 0) throw new Error(`Links to missing sections:\n${broken.join("\n")}`);
	},

	ignoreDeadLinks: [
		// Localhost URLs are intentional for development examples and aren't
		// reachable at build time (e.g. the relay on :4443, the dev server on :5173).
		/^https?:\/\/localhost(:\d+)?(\/|\?|#|$)/,
	],
});
