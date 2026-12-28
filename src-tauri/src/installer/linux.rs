//! Finds installed programs on Linux: what the package manager and Flatpak
//! list, and AppImages in their usual folders. Snap is left out because it
//! updates its programs itself.
//!
//! It compiles for the tests on macOS too, so the parsing is tested there.

use super::InstalledProgram;
use crate::linux_system::{in_flatpak, run_on_host, LinuxSystem, PackageFormat, PackageManager};
use crate::sources::program_name;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// One pass over everything Linux can cheaply list, reusable for every app,
/// like the macOS directory index.
#[derive(Default)]
pub(crate) struct InstalledAppIndex {
    programs: Vec<InstalledProgram>,
    /// The first program of each name, as a position in `programs`. Names are
    /// spelled like packages: lowercase, with dashes.
    by_name: HashMap<String, usize>,
    /// The same by `loose_name`, for spellings that differ in more than case.
    by_loose_name: HashMap<String, usize>,
}

/// An installed program with the names it goes by.
type Found = (Vec<String>, InstalledProgram);

impl InstalledAppIndex {
    pub(crate) fn scan() -> Self {
        let system = LinuxSystem::current();
        // Of two installs with the same name the managed one counts, so a
        // loose AppImage comes last.
        let mut found = system
            .package_manager
            .map(installed_packages)
            .unwrap_or_default();
        if system.has_flatpak {
            found.extend(installed_flatpaks());
        }
        found.extend(installed_appimages());
        Self::new(found)
    }

    fn new(found: impl IntoIterator<Item = Found>) -> Self {
        let mut index = Self::default();
        for (names, program) in found {
            let position = index.programs.len();
            index.programs.push(program);
            for name in names {
                for (key, positions) in [
                    (package_name(&name), &mut index.by_name),
                    (loose_name(&name), &mut index.by_loose_name),
                ] {
                    if !key.is_empty() {
                        positions.entry(key).or_insert(position);
                    }
                }
            }
        }
        index
    }

    pub(crate) fn detect(&self, app_name: &str) -> Option<InstalledProgram> {
        let position = self
            .by_name
            .get(&package_name(app_name))
            .or_else(|| self.by_loose_name.get(&loose_name(app_name)));
        let program = position.map(|position| self.programs[*position].clone());
        log::debug!("Searched the installed programs for {app_name}: {program:?}");
        program
    }
}

/// Detects a program installed as a package, a Flatpak or an AppImage.
pub(crate) fn detect_installed_app(app_name: &str) -> Option<InstalledProgram> {
    InstalledAppIndex::scan().detect(app_name)
}

/// The Flatpak or AppImage this process runs from. A packaged build is found
/// by the ordinary lookup, and a dev build has neither, so the caller falls
/// back to the compiled-in version.
pub(crate) fn detect_running_bundle() -> Option<InstalledProgram> {
    if in_flatpak() {
        let info = std::fs::read_to_string("/.flatpak-info").ok()?;
        let id = std::env::var("FLATPAK_ID").ok()?;
        return Some(InstalledProgram {
            location: flatpak_location(running_flatpak_installation(&info), &id),
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
        });
    }

    // The AppImage runtime exports the file's path, and the version is part
    // of its name.
    let appimage = std::env::var("APPIMAGE").ok()?;
    let file_name = Path::new(&appimage).file_name()?.to_str()?;
    let (_, version) = parse_appimage_file_name(file_name)?;
    Some(InstalledProgram {
        location: appimage,
        version,
    })
}

