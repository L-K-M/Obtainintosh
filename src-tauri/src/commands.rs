use crate::app_list::{self, RejectedEntry};
use crate::install_guide::InstallGuide;
use crate::linux_system::{in_flatpak, LinuxSystem, PackageFormat};
use crate::models::{
    bounded_check_message, App, CheckAttempt, CheckAttemptState, DownloadedRelease,
    ReleasePrograms, Settings, SourceType, SystemColors,
};
use crate::sources::{AssetFilter, DownloadAuth, ForgeCredentials, ForgejoAdapter, GitHubAdapter};
use crate::storage::{same_source_identity, CheckOwnedUpdate, PendingResultApplication, Storage};
use crate::system_colors;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tauri::{Emitter, State};
use tauri_plugin_dialog::{DialogExt, FileDialogBuilder, FilePath};

pub struct AppState {
    pub storage: Arc<Storage>,
    /// The download or installation currently using the download cache.
    pub active_download: Arc<Mutex<Option<String>>>,
}

/// How long a download may make no progress before it is abandoned. There is
/// deliberately no *total* timeout — a large asset on a slow link is fine — so
/// without this a server that accepts the connection and then goes silent
/// would hang the download forever.
const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How many release lookups may be in flight during a batch check. Bounded
/// rather than unlimited so a long list of tracked programs cannot open a
/// connection per app at once, or trip a forge's rate limiting.
const RELEASE_CHECK_CONCURRENCY: usize = 4;

/// What the platform's file browser is called in user-facing messages.
#[cfg(target_os = "macos")]
const FILE_MANAGER_NAME: &str = "Finder";
#[cfg(not(target_os = "macos"))]
const FILE_MANAGER_NAME: &str = "the file manager";

/// Serializes downloads and installs so a file cannot be replaced or
/// evicted while the package manager is reading it.
/// Released on drop, which covers the error and early-return paths too.
///
/// The limit is global rather than per-app because the frontend has exactly one
/// progress dialog, fed by a single `downloadProgress` value that each
/// `download-progress` event overwrites. Two concurrent downloads would
/// interleave in it, showing one app's byte count under the other's file name,
/// and the first to finish would close the dialog for both.
struct InFlightDownloadGuard {
    active_download: Arc<Mutex<Option<String>>>,
}

impl InFlightDownloadGuard {
    fn acquire(
        operation: &str,
        active_download: Arc<Mutex<Option<String>>>,
    ) -> Result<Self, String> {
        let mut active = lock_active_download(&active_download);
        if let Some(active_operation) = active.as_deref() {
            return Err(format!(
                "{active_operation} is already in progress. Wait for it to finish."
            ));
        }
        *active = Some(operation.to_string());
        drop(active);

        Ok(Self { active_download })
    }
}

impl Drop for InFlightDownloadGuard {
    fn drop(&mut self) {
        let mut active = lock_active_download(&self.active_download);
        active.take();
    }
}

/// A panic while the slot was held would otherwise poison it and refuse every
/// later download. The tracked value is just a description of what is running,
/// so recovering the last known state is safe.
fn lock_active_download(active_download: &Mutex<Option<String>>) -> MutexGuard<'_, Option<String>> {
    active_download.lock().unwrap_or_else(|poisoned| {
        log::warn!("Active download state was poisoned; recovering its last known state");
        let guard = poisoned.into_inner();
        active_download.clear_poison();
        guard
    })
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadProgress {
    app_id: String,
    file_name: String,
    downloaded: u64,
    total: Option<u64>,
    done: bool,
}

/// Progress of a batch update check, for the frontend's modal progress
/// dialog. `position - 1` apps are finished when the event arrives, so a
/// progress bar driven by that count never overstates completion — the
/// invariant holds with several checks in flight because `position` is derived
/// from how many have actually completed, not how many have been started.
/// `app_name` is an app still outstanding, so the dialog names something that
/// really is being worked on.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckProgress {
    position: usize,
    total: usize,
    app_name: String,
    done: bool,
}

/// What the frontend is told about one app's check. `Skipped` covers a result
/// that could not be applied because the app moved out from under it.
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckOutcomeState {
    Succeeded,
    Failed,
    Unsupported,
    Skipped,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckOutcome {
    app_id: String,
    app_name: String,
    state: CheckOutcomeState,
    message: Option<String>,
}

fn check_outcome(app: &App, state: CheckOutcomeState, message: Option<String>) -> CheckOutcome {
    CheckOutcome {
        app_id: app.id.clone(),
        app_name: app.name.clone(),
        state,
        message,
    }
}

/// What to report when the result of a check could not be saved. If the check
/// itself had failed, that comes first. `failure` is a bounded message, and so
/// is the rest, so neither can push the other out.
fn unsaved_check_message(failure: Option<&str>, error: &anyhow::Error) -> String {
    let unsaved = bounded_check_message(&format!("Could not save the update check: {error}"));
    match failure {
        Some(failure) => {
            // Takes one period only, so the dots of a shortened message stay.
            let failure = failure.strip_suffix('.').unwrap_or(failure);
            format!("{failure}. {unsaved}")
        }
        None => unsaved,
    }
}

fn skipped_check_outcome(app: &App, application: PendingResultApplication) -> CheckOutcome {
    let message = match application {
        PendingResultApplication::AppRemoved => {
            "The program was removed while its update check was running"
        }
        PendingResultApplication::DependenciesChanged => {
            "The program changed while its update check was running, so the result was discarded"
        }
        PendingResultApplication::Applied => unreachable!("applied results are not skipped"),
    };
    check_outcome(app, CheckOutcomeState::Skipped, Some(message.to_string()))
}

#[tauri::command]
pub async fn get_all_apps(state: State<'_, AppState>) -> Result<Vec<App>, String> {
    let mut apps = state.storage.get_all_apps().map_err(|e| e.to_string())?;

    // The download cache lives in the system's temporary directory, which the
    // OS clears on its own schedule — usually a reboot — so a `downloaded`
    // record must be re-verified against the disk whenever the list is read,
    // or the UI would keep offering to reveal a file that is no longer there.
    let vanished: Vec<String> = apps
        .iter()
        .filter(|app| {
            app.downloaded
                .as_ref()
                .is_some_and(|downloaded| !Path::new(&downloaded.path).is_file())
        })
        .map(|app| app.id.clone())
        .collect();
    if !vanished.is_empty() {
        // Best-effort: failing to persist this bookkeeping must not fail the
        // whole app-list load — the stale records are simply re-checked and
        // re-cleared on the next successful load.
        if let Err(e) = state.storage.forget_downloads(&vanished) {
            log::warn!("Failed to clear vanished download records: {e}");
        }
        for app in apps.iter_mut() {
            if vanished.contains(&app.id) {
                app.downloaded = None;
            }
        }
    }
    Ok(apps)
}

/// The forge a URL belongs to: the type the user picked in the dialog, or a
/// guess from the URL when they left it on "Detect automatically". A private
/// Forgejo instance can be at any host, so detection alone can't be relied on.
/// When the forge can't read a repository from the URL, that is an error here,
/// where the user can correct it, and not only in every later check.
fn resolve_source_type(source_type: Option<SourceType>, url: &str) -> Result<SourceType, String> {
    let source_type = source_type
        .or_else(|| crate::sources::detect_source_type(url))
        .ok_or_else(|| {
            "Unsupported source URL. Pick the source type (for example Forgejo) if the \
             URL is not a github.com repository."
                .to_string()
        })?;
    crate::sources::validate_repo_url(source_type, url).map_err(|error| error.to_string())?;
    Ok(source_type)
}

/// Credentials the dialog sent, kept only for a forge that authenticates with
/// them. The dialog already blanks the fields for the other source types, but
/// enforcing it here too means a bug or a hand-made IPC call can't park an
/// application key in the plaintext data file against a source that would
/// never send it. Matched exhaustively on purpose: a new forge has to make
/// this decision rather than inherit one.
pub(crate) fn credentials_for(
    source_type: SourceType,
    username: Option<String>,
    access_token: Option<String>,
) -> ForgeCredentials {
    match source_type {
        SourceType::Forgejo => ForgeCredentials::new(username, access_token),
        SourceType::GitHub | SourceType::GitLab => ForgeCredentials::default(),
    }
}

/// The program an entry tracks, read back from its stored canonical form.
/// That always parses unless the data file was edited by hand, and then the
/// check reports it rather than quietly tracking another program.
fn stored_asset_filter(app: &App) -> Result<Option<AssetFilter>> {
    AssetFilter::parse(app.asset_filter.as_deref().unwrap_or(""))
        .map_err(|error| anyhow::anyhow!("The stored program filter is invalid: {error}"))
}

/// The format a program is installed in, for an update to stay with it. None
/// on macOS, where a program is an app bundle whatever it was released as.
fn installed_format(app: &App) -> Option<PackageFormat> {
    PackageFormat::from_location(app.install_path.as_deref()?)
}

/// What the Add/Edit Program dialog sends about a program: `SourceInput` in
/// the frontend. `Debug` is deliberately not derived — it carries an
/// application key.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceInput {
    #[serde(deserialize_with = "crate::sources::deserialize_with_https")]
    url: String,
    name: String,
    /// `None` leaves the forge to be detected from the URL.
    source_type: Option<SourceType>,
    username: Option<String>,
    access_token: Option<String>,
    /// The program of a multi-program release, as typed; blank for none.
    asset_filter: Option<String>,
}

