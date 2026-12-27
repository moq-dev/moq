/** Shared DOM helpers for custom elements and overlays. @module */

/** Importable without a DOM. Keep the native base in declarations. @internal */
export const HTMLElement = globalThis.HTMLElement ?? (class {} as typeof globalThis.HTMLElement);

// Constructable stylesheets are tied to the Window that created them. Keep one sheet per document and
// stylesheet text so reconnects and overlays moving between documents do not synchronously parse CSS
// again. The map stays private because the helper only serves the bundled element implementations.
const sheets = new WeakMap<Document, Map<string, CSSStyleSheet>>();

/** Get a cached constructable stylesheet for `document`, or undefined when the realm has no CSSOM. @internal */
export function stylesheet(document: Document | null | undefined, css: string): CSSStyleSheet | undefined {
	if (!document) return undefined;
	const view = document.defaultView;
	if (!view) return undefined;
	const CSSStyleSheet = view.CSSStyleSheet;
	if (typeof CSSStyleSheet !== "function") return undefined;
	let cached = sheets.get(document);
	if (!cached) {
		cached = new Map();
		sheets.set(document, cached);
	}
	let sheet = cached.get(css);
	if (!sheet) {
		sheet = new CSSStyleSheet();
		sheet.replaceSync(css);
		cached.set(css, sheet);
	}
	return sheet;
}
