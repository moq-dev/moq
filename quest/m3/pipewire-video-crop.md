# [S] PipeWire window captures crop to their content

## Goal

A GNOME ScreenCast portal window capture through `moq-video`'s PipeWire source publishes
only the window's content rectangle at its own size, with no black band from the buffer's
padding.

## Plan

GNOME (Mutter 51, xdg-desktop-portal-gnome 51) sends a window stream at the monitor's size
(1280×800 for a 600×300 window), with zero RGBA outside the window. The capture
(`rs/moq-video/src/capture/pipewire.rs`) neither requests nor reads `SPA_META_VideoCrop`,
and converts the whole negotiated buffer to I420, which loses the alpha.

Request `SPA_META_VideoCrop` in the stream's buffer params and convert only the crop
rectangle, reporting its dimensions. Changing the rectangle mid-stream reconfigures the
encoder as a resize does. Verify which crop metadata GNOME actually sends before relying on
it. Add a capture-side test feeding a padded buffer with a smaller crop region.

[moq-dev/studio#337](https://github.com/moq-dev/studio/pull/337) pins the fix so Add fits the
window content.

Public API: none. Wire: none.

## Hosts

- linux - PipeWire capture

## Closes

- [#10621](https://github.com/moq-dev/moq/issues/10621)

## Related

- [Linux capture parity](/quest/m3/capture-linux.md) - Wayland window capture
