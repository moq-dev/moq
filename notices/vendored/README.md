# Vendored license texts

Crates published to crates.io without their license files, so a clarification
in `../../about.toml` gives cargo-about their notice from here instead, pinned by
checksum. Each file's content is copied verbatim, under a plain-text name, from
the upstream repository at the commit the crate's `.cargo_vcs_info.json` names,
unless noted otherwise; check a bumped release against it, and whether it now
ships its own.

| Directory | Crates | Source |
| --- | --- | --- |
| `cookie-factory` | cookie-factory | [rust-bakery/cookie-factory@d36b805](https://github.com/rust-bakery/cookie-factory/blob/d36b805dbd7dd65f2df947235c5bcc573afe2c76/LICENSES/MIT.txt) |
| `ebml-iterable` | ebml-iterable-specification | [austinleroy/ebml-iterable@1e7cf30](https://github.com/austinleroy/ebml-iterable/blob/1e7cf300fc4023fe79f11568a8bb9d8eb1c8adbd/LICENSE) (the crate records no commit) |
| `keyed_priority_queue` | keyed_priority_queue | [AngelicosPhosphoros/keyed_priority_queue@2656a97](https://github.com/AngelicosPhosphoros/keyed_priority_queue/blob/2656a970a1ff174010bb8ebfb676f922d2d59599/LICENSE.md) |
| `objc2` | block2, objc-sys, objc2, objc2-app-kit, objc2-encode, objc2-foundation, objc2-ui-kit | `LICENSE.txt` from [madsmtm/objc2@4fc083f](https://github.com/madsmtm/objc2/blob/4fc083f1c6d6784577e38b0ee8dbd344481e2fd2/LICENSE.txt), the MIT notice; `LICENSE-current.txt` is `LICENSE.md` from [madsmtm/objc2@d7d2fa2](https://github.com/madsmtm/objc2/blob/d7d2fa23ceaa5e6096c923b081040e5d81b3b9df/LICENSE.md), which replaced it |
| `sonora` | sonora-aec3 | [dignifiedquire/sonora@1632d47](https://github.com/dignifiedquire/sonora/blob/1632d47c1e77d0857f9145bd175134b348541e11/LICENSE) |
| `usage` | usage-argv, usage-config, usage-rs | [jdx/usage@50e035d](https://github.com/jdx/usage/blob/50e035d5/LICENSE) (7.5.0), identical at [8264d80](https://github.com/jdx/usage/blob/8264d80d/LICENSE) (7.4.1) |

The upstream repositories of these crates hold no license text, so each file is
the license their manifest declares, with the copyright of their manifest's
`authors`. openh264's README confirms it ("Wrapper code is BSD-2, Ralf
Biedert"); dispatch and hex-slice name no holder anywhere else, so their files
say the holder is the manifest's author:

| Directory | Crates | License | Repository |
| --- | --- | --- | --- |
| `dispatch` | dispatch | MIT | [SSheldon/rust-dispatch](https://github.com/SSheldon/rust-dispatch) |
| `hex-slice` | hex-slice | MIT | [cstorey/hex-slice](https://github.com/cstorey/hex-slice) |
| `openh264` | openh264, openh264-sys2 | BSD-2-Clause | [ralfbiedert/openh264-rs](https://github.com/ralfbiedert/openh264-rs) |

These files were checked against dispatch 0.2.0, hex-slice 0.1.4, and openh264 and
openh264-sys2 0.9.10, the versions `AUTHORED` in `../../sh/notices.sh` lists.
Generating notices with any other version fails until it is checked again, as a
checksum of our own copy cannot notice a new release adding or changing a license.

License headers of individual source files, which a crate's own license files do
not cover, are not copied here: the crate's clarification ships the header from its
own source with `start` and `end`, checksummed there, beside its license files. They
cover futures-channel's `src/mpsc/queue.rs` (BSD-2-Clause, Dmitry Vyukov),
openh264-sys2's `upstream/codec/common/arm64/arm_aarch64_common.h` (BSD-2-Clause,
ARM Ltd.), which its AArch64 assembly includes, and rustls-webpki's
`src/subject_name/mod.rs` (ISC, Rafael Fernández López) and `src/crl/mod.rs` (ISC,
Daniel McCarney).
