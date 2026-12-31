//! What the Linux system Obtainintosh runs on installs, and how.
//!
//! The picker in `sources` ranks release assets by it, `installer` asks its
//! package manager what is installed, and `install_guide` runs the installer
//! for a download. It compiles on macOS too, so its tests run on both.

use serde::Serialize;
use std::cmp::Ordering;
use std::env;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// A format Linux programs are released in.
///
/// Snap packages are absent on purpose: `snapd` updates the ones it installs,
/// and takes a downloaded one only with its signature check turned off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageFormat {
    Deb,
    Rpm,
    /// An Arch Linux package.
    Pacman,
    /// A Flatpak in a single file.
    Flatpak,
    AppImage,
    /// A plain archive, which the user unpacks.
    Archive,
}

/// File name endings in lowercase. The first match counts, so a package's
/// ending comes before that of the archive it is.
const EXTENSIONS: &[(&str, PackageFormat)] = &[
    (".deb", PackageFormat::Deb),
    (".rpm", PackageFormat::Rpm),
    (".pkg.tar.zst", PackageFormat::Pacman),
    (".pkg.tar.xz", PackageFormat::Pacman),
    (".flatpak", PackageFormat::Flatpak),
    (".appimage", PackageFormat::AppImage),
    (".tar.gz", PackageFormat::Archive),
    (".tgz", PackageFormat::Archive),
    (".tar.xz", PackageFormat::Archive),
    (".tar.bz2", PackageFormat::Archive),
    (".tar.zst", PackageFormat::Archive),
    (".zip", PackageFormat::Archive),
];

impl PackageFormat {
    pub fn from_file_name(file_name: &str) -> Option<Self> {
        let name = file_name.to_ascii_lowercase();
        EXTENSIONS
            .iter()
            .find(|(extension, _)| name.ends_with(extension))
            .map(|(_, format)| *format)
    }

    /// Where a packaged program is installed: `rpm:my-app`. Package managers
    /// track packages rather than paths. An AppImage's location is its path.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub fn location(self, id: &str) -> String {
        format!("{}:{id}", self.scheme().unwrap_or_default())
    }

    /// The format of an installed program, from the location `installer`
    /// recorded for it.
    pub fn from_location(location: &str) -> Option<Self> {
        let packaged = [Self::Deb, Self::Rpm, Self::Pacman, Self::Flatpak];
        packaged
            .into_iter()
            .find(|format| format.package_id(location).is_some())
            .or_else(|| Self::from_file_name(location).filter(|format| *format == Self::AppImage))
    }

    /// The package named by a location of this format.
    pub fn package_id(self, location: &str) -> Option<&str> {
        location.strip_prefix(self.scheme()?)?.strip_prefix(':')
    }

    fn scheme(self) -> Option<&'static str> {
        match self {
            Self::Deb => Some("deb"),
            Self::Rpm => Some("rpm"),
            Self::Pacman => Some("pacman"),
            Self::Flatpak => Some("flatpak"),
            Self::AppImage | Self::Archive => None,
        }
    }
}

/// The distributions that packages are built for. Others count as the one
/// they derive from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Distribution {
    Debian,
    Ubuntu,
    Fedora,
    Rhel,
    Suse,
    Arch,
}

impl Distribution {
    /// Reads an `ID` or a word of `ID_LIKE` from os-release.
    fn from_id(id: &str) -> Option<Self> {
        match id {
            "debian" => Some(Self::Debian),
            "ubuntu" => Some(Self::Ubuntu),
            "fedora" => Some(Self::Fedora),
            "rhel" | "centos" => Some(Self::Rhel),
            "suse" | "opensuse" => Some(Self::Suse),
            "arch" => Some(Self::Arch),
            _ => None,
        }
    }
}

/// Words that name a distribution in a file name. `fc` and `el` only do with
/// a number: `fc45`, `el9`.
const BUILD_WORDS: &[(&str, Distribution)] = &[
    ("ubuntu", Distribution::Ubuntu),
    ("debian", Distribution::Debian),
    ("fedora", Distribution::Fedora),
    ("fc", Distribution::Fedora),
    ("rhel", Distribution::Rhel),
    ("centos", Distribution::Rhel),
    ("el", Distribution::Rhel),
    ("opensuse", Distribution::Suse),
    ("suse", Distribution::Suse),
    ("archlinux", Distribution::Arch),
];

