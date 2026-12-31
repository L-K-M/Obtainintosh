//! Offers and runs a host installer for a Linux download. Only the backend
//! selects the executable and arguments, including on a retry.

use crate::linux_system::{host_command, Base, LinuxSystem, PackageFormat, PackageManager};
use crate::models::DownloadedRelease;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallGuide {
    file_name: String,
    version: String,
    /// None for a font.
    format: Option<PackageFormat>,
    installer: Option<Installer>,
    needs_flatpak: bool,
    /// The format the program is installed in, when it is not this one.
    other_format: Option<PackageFormat>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "target", rename_all = "lowercase")]
enum Installer {
    Apt,
    Dnf,
    Zypper,
    Pacman,
    /// The layered package to replace, if any.
    Ostree(Option<String>),
    /// User, system, or a named installation.
    Flatpak(String),
    /// The directory where the executable will go.
    AppImage(PathBuf),
}

impl InstallGuide {
    pub fn new(
        system: &LinuxSystem,
        download: &DownloadedRelease,
        installed_at: Option<&str>,
    ) -> Self {
        let file = Path::new(&download.path);
        let file_name = file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let format = PackageFormat::from_file_name(file_name);
        let installed_format = installed_at.and_then(PackageFormat::from_location);
        let updates = installed_at.filter(|_| installed_format == format);
        let installer = format
            .filter(|_| file.is_absolute() && !download.path.chars().any(char::is_control))
            .and_then(|format| Installer::select(system, format, updates));

        Self {
            file_name: file_name.into(),
            version: download.version.clone(),
            format,
            installer,
            needs_flatpak: format == Some(PackageFormat::Flatpak) && !system.has_flatpak,
            other_format: installed_format.filter(|installed| Some(*installed) != format),
        }
    }

    pub fn install(&self, file: &Path) -> Result<(), String> {
        let installer = self
            .installer
            .as_ref()
            .ok_or("This file needs to be installed manually.")?;
        let mut command = installer.command(file);
        let output = command.stdin(Stdio::null()).output().map_err(|error| {
            let tool = command.get_program().to_string_lossy();
            format!("Could not start {tool}. {error}")
        })?;
        installer.check_result(output)
    }
}

impl Installer {
    fn select(system: &LinuxSystem, format: PackageFormat, updates: Option<&str>) -> Option<Self> {
        // A cached file might no longer match the host, e.g. after a change
        // to an immutable system.
        system.format_rank(format)?;
        let package = updates.and_then(|location| format.package_id(location));
        match format {
            PackageFormat::Deb => Some(Self::Apt),
            PackageFormat::Rpm if system.base == Base::Layered => {
                Some(Self::Ostree(package.map(str::to_owned)))
            }
            PackageFormat::Rpm if system.package_manager == Some(PackageManager::Zypper) => {
                Some(Self::Zypper)
            }
            PackageFormat::Rpm => Some(Self::Dnf),
            PackageFormat::Pacman => Some(Self::Pacman),
            PackageFormat::Flatpak if system.has_flatpak => {
                let installation = match package {
                    Some(id) => id.split_once('/')?.0,
                    None => "system",
                };
                Some(Self::Flatpak(installation.to_string()))
            }
            PackageFormat::AppImage => {
                let folder = match updates {
                    Some(location) => Path::new(location).parent()?.to_path_buf(),
                    None => dirs::home_dir()?.join("Applications"),
                };
                folder.is_absolute().then_some(Self::AppImage(folder))
            }
            PackageFormat::Flatpak | PackageFormat::Archive => None,
        }
    }