#[tauri::command]
pub async fn add_app(input: SourceInput, state: State<'_, AppState>) -> Result<App, String> {
    let SourceInput {
        url,
        name,
        source_type,
        username,
        access_token,
        asset_filter,
    } = input;
    let source_type = resolve_source_type(source_type, &url)?;
    let credentials = credentials_for(source_type, username, access_token);
    let asset_filter = AssetFilter::canonicalize(asset_filter.as_deref().unwrap_or(""))?;

    // Check if app is already installed. Off the async runtime like every
    // other detection call: it reads directories and, on Linux, shells out to
    // the package manager, which would block a worker thread here.
    let (current_version, install_path) = detect_installed_app_off_runtime(name.clone()).await?;

    let app = App {
        id: String::new(),
        name,
        source_type,
        source_url: url,
        asset_filter,
        current_version,
        latest_version: None,
        install_path,
        last_checked: None,
        last_check_attempt: None,
        downloaded: None,
        username: credentials.username().map(str::to_string),
        access_token: credentials.token().map(str::to_string),
    };

    // Storage assigns the UUID, rejects a repository and program tracked
    // already, and returns the stored record
    state.storage.add_app(app).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn remove_app(id: String, state: State<'_, AppState>) -> Result<(), String> {
    state.storage.remove_app(&id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn update_app(
    id: String,
    input: SourceInput,
    state: State<'_, AppState>,
) -> Result<App, String> {
    edit_app(&state.storage, &id, &input, |app| async move {
        let detected = detect_apps_for_check(vec![app], false).await?;
        Ok(detected.into_iter().next().unwrap_or_default())
    })
    .await
}

/// Saves what the Edit Program dialog sent about a program. `detect_installed`
/// finds the installed version and location of the program an entry names.
async fn edit_app<F, Fut>(
    storage: &Storage,
    id: &str,
    input: &SourceInput,
    detect_installed: F,
) -> Result<App, String>
where
    F: FnOnce(App) -> Fut,
    Fut: std::future::Future<Output = Result<(Option<String>, Option<String>), String>>,
{
    let stored = stored_app(storage, id)?;
    let edited = edited_app(&stored, input)?;

    // An installed program is found by its name, so under another name it is
    // another program, or none. A font is found by its file, which only a
    // check learns.
    let is_font = stored
        .install_path
        .as_deref()
        .is_some_and(crate::installer::is_font_file);
    let installed = if edited.name == stored.name || is_font {
        None
    } else {
        Some(detect_installed(edited).await?)
    };

    // A check may have stored its result while the program was looked up, so
    // the edit goes to the record as it is now.
    let mut app = edited_app(&stored_app(storage, id)?, input)?;
    if let Some((current_version, install_path)) = installed {
        app.current_version = current_version;
        app.install_path = install_path;
    }

    storage.update_app(app.clone()).map_err(|e| e.to_string())?;
    Ok(app)
}

fn stored_app(storage: &Storage, id: &str) -> Result<App, String> {
    storage
        .get_app(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "App not found".to_string())
}

/// A record with the values of the Edit Program dialog.
fn edited_app(stored: &App, input: &SourceInput) -> Result<App, String> {
    let mut app = stored.clone();
    app.name = input.name.clone();
    app.source_url = input.url.clone();
    app.asset_filter = AssetFilter::canonicalize(input.asset_filter.as_deref().unwrap_or(""))?;
    // The dialog sends the source type it displayed; fall back to detection so
    // an edit that only changed the URL still re-detects it.
    app.source_type = resolve_source_type(input.source_type, &input.url)?;

    if !same_source_identity(stored, &app) {
        // Version info from the old source is meaningless for the new one —
        // and so is any file downloaded from it, or the outcome of its last
        // check, which would otherwise keep showing a failure the edit may
        // have just fixed. Another program of the same repository is another
        // source.
        app.latest_version = None;
        app.last_checked = None;
        app.last_check_attempt = None;
        app.downloaded = None;
    }

    // Credentials come from the dialog every time, so clearing a field there
    // clears the stored one too — as does retyping the app to a forge that
    // does not use them, which drops any key left over from the old type.
    let credentials = credentials_for(
        app.source_type,
        input.username.clone(),
        input.access_token.clone(),
    );
    app.username = credentials.username().map(str::to_string);
    app.access_token = credentials.token().map(str::to_string);
    Ok(app)
}

/// The programs the latest release of a repository offers this platform, for
/// the Add Program dialog to offer when there are several. Takes the dialog's
/// fields rather than an entry, because the program is not tracked yet; the
/// name and filter are not needed for the lookup.
#[tauri::command]
pub async fn list_release_programs(
    input: SourceInput,
    state: State<'_, AppState>,
) -> Result<ReleasePrograms, String> {
    let SourceInput {
        url,
        source_type,
        username,
        access_token,
        ..
    } = input;
    let source_type = resolve_source_type(source_type, &url)?;
    let programs = match source_type {
        SourceType::GitHub => {
            let settings = state.storage.get_settings().map_err(|e| e.to_string())?;
            GitHubAdapter::new(settings.github_token)
                .get_release_programs(&url)
                .await
        }
        SourceType::Forgejo => {
            ForgejoAdapter::new(credentials_for(source_type, username, access_token))
                .get_release_programs(&url)
                .await
        }
        SourceType::GitLab => return Err("GitLab support not yet implemented".to_string()),
    };
    programs.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn check_for_updates(
    app_id: Option<String>,
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<CheckOutcome>, String> {
    // Only a batch check pays for indexing the application directories; a
    // single-app check would scan them just to answer one question.
    let is_batch = app_id.is_none();
    let apps = if let Some(id) = app_id {
        vec![state
            .storage
            .get_app(&id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "App not found".to_string())?]
    } else {
        state.storage.get_all_apps().map_err(|e| e.to_string())?
    };

    let settings = state.storage.get_settings().map_err(|e| e.to_string())?;
    let total = apps.len();

    // Re-detect installed versions for every app in one pass, off the async
    // runtime. This walks the platform's application inventory (application
    // directories on macOS, the package database and AppImage directories on
    // Linux), which is blocking work: on the runtime it stalls the executor,
    // and once per app it re-reads the same sources N times.
    let detected = detect_apps_for_check(apps.clone(), is_batch).await?;
    let names: Arc<Vec<String>> = Arc::new(apps.iter().map(|app| app.name.clone()).collect());
    // The records as they were before the check ran. apply_check_result
    // compares against these, so a result cannot overwrite an edit the user
    // made while the network work was in flight.
    let snapshots = apps.clone();
    let pending: Vec<App> = apps
        .into_iter()
        .zip(detected)
        .map(|(mut app, (current_version, install_path))| {
            app.current_version = current_version;
            app.install_path = install_path;
            app
        })
        .collect();

    // Fire-and-forget: progress display must never fail a check.
    if total > 0 {
        let _ = app_handle.emit(
            "check-progress",
            CheckProgress {
                position: 1,
                total,
                app_name: names[0].clone(),
                done: false,
            },
        );
    }

    let github_token = settings.github_token;
    let finished = Arc::new(Mutex::new(vec![false; total]));
    let checked = collect_bounded_ordered(
        pending.iter().cloned().enumerate(),
        RELEASE_CHECK_CONCURRENCY,
        |(index, app)| {
            let adapter = GitHubAdapter::new(github_token.clone());
            let handle = app_handle.clone();
            let finished = Arc::clone(&finished);
            let names = Arc::clone(&names);
            async move {
                let result = async {
                    let filter = stored_asset_filter(&app)?;
                    let filter = filter.as_ref();
                    let installed = installed_format(&app);
                    match app.source_type {
                        SourceType::GitHub => {
                            adapter
                                .get_latest_release(&app.source_url, filter, installed)
                                .await
                        }
                        SourceType::Forgejo => {
                            ForgejoAdapter::new(forge_credentials(&app))
                                .get_latest_release(&app.source_url, filter, installed)
                                .await
                        }
                        SourceType::GitLab => {
                            Err(anyhow::anyhow!("GitLab support not yet implemented"))
                        }
                    }
                }
                .await;

                // Report against the count actually finished, so the dialog's
                // `position - 1` still means "this many are done" with several
                // checks in flight. The name is the earliest app still
                // outstanding, which is one genuinely being worked on.
                let (position, app_name) = {
                    let mut flags = finished.lock().unwrap_or_else(|e| e.into_inner());
                    flags[index] = true;
                    let done_count = flags.iter().filter(|done| **done).count();
                    let outstanding = flags.iter().position(|done| !*done);
                    let name = names[outstanding.unwrap_or(index)].clone();
                    ((done_count + 1).min(total), name)
                };
                let _ = handle.emit(
                    "check-progress",
                    CheckProgress {
                        position,
                        total,
                        app_name,
                        done: false,
                    },
                );

                (app, result)
            }
        },
    )
    .await;

    let font_lookups = checked
        .iter()
        .zip(&snapshots)
        .map(|(joined, snapshot)| match joined {
            Ok((_, Ok(release))) => crate::installer::is_font_file(&release.file_name)
                .then(|| FontLookup::Named(release.file_name.clone())),
            _ => snapshot
                .install_path
                .clone()
                .filter(|path| crate::installer::is_font_file(path))
                .map(FontLookup::LastFoundAt),
        })
        .collect();
    let installed_fonts = detect_fonts_for_check(font_lookups).await?;

    let mut outcomes = Vec::with_capacity(total);
    for ((joined, snapshot), installed_font) in
        checked.into_iter().zip(snapshots).zip(installed_fonts)
    {
        let (mut app, result) = match joined {
            Ok(checked) => checked,
            Err(error) => {
                // The task died rather than returning an error. Record that
                // against the app and carry on with the rest.
                log::error!("Update check task failed for {}: {error}", snapshot.name);
                (
                    snapshot.clone(),
                    Err(anyhow::anyhow!("Update check failed")),
                )
            }
        };

        if let Some((current_version, install_path)) = installed_font {
            app.current_version = current_version;
            app.install_path = install_path;
        }

        let failure_state = match app.source_type {
            SourceType::GitLab => CheckAttemptState::Unsupported,
            _ => CheckAttemptState::Failed,
        };
        let attempted_at = chrono::Utc::now().to_rfc3339();

        // The installed-version re-detection is fresh either way, so it is
        // persisted even when the release lookup failed. What a failure must
        // not do is move latest_version or last_checked — that is what makes a
        // stale figure distinguishable from a current one.
        let (update, outcome) = match result {
            Ok(release) => (
                CheckOwnedUpdate {
                    current_version: app.current_version.clone(),
                    install_path: app.install_path.clone(),
                    latest_version: Some(release.version),
                    attempt: CheckAttempt::succeeded(attempted_at),
                },
                (CheckOutcomeState::Succeeded, None),
            ),
            Err(error) => {
                log::error!("Failed to check updates for {}: {error:#}", app.name);
                let message = bounded_check_message(&error.to_string());
                let outcome_state = if failure_state == CheckAttemptState::Unsupported {
                    CheckOutcomeState::Unsupported
                } else {
                    CheckOutcomeState::Failed
                };
                (
                    CheckOwnedUpdate {
                        current_version: app.current_version.clone(),
                        install_path: app.install_path.clone(),
                        latest_version: None,
                        attempt: CheckAttempt::unsuccessful(attempted_at, failure_state, &message),
                    },
                    (outcome_state, Some(message)),
                )
            }
        };

        match state.storage.apply_check_result(&snapshot, update) {
            Ok(PendingResultApplication::Applied) => {
                outcomes.push(check_outcome(&app, outcome.0, outcome.1))
            }
            Ok(application) => outcomes.push(skipped_check_outcome(&app, application)),
            Err(error) => {
                log::error!("Failed to save update check for {}: {error:#}", app.name);
                outcomes.push(check_outcome(
                    &app,
                    CheckOutcomeState::Failed,
                    Some(unsaved_check_message(outcome.1.as_deref(), &error)),
                ));
            }
        }
    }

    let _ = app_handle.emit(
        "check-progress",
        CheckProgress {
            position: total,
            total,
            app_name: String::new(),
            done: true,
        },
    );

    Ok(outcomes)
}

#[tauri::command]
pub async fn get_settings(state: State<'_, AppState>) -> Result<Settings, String> {
    state.storage.get_settings().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn update_settings(settings: Settings, state: State<'_, AppState>) -> Result<(), String> {
    state
        .storage
        .update_settings(settings)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_system_colors() -> Result<SystemColors, String> {
    Ok(system_colors::get_system_colors())
}

/// The bundled third-party notices in the frontend Tauri embeds in the
/// binary; scripts/notices.sh writes them to the frontend's root.
const THIRD_PARTY_NOTICES: &str = "Third-Party-Notices.txt";
/// The first line scripts/third-party-notices.mjs writes.
const THIRD_PARTY_NOTICES_HEADER: &str = "Third-party notices for";

/// The third-party notices for the About dialog. They come from the embedded
/// frontend because the copy installed next to the app has a different path
/// in every package format (.app, .deb, AppImage, Flatpak). Async, so reading
/// the 2 MB text does not block the main thread.
#[tauri::command]
pub async fn get_third_party_notices(app: tauri::AppHandle) -> Result<String, String> {
    const MISSING: &str = "This build does not include its third-party notices.";
    let asset = app
        .asset_resolver()
        .get(THIRD_PARTY_NOTICES.to_string())
        .ok_or(MISSING)?;
    let text = String::from_utf8(asset.bytes)
        .map_err(|e| format!("The third-party notices are not valid UTF-8: {e}"))?;
    // Tauri answers a path it does not embed with index.html.
    if !text.starts_with(THIRD_PARTY_NOTICES_HEADER) {
        return Err(MISSING.to_string());
    }
    Ok(text)
}

/// What an export wrote, for the confirmation message.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSummary {
    file_name: String,
    count: usize,
}

/// What an import did with the file's entries. Everything the frontend needs
/// to word the outcome, with the entries that were turned away named so the
/// user can fix the file rather than guess.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSummary {
    file_name: String,
    added: usize,
    /// Entries whose repository was tracked already, left as they were.
    duplicates: usize,
    rejected: Vec<RejectedEntry>,
    /// Added Forgejo programs that came with a username but no application
    /// key — the export never writes keys, so a private instance needs its
    /// key entered again before its checks can succeed.
    missing_keys: usize,
}

/// Which way a native file dialog faces.
#[derive(Clone, Copy)]
enum FileDialogKind {
    Open,
    Save,
}

/// Shows a native file dialog and resolves to the chosen path, or `None` when
/// the user cancelled.
///
/// The dialog plugin runs the dialog on a thread of its own and calls back
/// when it closes; awaiting that through a channel keeps the runtime worker
/// free for as long as the dialog is open, where the plugin's `blocking_*`
/// variants would park it. The dialogs are shown on the Rust side on purpose:
/// the file is read or written only at a path the user just picked in a
/// native dialog, and no path ever crosses the IPC boundary from the webview.
async fn choose_file(
    builder: FileDialogBuilder<tauri::Wry>,
    kind: FileDialogKind,
) -> Result<Option<PathBuf>, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let deliver = move |chosen: Option<FilePath>| {
        // The receiver is only gone if the command was dropped meanwhile,
        // and then nobody is waiting for the answer.
        let _ = sender.send(chosen);
    };
    match kind {
        FileDialogKind::Open => builder.pick_file(deliver),
        FileDialogKind::Save => builder.save_file(deliver),
    }
    let chosen = receiver
        .await
        .map_err(|_| "The file dialog could not be opened".to_string())?;
    match chosen {
        None => Ok(None),
        Some(file) => file
            .into_path()
            .map(Some)
            .map_err(|error| format!("The chosen file has no usable path: {error}")),
    }
}

/// Exports the tracked programs to a file of the user's choosing. Resolves to
/// `None` when the save dialog is cancelled; the list is serialized before
/// the dialog opens so a serialization failure never asks for a path first.
#[tauri::command]
pub async fn export_app_list(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<ExportSummary>, String> {
    let apps = state.storage.get_all_apps().map_err(|e| e.to_string())?;
    if apps.is_empty() {
        return Err("There are no programs to export".to_string());
    }
    let contents = app_list::render(&apps).map_err(|e| e.to_string())?;

    let builder = app_handle
        .dialog()
        .file()
        .set_title("Export Program List")
        .add_filter(app_list::FILE_TYPE_LABEL, &[app_list::FILE_EXTENSION])
        .set_file_name(app_list::suggested_file_name(
            chrono::Local::now().date_naive(),
        ))
        .set_can_create_directories(true);
    let Some(chosen) = choose_file(builder, FileDialogKind::Save).await? else {
        return Ok(None);
    };

    let path = app_list::with_default_extension(chosen.clone());
    let written = if path == chosen {
        // The dialog confirmed replacing this exact name.
        tokio::fs::write(&path, contents).await
    } else {
        // The dialog asked about replacing the name the user typed, not the
        // name with the extension added; a file already sitting at the
        // latter was never agreed to be overwritten. Exclusive creation
        // makes that check and the write one step, so nothing that appears
        // in between — a file, a symlink — is clobbered or followed.
        write_new_file(&path, contents.as_bytes()).await
    };
    written.map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            format!(
                "A file named {} already exists there. Choose another name.",
                app_list::display_name(&path)
            )
        } else {
            format!("The program list could not be written: {error}")
        }
    })?;
    log::info!("Exported {} programs to {}", apps.len(), path.display());

    Ok(Some(ExportSummary {
        file_name: app_list::display_name(&path),
        count: apps.len(),
    }))
}

/// Writes `contents` to a path that must not exist yet; fails with
/// `AlreadyExists` (rather than overwriting) if it does.
async fn write_new_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await?;
    file.write_all(contents).await?;
    file.flush().await
}

/// Imports programs from a file of the user's choosing, merging them into the
/// tracked list. Resolves to `None` when the open dialog is cancelled.
#[tauri::command]
pub async fn import_app_list(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<ImportSummary>, String> {
    let builder = app_handle
        .dialog()
        .file()
        .set_title("Import Program List")
        .add_filter(app_list::FILE_TYPE_LABEL, &[app_list::FILE_EXTENSION])
        .add_filter("JSON", &["json"]);
    let Some(path) = choose_file(builder, FileDialogKind::Open).await? else {
        return Ok(None);
    };
    let file_name = app_list::display_name(&path);

    let size = tokio::fs::metadata(&path)
        .await
        .map_err(|error| format!("{file_name} could not be read: {error}"))?
        .len();
    if size > app_list::MAX_FILE_SIZE {
        return Err(format!(
            "{file_name} is too large to be a program list (the limit is {} MB)",
            app_list::MAX_FILE_SIZE / (1024 * 1024)
        ));
    }
    let contents = tokio::fs::read_to_string(&path)
        .await
        .map_err(|error| format!("{file_name} could not be read: {error}"))?;
    let entries = app_list::parse(&contents).map_err(|error| format!("{file_name}: {error}"))?;
    let plan = app_list::plan_import(entries);

    // Detect installed versions the way a batch check does, so an imported
    // program shows what is installed as soon as it appears — and off the
    // runtime, since the detection reads directories and may shell out.
    // Detection is a nicety here, not a gate: the file has already been
    // read and understood, and the quiet check that follows an import
    // re-detects everything, so a detection failure imports the programs
    // without versions rather than throwing the file away.
    let detected = match detect_apps_for_check(plan.apps.clone(), true).await {
        Ok(detected) => detected,
        Err(error) => {
            log::warn!("Importing without installed versions: {error}");
            vec![(None, None); plan.apps.len()]
        }
    };
    let apps: Vec<App> = plan
        .apps
        .into_iter()
        .zip(detected)
        .map(|(mut app, (current_version, install_path))| {
            app.current_version = current_version;
            app.install_path = install_path;
            app
        })
        .collect();

    // One write for the whole batch; repositories tracked already are left
    // as they are rather than failing the import.
    let addition = state.storage.add_apps(apps).map_err(|e| e.to_string())?;
    let missing_keys = addition
        .added
        .iter()
        .filter(|app| app_list::is_missing_application_key(app))
        .count();
    log::info!(
        "Imported {} programs from {} ({} already tracked, {} rejected)",
        addition.added.len(),
        path.display(),
        addition.duplicates.len(),
        plan.rejected.len()
    );

    Ok(Some(ImportSummary {
        file_name,
        added: addition.added.len(),
        duplicates: addition.duplicates.len(),
        rejected: plan.rejected,
        missing_keys,
    }))
}

/// Reveals the file a completed download left in the cache — the action
/// behind the folder button that replaces the download button once the
/// latest version's file is already on disk.
#[tauri::command]
pub async fn reveal_downloaded_file(
    app_id: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let app = state
        .storage
        .get_app(&app_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "App not found".to_string())?;
    let downloaded = app
        .downloaded
        .clone()
        .ok_or_else(|| "No downloaded file is recorded for this program".to_string())?;
    let path = PathBuf::from(&downloaded.path);

    // The cache is temporary; the file can vanish between the list being read
    // and this click. Forget the stale record so the UI offers the download
    // again, and say what happened rather than revealing a ghost.
    if !path.is_file() {
        // Clear only this field — a full-record rewrite from the snapshot read
        // at the start of the command would clobber the results of a check
        // that completes concurrently.
        state
            .storage
            .forget_downloads(&[app_id])
            .map_err(|e| e.to_string())?;
        return Err(format!(
            "The downloaded file for version {} is no longer on disk — the download \
             folder is temporary and may have been cleared. Download it again.",
            downloaded.version
        ));
    }

    reveal_download(&path)
        .await
        .map_err(|e| format!("The file could not be revealed in {FILE_MANAGER_NAME}: {e}"))?;
    Ok(format!(
        "The file for version {} was revealed in {FILE_MANAGER_NAME}.",
        downloaded.version
    ))
}

/// How a finished download is reported: `DownloadResult` in the frontend.
#[derive(Clone, serde::Serialize)]
pub struct DownloadResult {
    message: String,
    /// How to install the file, for the frontend to show instead of the
    /// message. None on macOS, where Finder shows the file.
    guide: Option<InstallGuide>,
}

/// How to install a download. The answer depends on the distribution, which
/// the first call asks the system for, so it runs off the async runtime.
async fn install_guide(app: &App, download: DownloadedRelease) -> Option<InstallGuide> {
    if !cfg!(target_os = "linux") {
        return None;
    }

    let installed_at = app.install_path.clone();
    tokio::task::spawn_blocking(move || {
        InstallGuide::new(LinuxSystem::current(), &download, installed_at.as_deref())
    })
    .await
    .map_err(|error| log::warn!("Could not work out how to install the download: {error}"))
    .ok()
}

/// How to install the file an earlier download left, or None when that file
/// is gone or the platform shows it in its file manager right away.
#[tauri::command]
pub async fn get_install_guide(
    app_id: String,
    state: State<'_, AppState>,
) -> Result<Option<InstallGuide>, String> {
    let app = state
        .storage
        .get_app(&app_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "App not found".to_string())?;
    match &app.downloaded {
        Some(downloaded) if Path::new(&downloaded.path).is_file() => {
            Ok(install_guide(&app, downloaded.clone()).await)
        }
        _ => Ok(None),
    }
}

/// The dialog confirms a particular release. Neither a command nor a path
/// supplied by the webview can become the installer input.
#[tauri::command]
pub async fn install_download(
    app_id: String,
    version: String,
    file_name: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err("Installing downloads is only supported on Linux.".into());
    }

    let storage = Arc::clone(&state.storage);
    let slot = Arc::clone(&state.active_download);
    tokio::task::spawn_blocking(move || {
        let _guard = InFlightDownloadGuard::acquire("An installation", slot)?;
        let app = stored_app(&storage, &app_id)?;
        let download = confirmed_download(&app, &download_root(), &version, &file_name)?;
        let guide = InstallGuide::new(
            LinuxSystem::current(),
            download,
            app.install_path.as_deref(),
        );
        guide.install(Path::new(&download.path))?;

        // Re-read the local inventory, without a forge request or assuming
        // the release tag is the installed version (especially on rpm-ostree).
        if let Some(installed) = crate::installer::detect_installed_app(&app.name) {
            if let Err(error) = storage.apply_install(&app, installed) {
                // A bookkeeping failure must not invite a second installation.
                log::warn!("Could not save the installed version: {error:#}");
            }
        }
        Ok(())
    })
    .await
    .map_err(|error| format!("The installation task failed. {error}"))?
}

fn confirmed_download<'a>(
    app: &'a App,
    root: &Path,
    version: &str,
    file_name: &str,
) -> Result<&'a DownloadedRelease, String> {
    let changed = "The download changed. Close this dialog and check the file again.";
    let download = app.downloaded.as_ref().ok_or(changed)?;
    let path = Path::new(&download.path);
    if download.version != version
        || path.file_name().and_then(|name| name.to_str()) != Some(file_name)
    {
        return Err(changed.into());
    }

    let expected = download_paths(root, &app.id, &download.version, file_name)
        .map_err(|_| changed)?
        .completed;
    let missing = "The downloaded file is missing or unsafe. Download it again.";
    if path != expected || !path.is_file() {
        return Err(missing.into());
    }
    // Reject links in the cache, but allow a symlinked home directory
    // above it, as on Fedora Silverblue.
    for component in path.ancestors().take_while(|dir| dir.starts_with(root)) {
        if component
            .symlink_metadata()
            .map_err(|_| missing)?
            .is_symlink()
        {
            return Err(missing.into());
        }
    }
    // A different local user could have recreated the temporary directory
    // after a reboot. Check ownership before trusting even a matching path.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::metadata("/proc/self").map_err(|_| missing)?.uid();
        let cache = std::fs::metadata(root).map_err(|_| missing)?;
        if cache.uid() != owner || cache.mode() & 0o077 != 0 {
            return Err(missing.into());
        }
    }
    Ok(download)
}

