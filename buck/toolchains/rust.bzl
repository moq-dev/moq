load("@prelude//rust:rust_toolchain.bzl", "PanicRuntime", "RustToolchainInfo")

# A Rust toolchain from a sysroot directory Buck downloads itself, so builds need no rustc on PATH.
def _pinned_rust_toolchain_impl(ctx):
    root = ctx.attrs.sysroot[DefaultInfo].default_outputs[0]
    return [
        DefaultInfo(),
        RustToolchainInfo(
            clippy_driver = RunInfo(args = cmd_args(root, format = "{}/bin/clippy-driver")),
            compiler = RunInfo(args = cmd_args(root, format = "{}/bin/rustc")),
            default_edition = ctx.attrs.default_edition,
            panic_runtime = PanicRuntime("unwind"),
            rustc_flags = ctx.attrs.rustc_flags,
            rustc_target_triple = "x86_64-unknown-linux-gnu",
            rustdoc = RunInfo(args = cmd_args(root, format = "{}/bin/rustdoc")),
        ),
    ]

pinned_rust_toolchain = rule(
    impl = _pinned_rust_toolchain_impl,
    attrs = {
        "default_edition": attrs.option(attrs.string(), default = None),
        "rustc_flags": attrs.list(attrs.arg(), default = []),
        "sysroot": attrs.exec_dep(providers = [DefaultInfo]),
    },
    is_toolchain_rule = True,
)
