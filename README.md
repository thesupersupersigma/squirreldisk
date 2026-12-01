# SquirrelDisk, original UI

A fork of [SquirrelDisk](https://github.com/adileo/squirreldisk) that keeps the **original interface** (0.3.4, Tauri + React) and gives it the **fast scanner of SquirrelDisk 2**. It is not affiliated with the original project.

![Screenshot](/public/squirrel-demo-2.gif)

## What's different from 0.3.4

- The bundled `pdu` program is replaced by a parallel scanner ported from SquirrelDisk 2
- Online-only OneDrive / Dropbox / iCloud folders are skipped instead of being listed over the network
- The disk list no longer reads every running process every 2 seconds
- No auto-updater and no update popup

Same PC, same folders, on Windows 10 (files already cached by the system):

| Scan | 0.3.4 | This fork |
|---|---|---|
| `C:\Users` (1.5 million items) | 36-44 s | 8-9 s |
| `C:\Windows`, full scan | 33 s | 13 s |
| All of `C:\` | 97-107 s | 40-44 s |

> **macOS is not tested.** The macOS fast path (`getattrlistbulk`) was written without a Mac. It only goes through an automatic test on GitHub's machines: nobody has used the app on a real Mac yet, and how much faster it is has not been measured. Linux has not been tried by hand either.

## Features

- Fast scan and deep directory scanning (right click a disk for a full scan)
- Disk scanning or pick a directory
- External disks real-time detection
- A sunburst chart to quickly visualize the disk usage
- Drag and drop: collect all items to be deleted
- Right click on a folder/file to open the file explorer

**Deleting is permanent**: files do not go to the Recycle Bin / Trash.

## Installation

Download the file for your computer from the [release page](https://github.com/thesupersupersigma/squirreldisk/releases):

| System | Processor | File |
|---|---|---|
| Windows | 64-bit (most PCs) | `SquirrelDisk-windows-x64.msi`, or `-portable.exe` |
| Windows | 32-bit | `SquirrelDisk-windows-x86.msi`, or `-portable.exe` |
| Windows | ARM | `SquirrelDisk-windows-arm64-portable.exe` |
| macOS | Apple silicon | `SquirrelDisk-macos-arm64.dmg` |
| macOS | Intel | `SquirrelDisk-macos-x64.dmg` |
| Linux | 64-bit | `SquirrelDisk-linux-x64.deb` or `.AppImage` |
| Linux | ARM 64-bit | `SquirrelDisk-linux-arm64.deb` |

The files are not signed, so the system warns you the first time:

- **Windows**: click "More info", then "Run anyway". The portable version needs the [WebView2 runtime](https://developer.microsoft.com/microsoft-edge/webview2/), which Windows 11 already has.
- **macOS**: try to open the app once, then allow it in System Settings, Privacy & Security, "Open Anyway".
- **Linux**: the packages need `webkit2gtk-4.0`, which Ubuntu 24.04 and later no longer have.

## Building

Needs [Rust](https://rustup.rs), [Node.js](https://nodejs.org) and the [Tauri 1 prerequisites](https://v1.tauri.app/v1/guides/getting-started/prerequisites).

```sh
npm ci
npx tauri build -b none
```

The app ends up in `src-tauri/target/release`. Pushing a `v1*` tag builds every version above and publishes a release.

## Credits and license

- [SquirrelDisk](https://github.com/adileo/squirreldisk) by adileo: the app, its interface and the scanner this one is ported from
- [Tauri](https://github.com/tauri-apps/tauri)

[AGPL-3.0](LICENSE), like the original. Modified in 2026 as described above.
