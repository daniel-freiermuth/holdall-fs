#!/bin/sh
# Shows the folder on a real desktop: server and client run on this machine
# and start with the session. For generated files only. The paths still carry
# the project's first name, so that existing trials keep working.
set -eu
here=$(dirname "$(realpath "$0")")
data=$HOME/.local/share/fileserver-test
folder=$HOME/Fileserver-Test
units=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user
services="fileserver-test-client.service fileserver-test-server.service"

case ${1:-} in
install)
    # shellcheck disable=SC2086
    systemctl --user stop $services 2>/dev/null || true
    mkdir -p "$data/bin" "$folder" "$units"
    install -m 755 "$here/../target/release/holdall-server" "$here/../target/release/holdall-client" "$data/bin/"
    [ -s "$data/token" ] || (umask 077; "$data/bin/holdall-server" --data "$data/server" add-device desktop > "$data/token")
    install -m 644 "$here"/*.service "$units/"
    systemctl --user daemon-reload
    # shellcheck disable=SC2086
    systemctl --user enable --now $services
    ;;
remove)
    # shellcheck disable=SC2086
    systemctl --user disable --now $services || true
    if mountpoint -q "$folder"; then
        echo "$folder is still in use" >&2
        exit 1
    fi
    rm -f "$units/fileserver-test-client.service" "$units/fileserver-test-server.service"
    systemctl --user daemon-reload
    rm -rf "$data"
    # Only removes an empty folder.
    rmdir "$folder"
    ;;
status)
    "$data/bin/holdall-client" --data "$data/laptop" status
    ;;
*)
    echo "usage: $0 install | status | remove" >&2
    exit 2
    ;;
esac
