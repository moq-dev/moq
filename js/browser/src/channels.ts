/**
 * Fit owned PCM planes to a fixed speaker layout. Preserve the front pair and mix
 * quad and 5.1 down as Web Audio does, so dialogue in the center survives a swap.
 * Each returned plane has its own buffer for transfer to an AudioWorklet.
 */
export function remix(planes: Float32Array[], count: number): Float32Array[] {
	if (planes.length === count) return planes;
	const samples = planes[0].length;
	if (planes.length > count && (planes.length === 4 || planes.length === 6)) {
		const [left, right, center] = planes;
		const [rearLeft, rearRight] = planes.slice(-2);
		for (let i = 0; i < samples; i++) {
			if (planes.length === 6) {
				left[i] += Math.SQRT1_2 * (center[i] + rearLeft[i]);
				right[i] += Math.SQRT1_2 * (center[i] + rearRight[i]);
			} else {
				left[i] = (left[i] + rearLeft[i]) / 2;
				right[i] = (right[i] + rearRight[i]) / 2;
			}
		}
		planes.length = 2;
	}
	if (count === 1) {
		for (let i = 0; i < samples; i++) planes[0][i] = (planes[0][i] + planes[1][i]) / 2;
	} else if (planes.length === 1) planes.push(planes[0].slice());
	while (planes.length < count) planes.push(new Float32Array(samples));
	planes.length = count;
	return planes;
}
