import { afterEach, expect, test } from "bun:test";
import { DOMParser as XmlDomParser } from "@xmldom/xmldom";
import { parse, XML_NAMESPACE } from "./xml.ts";

const LIMITS = { elements: 16, depth: 8, attributes: 8 };
const TT = `xmlns="http://www.w3.org/ns/ttml"`;
const shim = globalThis.DOMParser;
afterEach(() => {
	globalThis.DOMParser = shim;
});

// A DOMParser that answers every document with `doc`, as one browser engine shapes it.
function answer(doc: (text: string) => unknown): void {
	const parser = class {
		parseFromString(text: string) {
			return doc(text);
		}
	};
	Object.defineProperty(globalThis, "DOMParser", { value: parser, configurable: true, writable: true });
}

test("normalizes literal attribute whitespace but keeps whitespace a character reference makes", () => {
	const root = parse(`<tt ${TT} v="x\ty&#10;z&#9;"/>`, LIMITS);
	expect(root.attributes.get("v")).toBe("x y\nz\t");
});

test("keys prefixed attributes by namespace and drops comments and processing instructions", () => {
	const root = parse(
		`<?xml version="1.0"?><tt ${TT} xmlns:tts="http://www.w3.org/ns/ttml#styling" xml:lang="en" xml:space="preserve"><?pi x?><!--c--><p tts:color="red">a<![CDATA[<b>]]></p></tt>`,
		LIMITS,
	);
	expect(root.attributes.get(`{${XML_NAMESPACE}}lang`)).toBe("en");
	expect(root.attributes.get(`{${XML_NAMESPACE}}space`)).toBe("preserve");
	expect(root.children).toHaveLength(1);
	const p = root.children[0] as Exclude<(typeof root.children)[0], string>;
	expect(p.attributes.get("{http://www.w3.org/ns/ttml#styling}color")).toBe("red");
	expect(p.children).toEqual(["a", "<b>"]);
});

test("refuses a DOCTYPE or entity declaration before parsing", () => {
	answer(() => {
		throw new Error("parsed");
	});
	expect(() => parse(`<!DOCTYPE tt><tt ${TT}/>`, LIMITS)).toThrow(/DOCTYPE/);
	expect(() => parse(`<tt ${TT}><!ENTITY x "y"></tt>`, LIMITS)).toThrow(/DOCTYPE/);
});

test("refuses a parse error whether it is the root, as Gecko writes it, or inside the tree, as Chromium does", () => {
	expect(() => parse(`<tt ${TT}><p></tt>`, LIMITS)).toThrow(/well-formed/);
	answer((text) => {
		const doc = new XmlDomParser().parseFromString(text, "application/xml");
		const error = doc.createElementNS("http://www.w3.org/1999/xhtml", "parsererror");
		doc.documentElement?.insertBefore(error, doc.documentElement.firstChild);
		return doc;
	});
	expect(() => parse(`<tt ${TT}><p/></tt>`, LIMITS)).toThrow(/well-formed/);
});

test("refuses a root that is not tt in the TTML namespace", () => {
	expect(() => parse(`<tt/>`, LIMITS)).toThrow(/root/);
	expect(() => parse(`<html ${TT}/>`, LIMITS)).toThrow(/root/);
});

test("caps elements, depth, and attributes", () => {
	expect(() => parse(`<tt ${TT}>${"<br/>".repeat(16)}</tt>`, LIMITS)).toThrow(/too many elements/);
	expect(() => parse(`<tt ${TT}>${"<div>".repeat(8)}${"</div>".repeat(8)}</tt>`, LIMITS)).toThrow(/too deeply/);
	const attrs = Array.from({ length: 9 }, (_, i) => `a${i}="x"`).join(" ");
	expect(() => parse(`<tt ${TT} ${attrs}/>`, LIMITS)).toThrow(/too many attributes/);
});
