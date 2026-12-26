#!/bin/sh
# Runs after the .deb or .rpm installs or upgrades moq-relay.
set -e

state=/var/lib/moq-relay

# Without systemd there is no service to run, and installing it later creates the
# user from the same sysusers.d file.
if command -v systemd-sysusers >/dev/null 2>&1; then
    # Packages before the static user ran the service with DynamicUser. While one
    # still runs, its transient user holds this name and would pass for the account.
    SYSTEMD_NSS_DYNAMIC_BYPASS=1 systemd-sysusers moq-relay.conf

    if [ ! -e "$state" ] && [ ! -L "$state" ]; then
        # Exists before the first start, so certificates can be installed there.
        install -d -m 0750 -o moq-relay -g moq-relay "$state"
    elif [ -d "$state" ] && [ "$(stat -L -c %u "$state")" != "$(id -u moq-relay)" ]; then
        # DynamicUser left its files to a transient user, or on systemd 257+ to
        # `nobody`, mapped in a mount that hides any file the static user owns. The
        # unit cannot fix that from inside the mount. The slash follows DynamicUser's
        # symlink, which systemd replaces with the directory on the next start.
        chown -R moq-relay:moq-relay "$state/"
        echo "moq-relay: the service now runs as the moq-relay user; restart it to pick up new certificates"
    fi
fi

if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || true
fi
