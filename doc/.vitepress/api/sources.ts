import { TypeScript as ts } from "typedoc";

// Keys the options a parsed and bound file depends on, as TypeScript's language service shares files.
const registry = ts.createDocumentRegistry();

/**
 * Source files parsed once for every program built on its hosts.
 *
 * Each workspace package converts with its own program, yet most reach `@moq/net`'s sources and the
 * same libraries, so sharing parsed (and then bound) files spares re-reading them per package, as
 * TypeScript's language service shares files across projects.
 */
export class Sources {
	#files = new Map<string, ts.SourceFile | undefined>();

	/**
	 * A compiler host for `options` that reads source files through this cache, reporting each path it
	 * reads, with the parsed file (`undefined` if absent) when it reads one as a source.
	 */
	host(options: ts.CompilerOptions, onRead?: (path: string, source?: ts.SourceFile) => void): ts.CompilerHost {
		const host = ts.createCompilerHost(options);
		const { getSourceFile, readFile } = host;
		host.readFile = (path) => {
			onRead?.(path);
			return readFile(path);
		};
		host.getSourceFile = (path, version, onError, create) => {
			const parse = typeof version === "object" ? version : { languageVersion: version };
			// Everything that shapes a file's parse or binding, so a file read under other options, such as
			// another module format, gets its own copy.
			const key = [
				path,
				parse.languageVersion,
				parse.impliedNodeFormat,
				parse.jsDocParsingMode,
				options.strict,
				registry.getKeyForCompilationSettings(options),
			]
				.map((value) => JSON.stringify(value))
				.join("\0");
			if (create || !this.#files.has(key)) this.#files.set(key, getSourceFile(path, version, onError, create));
			const source = this.#files.get(key);
			onRead?.(path, source);
			return source;
		};
		return host;
	}
}
