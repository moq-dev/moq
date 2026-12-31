#!/usr/bin/env bash
# Hardware tests are opt-in; a detected GPU must have its driver and pass its tests.
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../local.sh" bash "$0" "$@"
fi
cd "$(git rev-parse --show-toplevel)"

shopt -s nullglob
declare -A vendors=()
renders=()
for device in /sys/bus/pci/devices/*; do
    [[ -f "$device/class" && $(<"$device/class") == 0x03* ]] || continue
    vendor=$(<"$device/vendor")
    case "$vendor" in
        0x10de | 0x1002 | 0x8086) ;;
        *)
            # A BMC or virtual display adapter has no tests; a supported GPU still must.
            echo "Skipping unsupported display controller $vendor at $device" >&2
            continue
            ;;
    esac
    [[ -L "$device/driver" ]] || {
        echo "GPU $device has no kernel driver" >&2
        exit 1
    }
    nodes=("$device"/drm/renderD*)
    if [[ "$vendor" != 0x10de && ${#nodes[@]} == 0 ]]; then
        echo "GPU $device has no DRM render node" >&2
        exit 1
    fi
    for node in "${nodes[@]}"; do
        renders+=("/sys/class/drm/${node##*/}")
    done
    vendors[$vendor]=1
done
[[ ${#vendors[@]} -gt 0 ]] || {
    echo 'No supported PCI GPU detected' >&2
    exit 1
}

for vendor in "${!vendors[@]}"; do
    case "$vendor" in
        0x10de)
            just rs nvidia
            ;;
        0x1002 | 0x8086)
            # The Nix shell has no Vulkan loader, and the host's Mesa links the host's
            # libc, so drive the GPU through the flake's own Mesa, as `just rs render-sw` does.
            mesa=$(nix build --inputs-from . --no-link --print-out-paths nixpkgs#mesa)
            loader=$(nix build --inputs-from . --no-link --print-out-paths nixpkgs#vulkan-loader)
            case "$vendor" in
                0x1002)
                    icd=("$mesa"/share/vulkan/icd.d/radeon_icd.*.json)
                    media=$mesa
                    driver=radeonsi
                    ;;
                0x8086)
                    icd=("$mesa"/share/vulkan/icd.d/intel_icd.*.json)
                    media=$(nix build --inputs-from . --no-link --print-out-paths nixpkgs#intel-media-driver)
                    driver=iHD
                    ;;
            esac
            [[ ${#icd[@]} -gt 0 ]] || {
                echo "No Vulkan ICD for GPU $vendor in $mesa/share/vulkan/icd.d" >&2
                exit 1
            }
            LD_LIBRARY_PATH="$loader/lib" VK_DRIVER_FILES="${icd[0]}" MOQ_GPU_VENDOR="$vendor" \
                just rs test -p moq-video --features vulkan-video --run-ignored only -E 'test(vulkan_gpu_device)'
            # A real driver exports memory where Mesa's software one cannot.
            tests='test(=render::export::vulkan::tests::vulkan_export_round_trips) | test(/^render::export::tests::(choosing_passes_over|a_named_encoder)_/)'
            if [[ "$vendor" == 0x1002 ]]; then
                tests+=' | test(radv_encodes_a_native_bgra_slot_at_two_sizes) | test(radv_h265_textured_motion_pixel_accuracy) | test(radv_exporter_prefers_vulkan_to_vaapi)'
            fi
            LD_LIBRARY_PATH="$loader/lib" VK_DRIVER_FILES="${icd[0]}" \
                just rs test -p moq-video --features render,openh264,vaapi,vulkan-video --lib --run-ignored only -E "$tests"
            # The Vulkan probes run once per vendor. Exercise every VA-API node,
            # including multiple cards using the same driver.
            va=$(nix build --inputs-from . --no-link --print-out-paths nixpkgs#libva.out)
            va_tests='test(/::vaapi_gpu::/)'
            if [[ "$vendor" == 0x1002 ]]; then
                # Gallium's pipe_format_to_drm_format lacks planar 4:2:0 for
                # VA_EXPORT_SURFACE_COMPOSED_LAYERS. iHD exports it.
                echo "Skipping I420 import on radeonsi: no YU12 DMA-BUF export" >&2
                va_tests+=' - test(the_i420_dmabuf_import_matches_the_cpu_path)'
            fi
            for render in "${renders[@]}"; do
                render_vendor=$(<"$render/device/vendor")
                [[ "$render_vendor" == "$vendor" ]] || continue
                node=/dev/dri/${render##*/}
                echo "Testing VA-API $driver on $node"
                LD_LIBRARY_PATH="$loader/lib:$va/lib" VK_DRIVER_FILES="${icd[0]}" \
                    LIBVA_DRIVERS_PATH="$media/lib/dri" LIBVA_DRIVER_NAME="$driver" VAAPI_TEST_DEVICE="$node" \
                    just rs test -p moq-video -p moq-transcode --features moq-video/openh264,moq-video/render,moq-video/vaapi,moq-video/vulkan-video,moq-transcode/vaapi --lib \
                    --run-ignored only -E "$va_tests"
            done
            ;;
    esac
done