/// A distribution's release, `24.04` as (24, 4) and `13` as (13, 0).
type Release = (u32, u32);

/// Release names used in place of numbers, by file names and by derivatives
/// that number their own releases (Linux Mint 22 is `noble`). Ubuntu's
/// short-lived releases are left out: nothing derives from them.
const CODENAMES: &[(&str, Distribution, Release)] = &[
    ("focal", Distribution::Ubuntu, (20, 4)),
    ("jammy", Distribution::Ubuntu, (22, 4)),
    ("noble", Distribution::Ubuntu, (24, 4)),
    ("resolute", Distribution::Ubuntu, (26, 4)),
    ("bullseye", Distribution::Debian, (11, 0)),
    ("bookworm", Distribution::Debian, (12, 0)),
    ("trixie", Distribution::Debian, (13, 0)),
    ("forky", Distribution::Debian, (14, 0)),
];

/// How well a package suits this system, judging by the distribution its file
/// name says it was built for. Better fits compare as smaller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BuildFit {
    /// `ubuntu24.04` or `noble` on Ubuntu 24.04.
    ThisRelease,
    /// `suse` on openSUSE.
    ThisDistribution,
    /// The name says nothing.
    Unnamed,
    /// For an earlier release of this distribution, with the distance to it.
    EarlierRelease(u32),
    /// For a distribution close to this one: `debian12` on Ubuntu, `el9` on
    /// Fedora. The likelier a build is to install, the smaller its number.
    RelatedDistribution(u32),
    /// For another distribution, so its dependencies may have other names.
    Foreign,
    /// For a later release of this distribution. It needs newer libraries
    /// than there are.
    LaterRelease,
}

/// The package managers whose packages releases carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManager {
    Apt,
    Dnf,
    Zypper,
    Pacman,
}

impl PackageManager {
    pub fn format(self) -> PackageFormat {
        match self {
            Self::Apt => PackageFormat::Deb,
            Self::Dnf | Self::Zypper => PackageFormat::Rpm,
            Self::Pacman => PackageFormat::Pacman,
        }
    }
}

/// How packages get into the system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base {
    /// The package manager installs them, as on most systems.
    Writable,
    /// `rpm-ostree` adds them to an image that takes effect after a restart
    /// (Fedora Silverblue, Bazzite).
    Layered,
    /// Not from a downloaded file (SteamOS, openSUSE MicroOS).
    ReadOnly,
}

/// Printed by `HOST_PROBE` next to the names of the tools it finds.
const OSTREE_MARKER: &str = "ostree-booted";

/// Lists what tells systems apart that os-release does not.
const HOST_PROBE: &str = "\
for tool in apt dnf zypper pacman transactional-update flatpak; do \
  command -v $tool >/dev/null 2>&1 && echo $tool; \
done; \
[ -e /run/ostree-booted ] && echo ostree-booted; \
exit 0";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxSystem {
    pub package_manager: Option<PackageManager>,
    pub base: Base,
    pub has_flatpak: bool,
    /// The distribution, or the one it derives from.
    distribution: Option<Distribution>,
    /// The distribution's release, when packages are named after it.
    release: Option<Release>,
    /// Names of the release: `noble`, `trixie`, `tumbleweed`.
    codenames: Vec<String>,
}

