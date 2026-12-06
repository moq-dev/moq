import type { Catalog } from "@moq/hang";
import type * as Msf from "@moq/msf";
import { toHang } from "../dist/index.js";

// A consumer lists an MSF catalog's renditions by the player's rules, with or without the broadcast path.
declare const msf: Msf.Catalog;
const root: Catalog.Root = toHang(msf);
const withBase: Catalog.Root = toHang(msf, "demo" as never);
void root;
void withBase;
