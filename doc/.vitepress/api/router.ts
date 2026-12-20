// One page per package entrypoint, such as `net.md` for `@moq/net` and `net/prefix.md` for
// `@moq/net/prefix`. Every symbol on it, namespace members included, gets an anchor.
import {
	type DeclarationReflection,
	type PageDefinition,
	PageKind,
	Reflection,
	ReflectionKind,
	type RouterTarget,
	Slugger,
} from "typedoc";
import { ModuleRouter } from "typedoc-plugin-markdown";

// typedoc-vitepress-theme re-slugs the anchor of every link it rewrites, so an anchor must
// already be in its form or the link and the heading's `{#anchor}` disagree.
class Anchors extends Slugger {
	override slug(value: string) {
		const slug = value
			.toLowerCase()
			.replace(/[^a-z0-9]+/g, "-")
			.replace(/^-+|-+$/g, "")
			.replace(/^(\d)/, "_$1");
		return super.slug(slug || "_");
	}
}

/** Routes each entrypoint module to its own page, named by its import specifier without the scope. */
export class EntrypointRouter extends ModuleRouter {
	override buildChildPages(reflection: Reflection, pages: PageDefinition[]) {
		if (!reflection.kindOf(ReflectionKind.Module))
			throw new Error(`unexpected top-level ${reflection.getFullName()}`);
		const entries = reflection.isDeclaration()
			? (reflection.children ?? []).filter((child) => child.kindOf(ReflectionKind.Module))
			: [];
		if (entries.length === 0) return this.page(reflection, pages);
		for (const entry of entries) this.page(entry, pages);
		// The package itself links to its main entrypoint.
		const main = entries.find((entry) => entry.name === reflection.name);
		if (!main) throw new Error(`${reflection.name} has no "." entrypoint`);
		this.fullUrls.set(reflection, this.getFullUrl(main));
	}

	// typedoc-plugin-markdown renders each signature of a type declaration's method as a copy of
	// the method, which these reflection-keyed maps miss, so the row lost the anchor links to.
	// The copy of the first signature stands for the method, keeping its anchor unique.
	override hasUrl(target: RouterTarget) {
		return super.hasUrl(this.original(target));
	}

	override getAnchor(target: RouterTarget) {
		return super.getAnchor(this.original(target));
	}

	private original(target: RouterTarget): RouterTarget {
		if (!(target instanceof Reflection) || !target.isDeclaration() || this.fullUrls.has(target)) return target;
		const original = this.anchored.get(target.id);
		// Accessor copies carry no signatures, so they never stand for the declaration.
		const first = target.signatures?.[0];
		return first && first === original?.signatures?.[0] ? original : target;
	}

	private anchored = new Map<number, DeclarationReflection>();

	override buildAnchors(target: RouterTarget, pageTarget: RouterTarget) {
		super.buildAnchors(target, pageTarget);
		if (target instanceof Reflection && target.isDeclaration() && this.anchors.has(target))
			this.anchored.set(target.id, target);
	}

	private page(reflection: Reflection, pages: PageDefinition[]) {
		const url = this.getFileName(reflection.name.replace(/^@[^/]+\//, ""));
		this.fullUrls.set(reflection, url);
		this.sluggers.set(reflection, new Anchors(this.sluggerConfiguration));
		pages.push({ kind: PageKind.Reflection, model: reflection, url });
		reflection.traverse((child) => {
			this.buildAnchors(child, reflection);
			return true;
		});
	}
}
