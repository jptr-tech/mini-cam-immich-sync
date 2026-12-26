# Mini Cam → Immich

A small COSMIC desktop app for backing up a mini camera SD card into Immich.

## What it does

- Signs in to your Immich server with an API key by default (Immich's recommended method for third-party apps), with a shortcut to open Immich's API key settings in your browser. Email-and-password login is also available as an alternative.
- Detects the mounted mini camera automatically by looking for `PHOTO` / `VIDEO` folders under `/run/media` and `/media`. Set `MINICAM_PATH` to override detection.
- Shows media counts, total size, and a storage-usage meter for the camera.
- Before upload, updates JPEG/PNG/WebP/TIFF/HEIF/JXL EXIF dates and AVI `ICRD` dates from each file's recording time (file modified time) on a temporary staging copy. Originals on the camera are never modified.
- Checks uploads against Immich by SHA1 checksum to skip duplicates, uploads via the Immich asset API, and shows progress with cancellation.
- When the camera storage is **more than half full**, files confirmed in Immich (uploaded or already present as duplicates) are deleted from the camera after confirmation. Cleanup is re-checked per file and stops once usage is at or below 50%. This can be toggled off in the UI.
- After a sync completes, an **Eject camera** button safely unmounts the device (and powers it off when supported via `udisksctl`). An optional **Eject camera automatically after syncing** checkbox ejects automatically after a successful sync.
- An optional **Re-encode AVI videos to H.265 MP4** checkbox converts AVI videos with `ffmpeg` (Intel QuickSync `hevc_qsv` on Intel CPUs, falling back to `libx265`). Duplicate checks run before re-encoding; a small conversion ledger in `converted.json` remembers the checksum of uploaded MP4s so previously converted videos aren’t re-encoded or re-uploaded.
- The sync option checkboxes (date updates, cleanup, auto-eject, re-encoding) are remembered between launches in the config file.

Only the server URL is saved in `~/.config/mini-cam-immich/config.json`. After a successful sign-in, the credentials (server URL, email, auth mode, and password/API key) are saved in the system keyring (Secret Service), and the app signs in automatically on the next launch. Signing out deletes the saved credentials.

If the system keyring is unavailable or locked, the app falls back to a local credentials file at `~/.config/mini-cam-immich/credentials.json` with `0600` permissions and a `0700` config directory.

## Build and run

The default build uses X11/XWayland and needs no extra pkg-config libraries:

```sh
cargo run
```

Native Wayland is optional and requires `libxkbcommon-devel` on Fedora:

```sh
cargo run --features wayland
```

Video re-encoding requires `ffmpeg` on `PATH` (or set `MINICAM_FFMPEG` to a specific binary). QuickSync uses `hevc_qsv`; the software fallback uses `libx265`, which on Fedora requires the full RPM Fusion `ffmpeg` build (the default `ffmpeg-free` build does not include `libx265`).

Run tests with:

```sh
cargo test
```

The UI follows the active COSMIC system theme.