#[tauri::command]
pub async fn download_and_install(
    app_id: String,
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<DownloadResult, String> {
    let app = state
        .storage
        .get_app(&app_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "App not found".to_string())?;

    // Held for the rest of the command: any other download is refused rather
    // than racing this one, and the slot is freed on every exit path including
    // the error returns below. Named so the refusal can say what is running.
    let download_operation = format!("The download for {}", app.name);
    let _download_guard =
        InFlightDownloadGuard::acquire(&download_operation, Arc::clone(&state.active_download))?;

    let settings = state.storage.get_settings().map_err(|e| e.to_string())?;

    // Get download URL, plus whatever the asset download itself needs to
    // authenticate with (a private Forgejo repository serves its assets behind
    // the same credentials the API call used).
    log::info!("Fetching release info for {}", app.name);
    let filter = stored_asset_filter(&app).map_err(|e| e.to_string())?;
    let installed = installed_format(&app);
    let (release, download_auth) = match app.source_type {
        SourceType::GitHub => {
            let adapter = GitHubAdapter::new(settings.github_token);
            let release = adapter
                .get_latest_release(&app.source_url, filter.as_ref(), installed)
                .await
                .map_err(|e| e.to_string())?;
            (release, None)
        }
        SourceType::Forgejo => {
            let adapter = ForgejoAdapter::new(forge_credentials(&app));
            let release = adapter
                .get_latest_release(&app.source_url, filter.as_ref(), installed)
                .await
                .map_err(|e| e.to_string())?;
            let auth = adapter
                .download_auth(&app.source_url)
                .map_err(|e| e.to_string())?;
            (release, Some(auth))
        }
        SourceType::GitLab => {
            return Err("GitLab support not yet implemented".to_string());
        }
    };
    let looked_up_at = chrono::Utc::now().to_rfc3339();

    log::info!(
        "Downloading {} from {}",
        release.file_name,
        release.download_url
    );

    // Without a size the download cannot be validated, and an unvalidated
    // download is what puts a truncated file in front of the user.
    let expected_size = release
        .file_size
        .context("The release asset is missing its expected size")
        .map_err(|e| e.to_string())?;

    // Download file, emitting progress events for the frontend
    let progress_handle = app_handle.clone();
    let progress_app_id = app_id.clone();
    let progress_file_name = release.file_name.clone();
    let download_result = download_file(
        &release.download_url,
        &release.file_name,
        expected_size,
        download_auth.as_ref(),
        &app.id,
        &release.version,
        move |downloaded, total| {
            let _ = progress_handle.emit(
                "download-progress",
                DownloadProgress {
                    app_id: progress_app_id.clone(),
                    file_name: progress_file_name.clone(),
                    downloaded,
                    total,
                    done: false,
                },
            );
        },
    )
    .await;

    // Always emit a final "done" event so the frontend can close its progress UI
    let _ = app_handle.emit(
        "download-progress",
        DownloadProgress {
            app_id: app_id.clone(),
            file_name: release.file_name.clone(),
            downloaded: expected_size,
            total: Some(expected_size),
            done: true,
        },
    );

    let download_path = download_result.map_err(|e| e.to_string())?;

    log::info!("Downloaded to {}", download_path.display());
    if in_flatpak() {
        remove_other_downloads(&download_root(), &app.id, &download_path);
    }

    // The folder button can reopen the install dialog for this download.
    let download = DownloadedRelease {
        version: release.version.clone(),
        path: download_path.to_string_lossy().into_owned(),
    };
    let recorded = state
        .storage
        .apply_download(&app, download.clone(), looked_up_at);
    let unlisted = unlisted_download_reason(&app, recorded);

    // The Linux dialog acts on a recorded download by app ID. Unlisted
    // files can only be revealed, as on macOS.
    let guide = match unlisted {
        Some(_) => None,
        None => install_guide(&app, download).await,
    };
    let mut message = if guide.is_some() {
        format!(
            "Downloaded {}. Click its folder button to continue.",
            release.file_name
        )
    } else {
        format!(
            "Download finished: {}\n\n{}",
            download_path.display(),
            reveal_message(&download_path).await
        )
    };
    if let Some(reason) = unlisted {
        message.push_str("\n\n");
        message.push_str(&reason);
    }

    Ok(DownloadResult { message, guide })
}

/// Why the list does not show a finished download, for the message about it.
/// None when it does.
fn unlisted_download_reason(
    app: &App,
    recorded: Result<PendingResultApplication>,
) -> Option<String> {
    match recorded {
        Ok(PendingResultApplication::Applied) => None,
        Ok(PendingResultApplication::AppRemoved) => {
            Some("The program was removed from the list during the download.".to_string())
        }
        Ok(PendingResultApplication::DependenciesChanged) => Some(
            "The program was changed to another source during the download, so the list doesn't \
             show this file."
                .to_string(),
        ),
        Err(error) => {
            log::error!("Failed to record the download of {}: {error:#}", app.name);
            Some(format!(
                "The list doesn't show this file, because it could not be saved: {}",
                bounded_check_message(&error.to_string())
            ))
        }
    }
}

/// Reveals a finished download and says how that went. The message has to
/// reflect what actually happened: telling the user to look in the file
/// browser when the reveal failed sends them hunting for a window that was
/// never opened.
async fn reveal_message(download: &Path) -> String {
    log::info!("Revealing downloaded file...");
    match reveal_download(download).await {
        Ok(()) => {
            log::info!("File revealed successfully");
            format!(
                "The file was revealed in {FILE_MANAGER_NAME}. Please double-click it to install."
            )
        }
        Err(error) => {
            log::warn!("Failed to reveal the download: {error}");
            format!(
                "The file could not be revealed in {FILE_MANAGER_NAME} ({error:#}). Please open its containing folder manually."
            )
        }
    }
}

/// One program's installed version and location, detected off the async
/// runtime. The batch equivalent is `detect_apps_for_check`.
async fn detect_installed_app_off_runtime(
    name: String,
) -> Result<(Option<String>, Option<String>), String> {
    tokio::task::spawn_blocking(
        move || match crate::installer::detect_installed_app(&name) {
            Some(program) => (program.version, Some(program.location)),
            None => (None, None),
        },
    )
    .await
    .map_err(|error| format!("Installed-app detection failed: {error}"))
}

/// Re-detects the installed version of every app in one blocking pass.
///
/// `use_shared_index` builds the platform's install index once for the whole
/// batch; a single-app check skips it and does the direct lookup instead.
async fn detect_apps_for_check(
    apps: Vec<App>,
    use_shared_index: bool,
) -> Result<Vec<(Option<String>, Option<String>)>, String> {
    tokio::task::spawn_blocking(move || {
        let index = use_shared_index.then(crate::installer::InstalledAppIndex::scan);
        apps.iter()
            .map(|app| {
                let installed = match &index {
                    Some(index) => index.detect(&app.name),
                    None => crate::installer::detect_installed_app(&app.name),
                };
                if !crate::updates::is_self_app(app) {
                    return match installed {
                        Some(program) => (program.version, Some(program.location)),
                        None => (None, None),
                    };
                }

                // Obtainintosh itself is running right now, so it always has
                // a current version — even without a system install. Prefer
                // the bundle the process runs from (stays accurate if that
                // bundle is replaced on disk by an update); the compiled-in
                // version is the fallback for dev builds outside a bundle.
                let (version, path) =
                    match installed.or_else(crate::installer::detect_running_bundle) {
                        Some(program) => (program.version, Some(program.location)),
                        None => (None, None),
                    };
                let version = version.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
                (Some(version), path)
            })
            .collect()
    })
    .await
    .map_err(|error| format!("Installed-app detection failed: {error}"))
}

/// How a check finds where a font is installed.
enum FontLookup {
    /// The lookup named the font's file, so the font directories are searched
    /// for it.
    Named(String),
    /// The lookup failed. The copy found last time is read again, so the
    /// installed version stays known while the forge cannot be reached.
    LastFoundAt(String),
}

/// The installed version and location of each font, in one blocking pass
/// that scans the font directories only when a lookup named a font. A None
/// lookup (not a font) gives None, leaving the program detection in place.
async fn detect_fonts_for_check(
    lookups: Vec<Option<FontLookup>>,
) -> Result<Vec<Option<(Option<String>, Option<String>)>>, String> {
    if lookups.iter().all(Option::is_none) {
        return Ok(lookups.iter().map(|_| None).collect());
    }

    tokio::task::spawn_blocking(move || {
        let index = lookups
            .iter()
            .any(|lookup| matches!(lookup, Some(FontLookup::Named(_))))
            .then(crate::installer::InstalledFontIndex::scan);
        lookups
            .into_iter()
            .map(|lookup| {
                let installed = match lookup? {
                    FontLookup::Named(file_name) => {
                        index.as_ref().and_then(|index| index.detect(&file_name))
                    }
                    FontLookup::LastFoundAt(path) => {
                        crate::installer::installed_font_version(Path::new(&path))
                            .map(|version| (path, version))
                    }
                };
                Some(match installed {
                    Some((path, version)) => (Some(version), Some(path)),
                    None => (None, None),
                })
            })
            .collect()
    })
    .await
    .map_err(|error| format!("Installed-font detection failed: {error}"))
}

/// Runs `operation` over `inputs` with at most `limit` in flight, returning
/// results in input order regardless of the order they finish in.
///
/// Ordering matters because the caller persists each result against the app it
/// came from; matching them up by position is only sound if the positions are
/// preserved.
async fn collect_bounded_ordered<I, F, Fut, T>(
    inputs: I,
    limit: usize,
    mut operation: F,
) -> Vec<std::result::Result<T, tokio::task::JoinError>>
where
    I: IntoIterator,
    F: FnMut(I::Item) -> Fut,
    Fut: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    assert!(limit > 0, "bounded operation limit must be positive");

    let mut inputs = inputs.into_iter().enumerate();
    let mut in_flight = tokio::task::JoinSet::new();
    let mut task_indices = std::collections::HashMap::new();
    let mut results = Vec::new();

    for _ in 0..limit {
        let Some((index, input)) = inputs.next() else {
            break;
        };
        results.push(None);
        let task = in_flight.spawn(operation(input));
        task_indices.insert(task.id(), index);
    }

    while let Some(joined) = in_flight.join_next_with_id().await {
        match joined {
            Ok((task_id, result)) => {
                let index = task_indices
                    .remove(&task_id)
                    .expect("completed bounded task must have an input index");
                results[index] = Some(Ok(result));
            }
            Err(error) => {
                // A panicked or cancelled task still owns its slot, so the
                // failure lands against the input it came from rather than
                // shifting every later result up by one.
                let index = task_indices
                    .remove(&error.id())
                    .expect("failed bounded task must have an input index");
                results[index] = Some(Err(error));
            }
        }

        if let Some((next_index, input)) = inputs.next() {
            results.push(None);
            let task = in_flight.spawn(operation(input));
            task_indices.insert(task.id(), next_index);
        }
    }

    debug_assert!(task_indices.is_empty());
    results
        .into_iter()
        .map(|result| result.expect("every bounded operation must complete"))
        .collect()
}