impl LinuxSystem {
    /// The system this build runs on, looked at once.
    pub fn current() -> &'static Self {
        static CURRENT: OnceLock<LinuxSystem> = OnceLock::new();
        CURRENT.get_or_init(|| {
            let os_release_files: &[&str] = if in_flatpak() {
                &["/run/host/os-release"]
            } else {
                &["/etc/os-release", "/usr/lib/os-release"]
            };
            let os_release = os_release_files
                .iter()
                .find_map(|path| std::fs::read_to_string(path).ok())
                .unwrap_or_default();
            let mut probe = run_on_host("sh", &["-c", HOST_PROBE]).unwrap_or_default();
            if in_flatpak() {
                // Known without asking, which takes a permission.
                probe.push_str("\nflatpak");
            }

            let system = Self::parse(&os_release, &probe);
            log::debug!("Detected {system:?}");
            system
        })
    }

    /// Reads the contents of os-release and the output of `HOST_PROBE`.
    pub fn parse(os_release: &str, probe: &str) -> Self {
        let field = |name: &str| os_release_field(os_release, name).unwrap_or_default();
        let has = |tool: &str| probe.lines().any(|line| line == tool);

        let id = field("ID");
        // ID_LIKE lists the closest relative first.
        let distribution = std::iter::once(id)
            .chain(field("ID_LIKE").split_whitespace())
            .find_map(Distribution::from_id);

        let package_manager = match distribution {
            Some(Distribution::Debian | Distribution::Ubuntu) => Some(PackageManager::Apt),
            Some(Distribution::Fedora | Distribution::Rhel) => Some(PackageManager::Dnf),
            Some(Distribution::Suse) => Some(PackageManager::Zypper),
            Some(Distribution::Arch) => Some(PackageManager::Pacman),
            None => [
                ("apt", PackageManager::Apt),
                ("dnf", PackageManager::Dnf),
                ("zypper", PackageManager::Zypper),
                ("pacman", PackageManager::Pacman),
            ]
            .into_iter()
            .find(|(tool, _)| has(tool))
            .map(|(_, manager)| manager),
        };

        let ostree = has(OSTREE_MARKER) || !field("OSTREE_VERSION").is_empty();
        let base = if ostree && package_manager == Some(PackageManager::Dnf) {
            Base::Layered
        } else if ostree || has("transactional-update") || id == "steamos" {
            Base::ReadOnly
        } else {
            Base::Writable
        };

        let codenames: Vec<String> = [
            field("VERSION_CODENAME"),
            field("UBUNTU_CODENAME"),
            field("DEBIAN_CODENAME"),
            id.strip_prefix("opensuse-").unwrap_or_default(),
        ]
        .into_iter()
        .filter(|codename| !codename.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
        let release = distribution.and_then(|distribution| {
            let named = codenames
                .iter()
                .find_map(|codename| codename_release(distribution, codename));
            // A derivative's own number could pass for a Debian release
            // (LMDE 7), but not for one of the others.
            let numbered = distribution != Distribution::Debian || id == "debian";
            named.or_else(|| release_number(distribution, field("VERSION_ID")).filter(|_| numbered))
        });

        Self {
            package_manager,
            base,
            has_flatpak: has("flatpak"),
            distribution,
            release,
            codenames,
        }
    }

    /// Where a format ranks among those this system installs, 0 for the best,
    /// or None for a package of another kind of distribution.
    pub fn format_rank(&self, format: PackageFormat) -> Option<usize> {
        let native = self.package_manager.map(PackageManager::format);
        let image = Some(PackageFormat::AppImage);
        let flatpak = Some(PackageFormat::Flatpak);
        let archive = Some(PackageFormat::Archive);
        let mut formats = match self.base {
            Base::Writable => vec![native, image, flatpak, archive],
            // Programs belong in the home folder and in Flatpaks here.
            Base::Layered => vec![flatpak, image, native, archive],
            Base::ReadOnly => vec![flatpak, image, archive],
        };
        if !self.has_flatpak {
            // Flatpak itself would have to be installed first.
            formats.retain(|format| *format != flatpak);
            formats.push(flatpak);
        }

        formats
            .into_iter()
            .flatten()
            .position(|candidate| candidate == format)
    }

    /// How well a package fits, from the distribution in its file name.
    pub fn build_fit(&self, file_name: &str) -> BuildFit {
        let name = file_name.to_ascii_lowercase();
        let names_this_release =
            words(&name).any(|word| self.codenames.iter().any(|codename| codename == word));
        let ordinal = |(major, minor): Release| major * 100 + minor;

        let Some((distribution, built_for)) = build_target(&name) else {
            return if names_this_release {
                BuildFit::ThisRelease
            } else {
                BuildFit::Unnamed
            };
        };
        match (self.distribution, distribution) {
            (Some(own), _) if own == distribution => {}
            // Fedora is ahead of every RHEL, so the newest build is closest.
            (Some(Distribution::Fedora), Distribution::Rhel) => {
                return BuildFit::RelatedDistribution(u32::MAX - built_for.map_or(0, ordinal));
            }
            // The oldest build is the likeliest to run.
            (Some(Distribution::Ubuntu), Distribution::Debian) => {
                return BuildFit::RelatedDistribution(built_for.map_or(0, ordinal));
            }
            _ => return BuildFit::Foreign,
        }
        if names_this_release {
            return BuildFit::ThisRelease;
        }

        match (built_for, self.release) {
            (None, _) => BuildFit::ThisDistribution,
            // The oldest build is the likeliest to run here too.
            (Some(built_for), None) => BuildFit::EarlierRelease(ordinal(built_for)),
            (Some(built_for), Some(own)) => match built_for.cmp(&own) {
                Ordering::Less => BuildFit::EarlierRelease(ordinal(own) - ordinal(built_for)),
                Ordering::Equal => BuildFit::ThisRelease,
                Ordering::Greater => BuildFit::LaterRelease,
            },
        }
    }
}

