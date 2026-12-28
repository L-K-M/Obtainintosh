//! How to install a download on Linux. That takes the administrator's
//! password and a tool that depends on the distribution, so Obtainintosh
//! shows the command instead of running it.

use crate::linux_system::{Base, LinuxSystem, PackageFormat, PackageManager};
use serde::Serialize;
use std::path::Path;

/// Where a first AppImage goes; `installer` looks for it there.
const APPIMAGE_FOLDER: &str = "~/Applications";

/// What the frontend's install dialog is worded from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallGuide {
    file_name: String,
    /// None for a font.
    format: Option<PackageFormat>,
    /// The terminal command that installs the file. None when it is unpacked
    /// or opened instead.
    command: Option<String>,
    /// The program appears after a restart.
    needs_restart: bool,
    /// Flatpak itself is missing.
    needs_flatpak: bool,
    /// The format the program is installed in, when it is not this one.
    other_format: Option<PackageFormat>,
}

impl InstallGuide {
    /// `installed_at` is the location `installer` found the program at.
    pub fn new(system: &LinuxSystem, file: &Path, installed_at: Option<&str>) -> Self {
        let file_name = file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let format = PackageFormat::from_file_name(&file_name);
        let installed_format = installed_at.and_then(PackageFormat::from_location);
        let updates = installed_at.filter(|_| installed_format == format);

        Self {
            command: format
                .zip(file.to_str())
                .and_then(|(format, file)| install_command(system, format, file, updates)),
            needs_restart: format == Some(PackageFormat::Rpm) && system.base == Base::Layered,
            needs_flatpak: format == Some(PackageFormat::Flatpak) && !system.has_flatpak,
            other_format: installed_format.filter(|installed| Some(*installed) != format),
            file_name,
            format,
        }
    }
}

/// `updates` is the location of the install this file replaces.
fn install_command(
    system: &LinuxSystem,
    format: PackageFormat,
    file: &str,
    updates: Option<&str>,
) -> Option<String> {
    let file = shell_word(file)?;
    let package = updates.and_then(|location| format.package_id(location));
    match format {
        PackageFormat::Deb => Some(format!("sudo apt install {file}")),
        PackageFormat::Rpm => match (system.base, system.package_manager) {
            (Base::Layered, _) => match package {
                // It refuses a second version of a package added by hand.
                Some(package) => {
                    let package = shell_word(package)?;
                    Some(format!("rpm-ostree install --uninstall={package} {file}"))
                }
                None => Some(format!("rpm-ostree install {file}")),
            },
            // Release packages are rarely signed, and zypper would stop there.
            (_, Some(PackageManager::Zypper)) => {
                Some(format!("sudo zypper install --allow-unsigned-rpm {file}"))
            }
            _ => Some(format!("sudo dnf install {file}")),
        },
        PackageFormat::Pacman => Some(format!("sudo pacman -U {file}")),
        PackageFormat::Flatpak => {
            // Without an option it installs for the system.
            let option = match package.and_then(|id| id.split_once('/')) {
                None => String::new(),
                Some((installation @ ("user" | "system"), _)) => format!("--{installation} "),
                Some((installation, _)) => {
                    format!("--installation={} ", shell_word(installation)?)
                }
            };
            Some(format!("flatpak install {option}{file}"))
        }
        PackageFormat::AppImage => {
            let folder = match updates.and_then(|location| Path::new(location).parent()) {
                Some(folder) => shell_word(folder.to_str()?)?,
                None => APPIMAGE_FOLDER.to_string(),
            };
            Some(format!("install -D -m 755 {file} -t {folder}"))
        }
        PackageFormat::Archive => None,
    }
}

