# Kensaku Scoop bucket

This directory is a [Scoop](https://scoop.sh) bucket for Kensaku's Windows
portable build. It supports x64 and ARM64 and uses the portable ZIPs from
[GitHub Releases](https://github.com/yjid/kensaku/releases); each contains an
Authenticode-signed `kensaku.exe`.

```powershell
scoop bucket add kensaku https://github.com/yjid/kensaku.git
scoop install kensaku
```

No administrator rights are required. Kensaku needs the system WebView2 runtime,
which is preinstalled on current Windows 10/11 installations.

## Updates and data

```powershell
scoop update kensaku
```

Quit Kensaku from the system tray before updating. Scoop owns updates for this
portable copy; Kensaku's in-app updater stays disabled.

Settings, the index, OCR state, and downloaded models live in Scoop's persistent
`data` directory and survive updates. `scoop uninstall kensaku` removes the app
but keeps that data. To delete it too, quit Kensaku, disable **Start at sign-in**
if enabled, and run:

```powershell
scoop uninstall -p kensaku
```

Scoop's WebView2 profile under `%LOCALAPPDATA%\com.gochi.kensaku` is shared with
other Kensaku installs and is not removed by the package.

## Maintainers

`kensaku.json` must match the version in `package.json`. CI runs
`node tools/check-scoop-manifest.mjs` to validate its shape and architecture
URLs, and the Windows job parses the `post_install` PowerShell hook.

After promoting a stable release, configure this bucket and run Scoop's
`checkver.ps1 kensaku -u`. Confirm that it updated the version, both portable
ZIP URLs, and both hashes from `SHA256SUMS`, then run the local check and commit
the manifest. Test install, update, uninstall, and purge on Windows before
publishing the bucket update.
