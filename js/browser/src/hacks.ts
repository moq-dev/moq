const ua = (globalThis.navigator?.userAgent ?? "").toLowerCase();

/** True when running in Chrome, used to work around https://issues.chromium.org/issues/40504498. */
export const isChrome = ua.includes("chrome");

/** True when running in Firefox, used to work around https://bugzilla.mozilla.org/show_bug.cgi?id=1967793. */
export const isFirefox = ua.includes("firefox");

/**
 * True when running in Safari, whose `hardwareAcceleration` hint we can't trust.
 * Chrome carries `Safari` in its user agent too, so exclude it.
 */
export const isSafari = ua.includes("safari") && !isChrome;