/// Whether a file name says which distribution it was built for.
pub fn names_distribution(file_name: &str) -> bool {
    build_target(&file_name.to_ascii_lowercase()).is_some()
}

/// The distribution a lowercase file name says it was built for, and its
/// release.
///
/// ```text
///   tool-1.0-1.fc45.x86_64.rpm        → Fedora 45
///   tool_1.0_ubuntu-24.04_amd64.deb   → Ubuntu 24.04
///   tool-1.0.x86_64-suse.rpm          → openSUSE
///   tool-debian-bookworm-amd64.deb    → Debian 12
///   tool_1.0~noble_amd64.deb          → Ubuntu 24.04
///   ubuntu-cleaner_1.0_all.deb        → None   (the program's own name)
///   tool_1.0-1ubuntu2_amd64.deb       → None   (a Debian revision)
/// ```
fn build_target(file_name: &str) -> Option<(Distribution, Option<Release>)> {
    // The first word is the program's name.
    let codename = words(file_name).skip(1).find_map(|word| {
        let (_, distribution, release) = CODENAMES.iter().find(|(name, ..)| *name == word)?;
        Some((*distribution, Some(*release)))
    });
    match named_distribution(file_name) {
        Some((distribution, None)) => {
            let release = codename
                .filter(|(of, _)| *of == distribution)
                .and_then(|(_, release)| release);
            Some((distribution, release))
        }
        named => named.or(codename),
    }
}

/// The distribution a lowercase file name spells out, with the number that
/// follows it.
fn named_distribution(file_name: &str) -> Option<(Distribution, Option<Release>)> {
    BUILD_WORDS.iter().find_map(|(word, distribution)| {
        file_name.match_indices(word).find_map(|(start, _)| {
            let after_separator = file_name[..start]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_alphanumeric());
            let rest = &file_name[start + word.len()..];
            if !after_separator || rest.starts_with(|c: char| c.is_alphabetic()) {
                return None;
            }

            let number = rest.strip_prefix(['-', '_', '.', ' ']).unwrap_or(rest);
            let release = release_number(*distribution, number);
            let is_tag = matches!(*word, "fc" | "el");
            (release.is_some() || !is_tag).then_some((*distribution, release))
        })
    })
}

/// The distribution's release a text starts with, or None when the number
/// cannot be one and is more likely the program's version.
fn release_number(distribution: Distribution, text: &str) -> Option<Release> {
    let end = text
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len());
    let mut parts = text[..end]
        .split('.')
        .map_while(|part| part.parse::<u32>().ok());
    let major = parts.next()?;
    let minor = parts.next();

    match (distribution, major, minor) {
        (Distribution::Ubuntu, 14..=99, Some(minor @ (4 | 10))) => Some((major, minor)),
        // 24.04 written as 2404
        (Distribution::Ubuntu, 1404..=9910, None) => Some((major / 100, major % 100)),
        (Distribution::Debian | Distribution::Fedora, 7..=99, None) => Some((major, 0)),
        (Distribution::Rhel, 7..=99, _) => Some((major, 0)),
        (Distribution::Suse, 12..=16, minor) => Some((major, minor.unwrap_or(0))),
        // Tumbleweed's snapshots are named by date.
        (Distribution::Suse, 20_000_000..=21_000_000, None) => Some((major, 0)),
        _ => None,
    }
}

fn codename_release(distribution: Distribution, codename: &str) -> Option<Release> {
    CODENAMES
        .iter()
        .find(|(name, of, _)| *name == codename && *of == distribution)
        .map(|(.., release)| *release)
}

fn words(name: &str) -> impl Iterator<Item = &str> {
    name.split(|c: char| !c.is_ascii_alphanumeric())
}

