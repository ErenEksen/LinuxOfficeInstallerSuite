# Linux Office Installer Suite

![Linux Office Installer Suite](docs/images/banner.png)

> [!WARNING]
> Both Soda (Wine) and this suite are highly experimental. Performance problems and bugs are expected.
>
> **Experimental project. Not ready for production.**
> Don't rely on it for work you can't afford to lose.

A one-click installer for **64-bit Microsoft 365 and Office 2024** on Linux, for people who already own an Office license. It is a single Rust binary with a [Slint](https://slint.dev) interface that runs directly on your system.

![Office running on Linux](docs/images/showcase.png)

## How it works

![How it works](docs/images/how-it-works.png)

1. Checks your distro and installs the 64-bit and 32-bit libraries Wine needs.
2. Downloads and verifies a [Bottles Soda](https://github.com/bottlesdevs/wine) Wine runner against its release checksums.
3. Builds a Wine prefix based on the Bottles Microsoft 365 recipe.
4. Downloads Office from Microsoft's CDN with the official Office Deployment Tool.
5. Creates desktop launchers, icons and file associations for every Office app.

Office, runners, the download cache and logs live under `~/.msoffice/`. The installer keeps its settings and a record of desktop files and previous MIME defaults in `~/.config/linux-office-installer-suite/` (or your XDG config directory). Removing only the installer keeps Office, its launch options and this record. Document defaults are independent of the `ms-appx-web` sign-in callback. Full removal also attempts to clear this suite’s Microsoft sign-ins from Secret Service. Unlock the keyring before removal.

## Supported distributions

| Family | Status |
| --- | --- |
| Arch (Arch, CachyOS, Manjaro, EndeavourOS) | Tested |
| Fedora (Fedora, Nobara) | Untested |
| Debian (Debian, Ubuntu, Mint, Pop!_OS) | Untested |
| Others | Lists the missing libraries for you to install |

Wine still needs WoW64 and 32-bit system libraries for its helper programs. Enable multilib before installation using `[multilib]` on Arch, or `dpkg --add-architecture i386` on Debian/Ubuntu.

## Runners and compatibility

Office requires Soda 11.0-32 or later and glibc 2.38 or newer. New installs default to [Soda 11.0-39 experimental](https://github.com/bottlesdevs/wine/releases/tag/soda-11.0-39-experimental). Existing installs keep their active runner. Close Office, then choose **Wine runtimes → Switch to Soda 39** to upgrade in place. To roll back, set the previous runner as active. **Office apps → Apply fixes** updates missing prefix components and launchers without reinstalling Office. Save your documents and close Office before maintenance.

- Native Wayland is the default and falls back to X11 when no Wayland session is available. You can also select X11 / XWayland or Automatic. Wine chooses synchronization, including NTSync where available. FSync is an optional override.
- DXVK is enabled whenever a Vulkan 1.3 graphics device is detected. Setup uses WineD3D if no compatible device is available. After installing a Vulkan driver, use **Apply fixes**. Disabling Office hardware acceleration is a separate troubleshooting option that can prevent Word from opening.
- Automatic Office updates are off by default. You can enable them on the Install page. At launch the suite checks the Office16 copies of `C2R64.dll` and `AppvIsvSubsystems64.dll` against Click-to-Run and refreshes stale files.
- Wine Gecko supports sign-in. A failed WebView2 install leaves Office usable and can be retried with **Apply fixes**. For Wine compatibility, Office launches with `--no-sandbox` for installed WebView2 by default. This reduces isolation for embedded web content. Use trusted documents and add-ins. Enabling the sandbox in Settings may affect add-ins or sign-in. The external sign-in browser receives no such flag from the suite.
- **Settings** offers required-only diagnostic data for Microsoft 365 Apps for enterprise. Wine logging defaults to `WINEDEBUG=-all`. Optional Wine logging writes to `~/.msoffice/logs/wine.log`. Eagle Tracing stores sessions in `~/.msoffice/prefix/logs/runs/`. Both can slow down Office and capture personal data. Keep raw traces private.

## Download verification

The installer follows the [Bottles office-runtime recipe](https://github.com/bottlesdevs/dependencies/blob/main/Essentials/office-runtime.yml). It verifies pinned SHA-256 digests for the archived Microsoft ODT 14729-20228 and its extracted `setup.exe`, fonts and redistributables. This includes both WDK `offreg.dll` archives and Q811493 from am.net or its Wayback fallback. Core fonts can fall back to SourceForge with the same hashes.

Office builds change over time. Their CDN payloads have no pinned digest in this project. The downloader validates response ranges and ETags, records SHA-256 hashes for cached chunks and checks them before reuse. Without a strong ETag it downloads a fresh copy in one request. Setup can also download files directly from Microsoft.

## Building

```sh
cargo build --release
```

Requires Rust, `pkgconf`, `fontconfig`, `libxkbcommon` and `libx11` development files.

## Legal note

- No Microsoft binaries are shipped.
- No product keys, KMS or activation bypass. Sign in with the Microsoft account that holds your license.
- Microsoft, Microsoft 365, Office, Word and Excel are trademarks of Microsoft Corporation. This project is not affiliated with or endorsed by Microsoft.

## Thanks

This project would not be possible without the **[Bottles](https://usebottles.com) team**. Their [Soda Wine runner](https://github.com/bottlesdevs/wine) runs Office, and their [Microsoft 365 installer recipe](https://github.com/bottlesdevs/programs) is the basis for the prefix setup. Known Office issues under Soda are tracked in [bottlesdevs/programs#500](https://github.com/bottlesdevs/programs/issues/500). Thank you!
