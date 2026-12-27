function baseURI(): string | undefined {
	return globalThis.document?.baseURI ?? globalThis.location?.href;
}

function directory(base: URL): URL {
	// Files resolve inside the directory and libav appends "/<file>" to the href minus its last character,
	// so the href must be exactly the directory: a trailing "/" and no query or fragment, even an empty one.
	if (base.href !== new URL(".", base).href) {
		throw new Error(`assets URL must end with "/" and have no query or fragment: ${base}`);
	}
	return base;
}

/** One package's directory of self-hosted worklets, workers, and wasm, for pages whose CSP refuses blob:. */
export class Directory {
	#url: URL | string | undefined;

	/** Load from files under `url`, which must end with "/" and have no query or fragment, instead of blob: URLs and bundler paths. */
	set(url: string | URL): void {
		const base = baseURI();
		if (base !== undefined || typeof url !== "string") {
			this.#url = directory(new URL(url, base));
			return;
		}

		// SSR can validate a relative reference, but only the real document or worker can resolve it.
		let absolute: URL;
		try {
			absolute = new URL(url);
		} catch {
			directory(new URL(url, "https://assets.invalid/page"));
			this.#url = url;
			return;
		}
		this.#url = directory(absolute);
	}

	/** A relative directory set during SSR resolves once a document or worker location is available. */
	get url(): URL | undefined {
		if (typeof this.#url !== "string") return this.#url;
		const base = baseURI();
		if (base === undefined) return undefined;
		this.#url = directory(new URL(this.#url, base));
		return this.#url;
	}
}
