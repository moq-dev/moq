/**
 * The page's capture devices, throwing a readable error where the browser hides them.
 *
 * Browsers leave out `navigator.mediaDevices` on a page that isn't a secure context, such as one opened
 * from a LAN address over HTTP.
 */
export function mediaDevices(kind: "camera" | "microphone" | "screen"): MediaDevices {
	const devices = availableDevices();
	if (!devices) {
		throw new Error(
			`${kind} capture is unavailable: navigator.mediaDevices needs a secure context, so serve the page over HTTPS or from localhost`,
		);
	}
	return devices;
}

/** The page's capture devices, or undefined where the browser hides them. See {@link mediaDevices}. */
export function availableDevices(): MediaDevices | undefined {
	// The DOM types claim it always exists.
	return globalThis.navigator?.mediaDevices as MediaDevices | undefined;
}
