import type MoqPublish from "../dist/element.js";
import type { Signals } from "../dist/index.js";

declare const element: MoqPublish;
const error: Signals.Getter<Error | undefined> = element.cameraError;
void error;
// @ts-expect-error Only the element clears a camera failure.
element.cameraError.set(undefined);
