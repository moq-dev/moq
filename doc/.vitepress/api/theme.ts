// typedoc-plugin-markdown's theme, with namespaces rendered in full on their entrypoint's page
// instead of as a bare title, since the router gives them no page of their own, and each documented
// object shape a variable's type wraps listed as a table, such as a zod schema's fields.
import {
	type DeclarationReflection,
	i18n,
	type PageEvent,
	ReferenceType,
	type Reflection,
	ReflectionKind,
	ReflectionType,
	type SomeType,
	TupleType,
	UnionType,
} from "typedoc";
import { type MarkdownPageEvent, MarkdownTheme, MarkdownThemeContext } from "typedoc-plugin-markdown";

class Context extends MarkdownThemeContext {
	constructor(...args: ConstructorParameters<typeof MarkdownThemeContext>) {
		super(...args);
		const member = this.partials.member;
		this.partials.member = (model: DeclarationReflection, options) =>
			model.kindOf(ReflectionKind.Namespace)
				? this.partials.memberWithGroups(model, { headingLevel: options.headingLevel + 1 })
				: member(model, options);
		// A constructor's heading is this partial's rather than its title's, so `useCustomAnchors`
		// drops the anchor every `Overrides` line links to.
		const declaration = this.partials.declaration;
		this.partials.declaration = (model: DeclarationReflection, options) => {
			const md = declaration(model, options);
			if (!model.kindOf(ReflectionKind.Variable) || model.type instanceof ReflectionType) return md;
			const level = options?.headingLevel ?? 2;
			const tables = shapes(model.type).map((shape) =>
				this.partials.typeDeclaration(shape, { headingLevel: level }),
			);
			if (!tables.length) return md;
			return [md, `${"#".repeat(level)} ${i18n.theme_type_declaration()}`, ...tables].join("\n\n");
		};
		const ctor = this.partials.constructor;
		this.partials.constructor = (model: DeclarationReflection, options) =>
			ctor(model, options).replace(/^(#+ Constructor)$/m, `$1 {#${this.router.getAnchor(model)}}`);
	}
}

// The object shapes reached through `type`'s type arguments, tuple elements, and union members with
// a documented field, which the default theme only prints as type text.
function shapes(type: SomeType | undefined): DeclarationReflection[] {
	if (type instanceof ReflectionType) {
		const children = type.declaration.children ?? [];
		return children.some((child) => child.hasComment()) ? [type.declaration] : [];
	}
	if (type instanceof ReferenceType) return (type.typeArguments ?? []).flatMap(shapes);
	if (type instanceof TupleType) return type.elements.flatMap(shapes);
	if (type instanceof UnionType) return type.types.flatMap(shapes);
	return [];
}

/** The markdown theme, with inline namespaces and schema fields. */
export class Theme extends MarkdownTheme {
	override getRenderContext(page: MarkdownPageEvent<Reflection>) {
		return new Context(this, page, this.application.options);
	}
}

/** Finish a page for VitePress. */
export function finish(page: PageEvent) {
	if (page.contents === undefined) return;
	// Generated, so there is no page to edit and no history to date it by.
	const frontmatter = "---\neditLink: false\nlastUpdated: false\n---\n\n";
	// Nested namespaces go deeper than h6, the deepest heading markdown has.
	page.contents = frontmatter + page.contents.replace(/^#{7,} /gm, "###### ");
}
