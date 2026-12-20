/**
 * The name of an entry's track in its broadcast: its `track` when set, otherwise its ID (its key
 * in the catalog). Every reader subscribes through this so the two never diverge. Mirrors Rust's
 * `Reference::track`.
 */
export function track(
	config: {
		/** The track name the entry overrides its ID with, if any. */
		track?: string;
	},
	id: string,
): string {
	return config.track ?? id;
}
