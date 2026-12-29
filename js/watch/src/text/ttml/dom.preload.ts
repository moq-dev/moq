// Bun has no DOMParser. Give tests xmldom's, made to stop at the first error and answer it the way
// Gecko and the DOM spec do, with a `parsererror` root, so the TTML decoder sees what a browser gives it.
import { DOMImplementation, onErrorStopParsing, DOMParser as XmlDomParser } from "@xmldom/xmldom";

class DOMParser {
	parseFromString(text: string, type: string) {
		try {
			return new XmlDomParser({ onError: onErrorStopParsing }).parseFromString(text, type as "application/xml");
		} catch {
			const gecko = "http://www.mozilla.org/newlayout/xml/parsererror.xml";
			return new DOMImplementation().createDocument(gecko, "parsererror");
		}
	}
}

// xmldom's types are its own, not the DOM's, so the global is set as a plain property.
if (typeof globalThis.DOMParser === "undefined") {
	Object.defineProperty(globalThis, "DOMParser", { value: DOMParser, configurable: true, writable: true });
}
