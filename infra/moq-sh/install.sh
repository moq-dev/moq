#!/bin/sh
# Install or upgrade moq or moq-relay from its GitHub release, served at https://moq.sh:
#
#   curl -fsSL https://moq.sh | sh
#   curl -fsSL https://moq.sh | sh -s -- --version 0.14.0 --dir ~/bin
#   curl -fsSL https://moq.sh | sh -s -- --package moq-relay
#
# POSIX sh, so `| sh` works under dash and busybox. Everything runs from the
# last line, so a download cut off mid-pipe runs nothing.
set -eu

# moq.sh replaces these with the newest moq-cli and moq-relay releases when it deploys.
MOQ_VERSION="@MOQ_VERSION@"
RELAY_VERSION="@RELAY_VERSION@"

# Overridable for tests and mirrors. Plain HTTP would let anyone on the path
# replace both SHA256SUMS and the archive.
RELEASES_URL="${MOQ_RELEASES_URL:-https://github.com/moq-dev/moq/releases/download}"

usage() {
    cat <<EOF
Install or upgrade moq, the MoQ media CLI, or moq-relay, the relay server.

Usage: curl -fsSL https://moq.sh | sh -s -- [options]

Options:
  --package <name>   Install moq or moq-relay (default: moq)
  --version <x.y.z>  Install this release of it
                     (default: moq $MOQ_VERSION, moq-relay $RELAY_VERSION)
  --dir <path>       Install into this directory (default: ~/.local/bin)
  -h, --help         Show this help
EOF
}

say() {
    echo "moq.sh: $*" >&2
}

die() {
    say "error: $*"
    exit 1
}

need() {
    command -v "$1" >/dev/null 2>&1 || die "$1 is required"
}

valid_version() {
    printf '%s\n' "$1" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$'
}

# Sets $target to the release target for this host, or refuses it.
detect_target() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$os" in
        Darwin)
            # A shell under Rosetta reports x86_64 on Apple silicon.
            if [ "$arch" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
                arch=arm64
            fi
            case "$arch" in
                arm64 | aarch64) target=aarch64-apple-darwin ;;
                *) die "no $package build for macOS on $arch; only Apple silicon is published. Try: cargo install $crate" ;;
            esac
            ;;
        Linux)
            # A 32-bit OS on a 64-bit kernel, as Raspberry Pi OS ships on a Pi 4,
            # reports aarch64 but runs only 32-bit binaries.
            if [ "$arch" = aarch64 ] && [ "$(getconf LONG_BIT 2>/dev/null || true)" = 32 ]; then
                arch=armv7l
            fi
            case "$arch" in
                x86_64 | amd64) target=x86_64-unknown-linux-gnu ;;
                aarch64 | arm64) target=aarch64-unknown-linux-gnu ;;
                # Only little-endian (`l`) is published; big-endian ARM reports armv7b.
                armv7l | armv8l)
                    [ "$package" = moq ] || die "no $package build for 32-bit Linux; x86_64 and aarch64 are published. Try: cargo install $crate"
                    target=armv7-unknown-linux-gnueabihf
                    ;;
                *) die "no $package build for Linux on $arch; x86_64, aarch64, and armv7 (moq only) are published. Try: cargo install $crate" ;;
            esac
            check_glibc
            ;;
        *) die "no $package build for $os; macOS and Linux are published. On Windows: winget install moq-dev.$package" ;;
    esac
}

# The Linux builds link glibc 2.34; musl and older glibc can't run them.
check_glibc() {
    glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null || true)
    case "$glibc" in
        "glibc "*) glibc=${glibc#glibc } ;;
        *) die "$package needs glibc 2.34 or newer, and this system has no glibc (musl?). Try: cargo install $crate, or docker run moqdev/$package" ;;
    esac
    major=${glibc%%.*}
    minor=${glibc#*.}
    minor=${minor%%.*}
    case "$major.$minor" in
        *[!0-9.]* | .* | *.) die "cannot parse glibc version '$glibc'" ;;
    esac
    if [ "$major" -lt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -lt 34 ]; }; then
        die "$package needs glibc 2.34 or newer; this system has $glibc. Try: cargo install $crate, or docker run moqdev/$package"
    fi
}