/// Where a single download operation writes. Each operation gets its own
/// directory, so two downloads that happen to share an asset file name — a
/// plain `App.dmg` is common — cannot write over each other.
struct DownloadPaths {
    directory: PathBuf,
    partial: PathBuf,
    completed: PathBuf,
}

/// Owns a download in progress. Until `published` is set, the partial file and
/// its directory are scratch, and dropping cleans them up — so a failed or
/// abandoned download never leaves a truncated file sitting where a complete
/// one belongs.
struct PartialDownload {
    paths: DownloadPaths,
    published: bool,
}

impl PartialDownload {
    fn new(paths: DownloadPaths) -> Self {
        Self {
            paths,
            published: false,
        }
    }
}

impl Drop for PartialDownload {
    fn drop(&mut self) {
        if !self.published {
            // Scratch only: the partial file, plus the directory when nothing
            // else is in it. A completed file from an earlier download of the
            // same version may sit in that directory — since the download
            // location is shared per app and version, a failed re-download
            // must not delete the file the earlier success left behind.
            // (`remove_dir` on a non-empty directory simply fails, which the
            // `let _` already ignores.)
            let _ = std::fs::remove_file(&self.paths.partial);
            let _ = std::fs::remove_dir(&self.paths.directory);
        }
    }
}

