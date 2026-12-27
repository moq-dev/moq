import type { Player } from "../dist/index.js";
import MoqWatchSupport from "../dist/support/element.js";

// A NodeNext consumer resolves the package's declarations, including the bundled private @moq/browser/ui.
declare const player: Player;
const banner: MoqWatchSupport = new MoqWatchSupport();
void player;
void banner;
