#!/usr/bin/env bash
# Run the NVIDIA tests with the host's matching kernel and userspace driver.
set -euo pipefail
# shellcheck source-path=SCRIPTDIR source=../jq.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/../jq.sh"

fail() {
    echo "NVIDIA tests: $*" >&2
    exit 1
}

[[ -c /dev/nvidiactl && -c /dev/nvidia-uvm ]] || fail 'missing NVIDIA control or UVM device'
cd "$(git rev-parse --show-toplevel)"

# Keep the Nix shell's libc while exposing the host's NVIDIA driver.
driver_dir=$(mktemp -d)
trap 'rm -rf "$driver_dir"' EXIT
shell_libs=(nixpkgs#vulkan-loader^out)
loaded=()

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

    # These libraries carry no RUNPATH, so the shell's dynamic loader finds
    # their dependencies only on LD_LIBRARY_PATH: the driver's own libraries
    # from the host, and the Vulkan driver's X11 libraries and glvnd's libEGL
    # from nixpkgs, built against the shell's libc.
    for library in "$host_lib"/lib{nvidia-*,EGL_nvidia}.so.*; do
        [[ -r "$library" ]] && ln -s "$library" "$driver_dir/"
    done
    shell_libs+=(nixpkgs#libx11^out nixpkgs#libxext^out nixpkgs#libglvnd^out)

    # The Vulkan driver starts through EGL, and nixpkgs' glvnd looks for
    # vendors only where NixOS keeps them, so name the host's NVIDIA vendor.
    egl_vendor=
    for candidate in {/usr/share,/etc}/glvnd/egl_vendor.d/10_nvidia.json; do
        [[ -r "$candidate" ]] && egl_vendor=$candidate && break
    done
    [[ -n "$egl_vendor" ]] || fail 'missing the NVIDIA EGL vendor manifest glvnd/egl_vendor.d/10_nvidia.json'
    egl_lib=$(jq --binary -er '.ICD.library_path' "$egl_vendor")
    [[ "$egl_lib" == /* ]] || egl_lib=$host_lib/$egl_lib
    [[ -r "$egl_lib" ]] || fail "missing NVIDIA EGL driver $egl_lib"
    loaded+=("$egl_lib")
    export __EGL_VENDOR_LIBRARY_FILENAMES=$egl_vendor
fi

for library in libcuda.so.1 libnvcuvid.so.1 libnvidia-encode.so.1 libnvidia-ml.so.1 libnvidia-ptxjitcompiler.so.1; do
    [[ -r "$host_lib/$library" ]] || fail "missing $host_lib/$library"
    ln -sf "$host_lib/$library" "$driver_dir/$library"
    loaded+=("$driver_dir/$library")
done

[[ -r "$icd" ]] || fail "missing NVIDIA Vulkan ICD at $icd"
icd_lib=$(jq --binary -er '.ICD.library_path' "$icd")
case "$icd_lib" in
    /*) icd_path=$icd_lib ;;
    */*) icd_path=${icd%/*}/$icd_lib ;;
    *)
        # A bare soname uses the host driver directory.
        icd_path=$host_lib/$icd_lib
        [[ -e "$driver_dir/$icd_lib" ]] || ln -s "$icd_path" "$driver_dir/$icd_lib"
        ;;
esac
[[ -r "$icd_path" ]] || fail "missing Vulkan driver $icd_path"

# Assigned first: a failing build inside the `for` list would not stop the script.
outs=$(nix build --inputs-from . --no-link --print-out-paths "${shell_libs[@]}")
library_path=$driver_dir
for out in $outs; do
    library_path+=:$out/lib
done
export LD_LIBRARY_PATH="$library_path${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export VK_DRIVER_FILES="$icd"

# The Vulkan loader skips a driver it cannot load, so name what is missing
# rather than failing every test with "no NVIDIA device". Only what the tests
# load: the driver's EGL and Wayland libraries need more.
missing=$(ldd "${loaded[@]}" "$icd_path" | awk '/=> not found/ {print $1}' | sort -u | tr '\n' ' ')
[[ -z "$missing" ]] || fail "the shell cannot load the driver's dependencies: $missing"

# The shared 8 GiB runner can have only 365 MiB free. A single NVIDIA test
# used 321 MiB and concurrent CUDA contexts ran out of memory (#15143).
# Hosts with more VRAM can opt into parallel tests.
export NEXTEST_TEST_THREADS="${NEXTEST_TEST_THREADS:-1}"
just rs test -p moq-video -p moq-transcode --features moq-video/nvidia,moq-transcode/nvidia,moq-video/openh264,moq-video/render --lib \
    --run-ignored only -E 'test(/::nvidia::/)'
