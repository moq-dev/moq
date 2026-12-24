/** The namespace the `xml:` prefix is bound to. */
export const XML_NAMESPACE = "http://www.w3.org/XML/1998/namespace";

const TTML = "http://www.w3.org/ns/ttml";
const XMLNS = "http://www.w3.org/2000/xmlns/";
const ELEMENT_NODE = 1;
const TEXT_NODE = 3;
const CDATA_SECTION_NODE = 4;

/** A parsed element. Attribute keys are `{namespace}local` when prefixed, else the bare local name. */
export type Element = {
	name: string;
	namespace: string | undefined;
	attributes: Map<string, string>;
	children: (Element | string)[];
};

/** How much of a document the walk accepts before refusing it. */
export type Limits = {
	elements: number;
	depth: number;
	attributes: number;
};

/**
 * Parse a TTML document with the browser's `DOMParser` and copy its `tt` root out of the DOM,
 * refusing a DOCTYPE, a parse error, another root, an unbound prefix, or anything past `limits`.
 *
 * Chromium and Firefox both expand the entities a DOCTYPE declares, so a document mentioning a
 * DOCTYPE or an entity declaration never reaches the parser. The engines cap only nesting depth, so
 * the walk caps elements, depth and attributes.
 * Comments and processing instructions are dropped and CDATA becomes text. The parsed nodes are only
 * read, never placed in the page.
 */
export function parse(text: string, limits: Limits): Element {
	if (/<!\s*(DOCTYPE|ENTITY)/i.test(text)) throw new Error("XML DOCTYPE is refused");
	const doc = new DOMParser().parseFromString(text.replace(/^\uFEFF/, ""), "application/xml");
	// Gecko and the spec make `parsererror` the root; Chromium inserts it into the partial tree.
	if (doc.getElementsByTagNameNS("*", "parsererror").length > 0) throw new Error("XML is not well-formed");
	const root = doc.documentElement;
	if (root?.namespaceURI !== TTML || root.localName !== "tt") throw new Error("TTML root is not a tt element");
	let elements = 0;

	const walk = (node: globalThis.Element, depth: number): Element => {
		if (depth > limits.depth) throw new Error("XML nests too deeply");
		if (++elements > limits.elements) throw new Error("XML has too many elements");
		if (node.attributes.length > limits.attributes) throw new Error("XML element has too many attributes");
		if (node.prefix && !node.namespaceURI) throw new Error(`XML prefix ${node.prefix} is not bound`);
		const attributes = new Map<string, string>();
		for (const attr of Array.from(node.attributes)) {
			if (attr.namespaceURI === XMLNS) continue;
			if (attr.prefix && !attr.namespaceURI) throw new Error(`XML prefix ${attr.prefix} is not bound`);
			attributes.set(attr.namespaceURI ? `{${attr.namespaceURI}}${attr.localName}` : attr.localName, attr.value);
		}
		const children: (Element | string)[] = [];
		for (const child of Array.from(node.childNodes)) {
			if (child.nodeType === ELEMENT_NODE) children.push(walk(child as globalThis.Element, depth + 1));
			else if (child.nodeType === TEXT_NODE || child.nodeType === CDATA_SECTION_NODE)
				children.push(child.nodeValue ?? "");
		}
		return { name: node.localName, namespace: node.namespaceURI ?? undefined, attributes, children };
	};
	return walk(root, 1);
}
