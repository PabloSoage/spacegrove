#!/bin/bash
# Checks the direct readers against the folder walker and du, on throwaway images. Needs root,
# e2fsprogs, btrfs-progs and ntfs-3g; everything happens in a temporary folder.
#
#   sudo tools/check_linux.sh target/release/spacegrove [ext4|inline|ext2|btrfs|ntfs ...]
set -eu
bin=$(realpath "$1"); shift
kinds=${*:-ext4 inline ext2 btrfs ntfs}
work=$(mktemp -d /tmp/spacegrove-check.XXXXXX)
mnt=$work/mnt
mkdir "$mnt"
trap 'umount "$mnt" 2>/dev/null || true; rm -rf --one-file-system "$work"' EXIT
fails=0

populate() {
    mkdir -p "$mnt/many" "$mnt/a/b/c/d/e" "$mnt/empty" "$mnt/links"
    # Enough entries for indexed folders, indirect blocks and extra inode groups.
    (cd "$mnt/many" && seq -f 'file with a long enough name %06g.dat' 1 6000 | xargs -d '\n' touch)
    head -c 5000000 /dev/urandom >"$mnt/a/random.bin"
    head -c 100 /dev/urandom >"$mnt/a/b/tiny"
    head -c 3000000 /dev/zero >"$mnt/a/b/zeros"
    truncate -s 200M "$mnt/a/b/c/sparse"
    printf x >"$mnt/a/b/c/d/e/ñandú 日本.txt"
    ln "$mnt/a/random.bin" "$mnt/links/one"
    ln "$mnt/a/random.bin" "$mnt/links/two"
    # The NTFS driver stores links in its own format, with another size.
    [ "$kind" = ntfs ] || ln -s /etc "$mnt/links/symlink"
    for i in $(seq 1 40); do head -c $((i * 7000)) /dev/urandom >"$mnt/a/r$i.bin"; done
    rm "$mnt/a/r7.bin"
    chmod 400 "$mnt/a/r8.bin"
    # A long stretch of deleted files, with something after it.
    mkdir "$mnt/deleted"
    (cd "$mnt/deleted" && seq -f '%06g' 1 5000 | xargs touch)
    printf after >"$mnt/a/after"
    rm -r "$mnt/deleted"
}

list() { # method, out
    "$bin" export "$mnt" -o "$2" --method "$1" --sort path --utc -x '$*' 2>"$2.log" || { cat "$2.log"; return 1; }
    # The first line is the header, with the free space.
    # `stat` says that files inside their inode take a block (they do not), and the NTFS driver
    # has no Windows attributes and counts a sector for files inside the MFT: those columns are
    # left out there.
    case $kind in
    inline) columns=1,2,4- ;;
    ntfs) columns=1,2,6- ;;
    *) columns=1- ;;
    esac
    tail -n +2 "$2" | cut -d, -f$columns >"$2.cmp"
}

for kind in $kinds; do
    img=$work/$kind.img
    truncate -s 400M "$img"
    case $kind in
    ext4) mkfs.ext4 -q "$img" && mount -o loop "$img" "$mnt" ;;
    inline) mkfs.ext4 -q -O inline_data "$img" && mount -o loop "$img" "$mnt" ;;
    ext2) mkfs.ext2 -q -b 1024 "$img" && mount -o loop "$img" "$mnt" ;;
    btrfs) mkfs.btrfs -q "$img" && mount -o loop "$img" "$mnt" ;;
    ntfs) mkntfs -q -F -c 4096 "$img" >/dev/null 2>&1 && mount -t ntfs-3g -o loop,streams_interface=xattr "$img" "$mnt" ;;
    esac
    populate
    if [ "$kind" = btrfs ]; then
        btrfs -q subvolume create "$mnt/a/sub"
        head -c 200000 /dev/urandom >"$mnt/a/sub/inside"
    fi
    sync
    # ext4 keeps the newest inodes in memory until the journal is written back.
    umount "$mnt"
    mount -o loop "$img" "$mnt"
    list raw "$work/raw.csv" && list walk "$work/walk.csv" || { fails=$((fails + 1)); umount "$mnt"; continue; }
    r=$(sed -n 2p "$work/raw.csv" | cut -d, -f2,3,6,7)
    w=$(sed -n 2p "$work/walk.csv" | cut -d, -f2,3,6,7)
    # du counts the blocks of the folders too.
    d=$(( $(du -sxB1 "$mnt" | cut -f1) - $(find "$mnt" -xdev -type d -printf '%b\n' | paste -sd+ | bc) * 512 ))
    diff "$work/raw.csv.cmp" "$work/walk.csv.cmp" >"$work/diff" && same=same || same=different
    echo "$kind: raw=$r walk=$w du=$d items: $same ($(tail -1 "$work/raw.csv.log" | sed 's/.*(//'))"
    [ $same = same ] || { head -12 "$work/diff"; fails=$((fails + 1)); }
    if [ "$kind" = btrfs ]; then
        # A reflink copy and a snapshot take no space: the total must stay the same.
        cp --reflink=always "$mnt/a/r40.bin" "$mnt/zz-copy.bin"
        btrfs -q subvolume snapshot "$mnt/a/sub" "$mnt/zz-snap"
        sync
        s=$("$bin" export "$mnt" -o - --method raw 2>/dev/null | sed -n 2p | cut -d, -f3)
        [ "$s" = "$(echo "$r" | cut -d, -f2)" ] && echo "btrfs: shared blocks counted once" || { echo "btrfs: shared=$s"; fails=$((fails + 1)); }
    fi
    umount "$mnt"
    if [ "$kind" != btrfs ]; then
        "$bin" export "$img" -o "$work/img.csv" --utc -x '$*' 2>/dev/null
        i=$(sed -n 2p "$work/img.csv" | cut -d, -f2,3,6,7)
        [ "$i" = "$r" ] && echo "$kind: image file gives the same totals" || { echo "$kind: image=$i"; fails=$((fails + 1)); }
    fi
done
echo "failures: $fails"
exit $((fails > 0))
