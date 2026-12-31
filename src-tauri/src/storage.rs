use crate::models::{App, AppData, CheckAttempt, CheckAttemptState, DownloadedRelease, Settings};
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// apps.json holds a GitHub token and, since Forgejo support, per-instance
/// application keys. Nothing but the owner has any business reading either, so
/// the directory and every file written into it are owner-only.
#[cfg(unix)]
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;

pub struct Storage {
    file_path: PathBuf,
    data: Mutex<AppData>,
}

/// What happened when the result of a check or a download was applied. Both run
/// against a snapshot taken before the network work started, so by the time a
/// result lands the user may have removed or edited the app. Writing anyway
/// would resurrect a deleted program or overwrite a fresh edit with stale data,
/// so those cases are reported rather than applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingResultApplication {
    Applied,
    AppRemoved,
    DependenciesChanged,
}

/// What a batch add did with each program it was handed, in the order given:
/// the ones now tracked (with their ids), and the ones whose repository was
/// tracked already and were therefore left out.
#[derive(Debug, Default)]
pub struct BatchAddition {
    pub added: Vec<App>,
    pub duplicates: Vec<App>,
}

/// The fields a completed check owns. Deliberately narrow: a check has no
/// business writing the name, source, or credentials, so it cannot clobber an
/// edit the user made while it was running.
pub struct CheckOwnedUpdate {
    pub current_version: Option<String>,
    pub install_path: Option<String>,
    pub latest_version: Option<String>,
    pub attempt: CheckAttempt,
}

/// Obtainintosh tracks itself by default: put the app's own entry at the top
/// of any data file that hasn't been seeded yet. That is deliberately not just
/// fresh installs — a data file from a pre-self-tracking version gets the
/// entry once, on the first launch after upgrading. Runs once per data file:
/// after the `self_entry_seeded` marker is set, removing the entry sticks. An
/// existing entry for the same repository (added by hand) is left alone.
/// Returns whether `data` changed and needs saving — setting the marker is
/// itself such a change, even when no entry was inserted.
fn seed_self_entry(data: &mut AppData) -> bool {
    if data.self_entry_seeded {
        return false;
    }
    if !data.apps.iter().any(crate::updates::is_self_app) {
        data.apps.insert(0, crate::updates::self_app_entry());
    }
    data.self_entry_seeded = true;
    true
}

/// Creates the support directory owner-only, and tightens it if a previous
/// version (or the user) left it readable by others.
fn prepare_storage_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(PRIVATE_DIRECTORY_MODE);
        builder
            .create(path)
            .context("Failed to create application support directory")?;
        fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_DIRECTORY_MODE))
            .context("Failed to secure application support directory")?;
    }

    #[cfg(not(unix))]
    fs::create_dir_all(path).context("Failed to create application support directory")?;

    Ok(())
}

fn tighten_storage_file_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_FILE_MODE))
        .context("Failed to secure apps.json")?;

    #[cfg(not(unix))]
    let _ = path;

    Ok(())
}

/// The scratch file an atomic save writes before renaming into place.
///
/// It matters that this is created fresh under a unique name rather than
/// written to a fixed `apps.json.tmp`: `fs::write` follows symlinks, so a
/// symlink sitting at a predictable temp path would redirect the save — tokens
/// and all — wherever it pointed. `create_new` refuses to open anything that
/// already exists, symlink included, and the name carries a UUID so two saves
/// cannot pick the same one. The file is born with owner-only permissions
/// instead of being tightened after the fact, so the contents are never briefly
/// world-readable.
struct PrivateTempFile {
    path: PathBuf,
    file: Option<fs::File>,
    cleanup: bool,
}

