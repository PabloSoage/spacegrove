# SpaceGrove

See what takes the space of your disks, in about a second. SpaceGrove reads the file table of
the drive directly when it can (NTFS, ext2/3/4, btrfs), lists folders in parallel when it
cannot, and shows the result as a tree, a list of files, file types, duplicates and a treemap.
Written in Rust, for Linux, Windows and macOS. One engine, four front ends:

| Front end | Command | For |
|---|---|---|
| Terminal UI | `spacegrove` | SSH sessions, consoles |
| Plain CLI | `spacegrove tree`, `top`, `types`, `dups`, `find`, `export`, `treemap` | scripts, cron |
| Desktop window | `spacegrove gui` (or a double click on Windows) | Windows, macOS, any X11/Wayland desktop |
| Web interface + JSON API + Prometheus | `spacegrove web` | headless servers, NAS |

## Screenshots

**Desktop window** (`spacegrove gui`)

![Window, tree and treemap](docs/screenshots/gui-tree.png)

![Window on Windows](docs/screenshots/gui-windows.png)

![Window, search](docs/screenshots/gui-files.png)

![Window, duplicates](docs/screenshots/gui-dups.png)

![Window, light theme](docs/screenshots/gui-light.png)

**Terminal UI** (`spacegrove`)

![Terminal, tree](docs/screenshots/tui-tree.png)

![Terminal, treemap](docs/screenshots/tui-map.png)

**CLI** (`spacegrove tree`, `spacegrove types`)

![CLI](docs/screenshots/cli.png)

**Web interface** (`spacegrove web`), desktop and phone

![Web](docs/screenshots/web.png)

<img src="docs/screenshots/web-mobile.png" alt="Web on a phone" width="320">

## Speed

| Machine | What | SpaceGrove | WizTree 4.34 |
|---|---|---|---|
| Ryzen 9 9950X3D, NVMe, Windows 11 | 598,000 files on NTFS, as a normal user: scan | **0.65 s** | |
| | the same, with the CSV written | **2.0-2.4 s** | 2.9-3.7 s |
| | 2.5 million files and folders, the whole of `C:`, as administrator: MFT | **1.5 s** (1.75 s the first time) | |
| | the same, with the CSV written (450 MB) | 5.4-6.4 s | 5.4-6.3 s |
| The same PC, WSL 2 | 2.6 million files and folders on ext4 | **0.9 s** | |
| GitHub's Windows runner | 1.26 million files, the whole of `C:`, as administrator: MFT | **4.8 s** (listing folders: 191 s) | |
| NAS, 4 cores, hard disks | 792,000 files, 10 TB on btrfs, as root | **0.8 s** (3.7 s the first time) | |
| Raspberry Pi 3 A+, 512 MB, SD card | 104,000 files, the whole system on ext4, as root: inode tables | **7-10 s** (listing folders: 52 s) | |
| Raspberry Pi 3 B, 1 TB USB hard disk | 46,000 files on NTFS, as root, nothing in memory: MFT | **2.3 s** (listing folders: 30 s) | |

Measured with the files' metadata already in memory, except where it says otherwise; the first
scan after a restart depends on the disk. The PC was also doing other things, for both
programs alike. On the whole of `C:` both programs give the same 2,080,126 files and 445,217
folders, with the same sizes and space on disk, except for 5 files that were being written.
Without administrator rights the space on disk differs, because WizTree then counts hard links
more than once.

## Install

