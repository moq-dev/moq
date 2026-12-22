/** The namespace the `xml:` prefix is bound to. */
export const XML_NAMESPACE = "http://www.w3.org/XML/1998/namespace";

/** A parsed element. Attribute keys are `{namespace}local` when prefixed, else the bare local name. */
export type Element = {
	name: string;
	namespace: string | undefined;
	attributes: Map<string, string>;
	children: (Element | string)[];
};

/** How much of a document the parser accepts before refusing it. */
export type Limits = {
	elements: number;
	depth: number;
	attributes: number;
};

const NAME = /[\p{L}_][\p{L}\p{N}_.\-:\u00B7]*/uy;
const SPACE = /[ \t\r\n]*/y;
const ENTITIES: Record<string, string> = { lt: "<", gt: ">", amp: "&", quot: '"', apos: "'" };

/**
 * Parse a well-formed XML document into its root element, refusing a DOCTYPE, an unknown entity, an
 * unbound prefix, or anything past `limits`.
 *
 * Comments and processing instructions are dropped; CDATA becomes text. No external resource is
 * ever fetched, so a document is only as large as its own bytes.
 */
export function parse(text: string, limits: Limits): Element {
	return new Parser(text.replace(/^\uFEFF/, ""), limits).document();
}

class Parser {
	#text: string;
	#limits: Limits;
	#at = 0;
	#elements = 0;

	constructor(text: string, limits: Limits) {
		this.#text = text;
		this.#limits = limits;
	}