/// Where downloads are kept: in the temporary folder, which the system clears
/// by itself. Inside a Flatpak that folder is private, so neither the file
/// manager nor the host installer could open the file. The
/// cache folder has the same path inside and outside.
fn download_root() -> PathBuf {
    let parent = if in_flatpak() {
        dirs::cache_dir()
    } else {
        None
    };
    parent
        .unwrap_or_else(std::env::temp_dir)
        .join("obtainintosh-downloads")
}

/// Removes an app's downloads of other versions than `kept`. Only needed
/// where nothing else clears the cache; failing to is no reason to fail the
/// download that just succeeded.
fn remove_other_downloads(root: &Path, app_key: &str, kept: &Path) {
    let Ok(versions) = std::fs::read_dir(root.join(safe_path_component(app_key))) else {
        return;
    };
    for version in versions.flatten().map(|entry| entry.path()) {
        if !kept.starts_with(&version) {
            log::debug!("Removing the superseded download {}", version.display());
            let _ = std::fs::remove_dir_all(&version);
        }
    }
}

/// The download cache is shared per app and version, so the newest download
/// of a release replaces any older copy instead of piling up duplicates —
/// and so "this version's file is already downloaded" is a single existence
/// check on a path that can be recomputed from the app alone.
fn download_paths(
    root: &Path,
    app_key: &str,
    version: &str,
    filename: &str,
) -> Result<DownloadPaths> {
    // Asset names and version tags come from the forge API; keep only the
    // final path component of each so a malicious value can't escape the
    // cache directory.
    let app_key = safe_path_component(app_key);
    let version = safe_path_component(version);
    let filename = Path::new(filename)
        .file_name()
        .and_then(|name| name.to_str())
        .context("Invalid asset file name")?;
    let directory = root.join(app_key).join(version);

    Ok(DownloadPaths {
        partial: directory.join(format!("{filename}.part")),
        completed: directory.join(filename),
        directory,
    })
}

