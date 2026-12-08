#!/usr/bin/env bash
# Run the NVIDIA tests with the host's matching kernel and userspace driver.
set -euo pipefail

fail() {
    echo "NVIDIA tests: $*" >&2
    exit 1
}

[[ -c /dev/nvidiactl && -c /dev/nvidia-uvm ]] || fail 'missing NVIDIA control or UVM device'
cd "$(git rev-parse --show-toplevel)"

if [[ -d /run/opengl-driver/lib ]]; then
    host_lib=/run/opengl-driver/lib
    icd=/run/opengl-driver/share/vulkan/icd.d/nvidia_icd.json
else
    # Distributions differ on the directory (Debian's multiarch, Fedora's lib64)
    # and the manifest name, so ask the loader cache and try each native manifest name.
    libcuda=$(/usr/sbin/ldconfig -p | awk '!found && $1 == "libcuda.so.1" && /x86-64/ {print $NF; found = 1}')
    [[ -n "$libcuda" ]] || fail 'missing libcuda.so.1 in the ldconfig cache'
    host_lib=${libcuda%/*}
    icd=/usr/share/vulkan/icd.d/nvidia_icd.json
    for candidate in {/usr/share,/etc}/vulkan/icd.d/nvidia_icd{,.x86_64}.json; do
        [[ -r "$candidate" ]] && icd=$candidate && break
    done
fi

# Keep the Nix shell's libc while exposing the host's NVIDIA driver.
driver_dir=$(mktemp -d)
trap 'rm -rf "$driver_dir"' EXIT
for library in libcuda.so.1 libnvcuvid.so.1 libnvidia-encode.so.1 libnvidia-ptxjitcompiler.so.1; do
    [[ -r "$host_lib/$library" ]] || fail "missing $host_lib/$library"
    ln -s "$host_lib/$library" "$driver_dir/$library"
done

[[ -r "$icd" ]] || fail "missing NVIDIA Vulkan ICD at $icd"
icd_lib=$(jq -er '.ICD.library_path' "$icd")
case "$icd_lib" in
    /*) [[ -r "$icd_lib" ]] || fail "missing Vulkan driver $icd_lib" ;;
    */*) [[ -r "${icd%/*}/$icd_lib" ]] || fail "missing Vulkan driver $icd_lib relative to $icd" ;;
    *)
        [[ -r "$host_lib/$icd_lib" ]] || fail "missing $host_lib/$icd_lib"
        ln -s "$host_lib/$icd_lib" "$driver_dir/$icd_lib"
        # A bare soname in the manifest uses the host driver directory, which
        # also has the ICD's versioned dependencies and shader compiler.
        for library in "$host_lib"/libnvidia-*.so.*; do
            [[ -r "$library" && ! -e "$driver_dir/${library##*/}" ]] || continue
            ln -s "$library" "$driver_dir/"
        done
        ;;
esac

loader=$(nix build --inputs-from . --no-link --print-out-paths nixpkgs#vulkan-loader)
export LD_LIBRARY_PATH="$driver_dir:$loader/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export VK_DRIVER_FILES="$icd"
just rs test -p moq-video -p moq-transcode --features moq-video/openh264,moq-video/render --lib \
    --run-ignored only -E 'test(/::nvidia::/)'