/// Every package the package manager knows, in one subprocess.
fn installed_packages(manager: PackageManager) -> Vec<Found> {
    let listed = match manager {
        PackageManager::Apt => run_on_host(
            "dpkg-query",
            &[
                "--show",
                "--showformat=${db:Status-Status}\t${Package}\t${Version}\n",
            ],
        )
        .map(|output| parse_dpkg_list(&output)),
        PackageManager::Dnf | PackageManager::Zypper => {
            run_on_host("rpm", &["-qa", "--qf", "%{NAME}\t%{VERSION}\n"])
                .map(|output| parse_rpm_list(&output))
        }
        PackageManager::Pacman => {
            run_on_host("pacman", &["-Q"]).map(|output| parse_pacman_list(&output))
        }
    };
    listed
        .unwrap_or_default()
        .into_iter()
        .map(|(package, version)| {
            let program = InstalledProgram {
                location: manager.format().location(&package),
                version: Some(version),
            };
            (vec![package], program)
        })
        .collect()
}

/// A removed package keeps its database entry until it is purged; only an
/// installed one counts.
fn parse_dpkg_list(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let (package, version) = line.strip_prefix("installed\t")?.split_once('\t')?;
            Some((package.to_string(), upstream_version(version)))
        })
        .collect()
}

/// rpm keeps the epoch and the release out of `%{VERSION}`.
fn parse_rpm_list(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let (package, version) = line.split_once('\t')?;
            Some((package.to_string(), prerelease_with_dash(version)))
        })
        .collect()
}

fn parse_pacman_list(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let (package, version) = line.split_once(' ')?;
            Some((package.to_string(), upstream_version(version)))
        })
        .collect()
}

/// Every Flatpak of the user and the system.
fn installed_flatpaks() -> Vec<Found> {
    run_on_host(
        "flatpak",
        &[
            "list",
            "--app",
            "--columns=application,name,version,installation",
        ],
    )
    .map(|output| parse_flatpak_list(&output))
    .unwrap_or_default()
}

fn parse_flatpak_list(output: &str) -> Vec<Found> {
    output
        .lines()
        .filter_map(|line| {
            let mut columns = line.split('\t').map(str::trim);
            let id = columns.next().filter(|id| id.contains('.'))?;
            let name = columns.next()?;
            let version = columns.next()?;
            let installation = columns.next()?;

            let names = [name.to_string(), flatpak_short_name(id)];
            let program = InstalledProgram {
                location: flatpak_location(installation_name(installation), id),
                // It comes from the program's metadata, which not every
                // Flatpak has.
                version: (!version.is_empty()).then(|| prerelease_with_dash(version)),
            };
            Some((names.into(), program))
        })
        .collect()
}

/// `flatpak:user/org.example.App`: a program can be installed for the user
/// and for the system, and an update has to go to the same place.
fn flatpak_location(installation: &str, id: &str) -> String {
    PackageFormat::Flatpak.location(&format!("{installation}/{id}"))
}

/// The installation's name for `--installation`: a system may have more than
/// its default one, listed as `system (extra)`.
fn installation_name(listed: &str) -> &str {
    listed
        .strip_prefix("system (")
        .and_then(|name| name.strip_suffix(')'))
        .unwrap_or(listed)
}

/// Whether the running Flatpak belongs to the user or the system, from its
/// `/.flatpak-info`.
fn running_flatpak_installation(info: &str) -> &'static str {
    let is_system = info
        .lines()
        .filter_map(|line| line.strip_prefix("app-path="))
        .any(|path| path.starts_with("/var/lib/flatpak/"));
    if is_system {
        "system"
    } else {
        "user"
    }
}

/// The program's name in an application ID: the last word that says more than
/// what kind of thing it is.
///
/// ```text
///   ch.lkmc.obtainintosh   → obtainintosh
///   com.lkm.seance_app     → seance
///   org.telegram.desktop   → telegram
/// ```
fn flatpak_short_name(id: &str) -> String {
    const GENERIC: [&str; 4] = ["app", "client", "desktop", "gui"];
    id.rsplit('.')
        .map(|part| {
            let mut words: Vec<&str> = part.split(['_', '-']).collect();
            while words
                .last()
                .is_some_and(|word| GENERIC.contains(&word.to_ascii_lowercase().as_str()))
            {
                words.pop();
            }
            words.join("-")
        })
        .find(|name| !name.is_empty())
        .unwrap_or_default()
}

