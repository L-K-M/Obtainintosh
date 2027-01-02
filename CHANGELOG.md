# Changelog

## 1.8.1 - 2027-01-02

- Linux: closing a dialog no longer freezes the window. With a screen reader or
  another assistive tool running, a cursor or selected text left behind by the
  closed dialog crashed WebKitGTK, for example after adding a program with
  Ctrl+N and Enter.
- Linux: the window reloads by itself when its web process crashes. It used to
  stay frozen until Obtainintosh was restarted. If it keeps crashing,
  Obtainintosh asks whether to reload it or quit.

## 1.8.0 - 2026-12-31

- Linux: install a downloaded release or a cached file from Obtainintosh.
  **Install** runs the package manager for `.deb`, `.rpm` and pacman
  packages, installs or updates Flatpak bundles, and copies AppImages into
  `~/Applications` or beside the installed copy. Linux handles administrator
  authorization through `pkexec` or the package manager, so Obtainintosh never
  receives your password. A failed install shows the error with a **Retry**
  button, and a successful one updates the installed version. **Show File**
  remains for manual installation, fonts and archives.

## 1.7.1 - 2026-12-30

1.7.0 was never published, so everything listed under it is new here as well.

- Linux: the AppImage runs natively on Wayland. It used to go through
  XWayland there.
- Keep what changes while a download runs, such as an edit or the result of a
  check. The finished download used to put the older state back.
- Track a repository only once, however its address is written. The address of
  its releases page, for example, counted as another repository.
- Refuse an address that names no repository when a program is added, edited
  or imported, and say why. Before, every check of such a program failed. This
  includes a name that can't exist, such as `repo)` with a bracket copied along.
- Add `https://` to an address entered without it, such as
  `github.com/owner/repo`. Clicking the name of such a program gave an error
  instead of opening its page.
- Tell the source of a program by the host of its address alone. A Codeberg
  repository called `gitlab-tools` was taken for a GitLab one.
- Look up what is installed when a program is renamed. The list used to show
  the version of the old name until the next check.
- Offer an update that only changes the fourth number of a version, such as
  131.0.6778.204 after 131.0.6778.109. The list used to say "Up to Date".
- Sort by the status the list shows, starting with programs whose last check
  failed. These used to be spread over the whole list.

## 1.7.0 - 2026-12-28

- Linux: pick the release file that suits the distribution. Besides `.deb`
  and AppImage, Obtainintosh now offers `.rpm` packages (Fedora, RHEL,
  openSUSE), Arch Linux packages, Flatpaks and more kinds of archives. An
  installed program keeps its format, and a package built for your release of
  the distribution wins over a general one.
- Linux: find programs installed as rpm or pacman packages and as Flatpaks,
  also when the repository spells the name differently ("ManorsAndMenaces"
  finds `manors-menaces`). An AppImage without a version in its name shows up
  as "Version Unknown" instead of "Not Installed".
- Linux: after a download, a dialog shows the command that installs the file
  on this system and copies it. The folder button opens it again.
- Ship an `.rpm` for Fedora and openSUSE and a Flatpak for any distribution.
  To see installed programs, the Flatpak asks for the permission to run the
  package tools outside its sandbox; the README explains it.
- The AppImage starts on distributions with a recent Mesa, such as Fedora 45.
  An old Wayland library inside it left the window empty there.
- Track one program of a release that carries several, chosen under Program
  in Release.
- Track fonts, both in releases and as files in a repository that publishes
  no releases.
- Export the list of programs to a file and import it on another computer.
- Say so when a Forgejo repository has its releases turned off.
- Linux: keep the window's active look while it is dragged.
- Show the help balloons in the list of programs, such as the reason for a
  failed check. The table cut them off.
- Ship the license notices of the bundled third-party code in every package
  (macOS app, `.deb`, `.rpm`, AppImage, Flatpak) and show them from the About
  dialog's Licenses button. Linux packages also gain AppStream metadata and a
  Debian copyright file.

Earlier history lives in the commit log and any GitHub releases.