/// Reduces one piece of forge-supplied text (an app id, a version tag) to a
/// single safe path component: the final path component of whatever arrived
/// (so `../` cannot traverse), with any remaining character outside
/// `[A-Za-z0-9._-]` folded to `_` — a version like `1.0+meta` becomes
/// `1.0_meta`. Two distinct values can collide only by folding to the same
/// component, and a collision merely makes them share a directory whose file
/// the newer download replaces; nothing can escape the cache root. An empty
/// result (e.g. the input was `..`) becomes `_` so a component is always
/// produced.
fn safe_path_component(component: &str) -> String {
    let last = Path::new(component)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let folded: String = last
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if folded.is_empty() {
        "_".to_string()
    } else {
        folded
    }
}

fn set_private_directory_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("Failed to secure download directory at {:?}", path))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn ensure_private_cache_directory(path: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .with_context(|| format!("Failed to create download cache directory at {:?}", path))?;
    set_private_directory_permissions(path)
}

fn create_private_directory(path: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    // Recursive because the download directory is nested per app and version
    // below the cache root, and intermediate levels may not exist yet.
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .with_context(|| format!("Failed to create private download directory at {:?}", path))?;
    set_private_directory_permissions(path)
}

fn validate_download_size(actual: u64, expected: u64) -> Result<()> {
    if actual != expected {
        anyhow::bail!(
            "Downloaded {actual} bytes, but the forge reported an asset size of {expected}"
        );
    }
    Ok(())
}

/// Reveals a file in the platform's file browser, retrying a bounded number
/// of times.
///
/// The retry exists for the Linux path: the reveal is a session-bus call to
/// `org.freedesktop.FileManager1`, and on a desktop where that service has
/// not run yet, activating it can take longer than the D-Bus client's method
/// timeout — the first reveal fails while the activation it triggered is
/// still finishing, and every later one succeeds. Retrying after a pause
/// turns that permanent-looking failure into a short delay; once the service
/// is up the first attempt succeeds and the retries never run.
///
/// If a timed-out call did open a window after all, a retry can open a second
/// one — an acceptable trade for the file reliably showing up at all.
///
/// Runs each attempt on a blocking thread: the macOS side shells out and the
/// Linux side makes a blocking D-Bus call, neither of which belongs on the
/// async runtime (zbus's blocking API in particular must never run inside
/// one).
async fn reveal_download(path: &Path) -> Result<()> {
    const ATTEMPTS: u32 = 3;
    const RETRY_PAUSE: Duration = Duration::from_secs(1);

    let path = path.to_path_buf();
    let mut last_error = None;
    for attempt in 1..=ATTEMPTS {
        let candidate = path.clone();
        let result = tokio::task::spawn_blocking(move || reveal_download_blocking(&candidate))
            .await
            .context("the reveal task failed")?;
        match result {
            Ok(()) => return Ok(()),
            Err(error) => {
                log::warn!("Reveal attempt {attempt} of {ATTEMPTS} failed: {error:?}");
                last_error = Some(error);
                if attempt < ATTEMPTS {
                    tokio::time::sleep(RETRY_PAUSE).await;
                }
            }
        }
    }
    Err(last_error
        .expect("the loop ran at least once")
        .context(format!("reveal failed after {ATTEMPTS} attempts")))
}

#[cfg(target_os = "macos")]
fn reveal_download_blocking(path: &Path) -> Result<()> {
    let output = std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .output()
        .context("could not run the macOS 'open' command")?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        anyhow::bail!("the macOS 'open' command exited with {}", output.status);
    }
    anyhow::bail!("the macOS 'open' command failed: {detail}")
}

/// The opener plugin asks the desktop's org.freedesktop.FileManager1 service
/// to select the file, falling back to opening its directory through the
/// portal — the two ways "reveal" exists across Linux desktops.
#[cfg(not(target_os = "macos"))]
fn reveal_download_blocking(path: &Path) -> Result<()> {
    tauri_plugin_opener::reveal_item_in_dir(path)
        .map_err(|error| anyhow::anyhow!("the file manager could not show it: {error}"))
}

/// Credentials stored on a tracked app, for the forges that need them.
fn forge_credentials(app: &App) -> ForgeCredentials {
    ForgeCredentials::new(app.username.clone(), app.access_token.clone())
}