    /// No shell, including inside the Flatpak. Only system package managers
    /// need pkexec. Flatpak and rpm-ostree handle their own authorization.
    fn command(&self, file: &Path) -> Command {
        let privileged = |program: &str, args: &[&str]| {
            let mut command = host_command("/usr/bin/pkexec");
            command
                .args(["--disable-internal-agent", program])
                .args(args);
            command
        };
        let mut command = match self {
            Self::Apt => privileged("/usr/bin/apt-get", &["-y", "--no-remove", "install"]),
            Self::Dnf => privileged("/usr/bin/dnf", &["-y", "install"]),
            Self::Zypper => privileged("/usr/bin/zypper", &["--non-interactive", "install"]),
            Self::Pacman => privileged("/usr/bin/pacman", &["-U", "--noconfirm"]),
            Self::Ostree(package) => {
                let mut command = host_command("rpm-ostree");
                command.arg("install");
                if let Some(package) = package {
                    command.arg(format!("--uninstall={package}"));
                }
                command
            }
            Self::Flatpak(installation) => {
                let mut command = host_command("flatpak");
                command.args([
                    "install",
                    "--bundle",
                    "--or-update",
                    "-y",
                    "--noninteractive",
                ]);
                command.arg(match installation.as_str() {
                    "user" | "system" => format!("--{installation}"),
                    _ => format!("--installation={installation}"),
                });
                command
            }
            Self::AppImage(folder) => {
                let mut command = host_command("install");
                command
                    .args(["-D", "-m", "755", "-t"])
                    .arg(folder)
                    .arg("--");
                command
            }
        };
        command.arg(file);
        command
    }