fn os_release_field<'a>(os_release: &'a str, name: &str) -> Option<&'a str> {
    os_release.lines().find_map(|line| {
        let value = line.trim().strip_prefix(name)?.strip_prefix('=')?;
        Some(value.trim_matches(['"', '\'']))
    })
}

/// Whether this is Obtainintosh's own Flatpak, which sees little of the
/// system around it.
pub fn in_flatpak() -> bool {
    Path::new("/.flatpak-info").exists()
}

/// Runs a program on the user's system and returns what it printed, or None
/// when it is missing or failed. Inside the Flatpak that takes the permission
/// to talk to `org.freedesktop.Flatpak`; without it the answer is None.
pub fn run_on_host(program: &str, arguments: &[&str]) -> Option<String> {
    let mut command = host_command(program);
    let output = command.args(arguments).stdin(Stdio::null()).output().ok()?;
    if !output.status.success() {
        log::debug!("{program} failed with {}", output.status);
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Both package queries and installations need the host's tools and libraries.
pub(crate) fn host_command(program: &str) -> Command {
    if in_flatpak() {
        let mut spawn = Command::new("flatpak-spawn");
        spawn.args(["--host", program]);
        spawn
    } else {
        let mut direct = Command::new(program);
        if let (Some(appdir), Some(paths)) = (env::var_os("APPDIR"), env::var_os(LIBRARY_PATH)) {
            match without_bundled_libraries(&paths, Path::new(&appdir)) {
                Some(paths) => direct.env(LIBRARY_PATH, paths),
                None => direct.env_remove(LIBRARY_PATH),
            };
        }
        direct
    }
}

/// Folders the dynamic linker looks in before the system's.
const LIBRARY_PATH: &str = "LD_LIBRARY_PATH";

/// A library path without the folders of the AppImage this process runs from,
/// or None when nothing is left. The AppImage puts them first for everything
/// it starts, and tools such as rpm fail with an older distribution's
/// libraries.
fn without_bundled_libraries(paths: &OsStr, appdir: &Path) -> Option<OsString> {
    let system: Vec<PathBuf> = env::split_paths(paths)
        .filter(|path| !path.as_os_str().is_empty() && !path.starts_with(appdir))
        .collect();
    env::join_paths(system)
        .ok()
        .filter(|paths| !paths.is_empty())
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::LinuxSystem;

    pub const UBUNTU: &str = r#"PRETTY_NAME="Ubuntu 24.04.3 LTS"
NAME="Ubuntu"
VERSION_ID="24.04"
VERSION="24.04.3 LTS (Noble Numbat)"
VERSION_CODENAME=noble
ID=ubuntu
ID_LIKE=debian
UBUNTU_CODENAME=noble
"#;
    pub const DEBIAN: &str = "ID=debian\nVERSION_ID=\"13\"\nVERSION_CODENAME=trixie\n";
    pub const FEDORA: &str = "ID=fedora\nVERSION_ID=45\nVERSION_CODENAME=\"\"\n";
    pub const TUMBLEWEED: &str =
        "ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\nVERSION_ID=\"20261223\"\n";
    pub const ARCH: &str = "ID=arch\nBUILD_ID=rolling\n";
    pub const STEAMOS: &str = "ID=steamos\nID_LIKE=arch\nVERSION_ID=3.7\nVERSION_CODENAME=holo\n";

    /// A system with Flatpak that is what os-release says.
    pub fn system(os_release: &str) -> LinuxSystem {
        LinuxSystem::parse(os_release, "flatpak\n")
    }

    pub fn silverblue() -> LinuxSystem {
        LinuxSystem::parse(FEDORA, "dnf\nflatpak\nostree-booted\n")
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    /// The formats a system installs, best first.
    fn formats(system: &LinuxSystem) -> Vec<PackageFormat> {
        let mut ranked: Vec<_> = [
            PackageFormat::Deb,
            PackageFormat::Rpm,
            PackageFormat::Pacman,
            PackageFormat::Flatpak,
            PackageFormat::AppImage,
            PackageFormat::Archive,
        ]
        .into_iter()
        .filter_map(|format| Some((system.format_rank(format)?, format)))
        .collect();
        ranked.sort_by_key(|(rank, _)| *rank);
        ranked.into_iter().map(|(_, format)| format).collect()
    }

    #[test]
    fn formats_are_read_from_file_names() {
        let cases = [
            ("tool_1.0_amd64.deb", Some(PackageFormat::Deb)),
            ("tool-1.0-1.x86_64.rpm", Some(PackageFormat::Rpm)),
            ("tool-1.0-1-x86_64.pkg.tar.zst", Some(PackageFormat::Pacman)),
            ("Tool-1.0-linux.flatpak", Some(PackageFormat::Flatpak)),
            ("Tool-1.0.APPIMAGE", Some(PackageFormat::AppImage)),
            ("tool-linux.tar.zst", Some(PackageFormat::Archive)),
            ("tool-linux.zip", Some(PackageFormat::Archive)),
            ("tool.dmg", None),
            ("tool.snap", None),
            ("tool_1.0_amd64.deb.sha256", None),
        ];
        for (file_name, expected) in cases {
            assert_eq!(PackageFormat::from_file_name(file_name), expected);
        }
    }

    #[test]
    fn system_tools_do_not_load_an_appimages_libraries() {
        let appdir = Path::new("/tmp/.mount_Obtain1x2y");
        let system_paths = |paths: &str| {
            without_bundled_libraries(OsStr::new(paths), appdir)
                .map(|paths| paths.into_string().unwrap())
        };
        // AppRun ends its list with the path that was set before, or nothing.
        let bundled = "/tmp/.mount_Obtain1x2y/usr/lib/:/tmp/.mount_Obtain1x2y/lib64/";
        assert_eq!(system_paths(&format!("{bundled}:")), None);
        assert_eq!(
            system_paths(&format!("{bundled}:/opt/cuda/lib")).as_deref(),
            Some("/opt/cuda/lib")
        );
    }

    #[test]
    fn a_location_names_its_format_and_package() {
        let location = PackageFormat::Rpm.location("my-app");
        assert_eq!(location, "rpm:my-app");
        assert_eq!(
            PackageFormat::from_location(&location),
            Some(PackageFormat::Rpm)
        );
        assert_eq!(PackageFormat::Rpm.package_id(&location), Some("my-app"));
        assert_eq!(PackageFormat::Deb.package_id(&location), None);

        assert_eq!(
            PackageFormat::from_location("/home/user/Applications/Tool-1.0.AppImage"),
            Some(PackageFormat::AppImage)
        );
        for other in ["/Applications/Tool.app", "/home/user/.fonts/Inter.ttf", ""] {
            assert_eq!(PackageFormat::from_location(other), None, "{other}");
        }
    }

    #[test]
    fn each_family_installs_its_own_packages_first() {
        let cases = [
            (UBUNTU, PackageFormat::Deb),
            (DEBIAN, PackageFormat::Deb),
            (
                "ID=linuxmint\nID_LIKE=\"ubuntu debian\"\n",
                PackageFormat::Deb,
            ),
            (FEDORA, PackageFormat::Rpm),
            (
                "ID=rocky\nID_LIKE=\"rhel centos fedora\"\n",
                PackageFormat::Rpm,
            ),
            (TUMBLEWEED, PackageFormat::Rpm),
            (ARCH, PackageFormat::Pacman),
            ("ID=cachyos\nID_LIKE=arch\n", PackageFormat::Pacman),
        ];
        for (os_release, native) in cases {
            assert_eq!(
                formats(&system(os_release)),
                [
                    native,
                    PackageFormat::AppImage,
                    PackageFormat::Flatpak,
                    PackageFormat::Archive
                ],
                "{os_release}"
            );
        }
    }

    #[test]
    fn image_based_systems_leave_the_system_alone() {
        assert_eq!(
            formats(&silverblue()),
            [
                PackageFormat::Flatpak,
                PackageFormat::AppImage,
                PackageFormat::Rpm,
                PackageFormat::Archive
            ]
        );
        // Known without the probe, which the Flatpak needs a permission for.
        let atomic = system(&format!("{FEDORA}OSTREE_VERSION='45.20261220.0'\n"));
        assert_eq!(atomic.base, Base::Layered);

        let micro_os = LinuxSystem::parse(
            "ID=\"opensuse-microos\"\nID_LIKE=\"suse opensuse\"\n",
            "zypper\ntransactional-update\nflatpak\n",
        );
        for read_only in [system(STEAMOS), micro_os] {
            assert_eq!(
                formats(&read_only),
                [
                    PackageFormat::Flatpak,
                    PackageFormat::AppImage,
                    PackageFormat::Archive
                ]
            );
        }
    }

    #[test]
    fn flatpaks_come_last_where_flatpak_is_missing() {
        let system = LinuxSystem::parse(UBUNTU, "apt\n");
        assert_eq!(
            formats(&system),
            [
                PackageFormat::Deb,
                PackageFormat::AppImage,
                PackageFormat::Archive,
                PackageFormat::Flatpak
            ]
        );
    }

    #[test]
    fn an_unknown_distribution_goes_by_its_tools() {
        let solus = LinuxSystem::parse("ID=solus\n", "flatpak\n");
        assert_eq!(solus.package_manager, None);
        assert_eq!(formats(&solus)[0], PackageFormat::AppImage);

        let unnamed = LinuxSystem::parse("", "dnf\n");
        assert_eq!(unnamed.package_manager, Some(PackageManager::Dnf));
        // A Debian tool on Fedora does not make it Debian.
        let fedora = LinuxSystem::parse(FEDORA, "apt\ndnf\n");
        assert_eq!(fedora.package_manager, Some(PackageManager::Dnf));
    }

    #[test]
    fn file_names_say_what_they_were_built_for() {
        let cases = [
            (
                "tool-1.0-1.fc45.x86_64.rpm",
                Some((Distribution::Fedora, Some((45, 0)))),
            ),
            (
                "tool-1.0-1.fedora39.x86_64.rpm",
                Some((Distribution::Fedora, Some((39, 0)))),
            ),
            (
                "tool-1.0-1.el9.x86_64.rpm",
                Some((Distribution::Rhel, Some((9, 0)))),
            ),
            (
                "tool-1.0-1.el9_4.x86_64.rpm",
                Some((Distribution::Rhel, Some((9, 0)))),
            ),
            (
                "tool-1.0.ubuntu22.04.arm64.deb",
                Some((Distribution::Ubuntu, Some((22, 4)))),
            ),
            (
                "tool_1.0_ubuntu-24.04_amd64.deb",
                Some((Distribution::Ubuntu, Some((24, 4)))),
            ),
            (
                "tool-ubuntu2204.deb",
                Some((Distribution::Ubuntu, Some((22, 4)))),
            ),
            (
                "tool-1.0.debian12.deb",
                Some((Distribution::Debian, Some((12, 0)))),
            ),
            (
                "tool-1.0-0.x86_64-suse.rpm",
                Some((Distribution::Suse, None)),
            ),
            (
                "tool-1.0-1.opensuse_leap.x86_64.rpm",
                Some((Distribution::Suse, None)),
            ),
            (
                "sunshine-debian-bookworm-amd64.deb",
                Some((Distribution::Debian, Some((12, 0)))),
            ),
            (
                "tool_1.0~noble_amd64.deb",
                Some((Distribution::Ubuntu, Some((24, 4)))),
            ),
            // The program's own version, not Debian's.
            (
                "tool-debian-1.2.3-amd64.deb",
                Some((Distribution::Debian, None)),
            ),
            // Nothing about the distribution.
            ("tool_1.0_amd64.deb", None),
            ("tool_1.0-1ubuntu2_amd64.deb", None),
            ("ubuntu-cleaner_1.0_all.deb", None),
            ("noble-notes_1.0_amd64.deb", None),
            ("my-el-tool.rpm", None),
            ("tool-elf64.tar.gz", None),
        ];
        for (file_name, expected) in cases {
            assert_eq!(build_target(file_name), expected, "{file_name}");
        }
    }

    #[test]
    fn a_build_for_this_release_fits_best() {
        let ubuntu = system(UBUNTU);
        let fits: Vec<BuildFit> = [
            "tool_1.0_ubuntu24.04_amd64.deb",
            "tool_1.0_ubuntu_amd64.deb",
            "tool_1.0_amd64.deb",
            "tool_1.0_ubuntu22.04_amd64.deb",
            "tool_1.0_ubuntu20.04_amd64.deb",
            "tool_1.0_debian12_amd64.deb",
            "tool_1.0_ubuntu26.04_amd64.deb",
        ]
        .into_iter()
        .map(|file_name| ubuntu.build_fit(file_name))
        .collect();
        assert!(fits.is_sorted_by(|a, b| a < b), "{fits:?}");
        assert_eq!(fits[0], BuildFit::ThisRelease);
        assert_eq!(fits[6], BuildFit::LaterRelease);
        for (codename, fit) in [
            ("noble", BuildFit::ThisRelease),
            ("jammy", BuildFit::EarlierRelease(200)),
            ("resolute", BuildFit::LaterRelease),
        ] {
            let file_name = format!("tool_1.0_{codename}_amd64.deb");
            assert_eq!(ubuntu.build_fit(&file_name), fit, "{codename}");
        }
    }

    #[test]
    fn a_release_newer_than_the_known_names_still_matches_its_own() {
        let unknown = system("ID=ubuntu\nID_LIKE=debian\nVERSION_CODENAME=zesty\n");
        assert_eq!(
            unknown.build_fit("tool_1.0_zesty_amd64.deb"),
            BuildFit::ThisRelease
        );
    }

    #[test]
    fn an_rpm_for_another_distribution_is_foreign() {
        let (fedora, suse) = (system(FEDORA), system(TUMBLEWEED));
        let suse_rpm = "rustdesk-1.3.8-0.x86_64-suse.rpm";
        assert_eq!(fedora.build_fit(suse_rpm), BuildFit::Foreign);
        assert_eq!(suse.build_fit(suse_rpm), BuildFit::ThisDistribution);
        assert_eq!(suse.build_fit("t-1.fc45.x86_64.rpm"), BuildFit::Foreign);
        assert_eq!(suse.build_fit("t-1.el9.x86_64.rpm"), BuildFit::Foreign);
        assert_eq!(
            suse.build_fit("t-1.opensuse_tumbleweed.x86_64.rpm"),
            BuildFit::ThisRelease
        );
    }

    #[test]
    fn fedora_takes_the_newest_rhel_build() {
        let fedora = system(FEDORA);
        let fits = [
            fedora.build_fit("tool-1.0-1.fc44.x86_64.rpm"),
            fedora.build_fit("tool-1.0-1.el10.x86_64.rpm"),
            fedora.build_fit("tool-1.0-1.el9.x86_64.rpm"),
            fedora.build_fit("tool-1.0-0.x86_64-suse.rpm"),
        ];
        assert!(fits.is_sorted_by(|a, b| a < b), "{fits:?}");

        // Fedora's packages are too new for RHEL.
        let rhel = system("ID=\"rhel\"\nID_LIKE=\"fedora\"\nVERSION_ID=\"10.1\"\n");
        assert_eq!(
            rhel.build_fit("tool-1.0-1.el10.x86_64.rpm"),
            BuildFit::ThisRelease
        );
        assert_eq!(
            rhel.build_fit("tool-1.0-1.fc45.x86_64.rpm"),
            BuildFit::Foreign
        );
    }

    #[test]
    fn a_derivative_counts_as_the_release_it_is_based_on() {
        let mint = "ID=linuxmint\nID_LIKE=\"ubuntu debian\"\nVERSION_ID=\"22.1\"\n\
                    VERSION_CODENAME=xia\nUBUNTU_CODENAME=noble\n";
        let pop = "ID=pop\nID_LIKE=\"ubuntu debian\"\nVERSION_ID=\"24.04\"\n";
        for os_release in [mint, pop] {
            let fit = |file_name| system(os_release).build_fit(file_name);
            assert_eq!(
                fit("tool_1.0_ubuntu24.04_amd64.deb"),
                BuildFit::ThisRelease,
                "{os_release}"
            );
            assert_eq!(
                fit("tool_1.0_ubuntu26.04_amd64.deb"),
                BuildFit::LaterRelease,
                "{os_release}"
            );
        }

        // Linux Mint's Debian edition has a number that could be Debian's.
        let lmde = "ID=linuxmint\nID_LIKE=debian\nVERSION_ID=\"7\"\n";
        let named = system(&format!("{lmde}DEBIAN_CODENAME=trixie\n"));
        assert_eq!(
            named.build_fit("tool_1.0_debian13_amd64.deb"),
            BuildFit::ThisRelease
        );
        // With nothing to go by, the oldest build is the likeliest to run.
        let unnamed = system(lmde);
        assert!(
            unnamed.build_fit("tool_1.0_debian12_amd64.deb")
                < unnamed.build_fit("tool_1.0_debian13_amd64.deb")
        );
    }
}