/// Quotes a text for the shell. File names come from the forge, so one could
/// try to smuggle in a command. A name with control characters gets no
/// command at all, because pasting one into a terminal can act as a key.
fn shell_word(text: &str) -> Option<String> {
    if text.chars().any(char::is_control) {
        return None;
    }
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "/._-+:,@%".contains(c);
    if !text.is_empty() && text.chars().all(is_plain) {
        return Some(text.to_string());
    }
    Some(format!("'{}'", text.replace('\'', r"'\''")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux_system::fixtures::*;

    fn guide(system: &LinuxSystem, file: &str, installed_at: Option<&str>) -> InstallGuide {
        InstallGuide::new(system, Path::new(file), installed_at)
    }

    fn command(system: &LinuxSystem, file: &str, installed_at: Option<&str>) -> String {
        guide(system, file, installed_at).command.expect(file)
    }

    #[test]
    fn each_system_installs_with_its_own_tool() {
        let ubuntu = system(UBUNTU);
        assert_eq!(
            command(&ubuntu, "/tmp/d/tool_1.0_amd64.deb", None),
            "sudo apt install /tmp/d/tool_1.0_amd64.deb"
        );
        assert_eq!(
            command(&system(FEDORA), "/tmp/tool-1.0-1.x86_64.rpm", None),
            "sudo dnf install /tmp/tool-1.0-1.x86_64.rpm"
        );
        assert_eq!(
            command(&system(TUMBLEWEED), "/tmp/tool-1.0-1.x86_64.rpm", None),
            "sudo zypper install --allow-unsigned-rpm /tmp/tool-1.0-1.x86_64.rpm"
        );
        assert_eq!(
            command(&system(ARCH), "/tmp/tool-1.0-1-any.pkg.tar.zst", None),
            "sudo pacman -U /tmp/tool-1.0-1-any.pkg.tar.zst"
        );
    }

    #[test]
    fn an_image_based_system_restarts_and_replaces_the_old_package() {
        let file = "/tmp/tool-2.0-1.x86_64.rpm";
        let first = guide(&silverblue(), file, None);
        assert!(first.needs_restart);
        assert_eq!(
            first.command.as_deref(),
            Some("rpm-ostree install /tmp/tool-2.0-1.x86_64.rpm")
        );
        assert_eq!(
            command(&silverblue(), file, Some("rpm:tool")),
            "rpm-ostree install --uninstall=tool /tmp/tool-2.0-1.x86_64.rpm"
        );
        assert!(!guide(&system(FEDORA), file, None).needs_restart);
    }

    #[test]
    fn a_flatpak_update_goes_where_the_program_is_installed() {
        let ubuntu = system(UBUNTU);
        let file = "/tmp/Tool-1.0-linux.flatpak";
        for (installed_at, expected) in [
            (None, "flatpak install /tmp/Tool-1.0-linux.flatpak"),
            (
                Some("flatpak:user/org.example.Tool"),
                "flatpak install --user /tmp/Tool-1.0-linux.flatpak",
            ),
            (
                Some("flatpak:system/org.example.Tool"),
                "flatpak install --system /tmp/Tool-1.0-linux.flatpak",
            ),
            (
                Some("flatpak:games/org.example.Tool"),
                "flatpak install --installation=games /tmp/Tool-1.0-linux.flatpak",
            ),
        ] {
            assert_eq!(command(&ubuntu, file, installed_at), expected);
        }

        assert!(!guide(&ubuntu, file, None).needs_flatpak);
        let without_flatpak = LinuxSystem::parse(UBUNTU, "apt\n");
        assert!(guide(&without_flatpak, file, None).needs_flatpak);
    }

    #[test]
    fn an_appimage_goes_next_to_the_installed_one() {
        let ubuntu = system(UBUNTU);
        let file = "/tmp/Tool-1.1-x86_64.AppImage";
        assert_eq!(
            command(&ubuntu, file, None),
            "install -D -m 755 /tmp/Tool-1.1-x86_64.AppImage -t ~/Applications"
        );
        assert_eq!(
            command(
                &ubuntu,
                file,
                Some("/home/a user/.local/bin/Tool-1.0-x86_64.AppImage")
            ),
            "install -D -m 755 /tmp/Tool-1.1-x86_64.AppImage -t '/home/a user/.local/bin'"
        );
    }

    #[test]
    fn archives_and_fonts_have_no_command() {
        let archive = guide(&system(UBUNTU), "/tmp/tool-linux.tar.gz", None);
        assert_eq!(archive.format, Some(PackageFormat::Archive));
        assert_eq!(archive.command, None);

        let font = guide(&system(UBUNTU), "/tmp/Inter.ttf", None);
        assert_eq!(font.format, None);
        assert_eq!(font.command, None);
        assert_eq!(font.file_name, "Inter.ttf");
    }

    #[test]
    fn a_change_of_format_is_reported() {
        let ubuntu = system(UBUNTU);
        let deb = "/tmp/tool_2.0_amd64.deb";
        assert_eq!(
            guide(&ubuntu, deb, Some("flatpak:user/org.example.Tool")).other_format,
            Some(PackageFormat::Flatpak)
        );
        assert_eq!(guide(&ubuntu, deb, Some("deb:tool")).other_format, None);
        assert_eq!(guide(&ubuntu, deb, None).other_format, None);
    }

    #[test]
    fn a_file_name_cannot_smuggle_in_a_command() {
        let ubuntu = system(UBUNTU);
        assert_eq!(
            command(&ubuntu, "/tmp/$(reboot);'x'.deb", None),
            r"sudo apt install '/tmp/$(reboot);'\''x'\''.deb'"
        );
        assert_eq!(guide(&ubuntu, "/tmp/tool\n.deb", None).command, None);
    }

    /// The frontend reads these names; see `InstallGuide` in types.ts.
    #[test]
    fn the_dialog_gets_the_names_it_expects() {
        let guide = guide(&silverblue(), "/tmp/tool.AppImage", Some("rpm:tool"));
        assert_eq!(
            serde_json::to_value(guide).unwrap(),
            serde_json::json!({
                "fileName": "tool.AppImage",
                "format": "appimage",
                "command": "install -D -m 755 /tmp/tool.AppImage -t ~/Applications",
                "needsRestart": false,
                "needsFlatpak": false,
                "otherFormat": "rpm",
            })
        );
    }
}
