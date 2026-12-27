import type { Broadcast } from "../dist/index.js";
import MoqPublishSupport from "../dist/support/element.js";

// A NodeNext consumer resolves the package's declarations, including the bundled private @moq/browser/ui.
declare const broadcast: Broadcast;
const banner: MoqPublishSupport = new MoqPublishSupport();
void broadcast;
void banner;
