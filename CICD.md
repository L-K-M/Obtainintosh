# CI/CD

Obtainintosh ships GitHub Actions workflows for continuous integration and for
cutting desktop releases. CI runs on every pull request and on pushes to `main`;
releases are produced by pushing a version tag. Everything works with **no secrets
configured** — code signing and notarization are optional and only kick in when
the relevant secrets are present.

**Mac jobs.** GitHub has few Mac machines, so the Mac jobs run only for releases and
when started by hand (`gh workflow run ci.yml --ref <branch>`). On pull requests and
pushes to `main` they are skipped.

Obtainintosh started as a **Mac OS X** application (an "Obtainium for OS X") and
now also ships for Linux, so the release matrix covers macOS (`.dmg`) and
Linux (`.deb`, `.rpm`, `.AppImage` and `.flatpak`). Each platform has backend
code the other never compiles: AppKit system colors and the `.app` scanner on
macOS (`objc2-app-kit`), D-Bus reveal on Linux. CI therefore lints and tests on
both runners to exercise both real targets, on macOS only when started by hand.
What Linux systems install and how (`linux_system.rs`, `installer/linux.rs`,
`install_guide.rs`) also compiles for the tests on macOS.

## Workflows
| Workflow | Trigger | Purpose |
| --- | --- | --- |
| `.github/workflows/ci.yml` | PRs + pushes to `main` (without the Mac jobs), manual dispatch | Type-check and build the SvelteKit frontend, then run `cargo fmt`/`clippy`/`test` on macOS and Ubuntu; build the app bundles and check that they carry the license notices. |
| `.github/workflows/release.yml` | Pushing a `v*.*.*` tag, or manual dispatch with a `tag` input | Build the macOS Tauri `.dmg` bundles (Apple Silicon + Intel) and the Linux `.deb`, `.rpm`, `.AppImage` and `.flatpak` packages (x86_64), and attach them to a GitHub Release. |

## Continuous integration (`ci.yml`)

The CI workflow has four parallel jobs:

- **Frontend (check & build)** — installs npm dependencies with `npm ci`, runs
  `npm run check` (`svelte-kit sync` + `svelte-check`), then `npm run build`
  (`vite build`, then `scripts/third-party-notices.mjs`), and checks the
  generated `build/Third-Party-Notices.txt`.
- **Rust (fmt, clippy, test)** — builds the frontend into `build/` first
  (because `tauri::generate_context!` embeds it at compile time), then runs
  `cargo fmt --all --check`, `cargo clippy --locked --all-targets -- -D warnings`,
  and `cargo test --locked`. `Swatinem/rust-cache` caches the cargo build between
  runs. The job is a matrix over `macos-latest` and `ubuntu-22.04`: each
  platform's `#[cfg(target_os = ...)]` code (AppKit system colors on macOS,
  D-Bus reveal on Linux) only compiles on its own OS, so both real targets are
  exercised. The Ubuntu leg also runs `scripts/rust-notices.py
  --check` for all three shipped targets.
- **Bundle notices** builds the macOS `.app` and the Linux `.deb` and
  `.AppImage`, adds the AppImage's library notices
  (`scripts/appimage-notices.py`), and checks that each package carries
  `Third-Party-Notices.txt`, `Rust-Licenses.html` and the own license. The
  Linux leg then repacks the `.deb` as an `.rpm` (`scripts/build-rpm.sh`) and
  installs that in clean Fedora and openSUSE containers
  (`scripts/test-rpm.sh`), which fails on a missing dependency or library.
- **Flatpak notices** validates the AppStream metadata and runs
  `scripts/build-flatpak.sh` as the release does; the script fails unless the
  notices reach `/app/share/doc/obtainintosh/`. `scripts/test-flatpak.sh` then
  starts the Flatpak on a virtual screen and waits for its window.

Obtainintosh's `src-tauri` is a single crate (not a Cargo workspace), so the cargo
commands run without `--workspace`. There is no `Cargo.toml` at the repository
root — all cargo commands run from `src-tauri/` (the CI steps set
`working-directory: src-tauri`).

The Ubuntu jobs that compile Rust first install the Tauri v2 Linux system
packages: `libwebkit2gtk-4.1-dev` (the 4.1 series; Tauri v1 projects use
`-4.0-dev` instead) plus the usual build tools. The jobs that build packages
also install `patchelf` for the AppImage bundler and `rpm` for
`scripts/build-rpm.sh`.

### Running CI checks locally

