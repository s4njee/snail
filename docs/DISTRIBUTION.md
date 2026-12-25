# Distributing Snail

Use the [build prerequisites](../BUILDING.md) on each target. The release scripts produce artifacts locally. They do not upload them, publish a release, or change the user's default mail reader. A developer build does not have an update key by default.

## GitHub Releases

The [Release binaries workflow](../.github/workflows/release.yml) builds portable downloads for Apple Silicon and Intel Macs, x86-64 Linux, and x86-64 Windows. It smoke-tests each unpacked package and publishes a release only after all four jobs pass and the release draft contains all four archives plus `SHA256SUMS`.

To start a build, update the workspace version if needed, commit it, and push a tag that starts with that version. For example, `v0.1.0-preview.1` matches workspace version `0.1.0` and publishes as a prerelease. Check the workflow run before sharing the download link.

These portable downloads do not use the signed updater feed. The macOS app is ad-hoc signed, not notarized, and the Windows ZIP is unsigned. The Linux archive is built on Ubuntu 24.04 and needs a compatible desktop and a Vulkan or OpenGL driver. The signed distribution steps below are separate from this workflow.

## Release rhythm

- **Previews** come out about once a month while there are changes worth trying, and sooner for a
  security fix or a bug that can lose mail. Their tags have a suffix, such as `v0.1.0-preview.2`, and
  GitHub marks them as prereleases.
- **Stable releases** start when signed packages and the updater have been proven on a real release.
  Their tags have no suffix, such as `v0.2.0`. After that, a preview comes before each stable release.
- **The update feed** reads GitHub's latest release, which leaves out prereleases, so stable users are
  never offered a preview. A preview channel needs its own feed address, set with
  **SNAIL_UPDATE_FEED**. It isn't set up yet.

Every pull request that changes something people will notice adds a line under **Unreleased** in the
[changelog](../CHANGELOG.md). To release, rename that heading to the version and date, add a new empty
**Unreleased**, and commit before pushing the tag.

## Release packages

Set **SNAIL_UPDATE_PUBLIC_KEY** to the 64-hex-digit Ed25519 public key for the signed release feed before building all packages. The private key is used only to sign the feed, never to build the app.

- **macOS.** On a Mac with full Xcode, install the publisher's Developer ID Application certificate. Set **SNAIL_MAC_SIGN_ID** to that identity and **SNAIL_NOTARY_PROFILE** to a keychain profile stored with Apple's notarytool. Run **scripts/bundle.sh --release**. The release path hardens and signs the app, signs the DMG, waits for notarization, staples the ticket and checks it with Gatekeeper. An ordinary **scripts/bundle.sh** still produces a local ad-hoc .app. [Apple distribution signing and notarization](https://developer.apple.com/documentation/xcode/packaging-mac-software-for-distribution)
- **Windows x64.** In PowerShell 7 on a Windows SDK/Visual Studio build machine, put signtool.exe and Inno Setup's ISCC.exe on PATH. Set **SNAIL_WINDOWS_SIGNING_THUMBPRINT** to the organization’s Authenticode certificate thumbprint in the current-user signing store. Run **./scripts/package-windows.ps1 -Release** for a signed installer and a portable ZIP containing the signed executables. The installer registers per-user capabilities and does not write the system's default-app choice. Without **-Release**, the script still builds the unsigned development ZIP. [Windows default-app registration](https://learn.microsoft.com/en-us/windows/win32/shell/default-programs)
- **Linux Flatpak.** Build on a host whose runtime libraries are compatible with the freedesktop 25.08 Platform, and install the matching Platform and SDK, flatpak, and flatpak-builder. Run **scripts/package-linux.sh flatpak --release** with **SNAIL_LINUX_GPG_KEY** configured. It creates an offline bundle and a signed OSTree repository archive. Host that repository for managed updates, and distribute its public GPG key to users through a trusted channel. Set up the Flathub runtime separately if the host does not already have it. [Flatpak signing and export](https://docs.flatpak.org/en/latest/flatpak-builder.html#signing)
- **Linux AppImage.** With linuxdeploy and appimagetool available for the target architecture, run **scripts/package-linux.sh appimage --release** with the same GPG key. AppImage is the fallback if Flatpak is not available. Run **scripts/install-linux.sh /path/to/Snail.AppImage** to add its launcher, icon, and file associations for your account. [AppImage packaging tool](https://github.com/AppImage/appimagetool)

For real distribution, check installation on a clean desktop rather than the machine that built the package. Confirm that Gatekeeper, Authenticode or the Flatpak remote recognizes the intended publisher. Reputation prompts on Windows may still depend on the signing certificate and distribution history. Snail does not disable those checks.

## Sign the update feed

Generate and protect a release key outside the repository. For example, OpenSSL can generate a publishing key with **openssl genpkey -algorithm Ed25519 -out /secure/path/snail-update.pem**. Ask **scripts/sign-release-feed.py --key /secure/path/snail-update.pem --print-public-key** for the hex public key to embed at build time. Keep the private key offline or in controlled signing infrastructure. Back it up before publishing the first release.

After producing the signed packages, generate **snail-update.json** from the final files:

~~~sh
scripts/sign-release-feed.py \
  --key /secure/path/snail-update.pem --public-key "$SNAIL_UPDATE_PUBLIC_KEY" \
  --version 0.2.0 --notes release-notes.txt \
  --release-url https://github.com/s4njee/snail/releases/tag/v0.2.0 \
  --asset-base https://github.com/s4njee/snail/releases/download/v0.2.0 \
  --artifact macos-aarch64=dist/snail-0.2.0-macos-aarch64.dmg \
  --artifact windows-x86_64=dist/snail-0.2.0-windows-x86_64-setup.exe \
  --artifact linux-x86_64=dist/snail-0.2.0-linux-x86_64.AppImage
~~~

Upload the completed packages and envelope to the same release. Set the release as **Latest** only after all the files have been uploaded. The default endpoint is the GitHub release's latest-download URL for **snail-update.json**. Set **SNAIL_UPDATE_FEED** at build time for a separate staging release channel. HTTPS and the embedded public key are still required. Sign and publish again before the envelope's expiration. An existing installation can only accept a feed signed by the key it already trusts.

Configured builds automatically check on launch and daily. **Settings → Advanced → Updates** shows the authenticated notes. **Install on next quit** downloads and checks the exact package, then waits until the running app exits before starting installation. You can cancel a staged update. Flatpak and portable Windows ZIP users see the release information but use the package manager or download page instead. Updates do not touch SQLite or account data. On the next launch, the new Snail opens the store through its normal migration path. If installation fails, see **update-install.log** in the app's log directory.

## Email links, message files and badges

- During first-run account setup, Snail offers to become the default mail app once. You can also choose it in the OS's default-app settings. On Windows, select Snail for **MAILTO**. Flatpak users select the default on the host.
- A mailto link opens an unsent draft. It fills To, Cc, Subject and Body. It ignores hidden recipients, attachments and arbitrary headers. [RFC 6068](https://www.rfc-editor.org/rfc/rfc6068)
- Open an .eml file with Snail from the file manager, or invoke **snail -- "/path/to/Message.eml"**. It opens a separate reader, not an account import. Remote images stay blocked and attachment saving is an explicit action.
- Mail, optional Feeds, and optional due-today reminder counts share the app badge. On Linux the count works with launchers that implement Unity LauncherEntry, including compatible Plasma and GNOME dock extensions. On Windows the overlay is supplied by the taskbar, which controls whether it is displayed. [Windows overlay icon API](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-itaskbarlist3-setoverlayicon)