main() {
    package=moq
    version=
    dir=
    while [ $# -gt 0 ]; do
        case "$1" in
            --package)
                [ $# -ge 2 ] || die "--package needs a value"
                package=$2
                shift 2
                ;;
            --version)
                [ -n "${2:-}" ] || die "--version needs a value"
                version=$2
                shift 2
                ;;
            --dir)
                [ -n "${2:-}" ] || die "--dir needs a value"
                dir=$2
                shift 2
                ;;
            -h | --help)
                usage
                return
                ;;
            *) die "unknown option '$1'; see --help" ;;
        esac
    done

    # The moq binary is released as the moq-cli crate.
    case "$package" in
        moq) crate=moq-cli default=$MOQ_VERSION ;;
        moq-relay) crate=moq-relay default=$RELAY_VERSION ;;
        *) die "unknown package '$package'; expected moq or moq-relay" ;;
    esac

    if [ -z "$dir" ]; then
        [ -n "${HOME:-}" ] || die "HOME is not set; pass --dir"
        dir="$HOME/.local/bin"
    fi

    if [ -z "$version" ]; then
        valid_version "$default" || die "this copy of the installer has no default version; pass --version x.y.z"
        version=$default
    fi
    valid_version "$version" || die "invalid version '$version'; expected x.y.z, such as 0.14.0"

    case "$RELEASES_URL" in
        https://* | file://*) ;;
        *) die "MOQ_RELEASES_URL must be https:// or file://, not '$RELEASES_URL'" ;;
    esac

    detect_target
    need curl
    need tar
    if command -v sha256sum >/dev/null 2>&1; then
        sha256="sha256sum"
    elif command -v shasum >/dev/null 2>&1; then
        sha256="shasum -a 256"
    else
        die "sha256sum or shasum is required to verify the download"
    fi

    mkdir -p "$dir" || die "cannot create $dir"
    dir=$(
        unset CDPATH
        cd "$dir" && pwd
    )
    dest="$dir/$package"
    if [ -L "$dest" ]; then
        die "$dest is a symlink, probably from a package manager; upgrade $package there or pass --dir"
    fi
    if [ -e "$dest" ] && [ ! -f "$dest" ]; then
        die "$dest exists and is not a file"
    fi

    tmp=
    staged=
    trap 'rm -rf "$tmp"; [ -z "$staged" ] || rm -f "$staged"' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    tmp=$(mktemp -d)

    tag="$crate-v$version"
    asset="$tag-$target.tar.gz"
    base="$RELEASES_URL/$tag"

    say "downloading $package $version for $target"
    curl -fsSL --proto-redir =https "$base/SHA256SUMS" -o "$tmp/SHA256SUMS" ||
        die "$crate $version not found; see https://github.com/moq-dev/moq/releases"
    expected=$(awk -v f="$asset" '$2 == f { print $1 }' "$tmp/SHA256SUMS")
    [ -n "$expected" ] || die "release $tag has no $asset"
    curl -fsSL --proto-redir =https "$base/$asset" -o "$tmp/$asset" || die "cannot download $base/$asset"
    actual=$($sha256 "$tmp/$asset" | awk '{ print $1 }')
    [ "$actual" = "$expected" ] || die "checksum mismatch for $asset; refusing to install it"

    tar -xzf "$tmp/$asset" -C "$tmp" || die "cannot extract $asset"
    bin="$tmp/$tag-$target/bin/$package"
    [ -f "$bin" ] || die "$asset has no bin/$package"

    # Stage beside the destination so the rename is atomic, and run it first:
    # any failure leaves the previous binary untouched.
    staged=$(mktemp "$dir/.moq.XXXXXX" 2>/dev/null) || die "cannot write to $dir"
    cp "$bin" "$staged" || die "cannot write to $dir"
    chmod 755 "$staged"
    installed=$("$staged" --version) || die "$package $version fails to run on this host; keeping the existing install"
    mv -f "$staged" "$dest" || die "cannot replace $dest"
    staged=
    say "installed $installed to $dest"

    found=$(command -v "$package" || true)
    if [ "$found" != "$dest" ]; then
        case ":${PATH:-}:" in
            *":$dir:"*) say "warning: $found comes first on PATH and runs instead" ;;
            *) say "add $dir to PATH, for example: export PATH=\"$dir:\$PATH\"" ;;
        esac
    fi
}

main "$@"
