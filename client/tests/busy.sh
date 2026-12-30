#!/bin/bash
# Runs many copies of one test at once: busy.sh <test> <copies> <times each>.
# Some mistakes only show while all processors are busy. Each copy has a folder
# of its own.
set -eu
test=$1 copies=$2 times=$3
root=$(realpath "$(dirname "$0")/../..")
cd "$root/client"
binary=$(cargo test -p holdall-client --test folder --no-run --message-format=json 2>/dev/null |
    jq -r 'select(.executable != null and .target.name == "folder").executable')
logs=$(mktemp -d -p "$root/target" busy.XXXXXX)
trap 'rm -rf "$logs"' EXIT
mkdir -p "$root/target/tmp"

run() {
    local folder=$logs/$1 log=$logs/$1.log result=0
    mkdir "$folder"
    timeout 120 unshare --user --map-root-user --mount --pid --fork --kill-child --mount-proc \
        sh -c 'mount --bind "$1" "$2" && TMPDIR=$1 exec "$3" --exact "$4" --include-ignored' \
        sh "$folder" "$root/target/tmp" "$binary" "$test" >"$log" 2>&1 || result=$?
    # Without this, a wrong name would count as success.
    grep -q '1 passed' "$log" || result=1
    if [ $result -ne 0 ]; then
        echo failed >>"$logs/failed"
        grep -A4 'panicked at' "$log" || tail -5 "$log"
    fi
    rm -rf "$folder" "$log"
}

for copy in $(seq "$copies"); do
    for n in $(seq "$times"); do run "$copy-$n"; done &
done
wait
failed=$(cat "$logs/failed" 2>/dev/null | wc -l)
echo "$failed of $((copies * times)) failed"
[ "$failed" -eq 0 ]
