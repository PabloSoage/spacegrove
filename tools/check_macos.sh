#!/bin/bash
# Checks the scan on macOS against du and find, on a throwaway folder.
#
#   tools/check_macos.sh target/release/spacegrove
set -eu
bin=$1
t=$(mktemp -d /tmp/spacegrove-check.XXXXXX)
trap 'rm -rf "$t"' EXIT
mkdir -p "$t/many" "$t/a/b/c" "$t/empty" "$t/links"
(cd "$t/many" && seq -f 'file with a long enough name %06g.dat' 1 6000 | tr '\n' '\0' | xargs -0 touch)
head -c 5000000 /dev/urandom >"$t/a/random.bin"
head -c 100 /dev/urandom >"$t/a/b/tiny"
printf x >"$t/a/b/c/ñandú 日本.txt"
ln "$t/a/random.bin" "$t/links/one"
ln -s /etc "$t/links/symlink"
fails=0
check() { # folder
    line=$("$bin" export "$1" -o - 2>/dev/null | sed -n 2p)
    ours=$(echo "$line" | cut -d, -f2,3,6,7)
    files=$(find "$1" -x ! -type d | wc -l | tr -d ' ')
    folders=$(($(find "$1" -x -type d | wc -l) - 1))
    size=$(find "$1" -x ! -type d -print0 | xargs -0 stat -f %z | paste -sd+ - | bc)
    alloc=$(($(du -sxk "$1" | cut -f1) * 1024))
    echo "$1: ours=$ours system=$size,$alloc,$files,$folders"
    [ "$ours" = "$size,$alloc,$files,$folders" ] || fails=$((fails + 1))
}
sync
check "$t"
check /usr/share
"$bin" tree /Applications -d 1 -n 5
echo "failures: $fails"
exit $((fails > 0))
