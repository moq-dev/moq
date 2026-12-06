import { Failure } from "./failure.ts";

/**
 * The draft profile a credential names, also its HKDF salt. Only the finished `moq-e2ee-01`
 * exists; another profile is another format. Mirrors `moq_e2ee::Profile`.
 */
export type Profile = "moq-e2ee-01";

/** Check that `text` names a profile this package implements; throws {@link Failure} `profile` otherwise. */
export function parse(text: string): Profile {
	if (text !== "moq-e2ee-01") throw new Failure("profile");
	return text;
}
