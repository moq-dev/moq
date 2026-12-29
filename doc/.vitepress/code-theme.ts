import type { ThemeRegistration } from "vitepress";

// The syntax palette moq.dev uses for its code blocks.
export const codeTheme: ThemeRegistration = {
	name: "moq",
	type: "dark",
	colors: { "editor.background": "#020617", "editor.foreground": "#e2e8f0" },
	tokenColors: [
		{ scope: ["comment", "punctuation.definition.comment"], settings: { foreground: "#64748b" } },
		{ scope: ["string", "markup.inline.raw"], settings: { foreground: "#fde68a" } },
		{ scope: ["keyword", "storage", "entity.name.tag", "markup.heading"], settings: { foreground: "#4ade80" } },
		{ scope: ["constant", "support.constant", "variable.language"], settings: { foreground: "#7dd3fc" } },
		{
			scope: ["entity.name.function", "support.function", "entity.other.attribute-name", "entity.name.type"],
			settings: { foreground: "#c4b5fd" },
		},
		{ scope: ["punctuation", "keyword.operator", "meta.brace"], settings: { foreground: "#94a3b8" } },
	],
};
