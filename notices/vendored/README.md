# Vendored license texts

Crates published to crates.io without their license files, so `sh/notices.py`
reads their notice from here instead (its `VENDORED` maps each crate version to
a directory, so a bump rechecks whether the new release ships its own). Each file's content is copied verbatim, under a plain-text name,
from the upstream repository at the commit the crate's `.cargo_vcs_info.json`
names, unless noted otherwise.

| Directory | Crates | Source |
| --- | --- | --- |
| `cookie-factory` | cookie-factory | [rust-bakery/cookie-factory@d36b805](https://github.com/rust-bakery/cookie-factory/blob/d36b805dbd7dd65f2df947235c5bcc573afe2c76/LICENSES/MIT.txt) |
| `ebml-iterable` | ebml-iterable-specification | [austinleroy/ebml-iterable@1e7cf30](https://github.com/austinleroy/ebml-iterable/blob/1e7cf300fc4023fe79f11568a8bb9d8eb1c8adbd/LICENSE) (the crate records no commit) |
| `keyed_priority_queue` | keyed_priority_queue | [AngelicosPhosphoros/keyed_priority_queue@2656a97](https://github.com/AngelicosPhosphoros/keyed_priority_queue/blob/2656a970a1ff174010bb8ebfb676f922d2d59599/LICENSE.md) |
| `objc2` | block2, objc-sys, objc2, objc2-app-kit, objc2-encode, objc2-foundation, objc2-ui-kit | `LICENSE.txt` from [madsmtm/objc2@4fc083f](https://github.com/madsmtm/objc2/blob/4fc083f1c6d6784577e38b0ee8dbd344481e2fd2/LICENSE.txt), the MIT notice; `LICENSE-current.txt` is `LICENSE.md` from [madsmtm/objc2@d7d2fa2](https://github.com/madsmtm/objc2/blob/d7d2fa23ceaa5e6096c923b081040e5d81b3b9df/LICENSE.md), which replaced it |
| `sonora` | sonora-aec3 | [dignifiedquire/sonora@1632d47](https://github.com/dignifiedquire/sonora/blob/1632d47c1e77d0857f9145bd175134b348541e11/LICENSE) |

The upstream repositories of these crates hold no license text, so each file is
the license their manifest declares, with the copyright of their manifest's
`authors`. openh264's README confirms it ("Wrapper code is BSD-2, Ralf
Biedert"); dispatch and hex-slice name no holder anywhere else:

| Directory | Crate | License | Repository |
| --- | --- | --- | --- |
| `dispatch` | dispatch | MIT | [SSheldon/rust-dispatch](https://github.com/SSheldon/rust-dispatch) |
| `hex-slice` | hex-slice | MIT | [cstorey/hex-slice](https://github.com/cstorey/hex-slice) |
| `openh264` | openh264 | BSD-2-Clause | [ralfbiedert/openh264-rs](https://github.com/ralfbiedert/openh264-rs) |