async fn download_file(
    url: &str,
    filename: &str,
    expected_size: u64,
    auth: Option<&DownloadAuth>,
    app_key: &str,
    version: &str,
    on_progress: impl Fn(u64, Option<u64>),
) -> Result<PathBuf> {
    log::debug!(
        "download_file called with url={}, filename={}",
        url,
        filename
    );

    // Connect and per-read idle timeouts, but no total request timeout that
    // would abort large, slow downloads that are still progressing.
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .user_agent(crate::sources::USER_AGENT)
        .build()
        .context("Failed to build HTTP client")?;

    // Private-instance assets need the same credentials the release lookup
    // used. `DownloadAuth` only attaches them to the instance's own origin;
    // reqwest additionally drops the header if a redirect leaves that host.
    let mut request = client.get(url);
    if let Some(auth) = auth {
        request = auth.authorize(request, url);
    }

    let mut response = tokio::time::timeout(DOWNLOAD_IDLE_TIMEOUT, request.send())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "Download timed out after {} seconds while waiting for a response",
                DOWNLOAD_IDLE_TIMEOUT.as_secs()
            )
        })?
        .context("Failed to start download")?;

    if !response.status().is_success() {
        anyhow::bail!("Download failed: server returned {}", response.status());
    }

    on_progress(0, Some(expected_size));

    let cache_dir = download_root();
    ensure_private_cache_directory(&cache_dir)?;
    let paths = download_paths(&cache_dir, app_key, version, filename)?;
    create_private_directory(&paths.directory)?;
    let mut partial_download = PartialDownload::new(paths);
    log::debug!(
        "Partial download path: {:?}",
        partial_download.paths.partial
    );

    // Stream to disk instead of buffering the whole asset in memory
    let mut file = tokio::fs::File::create(&partial_download.paths.partial)
        .await
        .context("Failed to create download file")?;
    let mut downloaded: u64 = 0;
    let mut last_reported: u64 = 0;

    loop {
        let chunk = tokio::time::timeout(DOWNLOAD_IDLE_TIMEOUT, response.chunk())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "Download timed out after {} seconds without receiving data",
                    DOWNLOAD_IDLE_TIMEOUT.as_secs()
                )
            })?
            .context("Failed while downloading")?;
        let Some(chunk) = chunk else {
            break;
        };

        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .context("Failed to write download file")?;
        downloaded += chunk.len() as u64;
        // Stop as soon as the response outgrows what the forge advertised,
        // rather than filling the disk with a body that will be rejected.
        if downloaded > expected_size {
            anyhow::bail!(
                "Download exceeded the reported asset size: received {downloaded} bytes, expected {expected_size} bytes"
            );
        }

        // Throttle progress events to roughly every 256 KB
        if downloaded - last_reported >= 256 * 1024 {
            on_progress(downloaded, Some(expected_size));
            last_reported = downloaded;
        }
    }

    validate_download_size(downloaded, expected_size)?;
    tokio::io::AsyncWriteExt::flush(&mut file)
        .await
        .context("Failed to flush download file")?;
    file.sync_all()
        .await
        .context("Failed to sync download file")?;
    drop(file);

    // Only a fully written, correctly sized file gets the real name.
    tokio::fs::rename(
        &partial_download.paths.partial,
        &partial_download.paths.completed,
    )
    .await
    .context("Failed to publish completed download")?;
    partial_download.published = true;

    on_progress(downloaded, Some(expected_size));
    log::debug!(
        "Downloaded {} bytes to {:?}",
        downloaded,
        partial_download.paths.completed
    );

    Ok(partial_download.paths.completed.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_kept_only_for_the_forge_that_uses_them() {
        let entered = || (Some("alice".to_string()), Some("key123".to_string()));

        let (username, access_token) = entered();
        let forgejo = credentials_for(SourceType::Forgejo, username, access_token);
        assert_eq!(forgejo.username(), Some("alice"));
        assert_eq!(forgejo.token(), Some("key123"));

        // Retyping an app to a forge that authenticates differently drops the
        // key rather than leaving it in the plaintext data file.
        for source_type in [SourceType::GitHub, SourceType::GitLab] {
            let (username, access_token) = entered();
            let dropped = credentials_for(source_type, username, access_token);
            assert_eq!(dropped, ForgeCredentials::default(), "{source_type:?}");
        }
    }

    #[test]
    fn source_type_falls_back_to_detection_only_when_unset() {
        // An explicit pick wins, so a private instance on an unremarkable host
        // is reachable at all.
        assert_eq!(
            resolve_source_type(
                Some(SourceType::Forgejo),
                "https://git.example.internal/o/r"
            ),
            Ok(SourceType::Forgejo)
        );
        assert_eq!(
            resolve_source_type(None, "https://github.com/owner/repo"),
            Ok(SourceType::GitHub)
        );
        assert!(resolve_source_type(None, "https://git.example.internal/o/r").is_err());
    }

    #[test]
    fn an_address_the_source_cannot_read_is_turned_away() {
        for (source_type, url) in [
            (None, "https://github.com/owner"),
            (None, "git@github.com:owner/repo.git"),
            (
                Some(SourceType::GitHub),
                "https://git.example.internal/owner/repo",
            ),
            (
                Some(SourceType::Forgejo),
                "https://git.example.internal/owner",
            ),
            (
                Some(SourceType::Forgejo),
                "ftp://git.example.internal/owner/repo",
            ),
        ] {
            assert!(resolve_source_type(source_type, url).is_err(), "{url}");
        }

        // No adapter reads GitLab, and the checks of such a program say so.
        assert_eq!(
            resolve_source_type(None, "https://gitlab.com/group/tools/one"),
            Ok(SourceType::GitLab)
        );
    }

    #[test]
    fn the_dialog_accepts_an_address_without_https() {
        let input: SourceInput = serde_json::from_value(serde_json::json!({
            "url": "github.com/owner/program",
            "name": "Program",
        }))
        .unwrap();

        assert_eq!(input.url, "https://github.com/owner/program");
    }

    /// A program after a successful check, with its update downloaded.
    fn checked_app() -> App {
        let checked_at = "2026-08-06T00:00:00Z".to_string();
        App {
            id: "program".to_string(),
            name: "Program".to_string(),
            source_type: SourceType::GitHub,
            source_url: "https://github.com/owner/program".to_string(),
            asset_filter: None,
            current_version: Some("1.0.0".to_string()),
            latest_version: Some("1.1.0".to_string()),
            install_path: Some("/Applications/Program.app".to_string()),
            last_checked: Some(checked_at.clone()),
            last_check_attempt: Some(CheckAttempt::succeeded(checked_at)),
            downloaded: Some(DownloadedRelease {
                version: "1.1.0".to_string(),
                path: "/tmp/Program.dmg".to_string(),
            }),
            username: None,
            access_token: None,
        }
    }

    /// What the dialog sends for `app` when nothing in it was changed.
    fn dialog_input(app: &App) -> SourceInput {
        SourceInput {
            url: app.source_url.clone(),
            name: app.name.clone(),
            source_type: Some(app.source_type),
            username: app.username.clone(),
            access_token: app.access_token.clone(),
            asset_filter: app.asset_filter.clone(),
        }
    }

    #[test]
    fn an_edit_keeps_what_is_known_about_the_same_source() {
        let stored = checked_app();
        for url in [
            "https://github.com/owner/program",
            "https://github.com/Owner/Program.git",
            "github.com/owner/program/releases",
        ] {
            let mut input = dialog_input(&stored);
            input.url = url.to_string();
            input.name = "Renamed".to_string();

            let app = edited_app(&stored, &input).unwrap();

            assert_eq!(app.name, "Renamed");
            assert_eq!(app.source_url, url);
            assert_eq!(app.latest_version, stored.latest_version, "{url}");
            assert_eq!(app.last_checked, stored.last_checked, "{url}");
            assert_eq!(app.last_check_attempt, stored.last_check_attempt, "{url}");
            assert_eq!(app.downloaded, stored.downloaded, "{url}");
        }
    }

    #[test]
    fn an_edit_to_another_source_forgets_what_the_old_one_said() {
        let stored = checked_app();
        let mut other_repository = dialog_input(&stored);
        other_repository.url = "https://github.com/owner/other".to_string();
        let mut other_program = dialog_input(&stored);
        other_program.asset_filter = Some("seance".to_string());
        let mut other_forge = dialog_input(&stored);
        other_forge.source_type = Some(SourceType::Forgejo);

        for input in [other_repository, other_program, other_forge] {
            let app = edited_app(&stored, &input).unwrap();

            assert_eq!(app.latest_version, None);
            assert_eq!(app.last_checked, None);
            assert_eq!(app.last_check_attempt, None);
            assert_eq!(app.downloaded, None);
        }
    }

    /// A storage in a new directory, holding `app` besides the entry every
    /// new list starts with.
    fn storage_holding(app: App) -> (Storage, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("obtainintosh-edit-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let storage = Storage::load_from_path(root.join("apps.json")).unwrap();
        storage.add_app(app).unwrap();
        (storage, root)
    }

    #[tokio::test]
    async fn a_renamed_program_shows_what_is_installed_under_its_new_name() {
        let stored = checked_app();
        let (storage, root) = storage_holding(stored.clone());
        let mut input = dialog_input(&stored);
        input.name = "Renamed".to_string();

        edit_app(&storage, "program", &input, |app| {
            assert_eq!(app.name, "Renamed");
            // A check of the program ends while the new name is looked up.
            let applied = storage.apply_check_result(
                &stored,
                CheckOwnedUpdate {
                    current_version: stored.current_version.clone(),
                    install_path: stored.install_path.clone(),
                    latest_version: Some("1.2.0".to_string()),
                    attempt: CheckAttempt::succeeded("2026-08-07T00:00:00Z".to_string()),
                },
            );
            assert_eq!(applied.unwrap(), PendingResultApplication::Applied);
            async {
                Ok((
                    Some("3.0.0".to_string()),
                    Some("/Applications/Renamed.app".to_string()),
                ))
            }
        })
        .await
        .unwrap();

        let app = storage.get_app("program").unwrap().unwrap();
        assert_eq!(app.name, "Renamed");
        assert_eq!(app.current_version.as_deref(), Some("3.0.0"));
        assert_eq!(
            app.install_path.as_deref(),
            Some("/Applications/Renamed.app")
        );
        // What the check found is kept.
        assert_eq!(app.latest_version.as_deref(), Some("1.2.0"));
        assert_eq!(app.last_checked.as_deref(), Some("2026-08-07T00:00:00Z"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_program_is_looked_up_only_when_its_name_decides() {
        let mut font = checked_app();
        font.install_path = Some("/Library/Fonts/Program.ttf".to_string());
        let mut renamed_font = dialog_input(&font);
        renamed_font.name = "Renamed".to_string();
        let program = checked_app();
        let unchanged = dialog_input(&program);

        for (stored, input) in [(font, renamed_font), (program, unchanged)] {
            let (storage, root) = storage_holding(stored.clone());

            edit_app(&storage, "program", &input, |_| async {
                Err("looked up".to_string())
            })
            .await
            .unwrap();

            let app = storage.get_app("program").unwrap().unwrap();
            assert_eq!(app.name, input.name);
            assert_eq!(app.current_version, stored.current_version);
            assert_eq!(app.install_path, stored.install_path);
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_the_confirmed_regular_file_in_this_downloads_cache_can_be_installed() {
        let mut app = checked_app();
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(uuid::Uuid::new_v4().to_string());
        ensure_private_cache_directory(&root).unwrap();
        let paths = download_paths(&root, &app.id, "1.1.0", "tool.deb").unwrap();
        create_private_directory(&paths.directory).unwrap();
        app.downloaded.as_mut().unwrap().path = paths.completed.to_str().unwrap().into();
        let confirmed = |app: &App| confirmed_download(app, &root, "1.1.0", "tool.deb").is_ok();
        assert!(!confirmed(&app));
        std::fs::write(&paths.completed, b"package").unwrap();
        assert!(confirmed(&app));
        assert!(confirmed_download(&app, &root, "1.2.0", "tool.deb").is_err());
        assert!(confirmed_download(&app, &root, "1.1.0", "other.deb").is_err());
        let mut different = app.clone();
        different.id = "different".to_string();
        assert!(!confirmed(&different));

        let other = root.join("tool.deb");
        std::fs::rename(&paths.completed, &other).unwrap();
        std::os::unix::fs::symlink(&other, &paths.completed).unwrap();
        assert!(!confirmed(&app));
        app.downloaded.as_mut().unwrap().path = other.to_str().unwrap().into();
        assert!(!confirmed(&app));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn download_paths_are_scoped_to_the_app_and_version() {
        let root = Path::new("/tmp/cache");
        let paths = download_paths(root, "app-1", "1.2.0", "App.dmg").unwrap();

        assert_eq!(paths.directory, root.join("app-1").join("1.2.0"));
        assert_eq!(paths.completed, paths.directory.join("App.dmg"));
        assert_eq!(paths.partial, paths.directory.join("App.dmg.part"));
    }

    #[test]
    fn the_same_app_and_version_always_share_a_download_directory() {
        // The deterministic location is what makes "already downloaded" a
        // simple existence check — and what keeps a re-download from piling
        // up a second copy of the same release.
        let root = Path::new("/tmp/cache");
        let first = download_paths(root, "app-1", "1.2.0", "App.dmg").unwrap();
        let second = download_paths(root, "app-1", "1.2.0", "App.dmg").unwrap();

        assert_eq!(first.directory, second.directory);
        assert_eq!(first.completed, second.completed);

        // A different version — or a different app — gets its own directory.
        let other_version = download_paths(root, "app-1", "1.3.0", "App.dmg").unwrap();
        let other_app = download_paths(root, "app-2", "1.2.0", "App.dmg").unwrap();
        assert_ne!(first.directory, other_version.directory);
        assert_ne!(first.directory, other_app.directory);
    }

    #[test]
    fn unsafe_version_and_app_components_cannot_escape_the_cache() {
        let root = Path::new("/tmp/cache");
        let paths =
            download_paths(root, "../../etc", "1.0/../../evil", "../../etc/passwd").unwrap();

        // Every piece is reduced to its final component, so traversal stays
        // inside the cache root.
        assert_eq!(paths.directory, root.join("etc").join("evil"));
        assert_eq!(paths.completed, paths.directory.join("passwd"));
        assert!(paths.completed.starts_with(root));

        // Non-filename-safe characters fold to underscores rather than
        // becoming separators or illegal names.
        assert_eq!(safe_path_component("1.0+meta:2"), "1.0_meta_2");
        assert_eq!(safe_path_component(".."), "_");
    }

    #[test]
    fn download_paths_keep_a_traversing_asset_name_inside_the_directory() {
        let root = Path::new("/tmp/cache");

        let paths = download_paths(root, "app-1", "1.0", "../../etc/passwd").unwrap();

        assert_eq!(paths.completed, paths.directory.join("passwd"));
        assert_eq!(paths.completed.parent(), Some(paths.directory.as_path()));
        assert!(download_paths(root, "app-1", "1.0", "..").is_err());
    }

    #[test]
    fn a_check_that_could_not_be_saved_still_says_why_it_failed() {
        let error = anyhow::anyhow!("Failed to write temp file");

        assert_eq!(
            unsaved_check_message(None, &error),
            "Could not save the update check: Failed to write temp file"
        );
        for failure in ["GitHub was unavailable", "GitHub was unavailable."] {
            assert_eq!(
                unsaved_check_message(Some(failure), &error),
                "GitHub was unavailable. Could not save the update check: \
                 Failed to write temp file"
            );
        }

        // Even the longest reason leaves room for the failed save.
        let failure = bounded_check_message(&"a long reason ".repeat(40));
        assert_eq!(
            unsaved_check_message(Some(&failure), &error),
            format!("{failure} Could not save the update check: Failed to write temp file")
        );
    }

    #[test]
    fn download_size_must_match_exactly() {
        assert!(validate_download_size(10, 10).is_ok());
        let short = validate_download_size(9, 10).unwrap_err().to_string();
        assert!(short.contains("Downloaded 9 bytes"), "{short}");
        assert!(validate_download_size(11, 10).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn download_directories_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let root =
            std::env::temp_dir().join(format!("obtainintosh-dl-test-{}", uuid::Uuid::new_v4()));

        ensure_private_cache_directory(&root).unwrap();
        assert_eq!(mode(&root), 0o700);

        // One that is there already and open to others gets closed.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_cache_directory(&root).unwrap();
        let paths = download_paths(&root, "app-1", "1.0", "App.dmg").unwrap();
        create_private_directory(&paths.directory).unwrap();

        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(paths.directory.parent().unwrap()), 0o700);
        assert_eq!(mode(&paths.directory), 0o700);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_unpublished_partial_download_cleans_up_after_itself() {
        let root =
            std::env::temp_dir().join(format!("obtainintosh-dl-test-{}", uuid::Uuid::new_v4()));
        ensure_private_cache_directory(&root).unwrap();
        let paths = download_paths(&root, "app-1", "1.0", "App.dmg").unwrap();
        create_private_directory(&paths.directory).unwrap();
        let partial = paths.partial.clone();
        let directory = paths.directory.clone();
        std::fs::write(&partial, b"half a file").unwrap();

        drop(PartialDownload::new(paths));

        assert!(!partial.exists(), "partial file survived");
        assert!(!directory.exists(), "empty directory survived");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_failed_redownload_keeps_the_earlier_completed_file() {
        // The download location is shared per app and version, so a completed
        // file may already sit in the directory when a re-download of the same
        // release fails. Dropping the failed attempt must remove only the
        // partial — deleting the completed file would throw away the one good
        // copy the user has.
        let root =
            std::env::temp_dir().join(format!("obtainintosh-dl-test-{}", uuid::Uuid::new_v4()));
        ensure_private_cache_directory(&root).unwrap();
        let paths = download_paths(&root, "app-1", "1.0", "App.dmg").unwrap();
        create_private_directory(&paths.directory).unwrap();
        let completed = paths.completed.clone();
        std::fs::write(&completed, b"the earlier good file").unwrap();
        let partial = paths.partial.clone();
        std::fs::write(&partial, b"half a re-download").unwrap();

        drop(PartialDownload::new(paths));

        assert!(!partial.exists(), "partial file survived");
        assert_eq!(
            std::fs::read(&completed).unwrap(),
            b"the earlier good file",
            "the earlier completed file was deleted by a failed re-download"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_new_version_replaces_the_apps_older_downloads() {
        let root =
            std::env::temp_dir().join(format!("obtainintosh-dl-test-{}", uuid::Uuid::new_v4()));
        let download = |app: &str, version: &str| {
            let paths = download_paths(&root, app, version, "tool.flatpak").unwrap();
            create_private_directory(&paths.directory).unwrap();
            std::fs::write(&paths.completed, b"a whole file").unwrap();
            paths.completed
        };
        let older = download("app-1", "1.0");
        let kept = download("app-1", "1.1");
        let other_app = download("app-2", "1.0");

        remove_other_downloads(&root, "app-1", &kept);

        assert!(!older.exists());
        assert!(kept.is_file());
        assert!(other_app.is_file());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_published_download_is_left_in_place() {
        let root =
            std::env::temp_dir().join(format!("obtainintosh-dl-test-{}", uuid::Uuid::new_v4()));
        ensure_private_cache_directory(&root).unwrap();
        let paths = download_paths(&root, "app-1", "1.0", "App.dmg").unwrap();
        create_private_directory(&paths.directory).unwrap();
        let completed = paths.completed.clone();
        std::fs::write(&completed, b"a whole file").unwrap();
        let mut download = PartialDownload::new(paths);
        download.published = true;

        drop(download);

        assert_eq!(std::fs::read(&completed).unwrap(), b"a whole file");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn downloads_are_globally_serialized_and_the_slot_is_reusable() {
        let active_download = Arc::new(Mutex::new(None));
        let first = InFlightDownloadGuard::acquire(
            "The download for App One",
            Arc::clone(&active_download),
        )
        .unwrap();

        // A different app is refused too, not just the same one: there is only
        // one progress dialog to report into.
        let error =
            match InFlightDownloadGuard::acquire("App Two (app-2)", Arc::clone(&active_download)) {
                Ok(_) => panic!("a cross-app download should be rejected"),
                Err(error) => error,
            };
        assert_eq!(
            error,
            "The download for App One is already in progress. Wait for it to finish."
        );

        drop(first);
        assert!(
            InFlightDownloadGuard::acquire("App Two (app-2)", Arc::clone(&active_download)).is_ok()
        );
    }

    #[test]
    fn a_poisoned_download_slot_still_admits_the_next_download() {
        let active_download = Arc::new(Mutex::new(None));
        let poisoned = Arc::clone(&active_download);
        // Panic while the lock is held, poisoning it.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = poisoned.lock().unwrap();
            panic!("poison the slot");
        }));
        assert!(active_download.is_poisoned());

        assert!(
            InFlightDownloadGuard::acquire("The download for App One", active_download).is_ok()
        );
    }

    #[tokio::test]
    async fn bounded_operations_respect_the_limit_and_return_input_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let results = collect_bounded_ordered(0..20_usize, 4, |index| {
            let in_flight = Arc::clone(&in_flight);
            let peak = Arc::clone(&peak);
            async move {
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                // Yield so tasks genuinely overlap rather than running to
                // completion one at a time.
                tokio::task::yield_now().await;
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                index * 10
            }
        })
        .await;

        let values: Vec<usize> = results.into_iter().map(|r| r.unwrap()).collect();
        assert_eq!(values, (0..20).map(|i| i * 10).collect::<Vec<_>>());
        assert!(peak.load(Ordering::SeqCst) <= 4, "limit exceeded");
        assert!(
            peak.load(Ordering::SeqCst) > 1,
            "never actually ran concurrently"
        );
    }

    #[tokio::test]
    async fn a_panicking_bounded_operation_keeps_its_input_slot() {
        let results = collect_bounded_ordered(0..4_usize, 2, |index| async move {
            if index == 1 {
                panic!("task {index} fails");
            }
            index
        })
        .await;

        assert_eq!(results.len(), 4);
        assert_eq!(*results[0].as_ref().unwrap(), 0);
        // The failure stays at index 1 rather than shifting the rest up.
        assert!(
            results[1].is_err(),
            "the panicking task should report an error"
        );
        assert_eq!(*results[2].as_ref().unwrap(), 2);
        assert_eq!(*results[3].as_ref().unwrap(), 3);
    }
}