impl PrivateTempFile {
    fn create(destination: &Path) -> io::Result<Self> {
        let file_name = destination.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Storage path has no file name")
        })?;
        let mut options = fs::OpenOptions::new();
        // Exclusive creation atomically rejects pre-existing files and symlinks.
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(PRIVATE_FILE_MODE);

        loop {
            let mut temp_name = file_name.to_os_string();
            temp_name.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
            let path = destination.with_file_name(temp_name);
            match options.open(&path) {
                Ok(file) => {
                    let temp = Self {
                        path,
                        file: Some(file),
                        cleanup: true,
                    };
                    // The mode above applies only at creation, and umask can
                    // still clear bits from it; set it explicitly as well.
                    #[cfg(unix)]
                    temp.file
                        .as_ref()
                        .unwrap()
                        .set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
                    return Ok(temp);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    #[cfg(test)]
    fn path(&self) -> &Path {
        &self.path
    }

    fn write_all(&mut self, contents: &[u8]) -> io::Result<()> {
        self.file.as_mut().unwrap().write_all(contents)
    }

    fn replace(mut self, destination: &Path) -> io::Result<()> {
        self.file.take();
        fs::rename(&self.path, destination)?;
        self.cleanup = false;
        Ok(())
    }
}

impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        self.file.take();
        if self.cleanup {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Storage {
    /// Loads (or initializes) the data file. Note the write side effect: the
    /// one-time self-entry seeding persists to apps.json, so constructing a
    /// Storage can mutate the real data file — anything building a Storage
    /// against a user's environment (tests, fixtures) inherits that.
    pub fn new() -> Result<Self> {
        // The platform's per-user data directory: `~/Library/Application
        // Support` on macOS (unchanged from when the path was spelled out
        // here), `$XDG_DATA_HOME` or `~/.local/share` on Linux.
        let app_support = dirs::data_dir()
            .context("Failed to get the user data directory")?
            .join("Obtainintosh");

        prepare_storage_directory(&app_support)?;

        Self::load_from_path(app_support.join("apps.json"))
    }

    /// The half of `new` that does not depend on the user's home directory, so
    /// the load and recovery paths are testable against a temporary file.
    pub(crate) fn load_from_path(file_path: PathBuf) -> Result<Self> {
        // symlink_metadata rather than exists(): the check has to see the entry
        // itself, not what it might point at.
        let mut data = match fs::symlink_metadata(&file_path) {
            Ok(metadata) => {
                // Following a symlink here would write the user's tokens
                // wherever it pointed, and a rename onto it would replace the
                // link rather than its target. Neither is a state to guess at.
                if metadata.file_type().is_symlink() {
                    anyhow::bail!("Refusing to use apps.json because it is a symbolic link");
                }
                if !metadata.file_type().is_file() {
                    anyhow::bail!("Refusing to use apps.json because it is not a regular file");
                }

                // A file written by an earlier version predates these
                // permissions; tighten it on the way in.
                tighten_storage_file_permissions(&file_path)?;
                let contents = fs::read(&file_path).context("Failed to read apps.json")?;
                match serde_json::from_slice(&contents) {
                    Ok(data) => data,
                    // A file we cannot parse is not a reason to refuse to start
                    // — that would leave the user with an app that never opens
                    // again and no way to fix it from inside. Preserve the
                    // original bytes, then carry on from defaults.
                    Err(error) => {
                        let backup_path = backup_corrupt_file(&file_path).with_context(|| {
                            format!("Failed to preserve unreadable apps.json after: {error}")
                        })?;
                        log::error!(
                            "Could not load persisted data at {} ({error}). The original file was preserved at {}. Starting with defaults.",
                            file_path.display(),
                            backup_path.display()
                        );
                        AppData::default()
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => AppData::default(),
            Err(error) => return Err(error).context("Failed to inspect apps.json"),
        };

        let seeded = seed_self_entry(&mut data);

        let storage = Self {
            file_path,
            data: Mutex::new(data),
        };
        if seeded {
            let data = storage.data.lock().unwrap();
            storage
                .persist(&data)
                .context("Failed to save the seeded self-entry")?;
        }
        Ok(storage)
    }

    /// Writes a snapshot to disk. Takes the data by reference rather than
    /// reading `self.data`, so a caller can persist a *proposed* state before
    /// deciding to adopt it — see the mutation methods below.
    fn persist(&self, data: &AppData) -> Result<()> {
        let json = serde_json::to_string_pretty(data).context("Failed to serialize data")?;

        // Atomic write: write to a private sibling file then rename.
        let mut temp =
            PrivateTempFile::create(&self.file_path).context("Failed to write temp file")?;
        temp.write_all(json.as_bytes())
            .context("Failed to write temp file")?;
        temp.replace(&self.file_path)
            .context("Failed to rename temp file")?;

        Ok(())
    }

    pub fn get_all_apps(&self) -> Result<Vec<App>> {
        let data = self.data.lock().unwrap();
        Ok(data.apps.clone())
    }

    pub fn get_app(&self, id: &str) -> Result<Option<App>> {
        let data = self.data.lock().unwrap();
        Ok(data.apps.iter().find(|app| app.id == id).cloned())
    }

    pub fn add_app(&self, app: App) -> Result<App> {
        let duplicate = already_tracked(&app);
        let mut addition = self.add_apps(vec![app])?;
        addition.added.pop().ok_or(duplicate)
    }

    /// Adds a batch of programs in one write, skipping any whose repository
    /// and program are tracked already — by an existing entry or by an
    /// earlier entry of the same batch. Skipping rather than failing is what an import wants:
    /// a list that overlaps the current one should add the new programs, not
    /// stop at the first familiar one. Ids are assigned to entries that
    /// arrive without one, or whose id is taken already — every path that
    /// resolves an app by id assumes ids are unique, so a colliding one is
    /// replaced rather than let in. Nothing is written when nothing is added.
    pub fn add_apps(&self, apps: Vec<App>) -> Result<BatchAddition> {
        let mut data = self.data.lock().unwrap();
        // Build the state we want, write it, and only then adopt it. Mutating
        // in place first would leave memory ahead of disk whenever the write
        // fails — the app would show a program it did not persist, and the
        // discrepancy would only surface on the next launch.
        let mut proposed = data.clone();
        let mut tracked: HashSet<TrackingKey> = proposed.apps.iter().map(tracking_key).collect();
        let mut ids: HashSet<String> = proposed.apps.iter().map(|app| app.id.clone()).collect();
        let mut addition = BatchAddition::default();
        for mut app in apps {
            if !tracked.insert(tracking_key(&app)) {
                addition.duplicates.push(app);
                continue;
            }
            if app.id.is_empty() || !ids.insert(app.id.clone()) {
                app.id = uuid::Uuid::new_v4().to_string();
                ids.insert(app.id.clone());
            }
            proposed.apps.push(app.clone());
            addition.added.push(app);
        }

        if !addition.added.is_empty() {
            self.persist(&proposed)?;
            *data = proposed;
        }
        Ok(addition)
    }

    pub fn update_app(&self, updated_app: App) -> Result<()> {
        let mut data = self.data.lock().unwrap();

        let Some(index) = data.apps.iter().position(|a| a.id == updated_app.id) else {
            anyhow::bail!("App not found: {}", updated_app.id);
        };

        // An edit must not turn an entry into a copy of another. Only a
        // changed identity is checked, so entries that already collide —
        // edits were not checked before — can still be renamed.
        let key = tracking_key(&updated_app);
        let identity_changed = tracking_key(&data.apps[index]) != key;
        if identity_changed
            && data
                .apps
                .iter()
                .any(|app| app.id != updated_app.id && tracking_key(app) == key)
        {
            return Err(already_tracked(&updated_app));
        }

        let mut proposed = data.clone();
        proposed.apps[index] = updated_app;

        self.persist(&proposed)?;
        *data = proposed;
        Ok(())
    }

    pub fn remove_app(&self, id: &str) -> Result<()> {
        let mut data = self.data.lock().unwrap();
        let mut proposed = data.clone();
        proposed.apps.retain(|app| app.id != id);

        self.persist(&proposed)?;
        *data = proposed;
        Ok(())
    }

    pub fn get_settings(&self) -> Result<Settings> {
        let data = self.data.lock().unwrap();
        Ok(data.settings.clone())
    }

    /// Clears the `downloaded` record of the named apps, persisting only when
    /// something actually changed. Used to drop records whose cached file has
    /// vanished — the download cache sits in the system's temporary directory,
    /// which the OS clears on its own schedule, so records go stale on their
    /// own and are re-verified whenever the app list is read.
    pub fn forget_downloads(&self, app_ids: &[String]) -> Result<usize> {
        if app_ids.is_empty() {
            return Ok(0);
        }
        let mut data = self.data.lock().unwrap();
        let mut proposed = data.clone();
        let cleared = proposed
            .apps
            .iter_mut()
            .filter(|app| app_ids.contains(&app.id) && app.downloaded.is_some())
            .map(|app| app.downloaded = None)
            .count();
        if cleared > 0 {
            self.persist(&proposed)?;
            *data = proposed;
        }
        Ok(cleared)
    }

    /// Applies the outcome of a check that ran against `snapshot`, writing only
    /// the fields a check owns and only if the record still matches what was
    /// checked.
    pub fn apply_check_result(
        &self,
        snapshot: &App,
        update: CheckOwnedUpdate,
    ) -> Result<PendingResultApplication> {
        let mut data = self.data.lock().unwrap();
        let Some(index) = data.apps.iter().position(|app| app.id == snapshot.id) else {
            return Ok(PendingResultApplication::AppRemoved);
        };
        let current = &data.apps[index];
        if current.name != snapshot.name
            || !same_source_identity(current, snapshot)
            || !same_check_metadata(current, snapshot)
            || current.current_version != snapshot.current_version
            || current.install_path != snapshot.install_path
        {
            return Ok(PendingResultApplication::DependenciesChanged);
        }

        let mut proposed = data.clone();
        let current = &mut proposed.apps[index];
        current.current_version = update.current_version;
        current.install_path = update.install_path;
        // A failed check must not touch latest_version or last_checked: the
        // previously known version stays, flagged as stale by the attempt
        // rather than silently replaced with nothing.
        if update.attempt.state == CheckAttemptState::Succeeded {
            current.latest_version = update.latest_version;
            current.last_checked = Some(update.attempt.attempted_at.clone());
        }
        current.last_check_attempt = Some(update.attempt);

        self.persist(&proposed)?;
        *data = proposed;
        Ok(PendingResultApplication::Applied)
    }

    /// An installation changes local state only. Keep any release information
    /// and edits that landed while the package manager was running.
    pub fn apply_install(
        &self,
        snapshot: &App,
        installed: crate::installer::InstalledProgram,
    ) -> Result<()> {
        let mut data = self.data.lock().unwrap();
        let mut proposed = data.clone();
        let Some(current) = proposed.apps.iter_mut().find(|app| app.id == snapshot.id) else {
            return Ok(());
        };
        if current.name != snapshot.name
            || !same_source_identity(current, snapshot)
            || current.downloaded != snapshot.downloaded
        {
            return Ok(());
        }
        current.current_version = installed.version;
        current.install_path = Some(installed.location);
        self.persist(&proposed)?;
        *data = proposed;
        Ok(())
    }

    /// Records a finished download that was started for `snapshot`: the file,
    /// and its version, which the lookup at `looked_up_at` found to be the
    /// latest. A download can take long, so everything else in the record is
    /// left as it is by now. The file is recorded as long as the entry still
    /// tracks the source it came from. Only one download runs at a time, so no
    /// newer one can have been recorded meanwhile.
    pub fn apply_download(
        &self,
        snapshot: &App,
        downloaded: DownloadedRelease,
        looked_up_at: String,
    ) -> Result<PendingResultApplication> {
        let mut data = self.data.lock().unwrap();
        let Some(index) = data.apps.iter().position(|app| app.id == snapshot.id) else {
            return Ok(PendingResultApplication::AppRemoved);
        };
        if !same_source_identity(&data.apps[index], snapshot) {
            return Ok(PendingResultApplication::DependenciesChanged);
        }

        let mut proposed = data.clone();
        let current = &mut proposed.apps[index];
        // A check that ended since the snapshot counts as the later look. One
        // that succeeded knows the latest version better; one that failed left
        // the version alone, and only the failure has to stay visible.
        if current.latest_version == snapshot.latest_version
            && current.last_checked == snapshot.last_checked
        {
            current.latest_version = Some(downloaded.version.clone());
            current.last_checked = Some(looked_up_at.clone());
        }
        if current.last_check_attempt == snapshot.last_check_attempt {
            current.last_check_attempt = Some(CheckAttempt::succeeded(looked_up_at));
        }
        current.downloaded = Some(downloaded);

        self.persist(&proposed)?;
        *data = proposed;
        Ok(PendingResultApplication::Applied)
    }

    pub fn update_settings(&self, settings: Settings) -> Result<()> {
        let mut data = self.data.lock().unwrap();
        let mut proposed = data.clone();
        proposed.settings = settings;

        self.persist(&proposed)?;
        *data = proposed;
        Ok(())
    }
}

/// What makes two entries track the same thing: the repository, and the
/// program of its releases when the entry names one. Two entries for
/// Hauntware's `seance` and `planchette` are different; two for its `seance`
/// are duplicates.
type TrackingKey = (String, Option<String>);

fn tracking_key(app: &App) -> TrackingKey {
    (
        crate::sources::normalize_repo_url(&app.source_url),
        canonical_filter(app.asset_filter.as_deref()),
    )
}

/// The stored filter in canonical form. Every write path stores it that way
/// already; this covers a hand-edited data file, where `Seance` and `seance`
/// must still be one program and an empty filter none. A filter that does
/// not parse is compared as written; its next check reports it.
fn canonical_filter(stored: Option<&str>) -> Option<String> {
    let stored = stored?;
    crate::sources::AssetFilter::canonicalize(stored).unwrap_or_else(|_| Some(stored.to_string()))
}

fn already_tracked(app: &App) -> anyhow::Error {
    match &app.asset_filter {
        Some(program) => {
            anyhow::anyhow!("\"{program}\" from this repository is already being tracked")
        }
        None => anyhow::anyhow!("This repository is already being tracked"),
    }
}

/// Whether two records still point at the same repository and program,
/// compared the way the dedupe in `add_app` does so the two cannot disagree.
pub(crate) fn same_source_identity(left: &App, right: &App) -> bool {
    left.source_type == right.source_type && tracking_key(left) == tracking_key(right)
}

/// Whether the check-owned fields are still as the snapshot left them. If they
/// moved, another check already landed and this result is the older one.
fn same_check_metadata(left: &App, right: &App) -> bool {
    left.latest_version == right.latest_version
        && left.last_checked == right.last_checked
        && left.last_check_attempt == right.last_check_attempt
}

/// Moves an unparseable data file aside and returns where it went, so the
/// caller can start from defaults without destroying whatever the user had.
///
/// The move is a hard link followed by an unlink rather than a rename: linking
/// fails with `AlreadyExists` instead of clobbering, which is what makes the
/// suffix search safe against an earlier backup. Repeated failures therefore
/// accumulate as `.corrupt-backup`, `.corrupt-backup.1`, and so on, rather than
/// the newest corruption overwriting the one copy that might still be
/// salvageable.
fn backup_corrupt_file(file_path: &Path) -> Result<PathBuf> {
    let file_name = file_path
        .file_name()
        .context("Storage path has no file name")?;

    for index in 0_u64.. {
        let mut backup_name = file_name.to_os_string();
        backup_name.push(".corrupt-backup");
        if index > 0 {
            backup_name.push(format!(".{index}"));
        }
        let backup_path = file_path.with_file_name(backup_name);
        match fs::hard_link(file_path, &backup_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("Failed to create corrupt storage backup"),
        }
        fs::remove_file(file_path).context("Failed to remove storage after backing it up")?;
        return Ok(backup_path);
    }

    unreachable!("u64 backup suffixes were exhausted")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{App, SourceType};

    /// A scratch directory that cleans itself up, so the storage tests can
    /// exercise the real filesystem paths without touching the user's data.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "obtainintosh-storage-test-{}",
                uuid::Uuid::new_v4()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            // Deliberately not unwrapped: a panic here during an already
            // failing test would replace the real assertion message.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// Every scratch file a save could have left behind next to `file_path`.
    fn storage_temp_paths(file_path: &Path) -> Vec<PathBuf> {
        let prefix = format!("{}.", file_path.file_name().unwrap().to_string_lossy());
        let mut paths = fs::read_dir(file_path.parent().unwrap())
            .unwrap()
            .filter_map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                (name.starts_with(&prefix) && name.ends_with(".tmp")).then_some(path)
            })
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    #[cfg(unix)]
    #[test]
    fn storage_directory_is_owner_only_when_created_or_tightened() {
        let temp_dir = TestDir::new();
        let new_path = temp_dir.path().join("new").join("Obtainintosh");
        prepare_storage_directory(&new_path).unwrap();
        assert_eq!(mode(&new_path), PRIVATE_DIRECTORY_MODE);

        let existing_path = temp_dir.path().join("existing");
        fs::create_dir(&existing_path).unwrap();
        set_mode(&existing_path, 0o777);
        prepare_storage_directory(&existing_path).unwrap();
        assert_eq!(mode(&existing_path), PRIVATE_DIRECTORY_MODE);
    }

    #[test]
    fn forget_downloads_clears_only_the_named_apps() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        let mut data = AppData {
            self_entry_seeded: true,
            ..AppData::default()
        };
        let mut with_record = test_app("gone", "https://github.com/owner/gone");
        with_record.downloaded = Some(crate::models::DownloadedRelease {
            version: "1.0".to_string(),
            path: "/tmp/nowhere/App.dmg".to_string(),
        });
        let mut keeps_record = test_app("kept", "https://github.com/owner/kept");
        keeps_record.downloaded = Some(crate::models::DownloadedRelease {
            version: "2.0".to_string(),
            path: "/tmp/still-there/App.dmg".to_string(),
        });
        data.apps.push(with_record);
        data.apps.push(keeps_record);
        fs::write(&file_path, serde_json::to_vec(&data).unwrap()).unwrap();
        let storage = Storage::load_from_path(file_path.clone()).unwrap();

        // The named app's record is cleared, the unnamed app's stays, and an
        // unknown id changes nothing.
        let cleared = storage
            .forget_downloads(&["gone".to_string(), "unknown".to_string()])
            .unwrap();
        assert_eq!(cleared, 1);
        let apps = storage.get_all_apps().unwrap();
        assert!(apps
            .iter()
            .find(|app| app.id == "gone")
            .unwrap()
            .downloaded
            .is_none());
        assert_eq!(
            apps.iter().find(|app| app.id == "kept").unwrap().downloaded,
            Some(crate::models::DownloadedRelease {
                version: "2.0".to_string(),
                path: "/tmp/still-there/App.dmg".to_string(),
            })
        );

        // Nothing left to clear, so nothing is written and no count lies.
        assert_eq!(storage.forget_downloads(&["gone".to_string()]).unwrap(), 0);

        // The cleanup was persisted: a fresh load of the same file agrees
        // that only the named record is gone.
        let reloaded = Storage::load_from_path(file_path).unwrap();
        let apps = reloaded.get_all_apps().unwrap();
        assert!(apps
            .iter()
            .find(|app| app.id == "gone")
            .unwrap()
            .downloaded
            .is_none());
        assert!(apps
            .iter()
            .find(|app| app.id == "kept")
            .unwrap()
            .downloaded
            .is_some());
    }

    #[cfg(unix)]
    #[test]
    fn startup_tightens_an_existing_apps_file_without_rewriting_it() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        let data = AppData {
            self_entry_seeded: true,
            ..AppData::default()
        };
        let original = serde_json::to_vec(&data).unwrap();
        fs::write(&file_path, &original).unwrap();
        set_mode(&file_path, 0o666);

        Storage::load_from_path(file_path.clone()).unwrap();

        assert_eq!(fs::read(&file_path).unwrap(), original);
        assert_eq!(mode(&file_path), PRIVATE_FILE_MODE);
    }

    #[cfg(unix)]
    #[test]
    fn startup_rejects_an_apps_symlink_without_touching_its_target() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        let target_path = temp_dir.path().join("target.json");
        let data = AppData {
            self_entry_seeded: true,
            ..AppData::default()
        };
        let original = serde_json::to_vec(&data).unwrap();
        fs::write(&target_path, &original).unwrap();
        set_mode(&target_path, 0o640);
        std::os::unix::fs::symlink(&target_path, &file_path).unwrap();

        let error = Storage::load_from_path(file_path.clone())
            .map(|_| ())
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Refusing to use apps.json because it is a symbolic link"
        );
        assert_eq!(fs::read(&target_path).unwrap(), original);
        assert_eq!(mode(&target_path), 0o640);
        assert!(fs::symlink_metadata(&file_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!temp_dir.path().join("apps.json.corrupt-backup").exists());
    }

    #[test]
    fn startup_rejects_a_non_regular_apps_path() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        fs::create_dir(&file_path).unwrap();

        let error = Storage::load_from_path(file_path).map(|_| ()).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Refusing to use apps.json because it is not a regular file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_rewrite_replaces_a_loose_apps_file_with_an_owner_only_file() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        let data = AppData {
            self_entry_seeded: true,
            ..AppData::default()
        };
        fs::write(&file_path, serde_json::to_vec(&data).unwrap()).unwrap();
        let storage = Storage::load_from_path(file_path.clone()).unwrap();
        set_mode(&file_path, 0o666);

        storage
            .update_settings(Settings {
                github_token: Some("secret".to_string()),
                gitlab_token: None,
            })
            .unwrap();

        assert_eq!(mode(&file_path), PRIVATE_FILE_MODE);
        assert!(storage_temp_paths(&file_path).is_empty());
    }

    #[test]
    fn private_temp_files_are_unique_siblings_and_cleanup_on_drop() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        let first = PrivateTempFile::create(&file_path).unwrap();
        let second = PrivateTempFile::create(&file_path).unwrap();
        let first_path = first.path().to_path_buf();
        let second_path = second.path().to_path_buf();

        assert_ne!(first_path, second_path);
        assert_eq!(first_path.parent(), file_path.parent());
        assert_eq!(second_path.parent(), file_path.parent());
        #[cfg(unix)]
        {
            assert_eq!(mode(&first_path), PRIVATE_FILE_MODE);
            assert_eq!(mode(&second_path), PRIVATE_FILE_MODE);
        }
        assert_eq!(storage_temp_paths(&file_path).len(), 2);

        drop(first);
        drop(second);
        assert!(storage_temp_paths(&file_path).is_empty());
    }

    /// The regression this whole type exists for: the old save wrote to a
    /// fixed `apps.json.tmp` with `fs::write`, which follows symlinks.
    #[cfg(unix)]
    #[test]
    fn fixed_temp_symlink_is_not_followed() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        let fixed_temp_path = file_path.with_extension("json.tmp");
        let victim_path = temp_dir.path().join("victim");
        fs::write(&victim_path, b"untouched").unwrap();
        std::os::unix::fs::symlink(&victim_path, &fixed_temp_path).unwrap();
        let storage = Storage {
            file_path: file_path.clone(),
            data: Mutex::new(AppData::default()),
        };

        storage.persist(&AppData::default()).unwrap();

        assert_eq!(fs::read(&victim_path).unwrap(), b"untouched");
        assert!(fs::symlink_metadata(&fixed_temp_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(storage_temp_paths(&file_path), vec![fixed_temp_path]);
        assert_eq!(mode(&file_path), PRIVATE_FILE_MODE);
    }

    #[test]
    fn failed_atomic_replacement_cleans_unique_temp_file() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        fs::create_dir(&file_path).unwrap();
        let storage = Storage {
            file_path: file_path.clone(),
            data: Mutex::new(AppData::default()),
        };

        let error = storage.persist(&AppData::default()).unwrap_err();

        assert!(
            error.to_string().contains("rename"),
            "unexpected error: {error}"
        );
        assert!(storage_temp_paths(&file_path).is_empty());
    }

    /// A storage whose file lives under a directory that does not exist, so
    /// every write fails. Lets the rollback tests drive the failure path
    /// without depending on filesystem permissions.
    fn failing_storage(data: AppData) -> (Storage, TestDir) {
        let temp_dir = TestDir::new();
        let storage = Storage {
            file_path: temp_dir.path().join("missing").join("apps.json"),
            data: Mutex::new(data),
        };
        (storage, temp_dir)
    }

    fn test_app(id: &str, source_url: &str) -> App {
        App {
            id: id.to_string(),
            name: id.to_string(),
            source_type: SourceType::GitHub,
            source_url: source_url.to_string(),
            asset_filter: None,
            current_version: None,
            latest_version: None,
            install_path: None,
            last_checked: None,
            last_check_attempt: None,
            downloaded: None,
            username: None,
            access_token: None,
        }
    }

    #[test]
    fn failed_add_does_not_change_memory() {
        let (storage, _temp_dir) = failing_storage(AppData::default());

        let error = storage
            .add_app(test_app("new", "https://github.com/owner/new"))
            .unwrap_err()
            .to_string();

        assert_eq!(error, "Failed to write temp file");
        assert!(storage.get_all_apps().unwrap().is_empty());
    }

    #[test]
    fn batch_add_skips_tracked_repositories_and_writes_once() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        let mut data = AppData {
            self_entry_seeded: true,
            ..AppData::default()
        };
        data.apps
            .push(test_app("existing", "https://github.com/owner/existing"));
        fs::write(&file_path, serde_json::to_vec(&data).unwrap()).unwrap();
        let storage = Storage::load_from_path(file_path.clone()).unwrap();

        let addition = storage
            .add_apps(vec![
                // Same repository as the stored one, spelled differently.
                test_app("", "https://GitHub.com/owner/existing.git"),
                test_app("", "https://github.com/owner/new"),
                // Repeated within the batch: the first occurrence wins.
                test_app("", "https://github.com/owner/new/"),
                test_app("", "https://github.com/owner/other"),
            ])
            .unwrap();

        let added_urls: Vec<&str> = addition
            .added
            .iter()
            .map(|app| app.source_url.as_str())
            .collect();
        assert_eq!(
            added_urls,
            [
                "https://github.com/owner/new",
                "https://github.com/owner/other"
            ]
        );
        assert!(addition.added.iter().all(|app| !app.id.is_empty()));
        assert_ne!(addition.added[0].id, addition.added[1].id);
        let duplicate_urls: Vec<&str> = addition
            .duplicates
            .iter()
            .map(|app| app.source_url.as_str())
            .collect();
        assert_eq!(
            duplicate_urls,
            [
                "https://GitHub.com/owner/existing.git",
                "https://github.com/owner/new/"
            ]
        );

        // The additions went to disk in one go, after the existing entry.
        let reloaded = Storage::load_from_path(file_path).unwrap();
        let ids: Vec<String> = reloaded
            .get_all_apps()
            .unwrap()
            .into_iter()
            .map(|app| app.id)
            .collect();
        assert_eq!(
            ids,
            [
                "existing".to_string(),
                addition.added[0].id.clone(),
                addition.added[1].id.clone()
            ]
        );
    }

    #[test]
    fn batch_add_keeps_ids_unique() {
        let mut data = AppData::default();
        data.apps
            .push(test_app("taken", "https://github.com/owner/existing"));
        let temp_dir = TestDir::new();
        let storage = Storage {
            file_path: temp_dir.path().join("apps.json"),
            data: Mutex::new(data),
        };

        let addition = storage
            .add_apps(vec![
                // Collides with the stored entry's id.
                test_app("taken", "https://github.com/owner/one"),
                // Collides with the entry just above, within the batch.
                test_app("taken", "https://github.com/owner/two"),
                // A free id is kept as given.
                test_app("free", "https://github.com/owner/three"),
            ])
            .unwrap();

        let mut ids: Vec<String> = storage
            .get_all_apps()
            .unwrap()
            .into_iter()
            .map(|app| app.id)
            .collect();
        assert_eq!(ids.len(), 4);
        assert!(ids.contains(&"taken".to_string()));
        assert!(ids.contains(&"free".to_string()));
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 4, "ids were not unique");
        assert_eq!(addition.added[2].id, "free");
        assert_ne!(addition.added[0].id, "taken");
        assert_ne!(addition.added[1].id, addition.added[0].id);
    }

    #[test]
    fn batch_add_with_nothing_new_leaves_the_file_alone() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        let mut data = AppData {
            self_entry_seeded: true,
            ..AppData::default()
        };
        data.apps
            .push(test_app("existing", "https://github.com/owner/existing"));
        let original = serde_json::to_vec(&data).unwrap();
        fs::write(&file_path, &original).unwrap();
        let storage = Storage::load_from_path(file_path.clone()).unwrap();

        let addition = storage
            .add_apps(vec![test_app("", "https://github.com/owner/existing")])
            .unwrap();

        assert!(addition.added.is_empty());
        assert_eq!(addition.duplicates.len(), 1);
        assert_eq!(fs::read(&file_path).unwrap(), original);
    }

    #[test]
    fn failed_batch_add_does_not_change_memory() {
        let (storage, _temp_dir) = failing_storage(AppData::default());

        let error = storage
            .add_apps(vec![
                test_app("", "https://github.com/owner/one"),
                test_app("", "https://github.com/owner/two"),
            ])
            .unwrap_err()
            .to_string();

        assert_eq!(error, "Failed to write temp file");
        assert!(storage.get_all_apps().unwrap().is_empty());
    }

    #[test]
    fn failed_update_does_not_change_memory() {
        let mut data = AppData::default();
        data.apps
            .push(test_app("existing", "https://github.com/owner/existing"));
        let (storage, _temp_dir) = failing_storage(data);
        let mut updated = storage.get_app("existing").unwrap().unwrap();
        updated.name = "Changed".to_string();

        let error = storage.update_app(updated).unwrap_err().to_string();

        assert_eq!(error, "Failed to write temp file");
        assert_eq!(
            storage.get_app("existing").unwrap().unwrap().name,
            "existing"
        );
    }

    #[test]
    fn failed_remove_does_not_change_memory() {
        let mut data = AppData::default();
        data.apps
            .push(test_app("existing", "https://github.com/owner/existing"));
        let (storage, _temp_dir) = failing_storage(data);

        let error = storage.remove_app("existing").unwrap_err().to_string();

        assert_eq!(error, "Failed to write temp file");
        assert!(storage.get_app("existing").unwrap().is_some());
    }

    #[test]
    fn failed_check_result_does_not_change_memory() {
        let mut data = AppData::default();
        data.apps
            .push(test_app("existing", "https://github.com/owner/existing"));
        let (storage, _temp_dir) = failing_storage(data);
        let snapshot = storage.get_app("existing").unwrap().unwrap();

        let error = storage
            .apply_check_result(&snapshot, succeeded_update("2.0.0"))
            .unwrap_err()
            .to_string();

        assert_eq!(error, "Failed to write temp file");
        let stored = storage.get_app("existing").unwrap().unwrap();
        assert_eq!(stored.current_version, None);
        assert_eq!(stored.latest_version, None);
        assert_eq!(stored.last_checked, None);
        assert_eq!(stored.last_check_attempt, None);
    }

    #[test]
    fn failed_download_record_does_not_change_memory() {
        let mut data = AppData::default();
        data.apps
            .push(test_app("existing", "https://github.com/owner/existing"));
        let (storage, _temp_dir) = failing_storage(data);
        let snapshot = storage.get_app("existing").unwrap().unwrap();

        let error = storage
            .apply_download(&snapshot, finished_download(), LOOKED_UP_AT.to_string())
            .unwrap_err()
            .to_string();

        assert_eq!(error, "Failed to write temp file");
        let stored = storage.get_app("existing").unwrap().unwrap();
        assert_eq!(stored.downloaded, None);
        assert_eq!(stored.latest_version, None);
        assert_eq!(stored.last_checked, None);
        assert_eq!(stored.last_check_attempt, None);
    }

    #[test]
    fn failed_settings_update_does_not_change_memory() {
        let mut data = AppData::default();
        data.settings.github_token = Some("old-token".to_string());
        let (storage, _temp_dir) = failing_storage(data);
        let settings = Settings {
            github_token: Some("new-token".to_string()),
            gitlab_token: Some("new-gitlab-token".to_string()),
        };

        let error = storage.update_settings(settings).unwrap_err().to_string();

        assert_eq!(error, "Failed to write temp file");
        let settings = storage.get_settings().unwrap();
        assert_eq!(settings.github_token.as_deref(), Some("old-token"));
        assert_eq!(settings.gitlab_token, None);
    }

    #[test]
    fn loads_older_data_with_missing_non_identity_fields() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        fs::write(
            &file_path,
            r#"{
                "apps": [{
                    "id": "legacy-id",
                    "name": "Legacy App",
                    "source_type": "github",
                    "source_url": "https://github.com/owner/legacy"
                }],
                "settings": { "github_token": "legacy-token" }
            }"#,
        )
        .unwrap();

        let storage = Storage::load_from_path(file_path).unwrap();

        let legacy = storage.get_app("legacy-id").unwrap().unwrap();
        assert_eq!(legacy.name, "Legacy App");
        assert_eq!(legacy.source_url, "https://github.com/owner/legacy");
        assert_eq!(legacy.current_version, None);
        assert_eq!(legacy.latest_version, None);
        assert_eq!(legacy.install_path, None);
        assert_eq!(legacy.last_checked, None);
        assert_eq!(legacy.access_token, None);
        let settings = storage.get_settings().unwrap();
        assert_eq!(settings.github_token.as_deref(), Some("legacy-token"));
        assert_eq!(settings.gitlab_token, None);
    }

    #[test]
    fn a_stored_address_without_https_gets_it() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        let mut data = AppData::default();
        data.apps.push(test_app("typed", "github.com/owner/typed"));
        fs::write(&file_path, serde_json::to_vec(&data).unwrap()).unwrap();

        let storage = Storage::load_from_path(file_path).unwrap();

        let app = storage.get_app("typed").unwrap().unwrap();
        assert_eq!(app.source_url, "https://github.com/owner/typed");
    }

    #[test]
    fn malformed_json_is_backed_up_before_recovery() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        let malformed = b"{ not valid json";
        fs::write(&file_path, malformed).unwrap();
        #[cfg(unix)]
        set_mode(&file_path, 0o666);

        let storage = Storage::load_from_path(file_path.clone()).unwrap();

        let backup_path = temp_dir.path().join("apps.json.corrupt-backup");
        assert_eq!(fs::read(&backup_path).unwrap(), malformed);
        // The file is tightened before it is read, so the hard link that
        // preserves it inherits owner-only permissions rather than the 0666 it
        // was found with.
        #[cfg(unix)]
        {
            assert_eq!(mode(&backup_path), PRIVATE_FILE_MODE);
            assert_eq!(mode(&file_path), PRIVATE_FILE_MODE);
        }
        assert!(storage
            .get_all_apps()
            .unwrap()
            .iter()
            .any(crate::updates::is_self_app));
        // The recovered file has to be loadable in its own right, or the next
        // launch backs it up all over again.
        serde_json::from_slice::<AppData>(&fs::read(file_path).unwrap()).unwrap();
    }

    #[test]
    fn corrupt_backups_do_not_collide() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        fs::write(&file_path, b"first malformed file").unwrap();
        Storage::load_from_path(file_path.clone()).unwrap();

        fs::write(&file_path, b"second malformed file").unwrap();
        Storage::load_from_path(file_path).unwrap();

        assert_eq!(
            fs::read(temp_dir.path().join("apps.json.corrupt-backup")).unwrap(),
            b"first malformed file"
        );
        assert_eq!(
            fs::read(temp_dir.path().join("apps.json.corrupt-backup.1")).unwrap(),
            b"second malformed file"
        );
    }

    #[test]
    fn valid_data_loads_without_rewriting_or_backup() {
        let temp_dir = TestDir::new();
        let file_path = temp_dir.path().join("apps.json");
        let valid = r#"{"apps":[{"id":"valid-id","name":"Valid App","source_type":"github","source_url":"https://github.com/owner/valid","current_version":"1.0.0","latest_version":null,"install_path":"/Applications/Valid.app","last_checked":null}],"settings":{"github_token":null,"gitlab_token":null},"self_entry_seeded":true}"#;
        fs::write(&file_path, valid).unwrap();

        let storage = Storage::load_from_path(file_path.clone()).unwrap();

        assert_eq!(storage.get_all_apps().unwrap().len(), 1);
        assert_eq!(
            storage.get_app("valid-id").unwrap().unwrap().name,
            "Valid App"
        );
        assert_eq!(fs::read_to_string(&file_path).unwrap(), valid);
        assert!(!temp_dir.path().join("apps.json.corrupt-backup").exists());
    }

    #[test]
    fn loads_a_data_file_written_before_forgejo_support() {
        // The credential fields were added to `App` after these files were
        // written, so an upgrade must not fail to parse its own apps.json.
        let stored = r#"{
            "apps": [
                {
                    "id": "abc",
                    "name": "Obtainintosh",
                    "source_type": "github",
                    "source_url": "https://github.com/L-K-M/Obtainintosh",
                    "current_version": "1.2.1",
                    "latest_version": null,
                    "install_path": null,
                    "last_checked": null
                }
            ],
            "settings": {"github_token": null, "gitlab_token": null},
            "self_entry_seeded": true
        }"#;

        let data: AppData = serde_json::from_str(stored).unwrap();
        assert_eq!(data.apps.len(), 1);
        assert!(data.apps[0].username.is_none());
        assert!(data.apps[0].access_token.is_none());
    }

    #[test]
    fn app_debug_output_redacts_the_application_key() {
        let mut app = crate::updates::self_app_entry();
        app.username = Some("alice".to_string());
        app.access_token = Some("key123".to_string());

        let rendered = format!("{:?}", app);
        assert!(!rendered.contains("key123"), "leaked the key: {rendered}");
        assert!(rendered.contains(crate::models::REDACTED), "{rendered}");
        assert!(rendered.contains("alice"), "{rendered}");
    }

    #[test]
    fn seeds_self_entry_into_fresh_data() {
        let mut data = AppData::default();
        assert!(seed_self_entry(&mut data));
        assert_eq!(data.apps.len(), 1);
        assert_eq!(data.apps[0].name, "Obtainintosh");
        assert_eq!(data.apps[0].source_url, crate::updates::self_repo_url());
        assert!(data.self_entry_seeded);
    }

    #[test]
    fn seeding_runs_once_so_removal_sticks() {
        let mut data = AppData::default();
        seed_self_entry(&mut data);
        data.apps.clear(); // the user removes the entry
        assert!(!seed_self_entry(&mut data)); // later launches leave it removed
        assert!(data.apps.is_empty());
    }

    #[test]
    fn does_not_duplicate_a_manually_added_self_entry() {
        // Same repo, different spellings: matching is case-insensitive and
        // ignores a trailing slash or `.git`, like Storage::add_app's dedupe.
        // Derived from self_repo_url() so these keep exercising the match
        // paths if OWNER/REPO ever change.
        let variants = [
            format!("{}/", crate::updates::self_repo_url().to_uppercase()),
            format!("{}.git", crate::updates::self_repo_url()),
        ];
        for source_url in variants {
            let mut data = AppData::default();
            data.apps.push(App {
                id: "existing".to_string(),
                name: "Obtainintosh (mine)".to_string(),
                source_type: SourceType::GitHub,
                source_url: source_url.clone(),
                asset_filter: None,
                current_version: None,
                latest_version: None,
                install_path: None,
                last_checked: None,
                last_check_attempt: None,
                downloaded: None,
                username: None,
                access_token: None,
            });
            assert!(seed_self_entry(&mut data)); // still marks the file as seeded
            assert_eq!(data.apps.len(), 1, "duplicated for {}", source_url);
            assert_eq!(data.apps[0].id, "existing");
            assert!(data.self_entry_seeded);
        }
    }

    fn succeeded_update(latest: &str) -> CheckOwnedUpdate {
        CheckOwnedUpdate {
            current_version: Some("1.0.0".to_string()),
            install_path: Some("/Applications/Existing.app".to_string()),
            latest_version: Some(latest.to_string()),
            attempt: CheckAttempt::succeeded("2026-08-06T00:00:00Z".to_string()),
        }
    }

    fn failed_update() -> CheckOwnedUpdate {
        CheckOwnedUpdate {
            current_version: Some("1.0.0".to_string()),
            install_path: Some("/Applications/Existing.app".to_string()),
            latest_version: None,
            attempt: CheckAttempt::unsuccessful(
                "2026-08-06T00:00:00Z".to_string(),
                CheckAttemptState::Failed,
                "the network went away",
            ),
        }
    }

    fn storage_with_one_app() -> (Storage, TestDir, App) {
        let temp_dir = TestDir::new();
        let app = test_app("existing", "https://github.com/owner/existing");
        let mut data = AppData::default();
        data.apps.push(app.clone());
        let storage = Storage {
            file_path: temp_dir.path().join("apps.json"),
            data: Mutex::new(data),
        };
        (storage, temp_dir, app)
    }

    #[test]
    fn a_successful_check_records_its_version_and_timestamp() {
        let (storage, _temp, snapshot) = storage_with_one_app();

        let applied = storage
            .apply_check_result(&snapshot, succeeded_update("2.0.0"))
            .unwrap();

        assert_eq!(applied, PendingResultApplication::Applied);
        let stored = storage.get_app("existing").unwrap().unwrap();
        assert_eq!(stored.latest_version.as_deref(), Some("2.0.0"));
        assert_eq!(stored.last_checked.as_deref(), Some("2026-08-06T00:00:00Z"));
        assert_eq!(
            stored.last_check_attempt.unwrap().state,
            CheckAttemptState::Succeeded
        );
    }

    #[test]
    fn a_failed_check_keeps_the_last_known_version_and_marks_it_stale() {
        let (storage, _temp, snapshot) = storage_with_one_app();
        storage
            .apply_check_result(&snapshot, succeeded_update("2.0.0"))
            .unwrap();
        let snapshot = storage.get_app("existing").unwrap().unwrap();

        storage
            .apply_check_result(&snapshot, failed_update())
            .unwrap();

        let stored = storage.get_app("existing").unwrap().unwrap();
        // The figure the user can still act on survives; only the attempt
        // records that it is no longer fresh.
        assert_eq!(stored.latest_version.as_deref(), Some("2.0.0"));
        assert_eq!(stored.last_checked.as_deref(), Some("2026-08-06T00:00:00Z"));
        let attempt = stored.last_check_attempt.unwrap();
        assert_eq!(attempt.state, CheckAttemptState::Failed);
        assert_eq!(attempt.message.as_deref(), Some("the network went away"));
    }

    #[test]
    fn a_result_for_a_removed_app_is_not_written_back() {
        let (storage, _temp, snapshot) = storage_with_one_app();
        storage.remove_app("existing").unwrap();

        let applied = storage
            .apply_check_result(&snapshot, succeeded_update("2.0.0"))
            .unwrap();

        assert_eq!(applied, PendingResultApplication::AppRemoved);
        assert!(storage.get_app("existing").unwrap().is_none());
    }

    #[test]
    fn a_result_does_not_overwrite_an_edit_made_while_it_ran() {
        let (storage, _temp, snapshot) = storage_with_one_app();
        let mut renamed = snapshot.clone();
        renamed.name = "Renamed".to_string();
        storage.update_app(renamed).unwrap();

        let applied = storage
            .apply_check_result(&snapshot, succeeded_update("2.0.0"))
            .unwrap();

        assert_eq!(applied, PendingResultApplication::DependenciesChanged);
        let stored = storage.get_app("existing").unwrap().unwrap();
        assert_eq!(stored.name, "Renamed");
        assert_eq!(stored.latest_version, None);
    }

    #[test]
    fn an_older_result_loses_to_one_that_already_landed() {
        let (storage, _temp, snapshot) = storage_with_one_app();
        storage
            .apply_check_result(&snapshot, succeeded_update("3.0.0"))
            .unwrap();

        // The stale snapshot still has no latest_version, so its result is
        // recognised as the older one and discarded.
        let applied = storage
            .apply_check_result(&snapshot, succeeded_update("2.0.0"))
            .unwrap();

        assert_eq!(applied, PendingResultApplication::DependenciesChanged);
        assert_eq!(
            storage
                .get_app("existing")
                .unwrap()
                .unwrap()
                .latest_version
                .as_deref(),
            Some("3.0.0")
        );
    }

    #[test]
    fn a_result_for_another_program_of_the_repository_is_not_written_back() {
        let (storage, _temp, snapshot) = storage_with_one_app();
        let mut refiltered = snapshot.clone();
        refiltered.asset_filter = Some("seance".to_string());
        storage.update_app(refiltered).unwrap();

        let applied = storage
            .apply_check_result(&snapshot, succeeded_update("2.0.0"))
            .unwrap();

        assert_eq!(applied, PendingResultApplication::DependenciesChanged);
        let stored = storage.get_app("existing").unwrap().unwrap();
        assert_eq!(stored.latest_version, None);
    }

    /// A lookup of the download's release after the checks above, and one
    /// before them.
    const LOOKED_UP_AT: &str = "2026-08-07T00:00:00Z";
    const LOOKED_UP_BEFORE_CHECK: &str = "2026-08-05T00:00:00Z";

    fn finished_download() -> DownloadedRelease {
        DownloadedRelease {
            version: "2.0.0".to_string(),
            path: "/tmp/obtainintosh-downloads/existing/2.0.0/App.dmg".to_string(),
        }
    }

    #[test]
    fn installation_refreshes_only_local_state_and_rejects_a_stale_check() {
        let (storage, _temp, snapshot) = storage_with_one_app();
        storage
            .apply_download(&snapshot, finished_download(), LOOKED_UP_AT.into())
            .unwrap();
        let snapshot = storage.get_app("existing").unwrap().unwrap();
        let installed = crate::installer::InstalledProgram {
            version: Some("2.0".into()),
            location: "deb:tool".into(),
        };
        storage.apply_install(&snapshot, installed.clone()).unwrap();
        let applied = storage
            .apply_check_result(&snapshot, succeeded_update("3.0.0"))
            .unwrap();
        assert_eq!(applied, PendingResultApplication::DependenciesChanged);
        let stored = storage.get_app("existing").unwrap().unwrap();
        assert_eq!(stored.current_version, installed.version);
        assert_eq!(stored.install_path.as_deref(), Some("deb:tool"));
        assert_eq!(stored.latest_version, snapshot.latest_version);
        assert_eq!(stored.last_check_attempt, snapshot.last_check_attempt);
        assert_eq!(stored.downloaded, snapshot.downloaded);

        let mut renamed = snapshot.clone();
        renamed.name = "Other".into();
        storage.update_app(renamed.clone()).unwrap();
        storage.apply_install(&snapshot, installed).unwrap();
        assert_eq!(
            storage.get_app("existing").unwrap().unwrap().install_path,
            renamed.install_path
        );
    }

    #[test]
    fn a_finished_download_records_its_file_and_the_version_it_found() {
        let (storage, _temp, snapshot) = storage_with_one_app();
        storage
            .apply_check_result(&snapshot, failed_update())
            .unwrap();
        let snapshot = storage.get_app("existing").unwrap().unwrap();

        let applied = storage
            .apply_download(&snapshot, finished_download(), LOOKED_UP_AT.to_string())
            .unwrap();

        assert_eq!(applied, PendingResultApplication::Applied);
        let stored = storage.get_app("existing").unwrap().unwrap();
        assert_eq!(stored.downloaded, Some(finished_download()));
        assert_eq!(stored.latest_version.as_deref(), Some("2.0.0"));
        assert_eq!(stored.last_checked.as_deref(), Some(LOOKED_UP_AT));
        // The failure was older than this lookup, which worked.
        assert_eq!(
            stored.last_check_attempt,
            Some(CheckAttempt::succeeded(LOOKED_UP_AT.to_string()))
        );
    }

    #[test]
    fn a_finished_download_keeps_an_edit_made_while_it_ran() {
        let (storage, _temp, snapshot) = storage_with_one_app();
        let mut edited = snapshot.clone();
        edited.name = "Renamed".to_string();
        // The same repository, written differently.
        edited.source_url = "https://www.github.com/Owner/Existing.git".to_string();
        edited.current_version = Some("1.5.0".to_string());
        edited.install_path = Some("/Applications/Renamed.app".to_string());
        edited.username = Some("someone".to_string());
        edited.access_token = Some("new-key".to_string());
        storage.update_app(edited.clone()).unwrap();

        let applied = storage
            .apply_download(&snapshot, finished_download(), LOOKED_UP_AT.to_string())
            .unwrap();

        assert_eq!(applied, PendingResultApplication::Applied);
        let stored = storage.get_app("existing").unwrap().unwrap();
        assert_eq!(stored.name, edited.name);
        assert_eq!(stored.source_url, edited.source_url);
        assert_eq!(stored.current_version, edited.current_version);
        assert_eq!(stored.install_path, edited.install_path);
        assert_eq!(stored.username, edited.username);
        assert_eq!(stored.access_token, edited.access_token);
        assert_eq!(stored.downloaded, Some(finished_download()));
    }

    #[test]
    fn a_finished_download_does_not_undo_a_later_check() {
        let (storage, _temp, snapshot) = storage_with_one_app();
        storage
            .apply_check_result(&snapshot, succeeded_update("3.0.0"))
            .unwrap();
        let checked = storage.get_app("existing").unwrap().unwrap();

        storage
            .apply_download(
                &snapshot,
                finished_download(),
                LOOKED_UP_BEFORE_CHECK.to_string(),
            )
            .unwrap();

        let stored = storage.get_app("existing").unwrap().unwrap();
        assert_eq!(stored.latest_version.as_deref(), Some("3.0.0"));
        assert_eq!(stored.last_checked, checked.last_checked);
        assert_eq!(stored.last_check_attempt, checked.last_check_attempt);
        assert_eq!(stored.current_version, checked.current_version);
        // The file is there all the same.
        assert_eq!(stored.downloaded, Some(finished_download()));
    }

    #[test]
    fn a_finished_download_does_not_hide_a_later_failure() {
        let (storage, _temp, snapshot) = storage_with_one_app();
        storage
            .apply_check_result(&snapshot, failed_update())
            .unwrap();
        let checked = storage.get_app("existing").unwrap().unwrap();

        storage
            .apply_download(
                &snapshot,
                finished_download(),
                LOOKED_UP_BEFORE_CHECK.to_string(),
            )
            .unwrap();

        let stored = storage.get_app("existing").unwrap().unwrap();
        assert_eq!(stored.last_check_attempt, checked.last_check_attempt);
        // The failed check did not learn a version, the download did.
        assert_eq!(stored.latest_version.as_deref(), Some("2.0.0"));
        assert_eq!(stored.last_checked.as_deref(), Some(LOOKED_UP_BEFORE_CHECK));
        assert_eq!(stored.downloaded, Some(finished_download()));
    }

    #[test]
    fn a_finished_download_is_not_recorded_for_another_source() {
        let (_, _temp, snapshot) = storage_with_one_app();
        let mut other_repository = snapshot.clone();
        other_repository.source_url = "https://github.com/owner/other".to_string();
        let mut other_program = snapshot.clone();
        other_program.asset_filter = Some("seance".to_string());

        for edited in [other_repository, other_program] {
            let (storage, _temp, snapshot) = storage_with_one_app();
            storage.update_app(edited.clone()).unwrap();

            let applied = storage
                .apply_download(&snapshot, finished_download(), LOOKED_UP_AT.to_string())
                .unwrap();

            assert_eq!(applied, PendingResultApplication::DependenciesChanged);
            let stored = storage.get_app("existing").unwrap().unwrap();
            assert_eq!(stored.source_url, edited.source_url);
            assert_eq!(stored.asset_filter, edited.asset_filter);
            assert_eq!(stored.latest_version, None);
            assert_eq!(stored.downloaded, None);
        }
    }

    #[test]
    fn a_finished_download_does_not_bring_back_a_removed_program() {
        let (storage, _temp, snapshot) = storage_with_one_app();
        storage.remove_app("existing").unwrap();

        let applied = storage
            .apply_download(&snapshot, finished_download(), LOOKED_UP_AT.to_string())
            .unwrap();

        assert_eq!(applied, PendingResultApplication::AppRemoved);
        assert!(storage.get_app("existing").unwrap().is_none());
    }

    fn hauntware_app(id: &str, program: Option<&str>) -> App {
        let mut app = test_app(id, "https://github.com/L-K-M/Hauntware");
        app.asset_filter = program.map(str::to_string);
        app
    }

    fn storage_with(apps: Vec<App>) -> (Storage, TestDir) {
        let temp_dir = TestDir::new();
        let storage = Storage {
            file_path: temp_dir.path().join("apps.json"),
            data: Mutex::new(AppData {
                apps,
                ..AppData::default()
            }),
        };
        (storage, temp_dir)
    }

    #[test]
    fn each_program_of_a_repository_is_tracked_once() {
        let (storage, _temp) = storage_with(Vec::new());

        for program in [Some("seance"), Some("planchette"), None] {
            storage.add_app(hauntware_app("", program)).unwrap();
        }
        let duplicate = storage
            .add_app(hauntware_app("", Some("seance")))
            .unwrap_err()
            .to_string();
        let unfiltered = storage
            .add_app(hauntware_app("", None))
            .unwrap_err()
            .to_string();

        assert_eq!(storage.get_all_apps().unwrap().len(), 3);
        assert_eq!(
            duplicate,
            "\"seance\" from this repository is already being tracked"
        );
        assert_eq!(unfiltered, "This repository is already being tracked");
    }

    #[test]
    fn a_repository_is_tracked_once_however_its_address_is_written() {
        let (storage, _temp) =
            storage_with(vec![test_app("first", "https://github.com/owner/repo")]);

        for spelling in [
            "github.com/owner/repo",
            "https://github.com/owner/repo/releases",
        ] {
            let error = storage
                .add_app(test_app("", spelling))
                .expect_err(spelling)
                .to_string();
            assert_eq!(error, "This repository is already being tracked");
        }
    }

    #[test]
    fn an_edit_cannot_make_an_entry_track_what_another_one_does() {
        let (storage, _temp) = storage_with(vec![
            hauntware_app("seance", Some("seance")),
            hauntware_app("planchette", Some("planchette")),
        ]);

        let mut retargeted = hauntware_app("planchette", Some("seance"));
        let error = storage
            .update_app(retargeted.clone())
            .unwrap_err()
            .to_string();

        assert_eq!(
            error,
            "\"seance\" from this repository is already being tracked"
        );
        let stored = storage.get_app("planchette").unwrap().unwrap();
        assert_eq!(stored.asset_filter.as_deref(), Some("planchette"));

        retargeted.asset_filter = Some("poltergeist".to_string());
        storage.update_app(retargeted).unwrap();
    }

    #[test]
    fn entries_that_already_collide_stay_editable() {
        // Edits were not checked before, so a data file can hold two entries
        // for the same repository already.
        let (storage, _temp) = storage_with(vec![
            test_app("first", "https://github.com/owner/same"),
            test_app("second", "https://github.com/owner/same"),
        ]);

        let mut renamed = storage.get_app("second").unwrap().unwrap();
        renamed.name = "Renamed".to_string();
        storage.update_app(renamed).unwrap();

        let stored = storage.get_app("second").unwrap().unwrap();
        assert_eq!(stored.name, "Renamed");
    }

    #[test]
    fn hand_edited_filters_are_compared_in_canonical_form() {
        let (storage, _temp) = storage_with(vec![
            hauntware_app("capitalised", Some("Seance")),
            hauntware_app("blank", Some("")),
        ]);

        let duplicate = storage.add_app(hauntware_app("", Some("seance")));
        let unfiltered = storage.add_app(hauntware_app("", None));

        assert!(
            duplicate.is_err(),
            "\"Seance\" and \"seance\" are one program"
        );
        assert!(unfiltered.is_err(), "an empty filter is no filter");
    }
}