/// Folders where AppImages conventionally live: `~/Applications`, as
/// AppImageLauncher has it, and `~/.local/bin`.
fn appimage_directories() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    vec![home.join("Applications"), home.join(".local").join("bin")]
}

fn installed_appimages() -> Vec<Found> {
    let paths = appimage_directories()
        .into_iter()
        .filter_map(|directory| std::fs::read_dir(directory).ok())
        .flat_map(|entries| entries.flatten().map(|entry| entry.path()));
    sorted_appimages(paths)
}

/// The AppImages among the paths, the newest version of each first. An update
/// lands next to the old file, so several versions of a program routinely sit
/// side by side, and reporting an older one would show an update as pending
/// that the user already has.
fn sorted_appimages(paths: impl IntoIterator<Item = PathBuf>) -> Vec<Found> {
    let mut appimages: Vec<(PathBuf, String, Option<String>)> = paths
        .into_iter()
        .filter_map(|path| {
            let (name, version) = parse_appimage_file_name(path.file_name()?.to_str()?)?;
            Some((path, name, version))
        })
        .collect();
    // Numeric, so 1.10 beats 1.9, and any version beats none. The path
    // settles exact ties.
    appimages.sort_by(|(path_a, _, a), (path_b, _, b)| {
        let key = |version: &Option<String>| version.as_deref().map(version_sort_key);
        key(b).cmp(&key(a)).then_with(|| path_a.cmp(path_b))
    });
    appimages
        .into_iter()
        .map(|(path, name, version)| {
            let program = InstalledProgram {
                location: path.to_string_lossy().into_owned(),
                version,
            };
            (vec![name], program)
        })
        .collect()
}

