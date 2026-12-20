/**
 * Compute the wire `(id, tie)` for a frame at `dts` in group `groupId` following `prior`
 * (the previous frame's Object ID, if any), per draft-lcurley-moq-timestamp.
 */
export function timestampObjectId(
	groupId: bigint,
	prior: bigint | undefined,
	dts: bigint,
): { id: bigint; tie: bigint } {
	const minOid = prior === undefined ? 0n : prior + 1n;
	const desired = dts > groupId ? dts - groupId : 0n;
	let id = minOid;
	if (desired > id) id = desired;
	const tie = groupId + id > dts ? groupId + id - dts : 0n;
	return { id, tie };
}