```bash
# Frontend
npm ci
npm run check
npm run build

# Rust (run from src-tauri/)
cd src-tauri
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

On Linux you also need the Tauri system dependencies (`libwebkit2gtk-4.1-dev`,
`build-essential`, `libxdo-dev`, `libssl-dev`, `libayatana-appindicator3-dev`,
`librsvg2-dev`, etc.). On macOS none of these are required.

## Releases (`release.yml`)

To cut a release:

```
git tag v1.2.3
git push origin v1.2.3
```

Or use the helper, which bumps the version everywhere it's declared (`package.json`, `src-tauri/tauri.conf.json`, `Cargo.toml`) and the README, then creates and pushes the matching tag:

```
scripts/release.sh 1.2.3 --push
```

If a release run fails after the tag is already pushed, there is no need to
delete and re-push the tag: run the **Release** workflow manually from the
Actions tab (workflow_dispatch) and pass the existing tag (e.g. `v1.2.3`) as
the `tag` input. The workflow builds that tagged commit and attaches the
bundles to a release for it. If the failed run already created a draft
release, the re-dispatch reuses it instead of creating a duplicate.

Note that a dispatched run executes the workflow *file* from the branch you
dispatch it on (the Actions tab defaults to `main`) while building the tagged
commit's *source* — so if the workflow changed since the tag, a re-dispatch
runs the new pipeline against the old code, which is usually exactly what you
want for fixing a broken release run.

Re-dispatching a tag whose release is already published temporarily flips the
release back to draft while the bundles rebuild, then re-publishes it — so
nobody downloads from a half-replaced asset list mid-run. If that rebuild
fails, the release stays hidden as a draft (a loud state — the run is red and
the release page is gone) until a later dispatch succeeds: the next run finds
the draft, rebuilds its assets, and re-publishes it.

Dispatching a release requires write access to the repository — the same trust
boundary as pushing a `v*.*.*` tag, so the manual path does not widen who can
cut releases. If the repository ever gains multiple writers plus tag
protection rules, gate this workflow with a protected environment (required
reviewers) to keep the two paths equivalent.

The workflow:

1. **Creates a draft GitHub Release** named `Obtainintosh v1.2.3` with
   auto-generated release notes. Tags containing `-` (e.g. `v1.2.3-rc.1`) are
   marked as pre-releases.
2. **Builds the desktop bundles** with `tauri-apps/tauri-action@v1` across a
   three-way matrix and uploads each artifact to the draft release:
   - macOS Apple Silicon (`aarch64-apple-darwin`) — `.dmg` / `.app`
   - macOS Intel (`x86_64-apple-darwin`) — `.dmg` / `.app`
   - Linux x86_64 (`x86_64-unknown-linux-gnu`, built on `ubuntu-22.04`) —
     `.deb` / `.AppImage`, then an `.rpm` from the `.deb`

   The `bundle.targets` in `src-tauri/tauri.conf.json` is `"all"`; on a macOS
   runner that resolves to the `.app` and `.dmg` formats. On Linux the
   platform-specific `src-tauri/tauri.linux.conf.json` overrides it to
   `["deb", "appimage"]`. The Linux leg builds on the oldest supported Ubuntu
   LTS runner so the binaries link against a glibc old enough for the systems
   users run.

   Tauri can bundle an `.rpm` itself, but only with dependencies under the
   names of one distribution. `scripts/build-rpm.sh` repacks the `.deb`
   instead and lets `rpmbuild` find the libraries, so one package installs on
   Fedora and openSUSE; `rpm/obtainintosh.spec` holds the rest. The package is
   installed in clean containers of both before it is attached.

   Tauri's `beforeBuildCommand` generates the license notices
   (`scripts/notices.sh`) that the bundle config places in each package.
   After the upload, each leg checks them in what it built (the macOS legs
   also inside the `.dmg`). The Linux leg first repacks the AppImage: it adds
   the notices and source pointers for the Ubuntu libraries and the runtime,
   and makes sure that libwayland-client, which has to come from the system, is
   not in it. Then it replaces the uploaded AppImage.
3. **Builds the Flatpak** in a job of its own: `scripts/build-flatpak.sh`
   repacks a `.deb` built on Ubuntu 24.04.
4. **Publishes the release** (flips it from draft to published) once all build
   jobs succeed. If a build fails, the release stays a draft so nothing
   half-built is published.

> **Why no Windows?** The Rust backend's platform-specific pieces currently
> exist for macOS and Linux only (installed-app detection, asset selection,
> reveal-in-file-manager). If Windows support is desired later you can extend
> the matrix with a `windows-latest` entry the same way the other Tauri repos
> do, after porting those pieces.

Builds are **unsigned** unless the optional signing secrets below are configured.
An unsigned macOS app still runs, but users will see Gatekeeper warnings;
add the Apple secrets later to enable notarization without editing the workflow.
The Apple signing step is skipped on the Linux leg; the Linux packages are not
signed.

## Secrets

All secrets are **optional** — the workflows build and release successfully
without any of them. They only enable code signing / notarization and Tauri
updater signing.

| Secret | Used for |
| --- | --- |
| `APPLE_CERTIFICATE` | Base64 of the Apple Developer ID signing certificate (.p12). |
| `APPLE_CERTIFICATE_PASSWORD` | Password for the .p12 certificate. |
| `APPLE_SIGNING_IDENTITY` | Signing identity name (e.g. `Developer ID Application: …`). |
| `APPLE_ID` | Apple ID used for notarization. |
| `APPLE_PASSWORD` | App-specific password for that Apple ID. |
| `APPLE_TEAM_ID` | Apple Developer Team ID. |
| `TAURI_SIGNING_PRIVATE_KEY` | Tauri updater private signing key. |
| `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | Password for the Tauri updater signing key. |

`GITHUB_TOKEN` is provided automatically by GitHub Actions; you do not need to
create it.