/// Numeric component-wise ordering key for versions parsed out of AppImage
/// file names. `looks_like_version` only lets digits-and-dots through, so
/// every component parses; a malformed component (empty from "1..2", or
/// absurdly long) just counts as 0.
fn version_sort_key(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

/// A name the way packages spell it. Tauri's bundler derives package names
/// from the product name like this, so "My App" is found as "my-app".
fn package_name(name: &str) -> String {
    name.trim().to_lowercase().replace([' ', '_'], "-")
}

/// A name without case, punctuation and "and". A repository, its package and
/// the program's title often differ in those alone: `ManorsAndMenaces`,
/// `manors-menaces` and `Manors & Menaces`.
fn loose_name(name: &str) -> String {
    let mut words = vec![String::new()];
    let mut after_lowercase = false;
    for c in name.chars() {
        if !c.is_alphanumeric() || (c.is_uppercase() && after_lowercase) {
            words.push(String::new());
        }
        if c.is_alphanumeric() {
            words
                .last_mut()
                .expect("starts with one word")
                .extend(c.to_lowercase());
        }
        after_lowercase = c.is_lowercase() || c.is_numeric();
    }
    words.retain(|word| word != "and");
    words.concat()
}

/// The upstream part of a dpkg or pacman version: `2:1.5.0-1ubuntu2` becomes
/// `1.5.0`, comparable with release tags, which carry neither an epoch nor a
/// package revision. A dash is only allowed inside the upstream version when
/// a revision follows, so splitting at the last one is safe.
fn upstream_version(version: &str) -> String {
    let without_epoch = match version.split_once(':') {
        Some((epoch, rest)) if !epoch.is_empty() && epoch.chars().all(|c| c.is_ascii_digit()) => {
            rest
        }
        _ => version,
    };
    let upstream = without_epoch
        .rsplit_once('-')
        .map_or(without_epoch, |(upstream, _)| upstream);
    prerelease_with_dash(upstream)
}

/// Packages write the dash before a pre-release as a tilde, which sorts it
/// before the release: `1.0.0~rc.1` is what was tagged `1.0.0-rc.1`. Other
/// tildes mark a rebuild for some distribution and stay.
fn prerelease_with_dash(version: &str) -> String {
    const PRERELEASES: [&str; 5] = ["alpha", "beta", "dev", "pre", "rc"];
    match version.split_once('~') {
        Some((release, suffix)) if PRERELEASES.iter().any(|word| suffix.starts_with(word)) => {
            format!("{release}-{suffix}")
        }
        _ => version.to_string(),
    }
}

/// Splits an AppImage file name into the program's name and the version in
/// it. Tauri names its AppImages `name_1.2.3_amd64.AppImage`; other builders
/// use dashes. Without a version the name ends where the build's description
/// starts: `tool-linux-x86_64.AppImage` is `tool`.
///
/// The extension is matched case-insensitively, like the asset picker's
/// own `.appimage` check: an asset the picker downloads must not then be
/// undetectable on disk because the project spells it `.APPIMAGE`.
fn parse_appimage_file_name(file_name: &str) -> Option<(String, Option<String>)> {
    let extension_start = file_name.len().checked_sub(".AppImage".len())?;
    let stem = file_name
        .get(extension_start..)
        .filter(|extension| extension.eq_ignore_ascii_case(".appimage"))
        .and_then(|_| file_name.get(..extension_start))?;

    let segments: Vec<&str> = stem
        .split(['-', '_', ' '])
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments
        .first()
        .is_some_and(|first| looks_like_version(first))
    {
        // A file named only by a version identifies no program.
        return None;
    }

    let Some(version_index) = segments
        .iter()
        .position(|segment| looks_like_version(segment))
    else {
        return Some((program_name(file_name)?, None));
    };
    let name = package_name(&segments[..version_index].join("-"));
    let version = segments[version_index].trim_start_matches(['v', 'V']);
    Some((name, Some(version.to_string())))
}

/// A digits-and-dots segment with at least one dot, optionally
/// `v`-prefixed: `1.5.0`, `v2.1`. Deliberately strict so an architecture
/// fragment is not mistaken for a version — `x86_64` splits at the
/// underscore into `x86` and a version-looking bare `64`, which the
/// required dot rules out.
fn looks_like_version(segment: &str) -> bool {
    let digits = segment.strip_prefix(['v', 'V']).unwrap_or(segment);
    digits.starts_with(|c: char| c.is_ascii_digit())
        && digits.contains('.')
        && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(location: &str, version: Option<&str>) -> InstalledProgram {
        InstalledProgram {
            location: location.to_string(),
            version: version.map(str::to_string),
        }
    }

    fn found(name: &str, location: &str, version: &str) -> Found {
        (vec![name.to_string()], program(location, Some(version)))
    }

    #[test]
    fn parses_tauri_and_dash_style_appimage_names() {
        for (file_name, expected) in [
            (
                "Obtainintosh_1.5.0_amd64.AppImage",
                ("obtainintosh", Some("1.5.0")),
            ),
            (
                "Obtainintosh-1.5.0-x86_64.AppImage",
                ("obtainintosh", Some("1.5.0")),
            ),
            ("My App 2.3.AppImage", ("my-app", Some("2.3"))),
            ("tool-v2.1.appimage", ("tool", Some("2.1"))),
            // The extension's case is the project's business, not ours:
            // the asset picker matches it case-insensitively, so anything
            // it downloads has to be detectable here.
            ("tool-2.1.APPIMAGE", ("tool", Some("2.1"))),
            ("tool-2.1.AppImagE", ("tool", Some("2.1"))),
            // The name may itself contain separators; the first
            // version-shaped segment ends it.
            (
                "some_long_name-0.9.1.AppImage",
                ("some-long-name", Some("0.9.1")),
            ),
            // Installed, though the file does not say which version it is.
            ("Tool.AppImage", ("tool", None)),
            ("nvim-linux-x86_64.appimage", ("nvim", None)),
        ] {
            let (name, version) = parse_appimage_file_name(file_name).expect(file_name);
            assert_eq!((name.as_str(), version.as_deref()), expected, "{file_name}");
        }
    }

    #[test]
    fn rejects_files_that_are_no_program() {
        for file_name in [
            // A version with no name in front identifies no program.
            "1.5.0.AppImage",
            // Not an AppImage at all.
            "Tool-1.5.0.tar.gz",
            "Tool-1.5.0",
        ] {
            assert!(
                parse_appimage_file_name(file_name).is_none(),
                "should reject {file_name}"
            );
        }
    }

    #[test]
    fn package_versions_lose_epoch_and_revision() {
        assert_eq!(upstream_version("1.5.0"), "1.5.0");
        assert_eq!(upstream_version("1.5.0-1"), "1.5.0");
        assert_eq!(upstream_version("2:1.5.0-1ubuntu2"), "1.5.0");
        // An upstream version may contain dashes when a revision follows;
        // only the revision is dropped.
        assert_eq!(upstream_version("1.0-beta-2"), "1.0-beta");
        assert_eq!(upstream_version("2:1.5.0"), "1.5.0");
    }

    #[test]
    fn a_prerelease_is_spelled_like_its_tag() {
        assert_eq!(upstream_version("1.0.0~rc.1-1"), "1.0.0-rc.1");
        assert_eq!(prerelease_with_dash("2.0~beta2"), "2.0-beta2");
        // Not a pre-release but a rebuild of the same version.
        assert_eq!(upstream_version("1.5.0~noble1"), "1.5.0~noble1");
    }

    #[test]
    fn dpkg_lists_only_installed_packages() {
        let output = "installed\tmy-app\t2:1.5.0-1ubuntu2\n\
                      config-files\told-app\t1.0\n\
                      installed\ttool\t0.9\n";
        assert_eq!(
            parse_dpkg_list(output),
            [
                ("my-app".to_string(), "1.5.0".to_string()),
                ("tool".to_string(), "0.9".to_string())
            ]
        );
    }

    #[test]
    fn rpm_and_pacman_lists_are_read() {
        assert_eq!(
            parse_rpm_list("lucerne\t0.8.0\ngpg-pubkey\t105ef944\ntool\t1.0.0~rc.1\n"),
            [
                ("lucerne".to_string(), "0.8.0".to_string()),
                ("gpg-pubkey".to_string(), "105ef944".to_string()),
                ("tool".to_string(), "1.0.0-rc.1".to_string())
            ]
        );
        assert_eq!(
            parse_pacman_list("tool 1:1.3.8-0\nzlib 1:1.3.1-2\n"),
            [
                ("tool".to_string(), "1.3.8".to_string()),
                ("zlib".to_string(), "1.3.1".to_string())
            ]
        );
    }

    /// Lines as `flatpak list` writes them to a pipe.
    #[test]
    fn flatpaks_are_found_by_title_and_application_id() {
        let output = "ch.lkmc.monkeyspaw\tMonkey's Paw\t1.2.0\tuser\n\
                      com.lkm.seance_app\tS\u{e9}ance\t1.10.0\tsystem\n\
                      ch.lkmc.manorsmenaces\tManors & Menaces\t\tsystem (games)\n\
                      org.telegram.desktop\tTelegram\t5.0\tsystem\n";
        let index = InstalledAppIndex::new(parse_flatpak_list(output));

        for (app_name, expected) in [
            (
                "MonkeysPaw",
                program("flatpak:user/ch.lkmc.monkeyspaw", Some("1.2.0")),
            ),
            (
                "Seance",
                program("flatpak:system/com.lkm.seance_app", Some("1.10.0")),
            ),
            // Its metadata names no version.
            (
                "ManorsAndMenaces",
                program("flatpak:games/ch.lkmc.manorsmenaces", None),
            ),
            (
                "telegram",
                program("flatpak:system/org.telegram.desktop", Some("5.0")),
            ),
        ] {
            assert_eq!(index.detect(app_name), Some(expected), "{app_name}");
        }
        assert_eq!(index.detect("Other"), None);
        assert_eq!(index.detect("!"), None);
    }

    #[test]
    fn the_running_flatpak_knows_its_installation() {
        let info = |path: &str| format!("[Instance]\ninstance-id=1\napp-path={path}\n");
        assert_eq!(
            running_flatpak_installation(&info("/var/lib/flatpak/app/ch.lkmc.obtainintosh/x")),
            "system"
        );
        assert_eq!(
            running_flatpak_installation(&info(
                "/home/user/.local/share/flatpak/app/ch.lkmc.obtainintosh/x"
            )),
            "user"
        );
    }

    #[test]
    fn a_managed_install_wins_over_a_loose_appimage() {
        let deb = found("my-app", "deb:my-app", "2.0.0");
        let appimage = found(
            "my-app",
            "/home/user/Applications/My_App_1.9.0.AppImage",
            "1.9.0",
        );
        let index = InstalledAppIndex::new([deb.clone(), appimage.clone()]);
        assert_eq!(index.detect("My App"), Some(deb.1));

        let appimage_only = InstalledAppIndex::new([appimage.clone()]);
        assert_eq!(appimage_only.detect("My App"), Some(appimage.1));
        assert_eq!(appimage_only.detect("Other"), None);
    }

    #[test]
    fn spellings_of_a_name_find_the_same_program() {
        for (title, package) in [
            ("ManorsAndMenaces", "manors-menaces"),
            ("Manors & Menaces", "manors-menaces"),
            ("MonkeysPaw", "monkeyspaw"),
            ("LLimit", "llimit"),
            ("My App", "my_app"),
        ] {
            let index = InstalledAppIndex::new([found(package, "rpm:x", "1.0")]);
            assert!(index.detect(title).is_some(), "{title}");
        }

        // The exact name wins over another program's similar one.
        let index = InstalledAppIndex::new([
            found("go-top", "deb:go-top", "1.0"),
            found("gotop", "deb:gotop", "2.0"),
        ]);
        assert_eq!(index.detect("gotop").unwrap().location, "deb:gotop");
        assert_eq!(index.detect("Go Top").unwrap().location, "deb:go-top");
        assert_eq!(loose_name("And"), "");
    }

    /// Several versions of an AppImage routinely sit side by side: the
    /// documented update flow drops the new file next to the old one and
    /// removes nothing. Reporting the older one would leave the program
    /// stuck showing an update the user already downloaded.
    #[test]
    fn the_newest_appimage_wins_when_several_versions_sit_side_by_side() {
        let directory = Path::new("/home/user/Applications");
        for (file_names, newest) in [
            // An ordinary bump, in both scan orders.
            (["Tool-1.5.0.AppImage", "Tool-1.6.0.AppImage"], "1.6.0"),
            (["Tool-1.6.0.AppImage", "Tool-1.5.0.AppImage"], "1.6.0"),
            // Numeric, not lexicographic: "1.10.0" < "1.9.0" as strings.
            (["Tool-1.9.0.AppImage", "Tool-1.10.0.AppImage"], "1.10.0"),
            (["Tool-1.10.0.AppImage", "Tool-1.9.0.AppImage"], "1.10.0"),
            // A file that names its version says more than one that doesn't.
            (["Tool.AppImage", "Tool-1.0.0.AppImage"], "1.0.0"),
        ] {
            let paths = file_names.map(|file_name| directory.join(file_name));
            let index = InstalledAppIndex::new(sorted_appimages(paths));
            assert_eq!(
                index.detect("Tool"),
                Some(program(
                    &format!("/home/user/Applications/Tool-{newest}.AppImage"),
                    Some(newest)
                )),
                "scan order {file_names:?}"
            );
        }
    }
}