Prebuilt binaries are on the [releases page](https://github.com/PabloSoage/spacegrove/releases):

| File | |
|---|---|
| `spacegrove-*-x86_64-windows.exe` | Windows 10/11, all four front ends |
| `spacegrove_*_amd64.deb` | Debian / Ubuntu package (binary, desktop entry, systemd unit, polkit policy) |
| `spacegrove-*-x86_64-linux-gnu` | Linux, all four front ends (glibc 2.35+: Ubuntu 22.04, Debian 12 and later) |
| `spacegrove-*-x86_64-linux-musl-headless` | Linux, static, terminal + web only: runs on any distribution or NAS |
| `spacegrove-*-aarch64-linux-musl-headless` | The same for 64-bit ARM: Raspberry Pi, ARM servers |
| `spacegrove-*-macos-universal` | macOS, Apple silicon and Intel, all four front ends |

The macOS binary is not notarized: `xattr -d com.apple.quarantine spacegrove-*` lets it run.

From source, on Linux:

```sh
sh scripts/setup.sh                 # build tools (Debian/Ubuntu/Fedora)
sh scripts/install.sh               # terminal, window and web
sh scripts/install.sh --headless    # servers: terminal and web only
sh scripts/install.sh --headless --service   # and run the web interface under systemd
```

Anywhere else, `cargo build --release`. Without the window:
`cargo build --release --no-default-features --features web`.

## How it reads the disk

| File system | With privileges | Without |
|---|---|---|
| NTFS on Windows | the Master File Table, in parallel, skipping its free stretches | `GetFileInformationByHandleEx`, one call per batch of files |
| ext2, ext3, ext4 | the inode tables, skipping free inodes by the bitmaps (hard disks and SD cards; on SSDs listing folders is as fast) | `getdents64` + `statx` |
| btrfs | the `TREE_SEARCH_V2` ioctl over every subvolume | the same as ext4 |
| APFS, HFS+ | `getattrlistbulk`, no privileges needed | the same |
| Anything else (XFS, ZFS, network...) | listing folders | listing folders |

`--method raw` or `--method walk` forces one. The direct readers also work on partition images
and unmounted partitions: `spacegrove tree disk.img`. `spacegrove dump-mft C: c.mft` saves the
table of a drive to look at it later, on any system.

What the numbers mean:

- **On disk** is the space really used: clusters, compression, sparse files, and on btrfs the
  compressed size. **Size** is the length of the contents.
- On NTFS the direct reader also counts alternate streams, and what files packed by Windows
  (CompactOS) really take. Without it, Windows does not always tell.
- A file with several hard links is counted once on disk, at its first path; the other names
  are marked. The same goes for btrfs blocks shared by snapshots and reflink copies.
- Symbolic links and junctions are never followed, and other mounted file systems are not
  entered unless you use `-X`.
- On btrfs as root, everything in the volume shows up, including subvolumes and snapshots
  hidden behind other mounts. Those take space too.

## Permissions

It works as a normal user, and says how many folders could not be read.

- Windows: press **As administrator** in the window, which asks through UAC, or start the
  console as administrator.
- Linux: `sudo spacegrove`, or **As administrator** in the window. That runs
  `pkexec spacegrove export` and reads its list, so the window itself never runs as root.
- macOS: give the terminal *Full Disk Access* to see the protected folders.

## Search

The same language in the window, the terminal, the page and `spacegrove find`:

```text
*.mp3|*.wav holiday      either extension, and "holiday" in the name
!*.log                   everything but logs
>=500m <2g               size                  a>1g  space on disk
<2020/01/01 >=today-7    modified date         >now-2h
=folder >1g              folders over 1 GB     =file  =link  =hardlink
node_modules/            a separator matches against the full path
re:\d{4}-\d{2}\.csv$     regular expression
namelen>100 pathlen>260  length in characters
```

## Command line

```sh
spacegrove tree / -d 2 -n 10                    # the largest folders, two levels
spacegrove top ~ -n 50                          # the largest files
spacegrove dups ~/Pictures                      # same contents, whatever the name
spacegrove find '=folder node_modules' ~/code
spacegrove export C:\ -o c.csv                  # columns of WizTree's CSV
spacegrove tree c.csv                           # and back: an old list opens like a disk
spacegrove treemap / -o map.png
```

## Deleting

The window and the terminal can move files to the trash or delete them for good, always after
a question that shows the paths and the total. Drives, system roots and your home folder are
refused. A link is removed, never what it points to.

## Web interface

```sh
spacegrove web /srv /home                                        # http://127.0.0.1:8087
sudo SPACEGROVE_TOKEN=change-me spacegrove web / --bind 0.0.0.0:8087
```

Only the folders given at the start can be scanned and seen. With a token, send
`Authorization: Bearer <token>` or open `http://host:8087/#token=<token>`. It speaks plain
HTTP: put it behind a reverse proxy with TLS outside a network you trust. Nothing can be
deleted from the page unless you start it with `--allow-delete`, which requires a token.

| Path | |
|---|---|
| `/` | the page |
| `GET /api/status`, `POST /api/scan`, `POST /api/cancel` | state, start and stop; `POST` needs an `X-SpaceGrove: 1` header |
| `GET /api/children?id=0&sort=allocated` | one folder; 0 is the top |
| `GET /api/files?q=*.iso` | search |
| `GET /api/types`, `/api/dups?by=content` | file types, duplicates |
| `GET /api/treemap.png?id=0&w=1600&h=900` | the picture |
| `GET /api/export.csv` | the CSV |
| `GET /metrics` | Prometheus: volumes, and the folders of the first level |

## Checks

`tools/check_linux.sh` makes ext2, ext4, btrfs and NTFS images with sparse, resident,
compressed and hard-linked files, and compares every item of the direct readers with the
folder walk, and the totals with `du`. `tools/check_windows.ps1` does the same with the MFT and
`tools/check_macos.sh` with `du` and `find`. `tools/check_pkexec.sh` presses the administrator button in a real
Linux session and types the password, and `tools/check_macos_window.sh` opens and reads the window
on both kinds of Mac. All of them run in CI. `tools/compare_csv.py` compares two exports item by
item.

## Support

This is made in spare time and given away. If it is useful to you, you can
[buy me a coffee on Ko-fi](https://ko-fi.com/pablosoage) or
[sponsor me on GitHub](https://github.com/sponsors/PabloSoage). Nothing is locked behind it.

[![Ko-fi](https://img.shields.io/badge/Ko--fi-FF6433?style=for-the-badge&logo=kofi&logoColor=white)](https://ko-fi.com/pablosoage)
[![GitHub Sponsors](https://img.shields.io/badge/GitHub_Sponsors-EA4AAA?style=for-the-badge&logo=githubsponsors&logoColor=white)](https://github.com/sponsors/PabloSoage)

## License

MIT. SpaceGrove is an independent program, inspired by [WizTree](https://diskanalyzer.com/) and
able to read and write its CSV format; it contains none of its code and is not affiliated with
Antibody Software.