    fn check_result(&self, output: Output) -> Result<(), String> {
        if output.status.success() {
            return Ok(());
        }
        if matches!(self, Self::Apt | Self::Dnf | Self::Zypper | Self::Pacman) {
            match output.status.code() {
                Some(126) => return Err("Installation canceled.".into()),
                Some(127) => {
                    return Err("Linux could not authorize the installation. Check your desktop authentication agent or use Show File.".into());
                }
                _ => {}
            }
        }
        // Package managers often put the actionable error after a long log.
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = [stderr, stdout]
            .into_iter()
            .find_map(|text| {
                text.lines()
                    .rev()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(crate::models::bounded_check_message)
            })
            .unwrap_or_else(|| output.status.to_string());
        Err(format!("Installation failed. {detail}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux_system::fixtures::*;

    fn guide(system: &LinuxSystem, file: &str, installed_at: Option<&str>) -> InstallGuide {
        let download = DownloadedRelease {
            path: file.into(),
            version: "1.0".into(),
        };
        InstallGuide::new(system, &download, installed_at)
    }

    fn command(system: &LinuxSystem, file: &str, installed_at: Option<&str>) -> Vec<String> {
        let installer = guide(system, file, installed_at).installer.expect(file);
        let command = installer.command(Path::new(file));
        let args = std::iter::once(command.get_program()).chain(command.get_args());
        args.map(|arg| arg.to_str().unwrap().to_string()).collect()
    }

    #[test]
    fn only_the_native_tool_runs_as_administrator() {
        for (distribution, file, expected) in [
            (
                UBUNTU,
                "/tmp/a.deb",
                vec!["/usr/bin/apt-get", "-y", "--no-remove", "install"],
            ),
            (FEDORA, "/tmp/a.rpm", vec!["/usr/bin/dnf", "-y", "install"]),
            (
                TUMBLEWEED,
                "/tmp/a.rpm",
                vec!["/usr/bin/zypper", "--non-interactive", "install"],
            ),
            (
                ARCH,
                "/tmp/a.pkg.tar.zst",
                vec!["/usr/bin/pacman", "-U", "--noconfirm"],
            ),
        ] {
            let mut args = vec!["/usr/bin/pkexec", "--disable-internal-agent"];
            args.extend(expected);
            args.push(file);
            assert_eq!(command(&system(distribution), file, None), args);
        }
    }

    #[test]
    fn image_based_systems_replace_layered_packages() {
        let file = "/tmp/tool.rpm";
        assert_eq!(
            command(&silverblue(), file, None),
            ["rpm-ostree", "install", file]
        );
        assert_eq!(
            command(&silverblue(), file, Some("rpm:tool")),
            ["rpm-ostree", "install", "--uninstall=tool", file]
        );
    }

    #[test]
    fn flatpak_updates_keep_their_installation() {
        let file = "/tmp/tool.flatpak";
        for (location, option) in [
            (None, "--system"),
            (Some("flatpak:user/org.example.Tool"), "--user"),
            (Some("flatpak:system/org.example.Tool"), "--system"),
            (
                Some("flatpak:games/org.example.Tool"),
                "--installation=games",
            ),
        ] {
            assert_eq!(
                command(&system(UBUNTU), file, location),
                [
                    "flatpak",
                    "install",
                    "--bundle",
                    "--or-update",
                    "-y",
                    "--noninteractive",
                    option,
                    file
                ]
            );
        }
        let missing = guide(&LinuxSystem::parse(UBUNTU, "apt\n"), file, None);
        assert!(missing.needs_flatpak);
        assert!(missing.installer.is_none());
    }

    #[test]
    fn appimages_go_next_to_an_existing_copy_or_in_applications() {
        let file = "/tmp/Tool-2.0.AppImage";
        let folder = dirs::home_dir().unwrap().join("Applications");
        assert_eq!(
            command(&system(UBUNTU), file, None),
            [
                "install",
                "-D",
                "-m",
                "755",
                "-t",
                folder.to_str().unwrap(),
                "--",
                file
            ]
        );
        assert_eq!(
            command(
                &system(UBUNTU),
                file,
                Some("/home/a user/.local/bin/Tool-1.0.AppImage")
            ),
            [
                "install",
                "-D",
                "-m",
                "755",
                "-t",
                "/home/a user/.local/bin",
                "--",
                file
            ]
        );
    }

    #[test]
    fn untrusted_names_are_one_literal_argument() {
        let file = "/tmp/$(reboot);'x' a.deb";
        assert_eq!(
            command(&system(UBUNTU), file, None),
            [
                "/usr/bin/pkexec",
                "--disable-internal-agent",
                "/usr/bin/apt-get",
                "-y",
                "--no-remove",
                "install",
                file
            ]
        );
    }

    #[test]
    fn unsupported_or_unsafe_files_have_no_installer() {
        for file in [
            "/tmp/tool-linux.tar.gz",
            "/tmp/Inter.ttf",
            "/tmp/a.rpm",
            "-bad.deb",
            "/tmp/a\n.deb",
        ] {
            assert_eq!(guide(&system(UBUNTU), file, None).installer, None);
        }
        assert_eq!(
            guide(&system(STEAMOS), "/tmp/a.pkg.tar.zst", None).installer,
            None
        );
    }

    #[test]
    fn the_dialog_gets_the_download_identity_and_change_of_format() {
        let guide = guide(
            &silverblue(),
            "/tmp/tool.rpm",
            Some("flatpak:user/org.tool"),
        );
        assert_eq!(
            serde_json::to_value(guide).unwrap(),
            serde_json::json!({
                "fileName": "tool.rpm",
                "version": "1.0",
                "format": "rpm",
                "installer": { "kind": "ostree", "target": null },
                "needsFlatpak": false,
                "otherFormat": "flatpak",
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_and_errors_are_not_successes() {
        use std::os::unix::process::ExitStatusExt;
        let output = |code| Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: b"progress\nPackage is corrupt\n".to_vec(),
        };
        assert!(Installer::Apt.check_result(output(0)).is_ok());
        assert_eq!(
            Installer::Apt.check_result(output(126)).unwrap_err(),
            "Installation canceled."
        );
        assert!(Installer::Apt
            .check_result(output(127))
            .unwrap_err()
            .contains("authorize"));
        assert_eq!(
            Installer::Apt.check_result(output(100)).unwrap_err(),
            "Installation failed. Package is corrupt"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn installs_an_executable_appimage_without_running_it() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&root).unwrap();
        let name = "Tool 2.0; $(false).AppImage";
        let file = root.join(name);
        let destination = root.join("user apps");
        std::fs::write(&file, b"test image").unwrap();
        let guide = guide(
            &system(UBUNTU),
            file.to_str().unwrap(),
            destination.join("old.AppImage").to_str(),
        );
        guide.install(&file).unwrap();
        let installed = destination.join(name);
        assert_eq!(std::fs::read(&installed).unwrap(), b"test image");
        assert_eq!(
            installed.metadata().unwrap().permissions().mode() & 0o777,
            0o755
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