	document(): Element {
		this.#misc();
		if (!this.#text.startsWith("<", this.#at)) throw new Error("XML has no root element");
		const root = this.#element(new Map([["xml", XML_NAMESPACE]]), 1);
		this.#misc();
		if (this.#at !== this.#text.length) throw new Error("XML has content after the root element");
		return root;
	}

	// Whitespace, comments, and processing instructions outside the root.
	#misc(): void {
		for (;;) {
			this.#space();
			if (this.#text.startsWith("<?", this.#at)) this.#skip("?>");
			else if (this.#text.startsWith("<!--", this.#at)) this.#skip("-->");
			else if (this.#text.startsWith("<!", this.#at)) throw new Error("XML DOCTYPE is refused");
			else return;
		}
	}

	#element(scope: Map<string, string>, depth: number): Element {
		if (depth > this.#limits.depth) throw new Error("XML nests too deeply");
		if (++this.#elements > this.#limits.elements) throw new Error("XML has too many elements");
		this.#at++; // <
		const qname = this.#name();

		const raw: [string, string][] = [];
		for (;;) {
			const spaced = this.#space();
			if (this.#text.startsWith("/>", this.#at) || this.#text.startsWith(">", this.#at)) break;
			if (!spaced) throw new Error("XML attributes must be separated by whitespace");
			const name = this.#name();
			this.#space();
			this.#expect("=");
			this.#space();
			raw.push([name, this.#value()]);
			if (raw.length > this.#limits.attributes) throw new Error("XML element has too many attributes");
		}

		// Namespace declarations apply to the element that carries them, so read them first.
		let inner = scope;
		for (const [name, value] of raw) {
			if (name === "xmlns" || name.startsWith("xmlns:")) {
				if (inner === scope) inner = new Map(scope);
				inner.set(name === "xmlns" ? "" : name.slice(6), value);
			}
		}

		const [prefix, local] = split(qname);
		const namespace = prefix === undefined ? inner.get("") || undefined : resolve(inner, prefix);
		const attributes = new Map<string, string>();
		for (const [name, value] of raw) {
			if (name === "xmlns" || name.startsWith("xmlns:")) continue;
			const [attrPrefix, attrLocal] = split(name);
			const key = attrPrefix === undefined ? attrLocal : `{${resolve(inner, attrPrefix)}}${attrLocal}`;
			if (attributes.has(key)) throw new Error(`XML attribute ${name} is repeated`);
			attributes.set(key, value);
		}

		const element: Element = { name: local, namespace, attributes, children: [] };
		if (this.#text.startsWith("/>", this.#at)) {
			this.#at += 2;
			return element;
		}
		this.#at++; // >

		for (;;) {
			const lt = this.#text.indexOf("<", this.#at);
			if (lt < 0) throw new Error(`XML element ${qname} is not closed`);
			if (lt > this.#at) element.children.push(decode(this.#text.slice(this.#at, lt)));
			this.#at = lt;
			if (this.#text.startsWith("</", this.#at)) {
				this.#at += 2;
				if (this.#name() !== qname) throw new Error(`XML element ${qname} is closed by another`);
				this.#space();
				this.#expect(">");
				return element;
			}
			if (this.#text.startsWith("<!--", this.#at)) this.#skip("-->");
			else if (this.#text.startsWith("<?", this.#at)) this.#skip("?>");
			else if (this.#text.startsWith("<![CDATA[", this.#at)) {
				const end = this.#text.indexOf("]]>", this.#at);
				if (end < 0) throw new Error("XML CDATA is not closed");
				element.children.push(this.#text.slice(this.#at + 9, end));
				this.#at = end + 3;
			} else if (this.#text.startsWith("<!", this.#at)) throw new Error("XML declaration inside an element");
			else element.children.push(this.#element(inner, depth + 1));
		}
	}

	#name(): string {
		NAME.lastIndex = this.#at;
		const match = NAME.exec(this.#text);
		if (!match) throw new Error("XML name expected");
		this.#at = NAME.lastIndex;
		return match[0];
	}

	#value(): string {
		const quote = this.#text[this.#at];
		if (quote !== '"' && quote !== "'") throw new Error("XML attribute value must be quoted");
		const end = this.#text.indexOf(quote, this.#at + 1);
		if (end < 0) throw new Error("XML attribute value is not closed");
		const value = this.#text.slice(this.#at + 1, end);
		if (value.includes("<")) throw new Error("XML attribute value contains <");
		this.#at = end + 1;
		// Literal whitespace normalizes; whitespace a character reference writes stays (XML 1.0 §3.3.3).
		return decode(value.replace(/[\t\r\n]/g, " "));
	}

	#space(): boolean {
		SPACE.lastIndex = this.#at;
		SPACE.exec(this.#text);
		const moved = SPACE.lastIndex > this.#at;
		this.#at = SPACE.lastIndex;
		return moved;
	}

	#expect(token: string): void {
		if (!this.#text.startsWith(token, this.#at)) throw new Error(`XML expected ${token}`);
		this.#at += token.length;
	}

	#skip(end: string): void {
		const at = this.#text.indexOf(end, this.#at);
		if (at < 0) throw new Error(`XML ${end} is missing`);
		this.#at = at + end.length;
	}
}

function split(qname: string): [string | undefined, string] {
	const colon = qname.indexOf(":");
	if (colon < 0) return [undefined, qname];
	const prefix = qname.slice(0, colon);
	const local = qname.slice(colon + 1);
	if (!prefix || !local || local.includes(":")) throw new Error(`XML name ${qname} is malformed`);
	return [prefix, local];
}

function resolve(scope: Map<string, string>, prefix: string): string {
	const namespace = scope.get(prefix);
	if (!namespace) throw new Error(`XML prefix ${prefix} is not bound`);
	return namespace;
}

// Replace character and predefined entity references, refusing any other.
function decode(text: string): string {
	if (!text.includes("&")) return text;
	return text.replace(/&([^;&]*);?/g, (match, name: string) => {
		if (!match.endsWith(";")) throw new Error("XML entity is not terminated");
		if (Object.hasOwn(ENTITIES, name)) return ENTITIES[name];
		const code = /^#x[0-9a-fA-F]+$/.test(name)
			? Number.parseInt(name.slice(2), 16)
			: /^#[0-9]+$/.test(name)
				? Number.parseInt(name.slice(1), 10)
				: Number.NaN;
		if (!Number.isInteger(code) || code < 1 || code > 0x10ffff || (code >= 0xd800 && code <= 0xdfff)) {
			throw new Error(`XML entity &${name}; is not supported`);
		}
		return String.fromCodePoint(code);
	});
}
