# Obtainintosh

> [!IMPORTANT]
> LLM disclosure: This codebase was written with substantial help from large language models: AI coding agents working from the [`AGENTS.md`](AGENTS.md) brief in this repo.

Obtainintosh is a desktop app for macOS and Linux that tracks applications and fonts distributed through GitHub or Forgejo releases. It compares releases with what is installed: `.app` bundles in `/Applications` or `~/Applications` on macOS; dpkg, rpm and pacman packages, Flatpaks and AppImages on Linux; fonts in the font folders on both. It downloads the release asset that suits the computer it runs on, then reveals the file in Finder on macOS or offers to install it on Linux.

Obtainintosh currently supports GitHub repositories and Forgejo instances, including private instances that require a username and an application key. GitLab and arbitrary download pages are not supported.

> [!IMPORTANT]
> Only install releases from sources you trust. Linux packages can run code with administrator privileges.

**Latest release:** v<!-- version -->1.7.1<!-- /version --> | [Download from GitHub Releases](https://github.com/L-K-M/Obtainintosh/releases/latest)

![Main window screenshot showing a list of programs in different states](./screenshot.png)

## Platform support

The release workflow builds Obtainintosh for:

- macOS on Apple Silicon (`aarch64-apple-darwin`), as a `.dmg`
- macOS on Intel (`x86_64-apple-darwin`), as a `.dmg`
- Linux on x86_64 (`x86_64-unknown-linux-gnu`), as a `.deb`, an `.rpm`, an `.AppImage` and a `.flatpak`

No minimum macOS version is currently documented. The `.deb`, `.rpm` and `.AppImage` are built on Ubuntu 22.04, so they need glibc 2.35 or later; the `.AppImage` should work on any distribution that has it. The `.deb` is for Ubuntu 22.04 and later and other Debian-family distributions. The `.rpm` is for Fedora and openSUSE; each release is installed on Fedora 45 and openSUSE Tumbleweed before it is published. The `.flatpak` runs against the GNOME runtime on any distribution with Flatpak, independent of the build host. Obtainintosh is not released for Windows.

Release builds can be produced without Apple signing credentials. The workflow enables signing and notarization only when the required secrets are configured, so this repository does not guarantee that a given release asset is signed or notarized. Check the release details and verify that downloads came from this repository before bypassing any macOS security warning. The Linux packages are not signed.

## Install a release

On macOS:

1. Open the [latest GitHub Release](https://github.com/L-K-M/Obtainintosh/releases/latest).
2. Download the `.dmg` for your Mac's architecture: Apple Silicon or Intel.
3. Open the disk image and copy Obtainintosh to your Applications folder.

On Linux, open the [latest GitHub Release](https://github.com/L-K-M/Obtainintosh/releases/latest), download the package for your distribution and install it:

| Distribution | File | Command |
| --- | --- | --- |
| Ubuntu, Debian and their relatives | `.deb` | `sudo apt install ./Obtainintosh_<version>_amd64.deb` |
| Fedora | `.rpm` | `sudo dnf install ./obtainintosh-<version>-1.x86_64.rpm` |
| openSUSE | `.rpm` | `sudo zypper install --allow-unsigned-rpm ./obtainintosh-<version>-1.x86_64.rpm` |
| Any, with Flatpak | `.flatpak` | `flatpak install --user ./Obtainintosh-<version>-linux.flatpak` |
| Any | `.AppImage` | `install -D -m 755 Obtainintosh_<version>_amd64.AppImage -t ~/Applications` |

The Flatpak's GNOME runtime comes from Flathub, so [set up Flathub](https://flathub.org/setup) first if your distribution has not. An AppImage runs from anywhere once it is executable; in `~/Applications` Obtainintosh also finds it as an installed program.

To see which programs are installed and to install downloads, the Flatpak asks the package tools outside its sandbox. The permission for that (`org.freedesktop.Flatpak`) would allow it to run any program. If you would rather not grant it, use another package, or take the permission away with `flatpak override --user --no-talk-name=org.freedesktop.Flatpak ch.lkmc.obtainintosh`. The Flatpak then sees only AppImages as installed and cannot install downloads.

## Use Obtainintosh

1. Choose **Add Program** and enter a repository URL such as `https://github.com/owner/project` or `https://codeberg.org/owner/project`.
2. Enter the application's name so Obtainintosh can detect its installed version: on macOS, the bundle name as it appears in `/Applications` or `~/Applications`; on Linux, the name of its package, its Flatpak or its AppImage in `~/Applications` or `~/.local/bin`. See [Installed programs on Linux](#installed-programs-on-linux).
3. If the repository publishes several programs in each release, choose the one to track under **Program in Release**. See [Releases with several programs](#releases-with-several-programs).
4. Leave **Source** on *Detect automatically* for a `github.com` repository, and choose *Forgejo* for an instance whose address does not identify the software. See [Forgejo instances](#forgejo-instances).
5. Check for updates. Obtainintosh also checks tracked applications when it starts.
6. Download an available update. Obtainintosh saves the asset to a temporary directory. If the latest version's file is already there, a folder button takes the place of the download button and leads to that file; the download button returns once a newer version is released or the file is cleared from the temporary directory.
7. On macOS, open the downloaded file in Finder. On Linux, choose **Install** after the download or use the folder button to return to it later. **Show File** opens the file manager for manual installation, including fonts and archives.

On Linux, Obtainintosh runs your package manager for `.deb`, `.rpm` and pacman packages. If administrator access is required, Linux handles authorization through `pkexec` or the package manager. Obtainintosh never receives your password. The package manager can refuse unsigned packages. Flatpak bundles use the existing installation or the system installation for a new program. Obtainintosh copies AppImages next to the installed version or into `~/Applications` and makes them executable.

Obtainintosh reads the latest published release. If a repository has no normal latest release, it can fall back to the newest non-draft release, including a prerelease.

## Export and import the program list

The list of tracked programs can be saved to a file and loaded from one — to back it up, to move it to another machine, or to hand it to someone else. Choose **Export…** or **Import…** on the toolbar; on macOS the same commands are under **File** (⌘E and ⌘I), and on Linux Ctrl+E and Ctrl+I do the same.

The file is JSON with the extension `.obtainintosh`, for example `Obtainintosh Programs 2026-09-05.obtainintosh`:

```json
{
  "format": "obtainintosh-app-list",
  "format_version": 1,
  "exported_at": "2026-09-05T12:00:00+00:00",
  "exported_by": "Obtainintosh/1.6.2",
  "apps": [
    { "name": "servo", "source_type": "github", "source_url": "https://github.com/servo/servo" },
    { "name": "Private", "source_type": "forgejo", "source_url": "https://git.example.com/owner/private", "username": "alice" }
  ]
}
```

An export records what identifies each program — the name, the source type, the repository URL, the program in the release (`asset_filter`) where one is chosen, and the Forgejo username where there is one — and nothing Obtainintosh works out for itself (installed and latest versions, check times, cached downloads). **Application keys are never written to the file**, so a file produced by Export is safe to share. After importing a private Forgejo program, edit it and enter its application key.

A file that contains an `asset_filter` is written as format version 2, which earlier versions of Obtainintosh refuse instead of tracking the wrong program; other files stay at version 1.

An import merges the file into the current list: programs whose repository (and program in the release) is already tracked are left as they are, and nothing is ever removed. A file that is not an Obtainintosh program list, or that was written in a newer format than this version of Obtainintosh reads, is refused as a whole; nothing is imported from it. Each new program's installed version is detected on import, and a quiet update check runs afterwards. Entries can be written by hand, too: `name` and `source_url` are required; `source_type` (`github` or `forgejo`) may be left out for a URL Obtainintosh recognises on its own — `github.com`, `codeberg.org`, or a host that names Forgejo or Gitea, exactly as in the Add Program dialog — and must be given for any other host. An entry may carry an `asset_filter` to track one program of a multi-program release, written as in the dialog's **Program in Release** field (see [Releases with several programs](#releases-with-several-programs)). A Forgejo entry may also carry an `access_token` — the same application key the Add Program dialog asks for — which is honoured on import; a hand-written file that contains one is **not** safe to share, so remove the key before passing the file on. An entry that cannot be added is named in a notification; the rest of the file is still imported.

## Forgejo instances

Forgejo is self-hosted, so an instance can be at any address. Obtainintosh recognises `codeberg.org` and hosts that name the software (for example `forgejo.example.org` or `gitea.example.org`) on its own. For anything else — `https://git.example.com/owner/project` — choose **Forgejo** under **Source** in the Add Program dialog, otherwise the URL is rejected as an unsupported source.

The repository must be the first two path segments of the URL: `<instance>/<owner>/<repository>`. Anything after that (`/releases`, `/src/branch/main`) is ignored, as is a trailing `.git`. An instance served under a URL path prefix is not supported.

### Private instances and repositories

A private instance rejects anonymous API reads, so Obtainintosh needs credentials for it. In the Add Program dialog, with **Source** set to *Forgejo*, fill in:

- **Forgejo Username** — the account name on that instance.
- **Application Key** — an access token generated on the instance under **Settings → Applications → Generate New Token**. Read access to the repository is enough.

Credentials are stored per tracked program, because every self-hosted instance issues its own key. They are sent to that instance only: the release lookup and the asset download both use them, and Obtainintosh does not attach them to a URL on any other host. Leave both fields blank for a public repository.

A username and key are sent as HTTP Basic credentials, which Forgejo accepts both on its API and on the routes that serve release assets. If an instance rejects that pair, leave **Forgejo Username** blank and enter only the application key: Obtainintosh then authenticates with Forgejo's `Authorization: token` scheme instead.

> [!WARNING]
> An `http://` instance address is accepted, because a Forgejo box on a local network often has no certificate. Both authentication schemes carry the application key in a request header, so over plain HTTP anyone on the network path can read it. Obtainintosh logs a warning each time it sends credentials that way. Prefer `https://` for anything beyond a trusted local network.

## Supported release assets

Repositories must publish an asset for the platform Obtainintosh runs on. Asset selection depends on filenames; Obtainintosh does not inspect archive contents or verify checksums.

On macOS, it looks for these formats in priority order:

1. `.dmg`
2. `.pkg`
3. `.app.tar.gz`
4. `.tar.gz`
5. `.zip`
6. Font files (see [Fonts](#fonts))

For generic archives such as `.tar.gz` and `.zip`, the filename must identify macOS or a supported architecture with a term such as `mac`, `macos`, `darwin`, `osx`, `universal`, `arm64`, `aarch64`, or `x86_64`. Universal assets are preferred, followed by assets matching the Mac's native architecture.

On Linux, the order depends on the distribution:

1. Its own packages: `.deb` on Debian, Ubuntu and their relatives; `.rpm` on Fedora, RHEL, openSUSE and theirs; `.pkg.tar.zst` or `.pkg.tar.xz` on Arch Linux. Other kinds of packages are not used.
2. `.AppImage`
3. `.flatpak`; last of all when Flatpak is not installed
4. Archives: `.tar.gz`, `.tgz`, `.tar.xz`, `.tar.bz2`, `.tar.zst` and `.zip`
5. Font files (see [Fonts](#fonts))

A program that is already installed keeps its format as long as the release has it, so an installed Flatpak is updated with a Flatpak even where an `.rpm` would come first. On Fedora Silverblue, Bazzite and other systems that `rpm-ostree` manages, Flatpaks and AppImages come before `.rpm` packages. Systems that can't install downloaded packages, such as SteamOS and openSUSE MicroOS, skip them. Snap packages are not used, because `snapd` updates them itself.

Among several packages of one format, the one built for your release of the distribution wins (`noble` or `ubuntu24.04` on Ubuntu 24.04, `fc45` on Fedora 45), then one for the distribution in general, then one that names no distribution, then one for an earlier release. Linux Mint, Zorin OS and other derivatives count as the Ubuntu or Debian release they are based on. A package for another distribution is used only when the release has no other suitable format, and one for a later release of yours only when there is nothing else.

For generic archives, the filename must identify Linux with a term such as `linux`, `ubuntu`, or `debian`. Assets naming the machine's architecture (`amd64`, `x86_64`, `arm64`, `aarch64`) are preferred over unmarked ones, and assets naming a different architecture are skipped, because there is no Rosetta on Linux.

### Installed programs on Linux

Obtainintosh asks the package manager (dpkg, rpm or pacman) and Flatpak what is installed, and looks for AppImages in `~/Applications` and `~/.local/bin`. A program is found by the name of its package, by its Flatpak's name or the program's name in its application ID (`telegram` in `org.telegram.desktop`), or by the beginning of its AppImage's file name.

Case, spaces, dashes and the word "and" don't matter: "My App" finds `my-app`, and "ManorsAndMenaces" finds `manors-menaces`. If several installs go by the same name, a package counts before a Flatpak, and a Flatpak before an AppImage. Of several AppImages, the one with the highest version counts.

The status **Version Unknown** means that the program is installed but does not say which version it is, like an AppImage with no version in its file name. Programs unpacked from an archive are not found.

### Releases with several programs

Some repositories publish several programs in each release, such as [Hauntware](https://github.com/L-K-M/Hauntware) with `planchette-macos-universal.zip`, `seance-macos-universal.zip`, and `seance_1.9.0-1_amd64.deb`. Unless told otherwise, Obtainintosh downloads the program whose file comes first alphabetically. To track another one, set **Program in Release** when adding or editing the program. Once the repository URL is entered, the dialog lists the programs the latest release offers your platform; choosing one also names the program after it.

A program is identified by how its file names begin, up to the first part that describes a version, platform, or architecture. `seance` matches `seance-macos-universal.zip` and `seance_1.9.0-1_amd64.deb`, but not `seance-sync-linux-x64.tar.gz`, which belongs to `seance-sync`. Case does not matter, and a pasted file name or download link counts as the program it belongs to. For a naming scheme this cannot tell apart, enter a pattern over the whole file name instead, where `*` stands for any text and `?` for one character, for example `*-gtk4-*`. The platform rules above still apply among the chosen program's files.

Each program of a repository can be tracked once. Name each entry after its program, so that its installed version can be detected. If the latest release lacks the chosen program, Obtainintosh uses the newest of the 10 most recent releases that has it.

### Fonts

Font files (`.ttf`, `.otf`, `.ttc`, `.otc`) suit every platform, so their names need no platform term. They rank after every other format, so a release that offers a program and its font is tracked for the program. Where a font comes in several formats, the `.ttf` is downloaded. A released font's version is the one the font declares, so it compares with the installed copy whatever the release's tag says.

A repository that publishes no releases, such as [C64 Keyboard](https://github.com/szabadkai/c64-keyboard-font), is tracked by the font files on its default branch instead, and so is a Forgejo repository with releases turned off. The latest version is the one the font declares (`Version 1.107`, or its revision when that has no number), read without downloading the font. A repository with several fonts offers them under **Program in Release**, like a release with several programs.

The installed version is read from the font with the same file name, in any of these formats, in the font folders: `~/Library/Fonts` and `/Library/Fonts` on macOS; `~/.local/share/fonts`, `~/.fonts`, `/usr/local/share/fonts`, and `/usr/share/fonts` on Linux. Font Book and GNOME Fonts keep the file name when they install a font, so the entry's name does not matter. When several copies are installed, the highest version counts.

## GitHub token and rate limits

Public repositories work without a token, but unauthenticated GitHub API requests have a lower rate limit. If checks are being rate-limited, add an optional GitHub personal access token under **Settings**. A fine-grained token with read-only access to public repositories is sufficient for public release checks. GitHub determines the applicable limits and reset time.

> [!WARNING]
> The token is currently stored in plaintext in `apps.json` (see [Data locations](#data-locations)) alongside tracked applications and settings. Forgejo application keys are stored the same way, next to the program they belong to. Use narrowly scoped credentials and protect that file. Obtainintosh does not currently store tokens in the macOS Keychain or a Linux keyring.

## Data locations

- Tracked applications, settings, tokens, and Forgejo application keys: `~/Library/Application Support/Obtainintosh/apps.json` on macOS; `$XDG_DATA_HOME/Obtainintosh/apps.json` (usually `~/.local/share/Obtainintosh/apps.json`) on Linux
- Downloads: the system temporary directory under `obtainintosh-downloads`, one directory per program and version (`obtainintosh-downloads/<program>/<version>/<file>`)
- The Flatpak keeps both below `~/.var/app/ch.lkmc.obtainintosh/`: the list in `data/Obtainintosh/apps.json`, downloads in `cache/obtainintosh-downloads/`

The download directory is temporary and may be cleared by the operating system. The Flatpak clears its own: a new version replaces the program's older downloads. Move files elsewhere if you need to keep them.

## Build from source

Install Node.js 22.17 or newer, npm, and the stable Rust toolchain. On Ubuntu, also install the Tauri v2 system prerequisites:

```bash
sudo apt install libwebkit2gtk-4.1-dev build-essential curl wget file \
  libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev
```

Then run:

```bash
git clone https://github.com/L-K-M/Obtainintosh.git
cd Obtainintosh
npm ci
npm run tauri dev
```

To create local bundles (a `.dmg` on macOS; a `.deb`, an `.AppImage`, an `.rpm` and a `.flatpak` on Linux):

```bash
scripts/build.sh            # everything this machine can build
scripts/build.sh --install  # macOS only: build Obtainintosh.app into /Applications
scripts/build.sh --run      # …or launch it
```

Bundles for the host architecture are written below `src-tauri/target/release/bundle/` (the `.rpm` and the `.flatpak` land in `dist/`). The release workflow cross-builds the separate Apple Silicon and Intel targets and builds the Linux packages on Ubuntu 22.04 (the `.flatpak` on Ubuntu 24.04).

## Troubleshooting

### `No published releases found`

The repository has no published releases that Obtainintosh can see. Draft releases are visible only to users with write access, so a release whose publishing step failed — for example, a release workflow that uploads assets and marks the release published only at the end — can show on the releases page for the repository's maintainers while Obtainintosh (and every other anonymous reader) sees no releases at all. Check the repository's Actions runs and publish the draft release.

### No macOS-compatible or Linux-compatible asset found

- Confirm that the repository has a published release with an asset in one of the formats listed under [Supported release assets](#supported-release-assets) for your platform.
- For archives such as `.tar.gz` and `.zip`, confirm that the filename clearly identifies the platform or the architecture using one of the terms listed above.
- Confirm that the release provides an asset matching your machine's architecture (or, on macOS, a universal one).
- For a program chosen under **Program in Release**, the message names it and lists the programs the newest release offers your platform. Edit the program and choose one of those.
- If the project's naming does not match Obtainintosh's rules, download the correct asset directly from its release page.

### GitHub API rate limit or `403` error

- Wait until GitHub resets the rate limit, then check again.
- Avoid repeatedly checking many tracked repositories.
- Add a valid, narrowly scoped GitHub token in **Settings**, or replace an expired token.

### Unsupported source URL

- The URL is not a `github.com` repository and does not identify a Forgejo instance by name. Choose **Forgejo** under **Source** in the Add Program dialog.

### `Repository not found on this Forgejo instance`

- Confirm the URL is `<instance>/<owner>/<repository>`.
- For a private repository, confirm the username and application key are filled in and that the key has read access to it. Forgejo answers the same way for a repository that does not exist and for one the credentials cannot see.

### `This repository has its releases turned off and no font files to track`

The repository is visible, but its releases are turned off in its settings, so it publishes nothing to download. Obtainintosh tracks such a repository by the font files on its default branch (see [Fonts](#fonts)), and this one has none.

### `Forgejo rejected the credentials`

- Regenerate the application key under **Settings → Applications** on the instance and re-enter it, or check that the key has not expired.
- If the instance does not accept a username and key pair, clear **Forgejo Username** and enter only the application key.

## License

Obtainintosh's own code is released under the [MIT License](./LICENSE). The apps bundle third-party code that keeps its own licenses: Tauri and its other Rust crates, the Rust standard library, Svelte, markdown-it and other npm packages, and the Sysfont and Geneva 9.1 fonts (SIL Open Font License 1.1). The MPL-2.0 crate `option-ext` is used unmodified; the notices give the location of its source. The Linux AppImage also bundles Ubuntu 22.04 libraries, most of them under the LGPL, and the AppImage runtime, which statically links libfuse (LGPL-2.1). Their notices ship inside each package:

- macOS: `Obtainintosh.app/Contents/Resources/` holds `Third-Party-Notices.txt`, `Rust-Licenses.html` and `LICENSE.txt`.
- Linux `.deb`, `.rpm` and AppImage: `/usr/share/doc/obtainintosh/` holds the Debian `copyright` file, `Third-Party-Notices.txt` and `Rust-Licenses.html`; the AppImage adds `SOURCES.txt`, which names the exact source package of each bundled library. The Flatpak has the same files in `/app/share/doc/obtainintosh/`.
- In the app: the **Licenses** button in the About dialog shows `Third-Party-Notices.txt`.
