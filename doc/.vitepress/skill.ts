import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { parse } from "yaml";

/** Publish the discovery index from the exact bytes served alongside it. */
export function publishSkill(outDir: string) {
	const source = readFileSync(new URL("../../skills/moq/SKILL.md", import.meta.url));
	const frontmatter = /^---\r?\n([\s\S]*?)\r?\n---\r?\n/.exec(source.toString());
	if (!frontmatter) throw new Error("Missing MoQ skill frontmatter");
	const { name, description } = parse(frontmatter[1]);
	if (name !== "moq" || typeof description !== "string" || !description.trim()) {
		throw new Error("Invalid MoQ skill metadata");
	}

	const base = "/.well-known/agent-skills";
	const dir = join(outDir, base);
	mkdirSync(join(dir, name), { recursive: true });
	writeFileSync(join(dir, name, "SKILL.md"), source);
	const index = {
		$schema: "https://schemas.agentskills.io/discovery/0.2.0/schema.json",
		skills: [
			{
				name,
				type: "skill-md",
				description,
				url: `${base}/${name}/SKILL.md`,
				digest: `sha256:${createHash("sha256").update(source).digest("hex")}`,
			},
		],
	};
	writeFileSync(join(dir, "index.json"), JSON.stringify(index));
}
