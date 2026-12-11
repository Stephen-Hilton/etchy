# Etchy: notes for assistants and power users

Etchy builds multi-partition USB drives, one partition of which can be bootable.
This file is written by the app to `~/.etchy/AGENTS.md` every time it starts, and
is shown in the app's About tab. Edit the files below, not this one.

## Where things live

| Path | What it is | Safe to edit by hand? |
|---|---|---|
| `~/.etchy/etchy.json` | App settings: the "Find Image" table | Yes, following the rules below |
| `~/.etchy/<name>.json` | Saved drive layouts ("Save this Config") | Yes, but prefer the app |
| `~/.etchy/images/` | Downloaded images, each with a `<file>.etchy.json` receipt | Do not edit receipts |
| `~/.etchy/tmp/` | Scratch space, wiped on start and after builds | No |
| `~/.etchy/AGENTS.md` | This file, rewritten on every start | No (changes are lost) |

Nothing else on the computer holds Etchy state. Etchy never stores passwords.

## The Find Image table (`etchy.json`)

```json
{
  "version": 1,
  "table_images_active": [
    {
      "id": "optional; leave out and Etchy assigns one",
      "name": "Github:Talos1.14.8",
      "info_url": "https://github.com/siderolabs/talos/releases#release-v1.14.8",
      "image_url": "https://github.com/siderolabs/talos/releases/download/v1.14.8/metal-amd64.iso",
      "checksum": "https://github.com/siderolabs/talos/releases/download/v1.14.8/sha256sum.txt"
    }
  ],
  "table_images_deleted": []
}
```

Field rules (the app applies the same rules in its Add dialog):

- `name`: required, `Site:Image` with text on both sides of the colon, at most 80
  characters, unique among active rows (case-insensitive). Put the version in the
  part after the colon (`Github:Talos1.14.8`): that part names the downloaded file.
- `info_url`: required, http or https. A page a person can read about the image.
- `image_url`: optional. A direct download link whose last path segment is a plain
  file name (letters, digits, `.`, `_`, `-`, `+`) ending in iso, img, dd, vhd, vhdx,
  zip, gz or xz. Leave it empty for a link-only row such as `DistroWatch:all`.
- `checksum`: optional but strongly preferred when there is an `image_url`. Either the
  64-character SHA-256 of the file, or an https link to a checksum listing
  (`SHA256SUMS`, `sha256sum.txt`, Fedora-style `CHECKSUM`) that includes the file name.
  Only SHA-256 is supported.

Downloads are saved as `<part of name after the colon>.<file name from image_url>`,
for example `~/.etchy/images/Talos1.14.8.metal-amd64.iso`, so two versions of an image
whose publisher reuses one file name do not overwrite each other. Characters outside
letters, digits, `.`, `_`, `-`, `+` become `-`. Two rows with different `image_url`
values may not resolve to the same saved name; the app marks such a row as a problem.
Renaming a row changes its saved name, so its image shows as not downloaded until it
is downloaded again (an already verified copy of the same link is reused, not fetched).

## Adding a row for a user, safely

1. Take links only from the project's official site or release page. Do not invent
   or guess a URL, version number or checksum; open the page and copy what is there.
2. Confirm the image link answers (an HTTP HEAD is enough) and that the checksum
   listing really contains the file name.
3. Read `etchy.json`, append one object to `table_images_active`, and write the whole
   file back as valid JSON. Keep every other key and row exactly as it was.
4. Tell the user what was added and where each link came from.

Etchy re-reads the file whenever the Find Image tab is opened or refreshed, so the
app does not need a restart. Rows that break the rules are still listed, marked with
the problem, and cannot be downloaded until fixed.

## Things not to do

- Do not delete rows. To remove one, move the object from `table_images_active` to
  `table_images_deleted`; the user can restore it from the app. Never empty
  `table_images_deleted`.
- Do not add a row without a checksum when the project publishes one.
- Do not put passwords, tokens or signed, expiring URLs in any Etchy file.
- Do not place files in `~/.etchy/images/` by hand and mark them verified. Only a
  download made by Etchy, checked against the row's checksum, counts as verified.
- Do not start a build, or change a saved layout's target, on the user's behalf.
  Building wipes a drive and must be confirmed by the user in the app.

## Saved layouts (`<name>.json`)

```json
{
  "version": 1,
  "name": "lab-usb",
  "scheme": "gpt",
  "partitions": [
    {
      "name": "TOOLS",
      "size_gb": 8.0,
      "fs": "exfat",
      "bootable": false,
      "immutable": false,
      "content": [{ "path": "/Users/me/tools", "kind": "dir", "extract": true }]
    }
  ]
}
```

- `scheme`: `gpt` or `mbr`. `fs`: `exfat`, `fat32`, `hfsplus`, `apfs`, or `image` for a
  bootable partition whose layout comes from a disk image.
- `kind`: `file`, `dir` or `zip`; `extract` applies to zips only.
- At most one partition may be `bootable`, and it takes exactly one content item.
- A layout does not name a drive. The user picks the drive in the app each time.
- The name `etchy` is reserved for the settings file.
