import { expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { declarations } from "./declarations";

test("the local site tracks public declarations and TSDoc through re-exports", () => {
	const dir = mkdtempSync(join(tmpdir(), "moq-declarations-"));
	try {
		const write = (name: string, text: string) => writeFileSync(join(dir, name), text);
		write("package.json", JSON.stringify({ exports: { ".": { types: "./index.d.ts" } } }));
		write("index.d.ts", 'export * as API from "./api.ts";');
		write("api.d.ts", 'export { read } from "./internal.ts";');
		const source = 'import * as dep from "./dep.ts";\n/** Read. */\nexport declare function read(): dep.Type;\n';
		write("internal.d.ts", source);
		write("dep.d.ts", "export type Type = number;");
		const key = declarations(dir);
		write("internal.d.ts", `${source}/** Private. */\nexport declare const extra = 1;`);
		expect(declarations(dir)).toBe(key);
		write("internal.d.ts", source.replace("Read.", "Changed."));
		expect(declarations(dir)).not.toBe(key);
		write("internal.d.ts", source);
		write("dep.d.ts", "export type Type = string;");
		expect(declarations(dir)).not.toBe(key);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});
