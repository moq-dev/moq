// List the declarations a model's Coverage table can name in a TypeScript file.
import { parse } from "@babel/parser";

const file = process.argv[2];
const { program } = parse(await Bun.file(file).text(), {
	sourceFilename: file,
	sourceType: "unambiguous",
	plugins: ["typescript"],
});
const symbols = new Set<string>();

type Statement = (typeof program.body)[number];
type Class = Extract<Statement, { type: "ClassDeclaration" }>;

type Expression = Extract<Statement, { type: "ExpressionStatement" }>["expression"];
type ObjectLiteral = Extract<Expression, { type: "ObjectExpression" }>;

function addMember(owner: string, member: Class["body"]["body"][number] | ObjectLiteral["properties"][number]) {
	if (!("key" in member)) return;
	const key = member.key;
	let name: string;
	if (key.type === "StringLiteral") name = key.value;
	else if ("computed" in member && member.computed) return;
	else if (key.type === "Identifier") name = key.name;
	else if (key.type === "PrivateName") name = `#${key.id.name}`;
	else return;
	symbols.add(`${owner}.${name}`);
}

for (const statement of program.body) {
	const decl =
		statement.type === "ExportNamedDeclaration" || statement.type === "ExportDefaultDeclaration"
			? statement.declaration
			: statement;
	switch (decl?.type) {
		case "ClassDeclaration":
			if (decl.id) {
				symbols.add(decl.id.name);
				for (const member of decl.body.body) addMember(decl.id.name, member);
			}
			break;
		case "FunctionDeclaration":
		case "TSDeclareFunction":
		case "TSInterfaceDeclaration":
		case "TSTypeAliasDeclaration":
			if (decl.id) symbols.add(decl.id.name);
			break;
		case "VariableDeclaration":
			if (decl.kind !== "const") break;
			for (const { id, init } of decl.declarations) {
				if (id.type !== "Identifier") continue;
				symbols.add(id.name);
				let value = init;
				while (value?.type === "TSAsExpression" || value?.type === "TSSatisfiesExpression")
					value = value.expression;
				if (value?.type === "ObjectExpression") {
					for (const member of value.properties) addMember(id.name, member);
				}
			}
			break;
		default:
			// Every other statement declares no symbol to cover.
			break;
	}
}
console.log(JSON.stringify([...symbols]));
