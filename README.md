# Etchy

Etchy is a desktop app that turns a USB drive into a boot drive with extra partitions beside it:
an OS installer to reimage a laptop, plus space for the drivers, tools and files you need after
the install.

![The partition editor](docs/editor.png)

**Status:** early. macOS is the only supported host so far. Builds have been verified on real USB
drives by reading the data back, but not yet by booting a machine from one.

## Install

Download `Etchy_0.1.0_aarch64.dmg` from this repository (Apple Silicon Macs), open it, and drag
Etchy onto Applications.

The app is not signed with an Apple developer certificate, so macOS blocks it on first launch.
Either allow it under System Settings → Privacy & Security → "Open Anyway", or run:

```sh
xattr -dr com.apple.quarantine /Applications/Etchy.app
```

## What it does

1. **Pick a drive.** Etchy lists external drives only, by label and device name.
2. **Lay out partitions.** Drag the dividers on the bar or type sizes in GB. Each partition has:
   - a name, a size and a file system (exFAT, FAT32, HFS+ or APFS);
   - content to copy: files, folders, or a zip to extract (with a password if it is protected);
   - **Immutable**: the partition's files are locked read-only;
   - **Bootable**: one partition per drive, holding a single boot image
     (`iso`, `img`, `dd`, `vhd`, `vhdx`, `zip`, `gz`, `img.xz`).
3. **ReImage USB.** After one last confirmation, Etchy wipes the drive, creates the partitions,
   copies the content, applies the locks and opens the new volumes in Finder.

Layouts can be saved and loaded ("Save this Config" / "Load from Config"). They are JSON files in
`~/.etchy`. Zip passwords are never written to disk.

### How the boot image is written

Etchy looks inside the image and picks the method:

- **Disk images and hybrid ISOs** (most Linux ISOs, `.img`, `.dd`, `.vhd`): written byte for byte
  from the start of the drive. The image's own partition table (GPT or MBR) is then extended so
  the other partitions follow it.
- **Plain installer ISOs** (for example Windows): the ISO's files are copied onto a FAT32
  partition, which UEFI firmware boots directly.

Everything that can be checked (image type, zip passwords, sizes, the 4 GB FAT32 file limit) is
checked before the drive is touched.

### Find Image

The Find Image tab is a table of images to download. Each row has a name such as
`Github:Talos1.14.8`, which links to a page about the image, and a download that Etchy fetches
into `~/.etchy/images` and verifies against the publisher's SHA-256 before it can be used.

- Files are saved as `<part of the name after the colon>.<publisher's file name>`, for example
  `Talos1.14.8.metal-amd64.iso`, so two versions that share a file name do not overwrite each other.
- "Add" checks a new row's name, links and checksum, including reaching the links, before saving.
- The trash icon moves a row to a Removed list, from which it can be restored. Nothing is deleted.

The table lives in `~/.etchy/etchy.json` (`table_images_active` and `table_images_deleted`).

### For AI assistants

The About tab documents where Etchy keeps its files and the rules for editing them safely. The
same text is written to `~/.etchy/AGENTS.md` every time the app starts, so an assistant can add
image rows for a user without the app open. Its source is
[`src-tauri/src/agent_notes.md`](src-tauri/src/agent_notes.md).

## Things to know

- **Immutable is best effort.** Files get the locked flag and, on GPT, the partition gets the
  read-only attribute (honoured by Windows). An administrator can still override both. On FAT32,
  existing files are protected but new files can still be added.
- **Administrator rights.** Writing a raw boot image or setting the read-only attribute needs
  them; macOS shows its own authorization prompt.
- **NTFS and ext4** are listed but disabled on a macOS host, which cannot create them.
- **Windows ISOs with an `install.wim` over 4 GB** need `wimlib` to split it: `brew install wimlib`.
- **VHDX** images need `qemu-img`: `brew install qemu`. Fixed and dynamic VHD work without it.
- **Hybrid ISOs with extra partitions.** macOS refuses to format partitions on a drive that starts
  with a CD file system, so the ISO's volume descriptors are written last. The finished drive
  matches the ISO apart from the partition table.
- **Links and special files** in copied folders are skipped, with a warning.

## Build from source

Requires [Node](https://nodejs.org) and [Rust](https://rustup.rs).

```sh
npm install
npm run dev      # run the app in development mode
npm test         # Rust unit tests
npm run build    # package ./Etchy.app and ./Etchy_<version>_<cpu>.dmg
```

Etchy is a [Tauri](https://tauri.app) app: a Rust program does the disk work and a small web
interface, embedded in the executable, draws the window.

| Path | Contents |
|---|---|
| `src/` | The interface (plain JavaScript, no framework) |
| `src-tauri/src/engine.rs` | The build sequence |
| `src-tauri/src/platform/` | Host disk backends behind the `Platform` trait; Windows and Linux would be added here |
| `src-tauri/src/ptable.rs` | GPT and MBR editing |
| `src-tauri/src/image.rs` | Boot image detection and decompression |
| `src-tauri/src/content.rs` | Copying files, folders and zips |
| `src-tauri/src/catalog.rs` | The Find Image table, link checks and downloader |
| `scripts/package.mjs` | Copies the built app to the project root and makes the `.dmg` |

Unit tests sit at the bottom of the Rust files they test.

### Testing without a USB stick

Attached, writable disk images are offered as targets when `ETCHY_ALLOW_DISK_IMAGES=1`:

```sh
mkfile -n 3g /tmp/scratch.img
hdiutil attach -imagekey diskimage-class=CRawDiskImage -nomount /tmp/scratch.img
ETCHY_ALLOW_DISK_IMAGES=1 npm run dev
```

## License

[MIT](LICENSE)
