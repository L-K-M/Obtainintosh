use crate::font_file;
use crate::linux_system::{names_distribution, BuildFit, LinuxSystem, PackageFormat};
use crate::models::{Release, ReleasePrograms, SourceType};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeSet;

mod asset_filter;
mod remote_font;
mod repository_fonts;

pub(crate) use asset_filter::program_name;
pub use asset_filter::AssetFilter;
use repository_fonts::{RepositoryFonts, Tree};

pub const USER_AGENT: &str = concat!("Obtainintosh/", env!("CARGO_PKG_VERSION"));

/// The platform this build picks release assets for, as named in user-facing
/// messages ("No macOS-compatible asset found").
#[cfg(target_os = "macos")]
const PLATFORM_LABEL: &str = "macOS";
#[cfg(not(target_os = "macos"))]
const PLATFORM_LABEL: &str = "Linux";

/// Canonical form for "is this the same repository?" comparisons, so that
/// every address the adapters read as one repository comes out the same:
/// lowercased (so `.GIT` trims like `.git`), without a query string, fragment
/// or credentials, with any scheme or none folded into `https://`, a `www.`
/// host prefix and `.git` dropped, and pages below the repository
/// (`/releases`) cut off. Shared by `Storage::add_app`'s dedupe and
/// `updates::is_self_app` so the two checks can't drift apart.
pub(crate) fn normalize_repo_url(url: &str) -> String {
    let lower = url.trim().to_ascii_lowercase();
    let base = lower.split(['?', '#']).next().unwrap_or("");
    let rest = base.split_once("://").map_or(base, |(_, rest)| rest);
    let mut segments = rest.split('/').filter(|segment| !segment.is_empty());
    let authority = segments.next().unwrap_or("");
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = host.strip_prefix("www.").unwrap_or(host);
    // GitLab nests projects in groups of any depth. For the other forges the
    // repository is `<owner>/<repo>` and the rest is a page about it.
    let depth = if host.contains("gitlab") {
        usize::MAX
    } else {
        2
    };
    let path = segments.take(depth).collect::<Vec<_>>().join("/");
    format!("https://{host}/{}", path.trim_end_matches(".git"))
}

/// An address with `https://` in front when it names no scheme. The adapters
/// read it that way, but a browser needs it spelled out.
fn with_https(url: &str) -> String {
    let url = url.trim();
    if url.is_empty() || url.contains("://") {
        return url.to_string();
    }
    format!("https://{}", url.trim_start_matches('/'))
}

/// `with_https` for serde, on every field an address comes in through: the
/// dialog's, an imported list's, and the data file's, where earlier versions
/// stored it as typed.
pub(crate) fn deserialize_with_https<'de, D>(
    deserializer: D,
) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(|url| with_https(&url))
}

/// Whether an account or a repository can have this name. GitHub and Forgejo
/// allow no other characters in either, and neither `.` nor `..`, which would
/// turn the API address into another one.
fn is_forge_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Drops `.git` from the end of a repository name, in any case, as
/// `normalize_repo_url` does.
fn trim_git_suffix(name: &str) -> &str {
    // Lowercasing ASCII letters keeps every byte position.
    &name[..name.to_ascii_lowercase().trim_end_matches(".git").len()]
}

/// Shared HTTP client for API calls: connection reuse, a request timeout so a
/// hung connection can't leave the UI stuck in "Checking..." forever, and the
/// default User-Agent GitHub requires — set here once so every caller gets it.
pub fn http_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .user_agent(USER_AGENT)
            .build()
            .expect("failed to build HTTP client")
    })
}

/// A release as both supported forges report it. Forgejo's API is
/// Gitea-compatible and names these fields exactly like GitHub's, so one type
/// deserializes both and the asset picker below can stay shared. Fields the
/// two disagree on are simply ignored by serde.
#[derive(Debug, Clone, Deserialize)]
struct ForgeRelease {
    tag_name: String,
    body: Option<String>,
    assets: Vec<ReleaseAsset>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// How far back to look when the newest release carries nothing this machine
/// can install. Matches the page size both forges are asked for.
const RECENT_RELEASE_LIMIT: usize = 10;

/// How many programs an error message names before summarising the rest, so
/// it fits the bounded check message.
const MAX_LISTED_PROGRAMS: usize = 5;

#[derive(Debug, Clone, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

impl ForgeRelease {
    /// Turns the forge's release into ours, picking the asset this machine can
    /// use — of the filtered program, when there is a filter, and in the
    /// format the program is installed in, when the release has it.
    fn build_release(
        &self,
        filter: Option<&AssetFilter>,
        installed: Option<PackageFormat>,
    ) -> Result<Release> {
        let asset = find_compatible_asset(&self.assets, filter, installed).with_context(|| {
            format!("Selected release has no {PLATFORM_LABEL}-compatible asset")
        })?;

        Ok(Release {
            version: clean_version_tag(&self.tag_name),
            download_url: asset.browser_download_url.clone(),
            file_name: asset.name.clone(),
            file_size: Some(asset.size),
            checksum: None,
            release_notes: self.body.clone(),
        })
    }

    fn has_compatible_asset(&self, filter: Option<&AssetFilter>) -> bool {
        find_compatible_asset(&self.assets, filter, None).is_some()
    }

    /// The programs this release offers this platform, and the one an entry
    /// without a filter gets.
    fn programs(&self) -> ReleasePrograms {
        ReleasePrograms {
            version: clean_version_tag(&self.tag_name),
            programs: self.platform_programs(),
            default_program: find_compatible_asset(&self.assets, None, None)
                .and_then(|asset| program_name(&asset.name)),
        }
    }

    /// The names of the programs with an asset this platform can install,
    /// sorted: `["planchette", "poltergeist", "seance"]`.
    fn platform_programs(&self) -> Vec<String> {
        let names: BTreeSet<String> = self
            .assets
            .iter()
            .filter_map(|asset| program_name(&asset.name))
            .collect();
        names
            .into_iter()
            .filter(|name| self.has_compatible_asset(Some(&AssetFilter::Program(name.clone()))))
            .collect()
    }
}

/// Whether the list contains even one published release. Drafts do not
/// count: both forges hide them from anyone without write access, so a
/// repository whose releases are all drafts publishes nothing as far as
/// every reader — this app included — can see.
fn has_published_release(releases: &[ForgeRelease]) -> bool {
    releases.iter().any(|release| !release.draft)
}

/// Picks a release this machine can actually install out of the recent list.
///
/// Whether the forge had a nominal latest release at all decides how much
/// freedom there is. Both forges' `releases/latest` returns the newest
/// published, non-prerelease release, so when it answered, the repository does
/// publish a stable channel and that is the channel the user is tracking.
/// Quietly moving them onto a prerelease because the stable build happened to
/// ship assets for other platforms only would change what they are subscribed
/// to without saying so, hence the restriction to stable there.
///
/// When it 404s there is no such expectation to protect, and the reason is not
/// knowable from here — a repository that only ever publishes prereleases, one
/// whose only stable releases are still drafts, or a forge that is simply
/// inconsistent about the flag. So the search widens to the newest published
/// release of any channel that carries an installable asset.
fn select_recent_release<'a>(
    releases: &'a [ForgeRelease],
    stable_release_published: bool,
    filter: Option<&AssetFilter>,
) -> Result<&'a ForgeRelease> {
    // A list with nothing published in it gets its own message — but only
    // when the list is the sole evidence. When `releases/latest` answered,
    // a published release exists by definition (perhaps just outside the
    // recent window), so the stable-channel message below stays accurate
    // there.
    //
    // "No compatible release" implies releases exist and merely missed this
    // platform; an unpublished repository is a different problem, and one
    // that is easy to miss from the releases page, because drafts *are*
    // shown there to the repository's maintainers — a release whose workflow
    // failed before publishing looks present to its owner and absent to
    // everyone else.
    if !stable_release_published && !has_published_release(releases) {
        anyhow::bail!(
            "No published releases found among the releases visible to \
             this app. Draft releases are invisible to anyone without write \
             access, so a release stuck in draft — for example by a failed \
             release workflow — shows on the releases page for its \
             maintainers while remaining unpublished"
        );
    }

    let channel = stable_release_published.then_some(false);
    find_compatible_release(releases, channel, filter)
        .with_context(|| no_compatible_release_message(releases, channel, filter))
}

/// Why no release qualified. With a filter, it names the program and lists
/// what the newest release of the channel offers this platform instead, so a
/// misspelt program can be corrected from the message alone:
/// `… release of "seanse" found in the 10 most recent releases. The newest
/// offers: planchette, poltergeist, seance`.
fn no_compatible_release_message(
    releases: &[ForgeRelease],
    prerelease: Option<bool>,
    filter: Option<&AssetFilter>,
) -> String {
    let channel = if prerelease == Some(false) {
        "stable "
    } else {
        ""
    };
    let Some(filter) = filter else {
        return format!(
            "No {PLATFORM_LABEL}-compatible {channel}release found in the \
             {RECENT_RELEASE_LIMIT} most recent releases"
        );
    };

    let mut message = format!(
        "No {PLATFORM_LABEL}-compatible {channel}release of \"{}\" found in the \
         {RECENT_RELEASE_LIMIT} most recent releases",
        filter.canonical()
    );
    let newest = releases
        .iter()
        .find(|release| !release.draft && in_channel(release, prerelease));
    let programs = newest
        .map(ForgeRelease::platform_programs)
        .unwrap_or_default();
    if !programs.is_empty() {
        message.push_str(". The newest offers: ");
        message.push_str(&list_programs(&programs));
    } else if newest.is_some() {
        // Tells "no build for this platform at all" apart from a misspelling.
        message.push_str(&format!(". The newest offers nothing for {PLATFORM_LABEL}"));
    }
    message
}

/// `a, b, c` — or, past `MAX_LISTED_PROGRAMS`, `a, b, c, d, e and 2 more`.
fn list_programs(programs: &[String]) -> String {
    let listed = programs[..programs.len().min(MAX_LISTED_PROGRAMS)].join(", ");
    match programs.len().saturating_sub(MAX_LISTED_PROGRAMS) {
        0 => listed,
        remaining => format!("{listed} and {remaining} more"),
    }
}

fn in_channel(release: &ForgeRelease, prerelease: Option<bool>) -> bool {
    prerelease.is_none_or(|wanted| release.prerelease == wanted)
}

/// The newest published release carrying an asset this machine can use,
/// optionally restricted to one channel. Drafts are unpublished and never
/// count. The list arrives newest-first from both forges, so the first match
/// is the newest.
fn find_compatible_release<'a>(
    releases: &'a [ForgeRelease],
    prerelease: Option<bool>,
    filter: Option<&AssetFilter>,
) -> Option<&'a ForgeRelease> {
    releases.iter().find(|release| {
        !release.draft && in_channel(release, prerelease) && release.has_compatible_asset(filter)
    })
}

/// What a repository offers to download: the assets of a release or, for a
/// repository that publishes no releases, the fonts committed to it.
enum Published {
    Release(ForgeRelease),
    Fonts(RepositoryFonts),
}

/// A font released as an asset takes the version it declares, which is what
/// an installed copy is compared with: a tag such as `r2024-01` says nothing
/// about it. When the font cannot be read, the tag stands.
async fn with_declared_font_version(
    mut release: Release,
    request: impl Fn(&str) -> reqwest::RequestBuilder,
) -> Release {
    if !font_file::is_font_file(&release.file_name) {
        return release;
    }

    match remote_font::read_version(&release.download_url, &request).await {
        Ok(version) => release.version = version,
        Err(error) => log::warn!(
            "Keeping the release tag as the version of {}: {error:#}",
            release.file_name
        ),
    }
    release
}

/// How many entries of a repository's file listing Forgejo is asked for at
/// a time: its largest page.
const TREE_PAGE_SIZE: usize = 1000;

/// How many pages of a Forgejo file listing are read before giving up on the
/// rest, so a huge repository cannot cost an unbounded number of requests.
const MAX_TREE_PAGES: usize = 10;

/// Where GitHub serves repository files from, outside the rate-limited API.
const GITHUB_RAW_ORIGIN: &str = "https://raw.githubusercontent.com/";

pub struct GitHubAdapter {
    token: Option<String>,
}

/// The CPU the running build targets. Shared by the macOS and Linux asset
/// pickers — both platforms ship for exactly these two architectures.
#[derive(Clone, Copy)]
enum CpuArch {
    Arm64,
    X86_64,
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
compile_error!("release asset selection supports only aarch64 and x86_64 targets");

fn target_cpu_arch() -> CpuArch {
    if cfg!(target_arch = "aarch64") {
        CpuArch::Arm64
    } else {
        CpuArch::X86_64
    }
}

/// CPU families no supported build can run, spelled the ways release assets
/// actually name them (including Debian architecture names like `ppc64el` and
/// `armel` — the boundary check in `has_name_marker` means `ppc64` does not
/// match inside `ppc64el`, so the long forms need their own entries).
/// One shared list for both pickers, so an architecture learned on one
/// platform cannot silently stay accepted on the other. Bare `x86` is absent
/// on purpose: `_` and `-` are marker boundaries, so it would also match
/// inside `x86_64` and `x86-64` and reject every 64-bit Intel asset.
const UNSUPPORTED_CPU_MARKERS: &[&str] = &[
    "armv5",
    "armv6",
    "armv6l",
    "armv7",
    "armv7l",
    "armv7hl",
    "armel",
    "armhf",
    "i386",
    "i486",
    "i586",
    "i686",
    "i786",
    "ia32",
    "x86_32",
    "x86-32",
    // 32-bit x86 by long-standing convention, like the win32/linux32 pairing.
    "linux32",
    "powerpc",
    "ppc",
    "ppc64",
    "ppc64el",
    "ppc64le",
    "mips",
    "mipsel",
    "mipsle",
    "mips64",
    "mips64el",
    "mips64le",
    "s390x",
    "sparc",
    "sparc64",
    "riscv32",
    "riscv64",
    "loongarch64",
    "loong64",
];

impl GitHubAdapter {
    pub fn new(token: Option<String>) -> Self {
        Self { token }
    }

    fn get(&self, url: &str) -> reqwest::RequestBuilder {
        let mut request = http_client()
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");

        if let Some(token) = &self.token {
            if !token.trim().is_empty() {
                request = request.header("Authorization", format!("Bearer {}", token));
            }
        }

        request
    }

    /// The release to install the filtered program from, or the repository's
    /// only program when there is no filter. `installed` is the format the
    /// program is installed in already, which an update should keep.
    pub async fn get_latest_release(
        &self,
        repo_url: &str,
        filter: Option<&AssetFilter>,
        installed: Option<PackageFormat>,
    ) -> Result<Release> {
        match self.resolve_release(repo_url, filter).await? {
            Published::Release(release) => {
                let release = release.build_release(filter, installed)?;
                Ok(with_declared_font_version(release, Self::get_file).await)
            }
            Published::Fonts(fonts) => fonts.release(filter, Self::get_file).await,
        }
    }

    /// The programs the release an unfiltered entry would install offers
    /// this platform.
    pub async fn get_release_programs(&self, repo_url: &str) -> Result<ReleasePrograms> {
        match self.resolve_release(repo_url, None).await? {
            Published::Release(release) => Ok(release.programs()),
            Published::Fonts(fonts) => fonts.programs(Self::get_file).await,
        }
    }

    /// Requests a file to download. Downloads are not authenticated, so
    /// neither is this.
    fn get_file(url: &str) -> reqwest::RequestBuilder {
        http_client().get(url)
    }

    async fn resolve_release(
        &self,
        repo_url: &str,
        filter: Option<&AssetFilter>,
    ) -> Result<Published> {
        let (owner, repo) = Self::parse_github_url(repo_url)?;

        let api_url = format!(
            "https://api.github.com/repos/{}/{}/releases/latest",
            owner, repo
        );

        let response = self
            .get(&api_url)
            .send()
            .await
            .context("Failed to fetch GitHub release")?;

        let latest: Option<ForgeRelease> = if response.status() == reqwest::StatusCode::NOT_FOUND {
            // `releases/latest` 404s when a repo only has pre-releases (common for
            // nightly/continuous builds), so fall back to the release list.
            None
        } else if !response.status().is_success() {
            anyhow::bail!("GitHub API error: {}", response.status());
        } else {
            Some(
                response
                    .json()
                    .await
                    .context("Failed to parse GitHub release")?,
            )
        };

        // The nominal latest release is only usable if it ships something this
        // machine can install. A project that publishes a source-only point
        // release, or one built for other platforms only, would otherwise make
        // the app report no compatible asset at all, even with a perfectly
        // good build one release back.
        let stable_release_published = latest.is_some();
        if let Some(release) = latest.filter(|release| release.has_compatible_asset(filter)) {
            return Ok(Published::Release(release));
        }

        let releases = self.get_recent_releases(&owner, &repo).await?;
        if !stable_release_published && !has_published_release(&releases) {
            if let Some(fonts) = self.get_repository_fonts(&owner, &repo).await? {
                return Ok(Published::Fonts(fonts));
            }
        }
        select_recent_release(&releases, stable_release_published, filter)
            .cloned()
            .map(Published::Release)
    }

    /// The font files on the repository's default branch, if it has any.
    async fn get_repository_fonts(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<Option<RepositoryFonts>> {
        let api_url = format!(
            "https://api.github.com/repos/{}/{}/git/trees/HEAD?recursive=1",
            owner, repo
        );

        let response = self
            .get(&api_url)
            .send()
            .await
            .context("Failed to fetch GitHub repository files")?;

        // An empty repository has no default branch to list (409 Conflict).
        if matches!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::CONFLICT
        ) {
            return Ok(None);
        }
        if !response.status().is_success() {
            anyhow::bail!("GitHub API error: {}", response.status());
        }

        let tree: Tree = response
            .json()
            .await
            .context("Failed to parse GitHub repository files")?;
        if tree.truncated {
            log::warn!(
                "GitHub listed only part of the files of {}/{}; fonts among the rest \
                 are not offered",
                owner,
                repo
            );
        }
        RepositoryFonts::from_tree(tree.tree, |path| {
            repository_file_url(GITHUB_RAW_ORIGIN, &[owner, repo, "HEAD"], path)
        })
    }

    async fn get_recent_releases(&self, owner: &str, repo: &str) -> Result<Vec<ForgeRelease>> {
        let api_url = format!(
            "https://api.github.com/repos/{}/{}/releases?per_page={}",
            owner, repo, RECENT_RELEASE_LIMIT
        );

        let response = self
            .get(&api_url)
            .send()
            .await
            .context("Failed to fetch GitHub releases")?;

        if !response.status().is_success() {
            anyhow::bail!("GitHub API error: {}", response.status());
        }

        response
            .json()
            .await
            .context("Failed to parse GitHub releases")
    }

    fn parse_github_url(url: &str) -> Result<(String, String)> {
        let url = url.trim();
        let without_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
        let mut parts = without_scheme.split('/').filter(|s| !s.is_empty());

        let host = parts.next().unwrap_or_default();
        if !host.eq_ignore_ascii_case("github.com") && !host.eq_ignore_ascii_case("www.github.com")
        {
            anyhow::bail!("Invalid GitHub URL: expected github.com/<owner>/<repo>");
        }

        // Ignore anything past owner/repo (e.g. /releases, /tree/main) as well as
        // query strings, fragments, and a trailing .git.
        let strip = |s: &str| s.split(['?', '#']).next().unwrap_or("").to_string();
        let owner = strip(
            parts
                .next()
                .context("GitHub URL is missing the repository owner")?,
        );
        let repo = strip(
            parts
                .next()
                .context("GitHub URL is missing the repository name")?,
        );
        let repo = trim_git_suffix(&repo).to_string();

        if !is_forge_name(&owner) || !is_forge_name(&repo) {
            anyhow::bail!("Invalid GitHub URL: expected github.com/<owner>/<repo>");
        }

        Ok((owner, repo))
    }
}

/// Forgejo is self-hosted, so unlike GitHub there is no fixed host to check
/// against and no anonymous access to assume: a private instance rejects
/// unauthenticated API reads outright. Credentials therefore travel with the
/// tracked app rather than living in global settings.
pub struct ForgejoAdapter {
    credentials: ForgeCredentials,
}

impl ForgejoAdapter {
    pub fn new(credentials: ForgeCredentials) -> Self {
        Self { credentials }
    }

    fn get(&self, url: &str) -> reqwest::RequestBuilder {
        self.credentials.authorize(
            http_client().get(url).header("Accept", "application/json"),
            url,
        )
    }

    /// The release to install the filtered program from, or the repository's
    /// only program when there is no filter. `installed` is the format the
    /// program is installed in already, which an update should keep.
    pub async fn get_latest_release(
        &self,
        repo_url: &str,
        filter: Option<&AssetFilter>,
        installed: Option<PackageFormat>,
    ) -> Result<Release> {
        let auth = self.download_auth(repo_url)?;
        let get_file = |url: &str| auth.authorize(http_client().get(url), url);
        match self.resolve_release(repo_url, filter).await? {
            Published::Release(release) => {
                let release = release.build_release(filter, installed)?;
                Ok(with_declared_font_version(release, get_file).await)
            }
            Published::Fonts(fonts) => fonts.release(filter, get_file).await,
        }
    }

    /// The programs the release an unfiltered entry would install offers
    /// this platform.
    pub async fn get_release_programs(&self, repo_url: &str) -> Result<ReleasePrograms> {
        let auth = self.download_auth(repo_url)?;
        match self.resolve_release(repo_url, None).await? {
            Published::Release(release) => Ok(release.programs()),
            Published::Fonts(fonts) => {
                fonts
                    .programs(|url| auth.authorize(http_client().get(url), url))
                    .await
            }
        }
    }

    async fn resolve_release(
        &self,
        repo_url: &str,
        filter: Option<&AssetFilter>,
    ) -> Result<Published> {
        let (base_url, owner, repo) = parse_forgejo_url(repo_url)?;
        let releases_url = format!("{}/api/v1/repos/{}/{}/releases", base_url, owner, repo);

        let response = self
            .get(&format!("{}/latest", releases_url))
            .send()
            .await
            .context("Failed to fetch Forgejo release")?;

        let latest: Option<ForgeRelease> = if response.status() == reqwest::StatusCode::NOT_FOUND {
            // Forgejo's `releases/latest` returns the newest non-draft,
            // non-prerelease release and 404s when there is none — the same
            // shape as GitHub, so fall back to the release list the same way.
            // A repository the credentials cannot see also 404s here, which
            // `get_recent_releases` reports on.
            None
        } else if !response.status().is_success() {
            anyhow::bail!("{}", forgejo_error(response.status()));
        } else {
            Some(
                response
                    .json()
                    .await
                    .context("Failed to parse Forgejo release")?,
            )
        };

        let stable_release_published = latest.is_some();
        if let Some(release) = latest.filter(|release| release.has_compatible_asset(filter)) {
            return Ok(Published::Release(release));
        }

        let Some(releases) = self.get_recent_releases(&releases_url).await? else {
            // A repository with releases turned off answers 404 here, like
            // one the credentials cannot see. Its files tell the two apart.
            let message = match self.get_repository_files(&base_url, &owner, &repo).await? {
                RepositoryFiles::Fonts(fonts) => return Ok(Published::Fonts(fonts)),
                RepositoryFiles::WithoutFonts => FORGEJO_RELEASES_TURNED_OFF,
                // An empty repository, or one with its code turned off too,
                // has no files to list either. The repository itself shows
                // whether it can be seen.
                RepositoryFiles::NotFound if self.is_visible(&base_url, &owner, &repo).await? => {
                    FORGEJO_RELEASES_TURNED_OFF
                }
                RepositoryFiles::NotFound => FORGEJO_REPOSITORY_NOT_FOUND,
            };
            anyhow::bail!(message);
        };
        if !stable_release_published && !has_published_release(&releases) {
            let files = self.get_repository_files(&base_url, &owner, &repo).await?;
            if let RepositoryFiles::Fonts(fonts) = files {
                return Ok(Published::Fonts(fonts));
            }
        }
        select_recent_release(&releases, stable_release_published, filter)
            .cloned()
            .map(Published::Release)
    }

    /// The recent releases, or None when the release list is not found.
    async fn get_recent_releases(&self, releases_url: &str) -> Result<Option<Vec<ForgeRelease>>> {
        let response = self
            .get(&format!("{}?limit={}", releases_url, RECENT_RELEASE_LIMIT))
            .send()
            .await
            .context("Failed to fetch Forgejo releases")?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            anyhow::bail!("{}", forgejo_error(response.status()));
        }

        response
            .json()
            .await
            .map(Some)
            .context("Failed to parse Forgejo releases")
    }

    /// Whether the credentials can see the repository at all.
    async fn is_visible(&self, base_url: &str, owner: &str, repo: &str) -> Result<bool> {
        let response = self
            .get(&format!("{}/api/v1/repos/{}/{}", base_url, owner, repo))
            .send()
            .await
            .context("Failed to fetch the Forgejo repository")?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !response.status().is_success() {
            anyhow::bail!("{}", forgejo_error(response.status()));
        }
        Ok(true)
    }

    /// The font files on the repository's default branch. Forgejo pages
    /// the listing; `total_count` says when it is complete.
    async fn get_repository_files(
        &self,
        base_url: &str,
        owner: &str,
        repo: &str,
    ) -> Result<RepositoryFiles> {
        let tree_url = format!(
            "{}/api/v1/repos/{}/{}/git/trees/HEAD?recursive=true&per_page={}",
            base_url, owner, repo, TREE_PAGE_SIZE
        );

        let mut entries = Vec::new();
        for page in 1..=MAX_TREE_PAGES {
            let response = self
                .get(&format!("{}&page={}", tree_url, page))
                .send()
                .await
                .context("Failed to fetch Forgejo repository files")?;

            if response.status() == reqwest::StatusCode::NOT_FOUND {
                return Ok(RepositoryFiles::NotFound);
            }
            if !response.status().is_success() {
                anyhow::bail!("{}", forgejo_error(response.status()));
            }

            let tree: Tree = response
                .json()
                .await
                .context("Failed to parse Forgejo repository files")?;
            let received = tree.tree.len();
            entries.extend(tree.tree);

            let total = tree.total_count.unwrap_or_default();
            if received == 0 || entries.len() >= total {
                break;
            }
            if page == MAX_TREE_PAGES {
                log::warn!(
                    "Read {} of {} files of {}/{}; fonts among the rest are not offered",
                    entries.len(),
                    total,
                    owner,
                    repo
                );
            }
        }

        let raw_origin = format!("{}/", base_url);
        let fonts = RepositoryFonts::from_tree(entries, |path| {
            repository_file_url(
                &raw_origin,
                &["api", "v1", "repos", owner, repo, "raw"],
                path,
            )
        })?;
        Ok(fonts.map_or(RepositoryFiles::WithoutFonts, RepositoryFiles::Fonts))
    }

    /// The credentials to reuse for the asset download that follows a release
    /// lookup, pinned to the instance the app is tracked from. Assets on a
    /// private repository are served by the instance's web routes, which need
    /// the same authentication the API call did.
    pub fn download_auth(&self, repo_url: &str) -> Result<DownloadAuth> {
        let (base_url, _, _) = parse_forgejo_url(repo_url)?;
        Ok(DownloadAuth {
            credentials: self.credentials.clone(),
            origin: base_url,
        })
    }
}

/// What listing a Forgejo repository's files finds.
enum RepositoryFiles {
    /// The listing is not found: the repository is not visible, or has no
    /// files to list.
    NotFound,
    /// The listing is found, so the repository is visible, but it holds no
    /// font files.
    WithoutFonts,
    Fonts(RepositoryFonts),
}

/// Shown for a visible repository whose release list is not found: its
/// releases are turned off in its settings. The README quotes it.
const FORGEJO_RELEASES_TURNED_OFF: &str = "This repository has its releases turned off \
     and no font files to track.";

/// Shown when a Forgejo repository cannot be found, which is also how a
/// private one looks to missing or wrong credentials. The README quotes it.
const FORGEJO_REPOSITORY_NOT_FOUND: &str = "Repository not found on this Forgejo instance. \
     A private repository also looks like this when the username or application key is \
     missing or wrong.";

/// The URL of a repository file: `origin`, then `prefix`, then the file's
/// path, each segment percent-encoded (`My Font.ttf` → `My%20Font.ttf`).
fn repository_file_url(origin: &str, prefix: &[&str], path: &str) -> Result<String> {
    let mut url = reqwest::Url::parse(origin).context("Invalid repository URL")?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("Invalid repository URL"))?
        .pop_if_empty()
        .extend(prefix)
        .extend(path.split('/'));
    Ok(url.into())
}

/// Credentials for a self-hosted forge instance: the account name plus the
/// application key generated under Settings → Applications.
///
/// `Debug` is hand-written so the key is redacted — `DownloadAuth` and anything
/// else holding these inherits that. It is kept rather than dropped because
/// `assert_eq!` needs it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ForgeCredentials {
    username: Option<String>,
    token: Option<String>,
}

impl std::fmt::Debug for ForgeCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForgeCredentials")
            .field("username", &self.username)
            .field(
                "token",
                &self.token.as_ref().map(|_| crate::models::REDACTED),
            )
            .finish()
    }
}

impl ForgeCredentials {
    /// Blank and whitespace-only entries are dropped, so a half-filled form
    /// behaves like no credentials at all instead of sending an empty key.
    pub fn new(username: Option<String>, token: Option<String>) -> Self {
        fn clean(value: Option<String>) -> Option<String> {
            value
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        }

        Self {
            username: clean(username),
            token: clean(token),
        }
    }

    pub fn username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// Adds the `Authorization` header Forgejo expects, if there is anything to
    /// send. `url` is the request's own URL, used only to warn about the
    /// transport.
    ///
    /// With a username, HTTP Basic carrying the application key as the
    /// password: Forgejo reads an access token out of the Basic password, and
    /// Basic is accepted on the plain web routes that serve release assets —
    /// not just on `/api/v1` — which is what a private repository's download
    /// needs. Without one, the API's own `Authorization: token <key>` scheme.
    fn authorize(&self, request: reqwest::RequestBuilder, url: &str) -> reqwest::RequestBuilder {
        // A username on its own authenticates nothing; send it to nobody.
        let Some(token) = &self.token else {
            return request;
        };

        // Both schemes carry the key in a header a passive observer can read.
        // `http://` instances are supported on purpose — a Forgejo box on the
        // LAN often has no certificate — so this warns rather than refuses.
        if is_plaintext_http(url) {
            log::warn!(
                "Sending Forgejo credentials over plain HTTP to {}; anyone on the network \
                 path can read the application key",
                url
            );
        }

        match &self.username {
            Some(username) => request.basic_auth(username, Some(token)),
            None => request.header("Authorization", format!("token {}", token)),
        }
    }
}

/// `str::get` rather than a `[..7]` slice: indexing panics when byte 7 lands
/// inside a multi-byte character, and this reads URLs that came off the
/// network. A short or non-ASCII-prefixed URL is simply not plain HTTP.
fn is_plaintext_http(url: &str) -> bool {
    url.trim_start()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
}

/// Credentials plus the instance origin they belong to. Asset URLs come from
/// the forge's own API response, but they are still data from the network:
/// scoping the credentials to the origin the user typed keeps a redirected or
/// off-site asset URL from collecting them.
#[derive(Debug, Clone)]
pub struct DownloadAuth {
    credentials: ForgeCredentials,
    origin: String,
}

impl DownloadAuth {
    pub fn authorize(
        &self,
        request: reqwest::RequestBuilder,
        url: &str,
    ) -> reqwest::RequestBuilder {
        if same_origin(url, &self.origin) {
            self.credentials.authorize(request, url)
        } else {
            log::warn!("Not sending instance credentials to a different origin: {url}");
            request
        }
    }
}

/// Splits a Forgejo repository URL into the instance base URL and the
/// `owner`/`repo` pair. The host is whatever the user self-hosts, so only the
/// `<owner>/<repo>` shape of the path is fixed; anything past the repository
/// (`/releases`, `/src/branch/main`) is ignored, as in `parse_github_url`. A
/// URL without a scheme is assumed to be https. An instance served under a URL
/// path prefix is not supported — the repository must be the first two path
/// segments.
fn parse_forgejo_url(url: &str) -> Result<(String, String, String)> {
    let url = url.trim();
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => ("https".to_string(), url),
    };
    if scheme != "https" && scheme != "http" {
        anyhow::bail!("Unsupported URL scheme for a Forgejo instance: {}", scheme);
    }

    let strip = |s: &str| s.split(['?', '#']).next().unwrap_or("").to_string();
    let mut parts = rest.split('/').filter(|s| !s.is_empty());

    // Hosts are case-insensitive; owner and repo keep the case the user typed.
    let authority = strip(parts.next().unwrap_or_default()).to_ascii_lowercase();
    // Drop any `user:password@` prefix rather than folding it into the host.
    let host = match authority.rsplit_once('@') {
        Some((_, host)) => host.to_string(),
        None => authority,
    };

    let owner = strip(
        parts
            .next()
            .context("Forgejo URL is missing the repository owner")?,
    );
    let repo = strip(
        parts
            .next()
            .context("Forgejo URL is missing the repository name")?,
    );
    let repo = trim_git_suffix(&repo).to_string();

    if host.is_empty() || !host.contains(|c: char| c.is_ascii_alphanumeric()) {
        anyhow::bail!("Invalid Forgejo URL: expected <host>/<owner>/<repo>");
    }
    if !is_forge_name(&owner) || !is_forge_name(&repo) {
        anyhow::bail!("Invalid Forgejo URL: expected <host>/<owner>/<repo>");
    }

    Ok((format!("{}://{}", scheme, host), owner, repo))
}

/// Turns the status codes a Forgejo instance answers with into advice, since
/// the usual cause is a credential problem rather than a broken repository.
fn forgejo_error(status: reqwest::StatusCode) -> String {
    match status {
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => format!(
            "Forgejo rejected the credentials (HTTP {}). Check the username and \
             application key, and that the key has read access to the repository.",
            status.as_u16()
        ),
        _ => format!("Forgejo API error: {}", status),
    }
}

/// Whether two URLs address the same origin (scheme, host, port), treating a
/// missing scheme as https so a stored `codeberg.org/owner/repo` still matches
/// its own asset URLs.
fn same_origin(a: &str, b: &str) -> bool {
    fn origin(url: &str) -> Option<(String, String, Option<u16>)> {
        let parsed = reqwest::Url::parse(&with_https(url)).ok()?;
        Some((
            parsed.scheme().to_ascii_lowercase(),
            parsed.host_str()?.to_ascii_lowercase(),
            parsed.port_or_known_default(),
        ))
    }

    match (origin(a), origin(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The release asset the platform this build runs on can install, if any.
/// A filter narrows the candidates to one program before the picker ranks
/// them, so its platform preferences still apply within that program.
///
/// `installed` is the format the program is installed in already, for the
/// Linux picker to stay with.
///
/// Dispatches with `cfg!` rather than `#[cfg]` so both platform pickers are
/// compiled — and their tests run — everywhere; the unused one is eliminated
/// as dead code in release builds.
fn find_compatible_asset<'a>(
    assets: &'a [ReleaseAsset],
    filter: Option<&AssetFilter>,
    installed: Option<PackageFormat>,
) -> Option<&'a ReleaseAsset> {
    let candidates = assets
        .iter()
        .filter(|asset| filter.is_none_or(|filter| filter.matches(&asset.name)));
    if cfg!(target_os = "macos") {
        find_macos_asset_for_arch(candidates, target_cpu_arch())
    } else {
        find_linux_asset(
            candidates,
            target_cpu_arch(),
            LinuxSystem::current(),
            installed,
        )
    }
}

fn find_macos_asset_for_arch<'a>(
    assets: impl IntoIterator<Item = &'a ReleaseAsset>,
    target_arch: CpuArch,
) -> Option<&'a ReleaseAsset> {
    let assets: Vec<&ReleaseAsset> = assets.into_iter().collect();
    log::debug!("Finding macOS asset from {} candidates", assets.len());
    let extensions = [".dmg", ".pkg", ".app.tar.gz", ".tar.gz", ".zip"];
    // The first index that is a generic archive rather than a macOS-specific
    // package format.
    const FIRST_GENERIC_ARCHIVE_RANK: usize = 3;
    let macos_markers = ["mac", "macos", "macosx", "darwin", "osx"];
    let other_os_markers = [
        "windows", "win", "win32", "win64", "linux", "linux32", "linux64", "ubuntu", "debian",
        "android", "freebsd", "openbsd", "netbsd", "solaris", "ios", "tvos",
    ];

    let selected = assets
        .into_iter()
        .filter_map(|asset| {
            let name = asset.name.to_ascii_lowercase();
            let package_rank = package_format_rank(&name, &extensions)?;

            if other_os_markers
                .iter()
                .any(|marker| has_name_marker(&name, marker))
            {
                return None;
            }

            let has_macos_marker = macos_markers
                .iter()
                .any(|marker| has_name_marker(&name, marker));
            let generic_archive =
                (FIRST_GENERIC_ARCHIVE_RANK..extensions.len()).contains(&package_rank);
            if generic_archive && !has_macos_marker {
                return None;
            }

            // They are separate markers because the boundary check intentionally
            // does not match "universal" within "universal2".
            let universal = ["universal", "universal2"]
                .iter()
                .any(|marker| has_name_marker(&name, marker));
            let arm64 = ["arm64", "aarch64"]
                .iter()
                .any(|marker| has_name_marker(&name, marker));
            let intel64 = ["x86_64", "x86-64", "amd64", "x64", "intel"]
                .iter()
                .any(|marker| has_name_marker(&name, marker));
            let unsupported_cpu = UNSUPPORTED_CPU_MARKERS
                .iter()
                .any(|marker| has_name_marker(&name, marker));

            if unsupported_cpu
                || matches!(target_arch, CpuArch::X86_64) && arm64 && !intel64 && !universal
            {
                return None;
            }

            // Intel-only builds remain a last-resort option on Apple Silicon because
            // Rosetta 2 can run them. The reverse is not possible on x86_64 Macs.
            let architecture_rank = match target_arch {
                CpuArch::Arm64 if universal => 0,
                CpuArch::Arm64 if arm64 => 1,
                CpuArch::Arm64 if !intel64 => 2,
                CpuArch::Arm64 => 3,
                CpuArch::X86_64 if universal => 0,
                CpuArch::X86_64 if intel64 => 1,
                CpuArch::X86_64 => 2,
            };

            Some((asset, (architecture_rank, package_rank)))
        })
        .min_by(|(asset_a, rank_a), (asset_b, rank_b)| {
            rank_a
                .cmp(rank_b)
                .then_with(|| asset_a.name.cmp(&asset_b.name))
        });

    match selected {
        Some((asset, (3, _))) if matches!(target_arch, CpuArch::Arm64) => {
            log::warn!(
                "Selected Intel-only macOS asset for Apple Silicon; Rosetta 2 is required: {}",
                asset.name
            );
            Some(asset)
        }
        Some((asset, _)) => {
            log::debug!("Selected compatible macOS asset: {}", asset.name);
            Some(asset)
        }
        None => {
            log::debug!("No suitable asset found");
            None
        }
    }
}

/// The Linux counterpart of `find_macos_asset_for_arch`: filters by package
/// format, platform and CPU, then takes the best rank, with the asset name as
/// the tiebreaker.
///
/// Which formats qualify, and in which order, depends on the system: its own
/// packages usually come first, and packages of another family of
/// distributions are left out (`LinuxSystem::format_rank`). The format the
/// program is installed in already wins over all of that, because an update
/// in another format would be a second install. Generic archives need a Linux
/// marker in the filename, exactly like generic archives need a macOS marker
/// on a Mac.
///
/// Unlike macOS there is no universal binary and no Rosetta: an asset marked
/// for the other CPU is never usable, so it is rejected outright.
fn find_linux_asset<'a>(
    assets: impl IntoIterator<Item = &'a ReleaseAsset>,
    target_arch: CpuArch,
    system: &LinuxSystem,
    installed: Option<PackageFormat>,
) -> Option<&'a ReleaseAsset> {
    let assets: Vec<&ReleaseAsset> = assets.into_iter().collect();
    log::debug!("Finding Linux asset from {} candidates", assets.len());

    let selected = assets
        .into_iter()
        .filter_map(|asset| {
            let rank = rank_linux_asset(&asset.name, target_arch, system, installed)?;
            Some((asset, rank))
        })
        .min_by(|(asset_a, rank_a), (asset_b, rank_b)| {
            rank_a
                .cmp(rank_b)
                .then_with(|| asset_a.name.cmp(&asset_b.name))
        });

    match selected {
        Some((asset, _)) => {
            log::debug!("Selected compatible Linux asset: {}", asset.name);
            Some(asset)
        }
        None => {
            log::debug!("No suitable asset found");
            None
        }
    }
}

/// How suitable a Linux asset is. Fields compare in order, smaller is better.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct LinuxAssetRank {
    /// A release that ships a program besides its font is tracked for the
    /// program.
    is_font: bool,
    /// Built for a later release of the distribution, so it won't install.
    needs_later_release: bool,
    /// Not in the format the program is installed in.
    changes_format: bool,
    /// Probably for the other CPU: a name without one usually means x86_64.
    doubtful_arch: bool,
    /// Built for another distribution, so it may not install.
    foreign_build: bool,
    format: usize,
    fit: BuildFit,
    /// The name leaves the CPU open, next to one that says it.
    unnamed_arch: bool,
    /// Of several programs the first by name is taken, as on macOS.
    program: Option<String>,
    /// Variants of a build have something added to the plain name:
    /// `bat-musl_0.24_amd64.deb` next to `bat_0.24_amd64.deb`.
    name_length: usize,
}

fn rank_linux_asset(
    name: &str,
    target_arch: CpuArch,
    system: &LinuxSystem,
    installed: Option<PackageFormat>,
) -> Option<LinuxAssetRank> {
    // "linux32" is deliberately not a valid marker: it names a 32-bit x86
    // build, which no supported target can run — it is rejected through
    // UNSUPPORTED_CPU_MARKERS instead.
    const LINUX_MARKERS: &[&str] = &["linux", "linux64", "ubuntu", "debian"];
    const OTHER_OS_MARKERS: &[&str] = &[
        "windows", "win", "win32", "win64", "mac", "macos", "macosx", "darwin", "osx", "android",
        "freebsd", "openbsd", "netbsd", "solaris", "ios", "tvos",
    ];
    // Packages that come with a program's but don't contain it.
    const COMPANION_MARKERS: &[&str] = &["debuginfo", "debugsource", "dbgsym", "dbg"];
    const SOURCE_PACKAGES: &[&str] = &[".src.rpm", ".nosrc.rpm"];

    let name = name.to_ascii_lowercase();
    let has_marker = |markers: &[&str]| markers.iter().any(|marker| has_name_marker(&name, marker));

    let format = PackageFormat::from_file_name(&name);
    let format_rank = match format {
        Some(format) => system.format_rank(format)?,
        None => package_format_rank(&name, &[])?,
    };
    if has_marker(OTHER_OS_MARKERS)
        || has_marker(UNSUPPORTED_CPU_MARKERS)
        || has_marker(COMPANION_MARKERS)
        || SOURCE_PACKAGES.iter().any(|suffix| name.ends_with(suffix))
    {
        return None;
    }
    if format == Some(PackageFormat::Archive)
        && !has_marker(LINUX_MARKERS)
        && !names_distribution(&name)
    {
        return None;
    }

    let arm64 = has_marker(&["arm64", "aarch64", "armv8"]);
    // "intel" is left out on purpose: unlike macOS naming, Linux asset
    // names rarely use it for the CPU (an "intel" variant is more
    // often about GPUs or MKL builds). "linux64" counts: by the same
    // convention that makes linux32 mean 32-bit x86, it means x86_64 —
    // and the boundary check keeps the bare "x64" marker from matching
    // inside it, so it needs its own entry.
    let x86_64 = has_marker(&["x86_64", "x86-64", "amd64", "x64", "linux64"]);
    let (native_arch, foreign_arch) = match target_arch {
        CpuArch::Arm64 => (arm64, x86_64),
        CpuArch::X86_64 => (x86_64, arm64),
    };
    // 32-bit names from Go's build tools. They are not among the unsupported
    // markers because "arm" means Apple silicon on macOS and "386" may be part
    // of a version.
    let unsupported_arch = has_marker(&["386", "arm"]);
    if (foreign_arch || unsupported_arch) && !native_arch {
        return None;
    }
    // Debian, rpm and pacman have a name each for "runs on any CPU".
    let any_arch = has_marker(&["all", "noarch", "any"]);

    let fit = system.build_fit(&name);
    // These name the distribution they were built on rather than one they
    // need, so it only counts among several of them.
    let runs_anywhere = matches!(
        format,
        Some(PackageFormat::AppImage | PackageFormat::Flatpak) | None
    );
    Some(LinuxAssetRank {
        is_font: format.is_none(),
        needs_later_release: !runs_anywhere && fit == BuildFit::LaterRelease,
        changes_format: installed.is_some() && format != installed,
        doubtful_arch: matches!(target_arch, CpuArch::Arm64) && !native_arch && !any_arch,
        foreign_build: !runs_anywhere && fit == BuildFit::Foreign,
        format: format_rank,
        fit,
        unnamed_arch: !native_arch,
        program: program_name(&name),
        name_length: name.len(),
    })
}

/// Where a lowercased asset name ranks among a picker's package formats, or
/// None when it is no format the picker takes. Font files rank after every
/// package, so a release that ships a program besides its font is tracked for
/// the program. Fonts suit every system, so they need no platform marker.
fn package_format_rank(name: &str, extensions: &[&str]) -> Option<usize> {
    extensions
        .iter()
        .chain(&font_file::FONT_EXTENSIONS)
        .position(|extension| name.ends_with(extension))
}

fn has_name_marker(name: &str, marker: &str) -> bool {
    name.match_indices(marker).any(|(start, matched)| {
        let before = name[..start].chars().next_back();
        let after = name[start + matched.len()..].chars().next();
        before.is_none_or(|c| !c.is_ascii_alphanumeric())
            && after.is_none_or(|c| !c.is_ascii_alphanumeric())
    })
}

/// Strip a single leading "v" from a version tag, but only when it actually
/// prefixes a number ("v1.2.3" -> "1.2.3", "version-2" stays untouched).
fn clean_version_tag(tag: &str) -> String {
    let tag = tag.trim();
    if let Some(rest) = tag.strip_prefix(['v', 'V']) {
        if rest.starts_with(|c: char| c.is_ascii_digit()) {
            return rest.to_string();
        }
    }
    tag.to_string()
}

/// Best-effort guess at which forge a URL belongs to, used when the user has
/// not picked one. Forgejo has no canonical host — an instance can be at any
/// domain — so only the public flagship and hosts that name the software are
/// recognised here; everything else has to be selected explicitly in the Add
/// Program dialog. Only the host counts: a repository may well be called
/// `gitlab-tools`.
pub fn detect_source_type(url: &str) -> Option<SourceType> {
    let host = url_host(url)?;
    if host == "github.com" || host.ends_with(".github.com") {
        Some(SourceType::GitHub)
    } else if host.contains("gitlab") {
        Some(SourceType::GitLab)
    } else if looks_like_forgejo_host(&host) {
        Some(SourceType::Forgejo)
    } else {
        None
    }
}

/// Fails when the adapter for `source_type` cannot read a repository from this
/// address, with the reason. GitLab has no adapter that could tell.
pub(crate) fn validate_repo_url(source_type: SourceType, url: &str) -> Result<()> {
    match source_type {
        SourceType::GitHub => GitHubAdapter::parse_github_url(url).map(drop),
        SourceType::Forgejo => parse_forgejo_url(url).map(drop),
        SourceType::GitLab => Ok(()),
    }
}

/// The lowercased host of a URL, with any userinfo prefix and port removed.
/// A bracketed IPv6 literal comes back truncated, which does not matter here:
/// the only caller matches host *names* against forge software, and an IP
/// literal never carries one, so such a URL falls through to "not detected"
/// and the user picks the source type by hand.
fn url_host(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split(':').next()?;
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Codeberg is the public Forgejo instance, and self-hosters overwhelmingly
/// name the host after the software (`forgejo.example.org`, `git.gitea.io`).
/// Gitea counts because Forgejo's API is a superset of the one this adapter
/// uses.
fn looks_like_forgejo_host(host: &str) -> bool {
    host == "codeberg.org"
        || host.ends_with(".codeberg.org")
        || host
            .split('.')
            .any(|label| label.contains("forgejo") || label.contains("gitea"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux_system::fixtures;

    fn asset(name: &str) -> ReleaseAsset {
        ReleaseAsset {
            name: name.to_string(),
            browser_download_url: "url".to_string(),
            size: 100,
        }
    }

    /// The Linux picker on Ubuntu, for tests in which the distribution makes
    /// no difference.
    fn find_linux_asset_for_arch<'a>(
        assets: impl IntoIterator<Item = &'a ReleaseAsset>,
        target_arch: CpuArch,
    ) -> Option<&'a ReleaseAsset> {
        let ubuntu = fixtures::system(fixtures::UBUNTU);
        find_linux_asset(assets, target_arch, &ubuntu, None)
    }

    /// What an x86_64 system takes from a release with these files.
    fn pick_on<'a>(
        system: &LinuxSystem,
        names: &[&'a str],
        installed: Option<PackageFormat>,
    ) -> Option<&'a str> {
        let assets: Vec<_> = names.iter().map(|name| asset(name)).collect();
        let picked = find_linux_asset(&assets, CpuArch::X86_64, system, installed)?;
        names.iter().copied().find(|name| *name == picked.name)
    }

    /// An asset name the picker accepts on the platform these tests run on,
    /// whatever the CPU: universal on macOS, architecture-unmarked on Linux.
    fn compatible_asset_name(stem: &str) -> String {
        if cfg!(target_os = "macos") {
            format!("{stem}-macos-universal.dmg")
        } else {
            format!("{stem}.AppImage")
        }
    }

    #[test]
    fn test_parse_github_url_basic() {
        assert_eq!(
            GitHubAdapter::parse_github_url("https://github.com/owner/repo").unwrap(),
            ("owner".to_string(), "repo".to_string())
        );
        assert_eq!(
            GitHubAdapter::parse_github_url("https://github.com/owner/repo/").unwrap(),
            ("owner".to_string(), "repo".to_string())
        );
        assert_eq!(
            GitHubAdapter::parse_github_url("github.com/owner/repo").unwrap(),
            ("owner".to_string(), "repo".to_string())
        );
    }

    #[test]
    fn test_normalize_repo_url() {
        for url in [
            "https://github.com/Owner/Repo",
            "https://GitHub.com/owner/repo/",
            "https://github.com/owner/repo.git",
            "https://github.com/owner/repo.git/",
            "https://github.com/owner/repo.GIT",
            "http://github.com/owner/repo",
            "https://www.github.com/owner/repo",
            "http://WWW.github.com/owner/repo.Git/",
            "https://github.com/owner/repo?tab=readme",
            "https://github.com/owner/repo/#readme",
            // The adapters also read an address without a scheme or with
            // another one, and one copied from a page below the repository.
            "github.com/owner/repo",
            "www.GitHub.com/owner/repo.git",
            "git://github.com/owner/repo.git",
            " https://github.com/owner/repo ",
            "HTTPS://github.com/owner/repo",
            "https://github.com/owner/repo/releases",
            "https://github.com/owner/repo/releases/tag/v1.0?expanded=true",
            "https://github.com//owner/repo",
        ] {
            assert_eq!(
                super::normalize_repo_url(url),
                "https://github.com/owner/repo",
                "normalizing {}",
                url
            );
        }

        // Credentials in an address are not part of what it names.
        assert_eq!(
            super::normalize_repo_url("https://user:secret@git.example.internal:3000/owner/repo"),
            "https://git.example.internal:3000/owner/repo"
        );
    }

    #[test]
    fn https_is_added_only_to_an_address_without_a_scheme() {
        for (url, expected) in [
            ("github.com/owner/repo", "https://github.com/owner/repo"),
            (
                " git.example.org:3000/owner/repo ",
                "https://git.example.org:3000/owner/repo",
            ),
            (
                "https://github.com/owner/repo",
                "https://github.com/owner/repo",
            ),
            // As a web page may write its links.
            ("//github.com/owner/repo", "https://github.com/owner/repo"),
            // An instance without a certificate stays reachable.
            (
                "http://192.168.1.10:3000/owner/repo",
                "http://192.168.1.10:3000/owner/repo",
            ),
            // A blank address stays blank, for the import to refuse it.
            (" ", ""),
        ] {
            assert_eq!(with_https(url), expected, "{url}");
        }
    }

    #[test]
    fn different_repositories_keep_different_addresses() {
        let addresses = [
            "https://github.com/owner/repo",
            "https://github.com/owner/repo2",
            "https://github.com/other/repo",
            "git://github.com/owner/repo3",
            "https://codeberg.org/owner/repo",
            "https://git.example.org:3000/owner/repo",
            "https://git.example.org/owner/repo",
            // GitLab nests projects in groups.
            "https://gitlab.com/group/tools/one",
            "https://gitlab.com/group/tools/two",
        ];
        let normalized: std::collections::HashSet<String> = addresses
            .iter()
            .map(|url| super::normalize_repo_url(url))
            .collect();

        assert_eq!(normalized.len(), addresses.len(), "{normalized:?}");
    }

    #[test]
    fn test_parse_github_url_extra_segments() {
        // URLs deeper than the repo root should still resolve to owner/repo
        assert_eq!(
            GitHubAdapter::parse_github_url("https://github.com/owner/repo/releases/latest")
                .unwrap(),
            ("owner".to_string(), "repo".to_string())
        );
        assert_eq!(
            GitHubAdapter::parse_github_url("https://github.com/owner/repo/tree/main/src").unwrap(),
            ("owner".to_string(), "repo".to_string())
        );
    }

    #[test]
    fn test_parse_github_url_git_suffix_and_query() {
        assert_eq!(
            GitHubAdapter::parse_github_url("https://github.com/owner/repo.git").unwrap(),
            ("owner".to_string(), "repo".to_string())
        );
        assert_eq!(
            GitHubAdapter::parse_github_url("https://github.com/Owner/Repo.GIT").unwrap(),
            ("Owner".to_string(), "Repo".to_string())
        );
        assert_eq!(
            GitHubAdapter::parse_github_url("https://github.com/owner/repo?tab=readme").unwrap(),
            ("owner".to_string(), "repo".to_string())
        );
        assert_eq!(
            GitHubAdapter::parse_github_url("https://github.com/owner/repo?from=https://a.org/b/c")
                .unwrap(),
            ("owner".to_string(), "repo".to_string())
        );
        assert_eq!(
            GitHubAdapter::parse_github_url("https://www.github.com/owner/repo#readme").unwrap(),
            ("owner".to_string(), "repo".to_string())
        );
    }

    #[test]
    fn test_parse_github_url_accepts_unusual_names() {
        // Not what GitHub lets you register today, but such accounts exist:
        // managed users have an underscore, old accounts odd hyphens.
        for (owner, repo) in [
            ("anna_example", ".github"),
            ("-old--name-", "repo.js"),
            ("0", "_"),
        ] {
            assert_eq!(
                GitHubAdapter::parse_github_url(&format!("https://github.com/{owner}/{repo}"))
                    .unwrap(),
                (owner.to_string(), repo.to_string())
            );
        }
    }

    #[test]
    fn test_parse_github_url_invalid() {
        for url in [
            "https://github.com/owner",
            "https://github.com/",
            "https://example.com/owner/repo",
            "not a url",
            // Other hosts that only look like GitHub.
            "https://github.com.example.org/owner/repo",
            "https://github.com@example.org/owner/repo",
            // Copied along with what stood around it.
            "https://github.com/owner/repo)",
            "<https://github.com/owner/repo>",
            "https://github.com/owner/repo, a program",
            // These would ask GitHub's API for something else.
            "https://github.com/owner/..",
            "https://github.com/./repo",
            "https://github.com/%2e%2e/repo",
        ] {
            assert!(
                GitHubAdapter::parse_github_url(url).is_err(),
                "expected error for {}",
                url
            );
        }
    }

    #[test]
    fn test_parse_forgejo_url_accepts_any_host() {
        for (url, expected) in [
            (
                "https://codeberg.org/owner/repo",
                ("https://codeberg.org", "owner", "repo"),
            ),
            (
                "https://git.example.internal/owner/repo/",
                ("https://git.example.internal", "owner", "repo"),
            ),
            // Scheme-less input is assumed to be https, like the GitHub parser.
            (
                "git.example.internal/owner/repo",
                ("https://git.example.internal", "owner", "repo"),
            ),
            // A plain-http instance on a non-standard port stays intact.
            (
                "http://192.168.1.10:3000/owner/repo",
                ("http://192.168.1.10:3000", "owner", "repo"),
            ),
            // Case is normalized on the host only: Forgejo paths are the
            // repository's own spelling.
            (
                "https://Git.Example.INTERNAL/Owner/Repo",
                ("https://git.example.internal", "Owner", "Repo"),
            ),
            (
                "https://git.example.internal/owner/repo.git",
                ("https://git.example.internal", "owner", "repo"),
            ),
            (
                "https://git.example.internal/Owner/Repo.GIT",
                ("https://git.example.internal", "Owner", "Repo"),
            ),
            (
                "https://git.example.internal/a.b-c_d/.profile",
                ("https://git.example.internal", "a.b-c_d", ".profile"),
            ),
            (
                "https://git.example.internal/owner/repo?tab=releases",
                ("https://git.example.internal", "owner", "repo"),
            ),
            (
                "https://git.example.internal/owner/repo#readme",
                ("https://git.example.internal", "owner", "repo"),
            ),
            // Anything past the repository is ignored.
            (
                "https://git.example.internal/owner/repo/releases/tag/v1.0.0",
                ("https://git.example.internal", "owner", "repo"),
            ),
            (
                "https://git.example.internal/owner/repo/src/branch/main",
                ("https://git.example.internal", "owner", "repo"),
            ),
        ] {
            let (base_url, owner, repo) = parse_forgejo_url(url).expect(url);
            assert_eq!(
                (base_url.as_str(), owner.as_str(), repo.as_str()),
                expected,
                "parsing {}",
                url
            );
        }
    }

    #[test]
    fn test_parse_forgejo_url_drops_userinfo() {
        // Credentials belong in the username/application key fields, not in the
        // URL — and they must never end up inside the instance origin.
        let (base_url, owner, repo) =
            parse_forgejo_url("https://user:secret@git.example.internal/owner/repo").unwrap();
        assert_eq!(base_url, "https://git.example.internal");
        assert_eq!((owner.as_str(), repo.as_str()), ("owner", "repo"));
    }

    #[test]
    fn test_parse_forgejo_url_invalid() {
        for url in [
            "https://git.example.internal/owner",
            "https://git.example.internal/",
            "https://git.example.internal",
            "not a url",
            "ftp://git.example.internal/owner/repo",
            "javascript://x/owner/repo",
            "https://git.example.internal/owner/repo)",
            "https://git.example.internal/owner/..",
            "https://git.example.internal/%2e%2e/repo",
        ] {
            assert!(
                parse_forgejo_url(url).is_err(),
                "expected error for {}",
                url
            );
        }
    }

    #[test]
    fn test_detect_source_type() {
        for (url, expected) in [
            ("https://github.com/owner/repo", Some(SourceType::GitHub)),
            ("https://gitlab.com/owner/repo", Some(SourceType::GitLab)),
            ("https://codeberg.org/owner/repo", Some(SourceType::Forgejo)),
            ("https://Codeberg.org/owner/repo", Some(SourceType::Forgejo)),
            (
                "https://forgejo.example.org/owner/repo",
                Some(SourceType::Forgejo),
            ),
            (
                "https://gitea.example.org/owner/repo",
                Some(SourceType::Forgejo),
            ),
            // A private instance on an unremarkable host can't be guessed; the
            // user picks Forgejo explicitly in the dialog instead.
            ("https://git.example.internal/owner/repo", None),
            ("https://example.com/downloads", None),
            ("GitHub.com/owner/repo", Some(SourceType::GitHub)),
            (
                "https://www.github.com/owner/repo",
                Some(SourceType::GitHub),
            ),
            (
                "https://gitlab.example.org/owner/repo",
                Some(SourceType::GitLab),
            ),
            // Only the host counts, not a repository named after a forge.
            (
                "https://codeberg.org/owner/gitlab-tools",
                Some(SourceType::Forgejo),
            ),
            (
                "https://forgejo.example.org/mirrors/github.com",
                Some(SourceType::Forgejo),
            ),
            (
                "https://github.com/owner/gitlab-runner",
                Some(SourceType::GitHub),
            ),
            ("https://git.example.internal/owner/gitlab-tools", None),
            ("https://github.com.example.org/owner/repo", None),
            ("https://notgithub.com/owner/repo", None),
        ] {
            assert_eq!(detect_source_type(url), expected, "detecting {}", url);
        }
    }

    #[test]
    fn test_credentials_drop_blank_entries() {
        let blank = ForgeCredentials::new(Some("   ".to_string()), Some(String::new()));
        assert_eq!(blank, ForgeCredentials::default());
        assert!(blank.username().is_none());
        assert!(blank.token().is_none());

        let trimmed = ForgeCredentials::new(Some(" alice ".to_string()), Some(" key ".to_string()));
        assert_eq!(trimmed.username(), Some("alice"));
        assert_eq!(trimmed.token(), Some("key"));
    }

    #[test]
    fn test_plaintext_http_is_recognised() {
        // Drives the warning logged before an application key goes out over a
        // connection anyone on the path can read.
        for url in [
            "http://192.168.1.10:3000/owner/repo",
            "HTTP://git.example.internal/owner/repo",
            "  http://git.example.internal/owner/repo",
        ] {
            assert!(is_plaintext_http(url), "expected plain HTTP: {url}");
        }
        for url in [
            "https://git.example.internal/owner/repo",
            "HTTPS://git.example.internal/owner/repo",
            // Not a scheme — a host that merely starts with the same letters.
            "https://http.example.internal/owner/repo",
            "http",
            "",
            // Byte 7 falls inside the two-byte "é": slicing here would panic.
            "http:/éxample.internal/owner/repo",
        ] {
            assert!(!is_plaintext_http(url), "expected not plain HTTP: {url}");
        }
    }

    #[test]
    fn test_debug_output_redacts_the_application_key() {
        // A stray `{:?}` must never put the key in the log — including through
        // a type that merely holds the credentials.
        let credentials =
            ForgeCredentials::new(Some("alice".to_string()), Some("key123".to_string()));
        let auth = DownloadAuth {
            credentials: credentials.clone(),
            origin: "https://git.example.internal".to_string(),
        };

        for rendered in [format!("{:?}", credentials), format!("{:?}", auth)] {
            assert!(!rendered.contains("key123"), "leaked the key: {rendered}");
            assert!(rendered.contains(crate::models::REDACTED), "{rendered}");
            // The username is not a secret and stays readable.
            assert!(rendered.contains("alice"), "{rendered}");
        }
    }

    /// The `Authorization` header the credentials produce, read back off a
    /// built request so the assertion covers what actually goes over the wire.
    fn authorization_header(credentials: &ForgeCredentials) -> Option<String> {
        let request = credentials
            .authorize(
                http_client().get("https://git.example.internal/"),
                "https://git.example.internal/",
            )
            .build()
            .unwrap();
        request
            .headers()
            .get(reqwest::header::AUTHORIZATION)
            .map(|value| value.to_str().unwrap().to_string())
    }

    #[test]
    fn test_username_and_key_authenticate_with_basic() {
        // Forgejo reads an application key out of the Basic password, and Basic
        // also works on the web routes that serve release assets.
        let credentials =
            ForgeCredentials::new(Some("alice".to_string()), Some("key123".to_string()));
        let expected = format!(
            "Basic {}",
            base64_standard(format!("{}:{}", "alice", "key123").as_bytes())
        );
        assert_eq!(authorization_header(&credentials), Some(expected));
    }

    #[test]
    fn test_key_without_username_uses_the_token_scheme() {
        let credentials = ForgeCredentials::new(None, Some("key123".to_string()));
        assert_eq!(
            authorization_header(&credentials),
            Some("token key123".to_string())
        );
    }

    #[test]
    fn test_no_key_sends_no_authorization() {
        assert_eq!(authorization_header(&ForgeCredentials::default()), None);
        // A username on its own authenticates nothing.
        assert_eq!(
            authorization_header(&ForgeCredentials::new(Some("alice".to_string()), None)),
            None
        );
    }

    /// Minimal standard-alphabet base64, so the Basic auth test asserts against
    /// an independently computed value rather than reqwest's own encoder.
    fn base64_standard(input: &[u8]) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in input.chunks(3) {
            let b = [
                chunk[0],
                chunk.get(1).copied().unwrap_or(0),
                chunk.get(2).copied().unwrap_or(0),
            ];
            let bits = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(ALPHABET[(bits >> (18 - 6 * i)) as usize & 0x3f] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[test]
    fn test_download_auth_is_scoped_to_the_instance() {
        let adapter = ForgejoAdapter::new(ForgeCredentials::new(
            Some("alice".to_string()),
            Some("key123".to_string()),
        ));
        let auth = adapter
            .download_auth("https://git.example.internal/owner/repo")
            .unwrap();

        let header = |url: &str| {
            auth.authorize(http_client().get(url), url)
                .build()
                .unwrap()
                .headers()
                .get(reqwest::header::AUTHORIZATION)
                .map(|value| value.to_str().unwrap().to_string())
        };

        // Assets served by the instance itself get the credentials...
        assert!(
            header("https://git.example.internal/owner/repo/releases/download/v1/App.dmg")
                .is_some()
        );
        // ...anywhere else does not, however the asset URL got there.
        assert_eq!(header("https://cdn.example.com/App.dmg"), None);
        assert_eq!(
            header("http://git.example.internal/owner/repo/releases/download/v1/App.dmg"),
            None
        );
    }

    #[test]
    fn test_same_origin() {
        assert!(same_origin(
            "https://git.example.internal/a/b",
            "https://git.example.internal"
        ));
        // A stored scheme-less URL is read as https, matching its asset URLs.
        assert!(same_origin(
            "https://codeberg.org/owner/repo",
            "codeberg.org"
        ));
        // The default port is implied, so it may be written either way.
        assert!(same_origin(
            "https://git.example.internal:443/a/b",
            "https://git.example.internal"
        ));
        assert!(!same_origin(
            "https://git.example.internal:3000/a/b",
            "https://git.example.internal"
        ));
        assert!(!same_origin(
            "https://evil.example.com/a/b",
            "https://git.example.internal"
        ));
        // A host suffix is not the same origin.
        assert!(!same_origin(
            "https://git.example.internal.evil.com/a/b",
            "https://git.example.internal"
        ));
        assert!(!same_origin("", "https://git.example.internal"));
    }

    #[test]
    fn test_forgejo_error_explains_credential_failures() {
        for status in [
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::FORBIDDEN,
        ] {
            assert!(forgejo_error(status).contains("application key"));
        }
        assert!(
            forgejo_error(reqwest::StatusCode::INTERNAL_SERVER_ERROR).contains("Forgejo API error")
        );
    }

    #[test]
    fn test_forge_release_shape_is_shared_by_both_forges() {
        // Field-for-field, a Forgejo release payload deserializes like a GitHub
        // one — the reason a single adapter-agnostic type is enough. Extra
        // Forgejo-only fields are ignored. Assets for both platforms, so the
        // pick works wherever this test runs.
        let payload = r#"{
            "tag_name": "v2.1.0",
            "body": "notes",
            "draft": false,
            "prerelease": false,
            "html_url": "https://git.example.internal/owner/repo/releases/tag/v2.1.0",
            "assets": [
                {
                    "id": 7,
                    "name": "App-macos-universal.dmg",
                    "size": 4096,
                    "uuid": "8e0f",
                    "browser_download_url": "https://git.example.internal/owner/repo/releases/download/v2.1.0/App-macos-universal.dmg"
                },
                {
                    "id": 8,
                    "name": "App.AppImage",
                    "size": 4096,
                    "uuid": "8e10",
                    "browser_download_url": "https://git.example.internal/owner/repo/releases/download/v2.1.0/App.AppImage"
                }
            ]
        }"#;

        let release: ForgeRelease = serde_json::from_str(payload).unwrap();
        let release = release.build_release(None, None).unwrap();
        assert_eq!(release.version, "2.1.0");
        assert_eq!(release.file_name, compatible_asset_name("App"));
        assert_eq!(release.file_size, Some(4096));
        assert_eq!(release.release_notes.as_deref(), Some("notes"));
        assert!(release
            .download_url
            .starts_with("https://git.example.internal/"));
    }

    struct RecordedRequest {
        target: String,
        authorization: Option<String>,
        range: Option<String>,
    }

    enum MockResponse {
        /// A status and a JSON body, in which `{address}` stands for the
        /// mock's own address.
        Json(u16, String),
        /// A file, served like a forge serves one: a `Range` request gets
        /// 206 Partial Content and just those bytes.
        File(Vec<u8>),
        /// A file served whole, as by a server that ignores `Range`.
        WholeFile(Vec<u8>),
    }

    fn header_value(lines: &[&str], name: &str) -> Option<String> {
        lines
            .iter()
            .find(|line| {
                line.split_once(':')
                    .is_some_and(|(header, _)| header.eq_ignore_ascii_case(name))
            })
            .and_then(|line| line.split_once(':'))
            .map(|(_, value)| value.trim().to_string())
    }

    /// The bytes a `bytes=<first>-<last>` range selects, clipped to the file.
    fn ranged(file: &[u8], range: &str) -> Vec<u8> {
        let (first, last) = range
            .strip_prefix("bytes=")
            .and_then(|range| range.split_once('-'))
            .unwrap();
        let first: usize = first.parse().unwrap();
        let end = (last.parse::<usize>().unwrap() + 1).min(file.len());
        file[first.min(end)..end].to_vec()
    }

    /// A stand-in for a Forgejo instance: answers with canned responses in
    /// order and records what was asked for, so the adapter's URL building,
    /// fallback and authentication can be exercised without a network.
    async fn mock_forge(
        responses: Vec<(u16, String)>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
    ) {
        mock_forge_serving(
            responses
                .into_iter()
                .map(|(status, body)| MockResponse::Json(status, body))
                .collect(),
        )
        .await
    }

    async fn mock_forge_serving(
        responses: Vec<MockResponse>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = std::sync::Arc::clone(&requests);

        let own_address = address.clone();
        tokio::spawn(async move {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };

                let mut buffer = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                    }
                    if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }

                let text = String::from_utf8_lossy(&buffer).to_string();
                let lines: Vec<&str> = text.lines().collect();
                let target = lines
                    .first()
                    .and_then(|line| line.split(' ').nth(1))
                    .unwrap_or_default()
                    .to_string();
                let authorization = header_value(&lines, "authorization");
                let range = header_value(&lines, "range");
                recorder.lock().unwrap().push(RecordedRequest {
                    target,
                    authorization,
                    range: range.clone(),
                });

                let (status, content_type, body) = match response {
                    MockResponse::Json(status, body) => (
                        status,
                        "application/json",
                        body.replace("{address}", &own_address).into_bytes(),
                    ),
                    MockResponse::File(file) => match range {
                        Some(range) => (206, "application/octet-stream", ranged(&file, &range)),
                        None => (200, "application/octet-stream", file),
                    },
                    MockResponse::WholeFile(file) => (200, "application/octet-stream", file),
                };
                let reason = match status {
                    200 => "OK",
                    206 => "Partial Content",
                    401 => "Unauthorized",
                    404 => "Not Found",
                    _ => "Error",
                };
                // Closing each connection keeps the accept loop above in step
                // with the requests instead of racing keep-alive reuse.
                let head = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    status,
                    reason,
                    content_type,
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.flush().await;
            }
        });

        (address, requests)
    }

    fn forgejo_release_json(tag: &str, draft: bool, asset: &str) -> String {
        format!(
            r#"{{
                "tag_name": "{tag}",
                "body": "notes for {tag}",
                "draft": {draft},
                "prerelease": false,
                "assets": [
                    {{
                        "name": "{asset}",
                        "size": 1024,
                        "browser_download_url": "https://forge.invalid/download/{asset}"
                    }}
                ]
            }}"#
        )
    }

    #[tokio::test]
    async fn test_forgejo_reads_the_latest_release_with_credentials() {
        let (address, requests) = mock_forge(vec![(
            200,
            forgejo_release_json("v1.4.0", false, &compatible_asset_name("App")),
        )])
        .await;

        let adapter = ForgejoAdapter::new(ForgeCredentials::new(
            Some("alice".to_string()),
            Some("key123".to_string()),
        ));
        let release = adapter
            .get_latest_release(&format!("{}/owner/repo", address), None, None)
            .await
            .unwrap();

        assert_eq!(release.version, "1.4.0");
        assert_eq!(release.file_name, compatible_asset_name("App"));
        assert_eq!(release.file_size, Some(1024));

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].target,
            "/api/v1/repos/owner/repo/releases/latest"
        );
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some(format!("Basic {}", base64_standard(b"alice:key123")).as_str())
        );
    }

    #[tokio::test]
    async fn test_forgejo_falls_back_to_the_release_list() {
        // Forgejo's `releases/latest` 404s for a repository that only publishes
        // prereleases, exactly like GitHub's.
        let (address, requests) = mock_forge(vec![
            (404, "{}".to_string()),
            (
                200,
                // Architecture-neutral assets so the fixture picks the same
                // release whatever CPU the tests run on.
                format!(
                    "[{}, {}]",
                    forgejo_release_json("v2.0.0-rc.1", true, &compatible_asset_name("Draft")),
                    forgejo_release_json("v1.9.0", false, &compatible_asset_name("App"))
                ),
            ),
        ])
        .await;

        let adapter = ForgejoAdapter::new(ForgeCredentials::default());
        let release = adapter
            .get_latest_release(&format!("{}/owner/repo", address), None, None)
            .await
            .unwrap();

        // The draft is skipped, so the newest published release wins.
        assert_eq!(release.version, "1.9.0");

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].target,
            "/api/v1/repos/owner/repo/releases?limit=10"
        );
        // Nothing to authenticate with, so nothing is sent.
        assert!(requests[1].authorization.is_none());
    }

    #[tokio::test]
    async fn test_forgejo_missing_repository_points_at_the_credentials() {
        // A private repository the credentials cannot see 404s just like a
        // repository that does not exist, so the message has to cover both.
        // The latest release, the release list, the file listing and the
        // repository itself all 404.
        let (address, _) = mock_forge(vec![(404, "{}".to_string()); 4]).await;

        let adapter = ForgejoAdapter::new(ForgeCredentials::default());
        let error = adapter
            .get_latest_release(&format!("{}/owner/repo", address), None, None)
            .await
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("application key"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn test_forgejo_rejected_credentials_are_reported_plainly() {
        let (address, _) = mock_forge(vec![(401, "{}".to_string())]).await;

        let adapter = ForgejoAdapter::new(ForgeCredentials::new(
            Some("alice".to_string()),
            Some("wrong".to_string()),
        ));
        let error = adapter
            .get_latest_release(&format!("{}/owner/repo", address), None, None)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("401"), "unexpected error: {error}");
        assert!(
            error.contains("username and application key"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_clean_version_tag() {
        assert_eq!(clean_version_tag("v1.2.3"), "1.2.3");
        assert_eq!(clean_version_tag("1.2.3"), "1.2.3");
        assert_eq!(clean_version_tag("V2.0"), "2.0");
        assert_eq!(clean_version_tag("version-2"), "version-2");
        assert_eq!(clean_version_tag("vapor"), "vapor");
    }

    #[test]
    fn test_asset_extension_requires_dot() {
        // "checksums-dmg" must not be mistaken for a .dmg file
        let assets = vec![asset("checksums-dmg"), asset("MyApp-macos.zip")];

        let selected = find_macos_asset_for_arch(&assets, target_cpu_arch()).unwrap();
        assert_eq!(selected.name, "MyApp-macos.zip");
    }

    #[test]
    fn test_ferrite_asset_selection() {
        // Reproduction case from user: Ferrite v0.2.3
        // Should favor macos tar.gz over windows zip
        let assets = vec![
            asset("ferrite-linux-x64.tar.gz"),
            asset("ferrite-macos-arm64.tar.gz"),
            asset("ferrite-macos-x64.tar.gz"),
            asset("ferrite-windows-x64.zip"),
        ];

        let selected = find_macos_asset_for_arch(&assets, target_cpu_arch()).unwrap();
        // Definitely a macOS tar.gz, never the windows zip
        assert!(selected.name.contains("macos"));
        assert!(selected.name.ends_with("tar.gz"));
    }

    #[test]
    fn test_universal_preferred() {
        let assets = vec![
            asset("tool-x86_64.dmg"),
            asset("tool-universal.dmg"),
            asset("tool-arm64.dmg"),
        ];
        for target_arch in [CpuArch::Arm64, CpuArch::X86_64] {
            let selected = find_macos_asset_for_arch(&assets, target_arch).unwrap();
            assert_eq!(selected.name, "tool-universal.dmg");
        }
    }

    #[test]
    fn test_native_arch_preferred_for_each_target() {
        let assets = vec![
            asset("tool-macos-x86_64.dmg"),
            asset("tool-macos-arm64.dmg"),
        ];
        for (target_arch, expected) in [
            (CpuArch::Arm64, "tool-macos-arm64.dmg"),
            (CpuArch::X86_64, "tool-macos-x86_64.dmg"),
        ] {
            let selected = find_macos_asset_for_arch(&assets, target_arch).unwrap();
            assert_eq!(selected.name, expected);
        }
    }

    #[test]
    fn test_asset_selection_wrapper_dispatches_to_build_target() {
        // Assets for both platforms and both CPUs, so the wrapper has a valid
        // pick wherever this test runs. Every Linux system takes an AppImage.
        let assets = vec![
            asset("tool-macos-x86_64.dmg"),
            asset("tool-macos-arm64.dmg"),
            asset("tool-linux-x86_64.AppImage"),
            asset("tool-linux-arm64.AppImage"),
        ];

        let expected = if cfg!(target_os = "macos") {
            find_macos_asset_for_arch(&assets, target_cpu_arch()).unwrap()
        } else {
            find_linux_asset_for_arch(&assets, target_cpu_arch()).unwrap()
        };
        let selected = find_compatible_asset(&assets, None, None).unwrap();
        assert_eq!(selected.name, expected.name);
    }

    #[test]
    fn test_dmg_fallback_without_keywords() {
        // dmg is macOS-specific, so it may match without a keyword
        let assets = vec![asset("MyTool-1.2.3.dmg")];
        let selected = find_macos_asset_for_arch(&assets, target_cpu_arch()).unwrap();
        assert_eq!(selected.name, "MyTool-1.2.3.dmg");
    }

    #[test]
    fn test_generic_archives_require_macos_marker() {
        let assets = vec![
            asset("tool-windows-arm64.zip"),
            asset("tool-linux-x86_64.tar.gz"),
            asset("tool-arm64.zip"),
            asset("tool-x86_64.tar.gz"),
        ];
        for target_arch in [CpuArch::Arm64, CpuArch::X86_64] {
            assert!(find_macos_asset_for_arch(&assets, target_arch).is_none());
        }
    }

    #[test]
    fn test_architecture_compatibility_precedes_package_preference() {
        let cases: &[(CpuArch, &[&str], &str)] = &[
            (
                CpuArch::Arm64,
                &["tool-macos-x86_64.dmg", "tool-macos-arm64.zip"],
                "tool-macos-arm64.zip",
            ),
            (
                CpuArch::X86_64,
                &["tool-macos-arm64.dmg", "tool-macos-x86_64.zip"],
                "tool-macos-x86_64.zip",
            ),
        ];

        for (target_arch, names, expected) in cases {
            let assets: Vec<_> = names.iter().map(|name| asset(name)).collect();
            let selected = find_macos_asset_for_arch(&assets, *target_arch).unwrap();
            assert_eq!(selected.name, *expected);
        }
    }

    #[test]
    fn test_equal_scores_use_asset_name_as_tiebreaker() {
        for names in [
            ["tool-macos-x86_64-zeta.dmg", "tool-macos-x86_64-alpha.dmg"],
            ["tool-macos-x86_64-alpha.dmg", "tool-macos-x86_64-zeta.dmg"],
        ] {
            let assets: Vec<_> = names.iter().map(|name| asset(name)).collect();
            let selected = find_macos_asset_for_arch(&assets, CpuArch::X86_64).unwrap();
            assert_eq!(selected.name, "tool-macos-x86_64-alpha.dmg");
        }
    }

    #[test]
    fn test_explicit_non_macos_markers_are_rejected() {
        let cases: &[(CpuArch, &[&str], &str)] = &[
            (
                CpuArch::Arm64,
                &["tool-linux-arm64.dmg", "tool-macos-arm64.zip"],
                "tool-macos-arm64.zip",
            ),
            (
                CpuArch::X86_64,
                &["tool-windows-x86_64.pkg", "tool-macos-x86_64.zip"],
                "tool-macos-x86_64.zip",
            ),
        ];

        for (target_arch, names, expected) in cases {
            let assets: Vec<_> = names.iter().map(|name| asset(name)).collect();
            let selected = find_macos_asset_for_arch(&assets, *target_arch).unwrap();
            assert_eq!(selected.name, *expected);
        }
    }

    #[test]
    fn test_intel_fallback_is_apple_silicon_only() {
        let assets = vec![
            asset("tool-windows-x86_64.pkg"),
            asset("tool-macos-x86_64.dmg"),
        ];
        assert_eq!(
            find_macos_asset_for_arch(&assets, CpuArch::Arm64)
                .unwrap()
                .name,
            "tool-macos-x86_64.dmg"
        );

        let assets = vec![asset("tool-macos-arm64.dmg")];
        assert!(find_macos_asset_for_arch(&assets, CpuArch::X86_64).is_none());
    }

    #[test]
    fn test_unsupported_cpu_assets_are_rejected() {
        for (target_arch, name) in [
            (CpuArch::Arm64, "tool-macos-armv7.dmg"),
            (CpuArch::Arm64, "tool-macos-x86_32.dmg"),
            (CpuArch::Arm64, "tool-macos-i786.dmg"),
            (CpuArch::X86_64, "tool-macos-arm64.dmg"),
            (CpuArch::X86_64, "tool-macos-x86_32.dmg"),
            (CpuArch::X86_64, "tool-macos-i786.dmg"),
        ] {
            let assets = vec![asset(name)];
            assert!(find_macos_asset_for_arch(&assets, target_arch).is_none());
        }
    }

    /// The names of a real release that ships almost every format.
    const EVERY_FORMAT: [&str; 11] = [
        "rustdesk-1.3.8-0-x86_64.pkg.tar.zst",
        "rustdesk-1.3.8-0.aarch64-suse.rpm",
        "rustdesk-1.3.8-0.aarch64.rpm",
        "rustdesk-1.3.8-0.x86_64-suse.rpm",
        "rustdesk-1.3.8-0.x86_64.rpm",
        "rustdesk-1.3.8-aarch64.deb",
        "rustdesk-1.3.8-x86_64.AppImage",
        "rustdesk-1.3.8-x86_64.deb",
        "rustdesk-1.3.8-x86_64.dmg",
        "rustdesk-1.3.8-x86_64.exe",
        "rustdesk-1.3.8-x86_64.flatpak",
    ];

    #[test]
    fn every_linux_system_gets_the_format_it_installs() {
        for (system, expected) in [
            (
                fixtures::system(fixtures::UBUNTU),
                "rustdesk-1.3.8-x86_64.deb",
            ),
            (
                fixtures::system(fixtures::FEDORA),
                "rustdesk-1.3.8-0.x86_64.rpm",
            ),
            (
                fixtures::system(fixtures::TUMBLEWEED),
                "rustdesk-1.3.8-0.x86_64-suse.rpm",
            ),
            (
                fixtures::system(fixtures::ARCH),
                "rustdesk-1.3.8-0-x86_64.pkg.tar.zst",
            ),
            (fixtures::silverblue(), "rustdesk-1.3.8-x86_64.flatpak"),
            (
                fixtures::system(fixtures::STEAMOS),
                "rustdesk-1.3.8-x86_64.flatpak",
            ),
            (
                fixtures::system("ID=nixos\n"),
                "rustdesk-1.3.8-x86_64.AppImage",
            ),
        ] {
            assert_eq!(pick_on(&system, &EVERY_FORMAT, None), Some(expected));
        }
    }

    #[test]
    fn an_update_stays_with_the_installed_format() {
        let fedora = fixtures::system(fixtures::FEDORA);
        for (installed, expected) in [
            (PackageFormat::Flatpak, "rustdesk-1.3.8-x86_64.flatpak"),
            (PackageFormat::AppImage, "rustdesk-1.3.8-x86_64.AppImage"),
            (PackageFormat::Rpm, "rustdesk-1.3.8-0.x86_64.rpm"),
        ] {
            assert_eq!(
                pick_on(&fedora, &EVERY_FORMAT, Some(installed)),
                Some(expected)
            );
        }
        // Without that format the release is still an update.
        assert_eq!(
            pick_on(
                &fedora,
                &["tool-1.0-1.x86_64.rpm"],
                Some(PackageFormat::Flatpak)
            ),
            Some("tool-1.0-1.x86_64.rpm")
        );
    }

    #[test]
    fn a_package_of_another_family_is_never_picked() {
        let names = ["tool_1.0_amd64.deb", "tool-1.0-1-x86_64.pkg.tar.zst"];
        assert_eq!(
            pick_on(&fixtures::system(fixtures::FEDORA), &names, None),
            None
        );
        // Nor is one that a read-only system cannot install.
        assert_eq!(
            pick_on(
                &fixtures::system(fixtures::STEAMOS),
                &["tool-1.0-1-x86_64.pkg.tar.zst", "tool-1.0-linux.tar.xz"],
                None
            ),
            Some("tool-1.0-linux.tar.xz")
        );
    }

    #[test]
    fn a_build_for_this_distribution_wins_over_one_for_another() {
        let names = [
            "wezterm-1.0-1.centos9.x86_64.rpm",
            "wezterm-1.0-1.fedora41.x86_64.rpm",
            "wezterm-1.0-1.fedora45.x86_64.rpm",
            "wezterm-1.0-1.opensuse_leap.x86_64.rpm",
            "wezterm-1.0-1.opensuse_tumbleweed.x86_64.rpm",
            "wezterm-1.0.Debian12.deb",
            "wezterm-1.0.Ubuntu20.04.AppImage",
            "wezterm-1.0.Ubuntu22.04.arm64.deb",
            "wezterm-1.0.Ubuntu22.04.deb",
            "wezterm-1.0.Ubuntu26.04.deb",
        ];
        for (os_release, expected) in [
            (fixtures::UBUNTU, "wezterm-1.0.Ubuntu22.04.deb"),
            (fixtures::DEBIAN, "wezterm-1.0.Debian12.deb"),
            (fixtures::FEDORA, "wezterm-1.0-1.fedora45.x86_64.rpm"),
            (
                fixtures::TUMBLEWEED,
                "wezterm-1.0-1.opensuse_tumbleweed.x86_64.rpm",
            ),
        ] {
            assert_eq!(
                pick_on(&fixtures::system(os_release), &names, None),
                Some(expected)
            );
        }
        // A package made for another distribution may not even install, so a
        // format that runs anywhere is the better choice.
        assert_eq!(
            pick_on(
                &fixtures::system(fixtures::TUMBLEWEED),
                &["tool-1.fc45.x86_64.rpm", "tool-x86_64.AppImage"],
                None
            ),
            Some("tool-x86_64.AppImage")
        );
        // An archive is not: Fedora installs RHEL's packages too.
        assert_eq!(
            pick_on(
                &fixtures::system(fixtures::FEDORA),
                &["tool-1.el9.x86_64.rpm", "tool-linux-x86_64.tar.gz"],
                None
            ),
            Some("tool-1.el9.x86_64.rpm")
        );
    }

    #[test]
    fn a_build_for_a_later_release_is_the_last_resort() {
        let ubuntu = fixtures::system(fixtures::UBUNTU);
        let names = [
            "tool_1.0_ubuntu26.04_amd64.deb",
            "tool-1.0-linux-x86_64.tar.gz",
        ];
        // Even for a program installed as a deb: this one cannot replace it.
        for installed in [None, Some(PackageFormat::Deb)] {
            assert_eq!(pick_on(&ubuntu, &names, installed), Some(names[1]));
        }
        assert_eq!(pick_on(&ubuntu, &names[..1], None), Some(names[0]));
    }

    #[test]
    fn the_distribution_in_an_appimages_name_only_decides_between_appimages() {
        let names = [
            "tool-ubuntu22.04-x86_64.AppImage",
            "tool-ubuntu24.04-x86_64.AppImage",
            "tool-ubuntu26.04-x86_64.AppImage",
            "tool-1.0-linux-x86_64.tar.gz",
        ];
        for (os_release, expected) in [
            (fixtures::UBUNTU, names[1]),
            (fixtures::FEDORA, names[0]),
            (fixtures::ARCH, names[0]),
        ] {
            let system = fixtures::system(os_release);
            assert_eq!(
                pick_on(&system, &names, None),
                Some(expected),
                "{os_release}"
            );
        }
    }

    #[test]
    fn the_plain_build_wins_over_its_variants() {
        let ubuntu = fixtures::system(fixtures::UBUNTU);
        for names in [
            ["bat-musl_0.26.1_amd64.deb", "bat_0.26.1_amd64.deb"],
            ["tool-linux-x86_64-v3.tar.gz", "tool-linux-x86_64.tar.gz"],
            ["tool-1.0-debug.flatpak", "tool-1.0.flatpak"],
            // A shorter name of another program counts for nothing.
            ["seance.AppImage", "planchette.AppImage"],
        ] {
            assert_eq!(pick_on(&ubuntu, &names, None), Some(names[1]));
        }
    }

    #[test]
    fn packages_without_the_program_are_never_picked() {
        let fedora = fixtures::system(fixtures::FEDORA);
        for name in [
            "tool-1.0-1.src.rpm",
            "tool-debuginfo-1.0-1.x86_64.rpm",
            "tool-debugsource-1.0-1.x86_64.rpm",
        ] {
            assert_eq!(pick_on(&fedora, &[name], None), None, "{name}");
        }
        let names = ["tool-dbgsym_1.0_amd64.deb", "tool_1.0_amd64.deb"];
        assert_eq!(
            pick_on(&fixtures::system(fixtures::UBUNTU), &names, None),
            Some("tool_1.0_amd64.deb")
        );
    }

    #[test]
    fn a_name_without_a_cpu_is_trusted_only_where_it_is_likely() {
        // Flatpaks are often named without one.
        let assets = vec![
            asset("tool-1.0-linux.flatpak"),
            asset("tool-1.0-x86_64.AppImage"),
            asset("tool-1.0-aarch64.AppImage"),
        ];
        let silverblue = fixtures::silverblue();
        for (target_arch, expected) in [
            (CpuArch::X86_64, "tool-1.0-linux.flatpak"),
            (CpuArch::Arm64, "tool-1.0-aarch64.AppImage"),
        ] {
            let selected = find_linux_asset(&assets, target_arch, &silverblue, None).unwrap();
            assert_eq!(selected.name, expected);
        }
        // "all" says that it runs on any CPU.
        let assets = vec![asset("tool_1.0_all.deb"), asset("tool-arm64.AppImage")];
        assert_eq!(
            find_linux_asset_for_arch(&assets, CpuArch::Arm64)
                .unwrap()
                .name,
            "tool_1.0_all.deb"
        );
    }

    #[test]
    fn test_linux_prefers_deb_then_appimage_then_marked_archives() {
        let assets = vec![
            asset("tool-linux-x86_64.tar.gz"),
            asset("tool-x86_64.AppImage"),
            asset("tool-linux-amd64.deb"),
            asset("tool-windows-x64.zip"),
            asset("tool-macos-universal.dmg"),
        ];

        let selected = find_linux_asset_for_arch(&assets, CpuArch::X86_64).unwrap();
        assert_eq!(selected.name, "tool-linux-amd64.deb");

        let without_deb = vec![
            asset("tool-linux-x86_64.tar.gz"),
            asset("tool-x86_64.AppImage"),
            asset("tool-windows-x64.zip"),
        ];
        let selected = find_linux_asset_for_arch(&without_deb, CpuArch::X86_64).unwrap();
        assert_eq!(selected.name, "tool-x86_64.AppImage");
    }

    #[test]
    fn fonts_need_no_platform_marker_and_rank_after_programs() {
        let fonts_only = vec![asset("Inter-Regular.otf"), asset("Inter-Regular.ttf")];
        let with_program = vec![
            asset("Inter-Regular.ttf"),
            asset("tool.dmg"),
            asset("tool.AppImage"),
        ];

        for target_arch in [CpuArch::Arm64, CpuArch::X86_64] {
            let mac_font = find_macos_asset_for_arch(&fonts_only, target_arch).unwrap();
            let linux_font = find_linux_asset_for_arch(&fonts_only, target_arch).unwrap();
            assert_eq!(mac_font.name, "Inter-Regular.ttf");
            assert_eq!(linux_font.name, "Inter-Regular.ttf");

            let mac = find_macos_asset_for_arch(&with_program, target_arch).unwrap();
            let linux = find_linux_asset_for_arch(&with_program, target_arch).unwrap();
            assert_eq!(mac.name, "tool.dmg");
            assert_eq!(linux.name, "tool.AppImage");
        }
    }

    #[test]
    fn test_linux_generic_archives_require_linux_marker() {
        // deb and AppImage are Linux-specific, so they match without a keyword;
        // a bare archive could be anything, source code included.
        let assets = vec![asset("tool-x86_64.tar.gz"), asset("tool-x86_64.zip")];
        assert!(find_linux_asset_for_arch(&assets, CpuArch::X86_64).is_none());

        for name in [
            "tool-linux-x86_64.tar.gz",
            "tool-linux-x86_64.tar.xz",
            "tool-linux-x86_64.tar.zst",
            "tool-x86_64-ubuntu22.04.tgz",
        ] {
            let assets = vec![asset(name)];
            assert_eq!(
                find_linux_asset_for_arch(&assets, CpuArch::X86_64)
                    .unwrap()
                    .name,
                name
            );
        }

        let assets = vec![asset("tool.deb"), asset("tool.AppImage")];
        assert_eq!(
            find_linux_asset_for_arch(&assets, CpuArch::X86_64)
                .unwrap()
                .name,
            "tool.deb"
        );
    }

    #[test]
    fn test_linux_native_arch_preferred_and_foreign_arch_rejected() {
        let assets = vec![asset("tool-linux-amd64.deb"), asset("tool-linux-arm64.deb")];
        for (target_arch, expected) in [
            (CpuArch::Arm64, "tool-linux-arm64.deb"),
            (CpuArch::X86_64, "tool-linux-amd64.deb"),
        ] {
            let selected = find_linux_asset_for_arch(&assets, target_arch).unwrap();
            assert_eq!(selected.name, expected);
        }

        // There is no Rosetta on Linux: an asset for the other CPU is never
        // usable, on either target.
        let assets = vec![asset("tool-linux-arm64.deb")];
        assert!(find_linux_asset_for_arch(&assets, CpuArch::X86_64).is_none());
        let assets = vec![asset("tool-linux-x86_64.AppImage")];
        assert!(find_linux_asset_for_arch(&assets, CpuArch::Arm64).is_none());
    }

    #[test]
    fn a_32_bit_name_counts_only_without_the_native_one() {
        // A cross compiler that runs on x86_64, and a version number.
        for name in [
            "gcc-arm-none-eabi-15-linux-x86_64.tar.xz",
            "tool-1.386-1.x86_64.AppImage",
        ] {
            let assets = vec![asset(name)];
            assert!(find_linux_asset_for_arch(&assets, CpuArch::X86_64).is_some());
            assert!(find_linux_asset_for_arch(&assets, CpuArch::Arm64).is_none());
        }
        // On a Mac, "arm" is Apple silicon.
        let mac_assets = vec![asset("tool-macos-arm.dmg")];
        assert!(find_macos_asset_for_arch(&mac_assets, CpuArch::Arm64).is_some());
    }

    #[test]
    fn armv8_is_the_64_bit_arm() {
        let assets = vec![asset("tool-linux-armv8.deb")];
        assert!(find_linux_asset_for_arch(&assets, CpuArch::Arm64).is_some());
        assert!(find_linux_asset_for_arch(&assets, CpuArch::X86_64).is_none());
    }

    #[test]
    fn test_linux_unmarked_arch_ranks_below_native() {
        let assets = vec![asset("tool-linux.deb"), asset("tool-linux-amd64.deb")];
        let selected = find_linux_asset_for_arch(&assets, CpuArch::X86_64).unwrap();
        assert_eq!(selected.name, "tool-linux-amd64.deb");

        // An unmarked asset is still acceptable when nothing names the CPU.
        let assets = vec![asset("tool-linux.deb")];
        assert!(find_linux_asset_for_arch(&assets, CpuArch::Arm64).is_some());
    }

    #[test]
    fn test_linux_architecture_compatibility_precedes_package_preference() {
        // A native-arch archive beats a foreign-format .deb-less pick: the
        // (architecture, package) rank order matches the macOS picker.
        let assets = vec![
            asset("tool-linux-arm64.AppImage"),
            asset("tool-linux-x86_64.tar.gz"),
        ];
        let selected = find_linux_asset_for_arch(&assets, CpuArch::X86_64).unwrap();
        assert_eq!(selected.name, "tool-linux-x86_64.tar.gz");
    }

    #[test]
    fn test_linux_rejects_other_platforms_and_unsupported_cpus() {
        for name in [
            "tool-macos-universal.dmg",
            "tool-macos-arm64.zip",
            "tool-windows-x64.zip",
            "tool-linux-x86_64.rpm",
            "tool-linux-armv7.deb",
            "tool-linux-i386.deb",
            "tool-linux-riscv64.AppImage",
            // 32-bit x86 by convention, so never runnable on a supported
            // target — and it must not pass as a mere "Linux" marker either.
            "tool-linux32.tar.gz",
            "tool-linux32.AppImage",
            // Debian architecture names: the marker boundary check means the
            // short forms don't match inside them, so each needs its own entry
            // in UNSUPPORTED_CPU_MARKERS.
            "tool_1.0_ppc64el.deb",
            "tool_1.0_armel.deb",
            "tool_1.0_s390x.deb",
            "tool_1.0_mips64el.deb",
            "tool_1.0_loong64.deb",
            "tool_1.0_sparc64.deb",
            // Go's names, and the machine names uname prints.
            "tool_1.0_linux_386.deb",
            "tool_1.0_linux_arm.tar.gz",
            "tool_1.0_linux_armv6l.tar.gz",
            "tool_1.0_linux_mips64le.tar.gz",
            "tool-1.0-armv7l.AppImage",
        ] {
            let assets = vec![asset(name)];
            for target_arch in [CpuArch::Arm64, CpuArch::X86_64] {
                assert!(
                    find_linux_asset_for_arch(&assets, target_arch).is_none(),
                    "should reject {name}"
                );
            }
        }
    }

    /// Obtainintosh tracks itself, so its own release has to be readable by
    /// every build it ships. These are the exact file names the release
    /// workflow produces (Tauri's `<Product>_<version>_<arch>` naming for the
    /// .deb and the AppImage, scripts/build-rpm.sh's and build-flatpak.sh's for
    /// the other Linux packages, tauri-action's for the macOS ones) — if a
    /// bundle target or naming convention changes, the app stops seeing its own
    /// updates, which is precisely the failure nobody notices until a release
    /// is out.
    #[test]
    fn test_obtainintoshs_own_release_assets_are_readable_on_every_shipped_build() {
        let assets = vec![
            asset("Obtainintosh_1.6.0_aarch64.dmg"),
            asset("Obtainintosh_1.6.0_x64.dmg"),
            asset("Obtainintosh_1.6.0_amd64.deb"),
            asset("Obtainintosh_1.6.0_amd64.AppImage"),
            asset("Obtainintosh-1.6.0-linux.flatpak"),
            asset("Obtainintosh-1.6.0-linux.flatpak.sha256"),
            asset("obtainintosh-1.6.0-1.x86_64.rpm"),
        ];

        // The Linux builds are x86_64-only. Each kind of install is updated
        // in kind, and a new one gets the system's own packages.
        for (os_release, installed, expected) in [
            (fixtures::UBUNTU, None, "Obtainintosh_1.6.0_amd64.deb"),
            (fixtures::FEDORA, None, "obtainintosh-1.6.0-1.x86_64.rpm"),
            (
                fixtures::TUMBLEWEED,
                None,
                "obtainintosh-1.6.0-1.x86_64.rpm",
            ),
            (fixtures::ARCH, None, "Obtainintosh_1.6.0_amd64.AppImage"),
            (
                fixtures::FEDORA,
                Some(PackageFormat::Flatpak),
                "Obtainintosh-1.6.0-linux.flatpak",
            ),
            (
                fixtures::UBUNTU,
                Some(PackageFormat::AppImage),
                "Obtainintosh_1.6.0_amd64.AppImage",
            ),
        ] {
            let system = fixtures::system(os_release);
            let selected = find_linux_asset(&assets, CpuArch::X86_64, &system, installed).unwrap();
            assert_eq!(selected.name, expected);
        }
        // Each Mac gets its own architecture's disk image, and never a Linux
        // package — the extension gate keeps .deb/.AppImage out entirely.
        assert_eq!(
            find_macos_asset_for_arch(&assets, CpuArch::Arm64)
                .unwrap()
                .name,
            "Obtainintosh_1.6.0_aarch64.dmg"
        );
        assert_eq!(
            find_macos_asset_for_arch(&assets, CpuArch::X86_64)
                .unwrap()
                .name,
            "Obtainintosh_1.6.0_x64.dmg"
        );
    }

    #[test]
    fn test_linux32_is_never_chosen_over_a_64_bit_build() {
        // The legacy naming pair: both carry a Linux marker and neither spells
        // out a CPU the short markers match, so without linux32/linux64 being
        // classified the name tiebreak would hand over the 32-bit build.
        let assets = vec![asset("tool-linux32.zip"), asset("tool-linux64.zip")];

        let selected = find_linux_asset_for_arch(&assets, CpuArch::X86_64).unwrap();
        assert_eq!(selected.name, "tool-linux64.zip");

        // linux64 names x86_64, so it is not for an arm64 machine at all.
        assert!(find_linux_asset_for_arch(&assets, CpuArch::Arm64).is_none());
    }

    #[test]
    fn test_linux64_counts_as_the_native_architecture() {
        // Ranked as native (0), so it beats an architecture-unmarked build
        // even though that one's package format would otherwise tie.
        let assets = vec![asset("tool-linux.tar.gz"), asset("tool-linux64.tar.gz")];
        let selected = find_linux_asset_for_arch(&assets, CpuArch::X86_64).unwrap();
        assert_eq!(selected.name, "tool-linux64.tar.gz");
    }

    #[test]
    fn test_unsupported_cpu_markers_are_shared_by_both_pickers() {
        // The list exists once so an architecture learned on one platform
        // cannot stay accepted on the other.
        for marker in ["ppc64el", "s390x", "armel", "loong64"] {
            let macos_asset = vec![asset(&format!("tool-macos-{marker}.dmg"))];
            let linux_asset = vec![asset(&format!("tool-linux-{marker}.deb"))];
            for target_arch in [CpuArch::Arm64, CpuArch::X86_64] {
                assert!(
                    find_macos_asset_for_arch(&macos_asset, target_arch).is_none(),
                    "macOS picker should reject {marker}"
                );
                assert!(
                    find_linux_asset_for_arch(&linux_asset, target_arch).is_none(),
                    "Linux picker should reject {marker}"
                );
            }
        }
    }

    #[test]
    fn test_x86_64_assets_survive_the_unsupported_cpu_list() {
        // A bare "x86" marker would also match inside "x86_64"/"x86-64" and
        // reject every 64-bit Intel asset, so it is deliberately absent.
        for name in ["tool-linux-x86_64.deb", "tool-linux-x86-64.AppImage"] {
            let assets = vec![asset(name)];
            assert!(
                find_linux_asset_for_arch(&assets, CpuArch::X86_64).is_some(),
                "should accept {name}"
            );
        }
        let assets = vec![asset("tool-macos-x86_64.dmg")];
        assert!(find_macos_asset_for_arch(&assets, CpuArch::X86_64).is_some());
    }

    fn parse_release(json: &str) -> ForgeRelease {
        serde_json::from_str(json).unwrap()
    }

    fn parse_releases(json: &str) -> Vec<ForgeRelease> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn latest_without_compatible_asset_falls_back_to_an_older_stable_release() {
        let latest = parse_release(include_str!(
            "../test-data/github/latest-missing-compatible-asset.json"
        ));
        assert!(
            !latest.has_compatible_asset(None),
            "fixture should lack a compatible asset"
        );

        let releases = parse_releases(include_str!("../test-data/github/older-stable-valid.json"));
        let selected = select_recent_release(&releases, true, None).unwrap();

        // The newer prerelease is skipped: the repository publishes stable
        // releases, so the user is tracking the stable channel.
        assert_eq!(selected.tag_name, "v1.9.0");
        assert_eq!(selected.build_release(None, None).unwrap().version, "1.9.0");
    }

    #[test]
    fn a_repository_with_only_prereleases_selects_a_compatible_prerelease() {
        let releases = parse_releases(include_str!("../test-data/github/prerelease-only.json"));

        // stable_release_published = false: `releases/latest` 404d.
        let selected = select_recent_release(&releases, false, None).unwrap();

        assert_eq!(selected.tag_name, "v4.0.0-beta.1");
    }

    #[test]
    fn drafts_are_never_selected() {
        let releases = parse_releases(include_str!("../test-data/github/draft-exclusion.json"));

        let selected = select_recent_release(&releases, true, None).unwrap();

        assert_eq!(selected.tag_name, "v2.9.0", "a draft was selected");
    }

    #[test]
    fn no_compatible_stable_release_does_not_silently_switch_channel() {
        let releases = parse_releases(include_str!(
            "../test-data/github/no-compatible-stable-release.json"
        ));

        // A compatible prerelease exists, but the repository publishes stable
        // releases, so switching the user onto it would change the channel
        // they track without saying so.
        let error = select_recent_release(&releases, true, None)
            .unwrap_err()
            .to_string();

        assert!(
            error.contains(&format!(
                "No {PLATFORM_LABEL}-compatible stable release found in the 10 most recent releases"
            )),
            "{error}"
        );
        // The prerelease is there and installable — it is withheld on purpose,
        // not missed.
        assert!(find_compatible_release(&releases, Some(true), None).is_some());
    }

    #[test]
    fn without_a_stable_release_any_published_channel_is_acceptable() {
        // `releases/latest` 404ing does not prove the repository is
        // prerelease-only: its stable releases may all still be drafts, or the
        // forge may be inconsistent about the flag. With no stable expectation
        // to protect, the newest installable published release wins whatever
        // its channel.
        let releases = parse_releases(include_str!(
            "../test-data/github/no-compatible-stable-release.json"
        ));

        let selected = select_recent_release(&releases, false, None).unwrap();

        assert_eq!(selected.tag_name, "v5.1.0-beta.1");
    }

    #[test]
    fn an_empty_release_list_names_the_absence_of_published_releases() {
        // `releases/latest` 404s and the list comes back empty: the repository
        // has published nothing at all, which is a different problem than
        // ten releases that all miss this platform.
        let error = select_recent_release(&[], false, None)
            .unwrap_err()
            .to_string();

        assert!(error.contains("No published releases"), "{error}");
        assert!(error.contains("draft"), "{error}");
        // It must not claim releases exist but miss the platform.
        assert!(!error.contains("compatible"), "{error}");
    }

    #[test]
    fn a_list_of_only_drafts_names_the_absence_of_published_releases() {
        // Reachable only through a token with write access, since drafts are
        // hidden from everyone else: every entry is a draft, each carrying an
        // asset this machine could install, and none of it is published.
        let releases: Vec<ForgeRelease> = ["v2.0.0", "v1.9.0"]
            .iter()
            .map(|tag| {
                serde_json::from_str(&forgejo_release_json(
                    tag,
                    true,
                    &compatible_asset_name("App"),
                ))
                .unwrap()
            })
            .collect();
        assert!(releases.iter().all(|release| release.draft));

        let error = select_recent_release(&releases, false, None)
            .unwrap_err()
            .to_string();

        assert!(error.contains("No published releases"), "{error}");
    }

    #[test]
    fn an_all_draft_window_keeps_the_stable_channel_message_when_latest_answered() {
        // With a write-access token the recent window can be all drafts even
        // though `releases/latest` answered — a published release exists by
        // definition, so the failure must stay about the stable channel, not
        // claim the repository has nothing published at all.
        let releases: Vec<ForgeRelease> = ["v2.0.0"]
            .iter()
            .map(|tag| {
                serde_json::from_str(&forgejo_release_json(
                    tag,
                    true,
                    &compatible_asset_name("App"),
                ))
                .unwrap()
            })
            .collect();
        assert!(releases.iter().all(|release| release.draft));

        let error = select_recent_release(&releases, true, None)
            .unwrap_err()
            .to_string();

        assert!(error.contains("stable"), "{error}");
        assert!(!error.contains("No published releases"), "{error}");
    }

    /// Hauntware 1.9.0: four programs in one release, for every platform.
    const HAUNTWARE_ASSETS: &[&str] = &[
        "planchette-linux-x64.AppImage",
        "planchette-linux-x64.flatpak",
        "planchette-linux-x64.tar.gz",
        "planchette-macos-universal.zip",
        "planchette-windows-x64.zip",
        "planchette_1.9.0-1_amd64.deb",
        "poltergeist-android.apk",
        "poltergeist-ios-unsigned.ipa",
        "poltergeist-linux-x64.AppImage",
        "poltergeist-macos-universal.zip",
        "poltergeist-windows-x64.zip",
        "poltergeist_1.9.0-1_amd64.deb",
        "seance-linux-x64.AppImage",
        "seance-linux-x64.tar.gz",
        "seance-macos-universal.zip",
        "seance-sync-linux-x64.tar.gz",
        "seance-sync-macos-arm64.tar.gz",
        "seance-sync-windows-x64.tar.gz",
        "seance-windows-x64.zip",
        "seance_1.9.0-1_amd64.deb",
        "SHA256SUMS",
    ];

    fn program_filter(name: &str) -> AssetFilter {
        AssetFilter::parse(name).unwrap().unwrap()
    }

    fn release(tag: &str, prerelease: bool, assets: &[&str]) -> ForgeRelease {
        ForgeRelease {
            tag_name: tag.to_string(),
            body: None,
            assets: assets.iter().map(|name| asset(name)).collect(),
            draft: false,
            prerelease,
        }
    }

    #[test]
    fn each_program_of_a_multi_program_release_is_selectable_on_every_target() {
        let assets: Vec<ReleaseAsset> = HAUNTWARE_ASSETS.iter().map(|name| asset(name)).collect();
        let cases = [
            (
                "planchette",
                CpuArch::Arm64,
                Some("planchette-macos-universal.zip"),
                None,
            ),
            (
                "poltergeist",
                CpuArch::X86_64,
                Some("poltergeist-macos-universal.zip"),
                Some("poltergeist_1.9.0-1_amd64.deb"),
            ),
            (
                "seance",
                CpuArch::Arm64,
                Some("seance-macos-universal.zip"),
                None,
            ),
            (
                "seance",
                CpuArch::X86_64,
                Some("seance-macos-universal.zip"),
                Some("seance_1.9.0-1_amd64.deb"),
            ),
            // Shipped for Apple Silicon only on macOS, so an Intel Mac has nothing.
            (
                "seance-sync",
                CpuArch::Arm64,
                Some("seance-sync-macos-arm64.tar.gz"),
                None,
            ),
            (
                "seance-sync",
                CpuArch::X86_64,
                None,
                Some("seance-sync-linux-x64.tar.gz"),
            ),
        ];

        for (program, arch, macos, linux) in cases {
            let filter = program_filter(program);
            let candidates = || assets.iter().filter(|asset| filter.matches(&asset.name));
            let selected_macos = find_macos_asset_for_arch(candidates(), arch);
            let selected_linux = find_linux_asset_for_arch(candidates(), arch);
            assert_eq!(selected_macos.map(|a| a.name.as_str()), macos, "{program}");
            assert_eq!(selected_linux.map(|a| a.name.as_str()), linux, "{program}");
        }
    }

    #[test]
    fn the_asset_selection_wrapper_applies_the_filter_before_ranking() {
        let assets = vec![
            asset(&compatible_asset_name("planchette")),
            asset(&compatible_asset_name("seance")),
            asset(&compatible_asset_name("seance-sync")),
        ];

        let unfiltered = find_compatible_asset(&assets, None, None).unwrap();
        let seance = find_compatible_asset(&assets, Some(&program_filter("Seance")), None).unwrap();
        let missing = find_compatible_asset(&assets, Some(&program_filter("poltergeist")), None);

        assert_eq!(unfiltered.name, compatible_asset_name("planchette"));
        assert_eq!(seance.name, compatible_asset_name("seance"));
        assert!(missing.is_none());
    }

    #[test]
    fn release_programs_are_the_ones_this_platform_can_install() {
        let release = release(
            "v1.9.0",
            false,
            &[
                &compatible_asset_name("seance"),
                &compatible_asset_name("planchette"),
                "seance-windows-x64.zip",
                "poltergeist-windows-x64.zip",
                "SHA256SUMS",
            ],
        );

        let programs = release.programs();

        assert_eq!(programs.version, "1.9.0");
        assert_eq!(programs.programs, ["planchette", "seance"]);
        assert_eq!(programs.default_program.as_deref(), Some("planchette"));
    }

    #[test]
    fn a_filtered_program_missing_from_the_newest_release_comes_from_an_older_one() {
        let releases = [
            release("v2.0.0", false, &[&compatible_asset_name("planchette")]),
            release(
                "v1.9.0",
                false,
                &[
                    &compatible_asset_name("planchette"),
                    &compatible_asset_name("seance"),
                ],
            ),
        ];
        let seance = program_filter("seance");

        assert!(!releases[0].has_compatible_asset(Some(&seance)));
        let selected = select_recent_release(&releases, true, Some(&seance)).unwrap();

        assert_eq!(selected.tag_name, "v1.9.0");
        let built = selected.build_release(Some(&seance), None).unwrap();
        assert_eq!(built.file_name, compatible_asset_name("seance"));
    }

    #[test]
    fn a_missing_program_is_reported_with_what_the_newest_release_offers() {
        let releases = [
            release(
                "v2.1.0-beta.1",
                true,
                &[&compatible_asset_name("beta-only")],
            ),
            release(
                "v2.0.0",
                false,
                &[
                    &compatible_asset_name("seance"),
                    &compatible_asset_name("planchette"),
                ],
            ),
        ];

        // Misspelt on purpose: the filter must match no program.
        let error = select_recent_release(&releases, true, Some(&program_filter("seanse")))
            .unwrap_err()
            .to_string();

        // The listing follows the tracked channel: the newer prerelease's
        // program is not one the stable channel offers.
        assert!(error.contains("stable release of \"seanse\""), "{error}");
        assert!(
            error.ends_with("The newest offers: planchette, seance"),
            "{error}"
        );
    }

    fn release_json(tag: &str, assets: &[String]) -> String {
        let assets: Vec<serde_json::Value> = assets
            .iter()
            .map(|name| {
                serde_json::json!({
                    "name": name,
                    "size": 1024,
                    "browser_download_url": format!("https://forge.invalid/download/{name}"),
                })
            })
            .collect();
        serde_json::json!({
            "tag_name": tag,
            "body": null,
            "draft": false,
            "prerelease": false,
            "assets": assets,
        })
        .to_string()
    }

    #[tokio::test]
    async fn test_forgejo_lists_the_programs_and_resolves_one_from_the_latest_release() {
        let latest = release_json(
            "v2.0.0",
            &[
                compatible_asset_name("planchette"),
                compatible_asset_name("seance"),
            ],
        );
        let (address, requests) = mock_forge(vec![(200, latest.clone()), (200, latest)]).await;
        let adapter = ForgejoAdapter::new(ForgeCredentials::default());
        let url = format!("{}/owner/repo", address);

        let programs = adapter.get_release_programs(&url).await.unwrap();
        let seance = adapter
            .get_latest_release(&url, Some(&program_filter("seance")), None)
            .await
            .unwrap();

        assert_eq!(programs.programs, ["planchette", "seance"]);
        assert_eq!(programs.default_program.as_deref(), Some("planchette"));
        assert_eq!(seance.file_name, compatible_asset_name("seance"));
        // The latest release has the program, so the list is never read.
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests
            .iter()
            .all(|request| request.target.ends_with("/releases/latest")));
    }

    #[tokio::test]
    async fn test_forgejo_finds_a_filtered_program_in_an_older_release() {
        let latest = release_json("v2.0.0", &[compatible_asset_name("planchette")]);
        let list = format!(
            "[{}, {}]",
            latest,
            release_json(
                "v1.9.0",
                &[
                    compatible_asset_name("planchette"),
                    compatible_asset_name("seance"),
                ],
            )
        );
        let (address, requests) = mock_forge(vec![(200, latest), (200, list)]).await;

        let release = ForgejoAdapter::new(ForgeCredentials::default())
            .get_latest_release(
                &format!("{}/owner/repo", address),
                Some(&program_filter("seance")),
                None,
            )
            .await
            .unwrap();

        assert_eq!(release.version, "1.9.0");
        assert_eq!(release.file_name, compatible_asset_name("seance"));
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_missing_program_is_reported_even_when_the_newest_release_offers_nothing_here() {
        let releases = [release("v2.0.0", false, &["seance-windows-x64.zip"])];

        let error = select_recent_release(&releases, true, Some(&program_filter("seance")))
            .unwrap_err()
            .to_string();

        assert!(
            error.ends_with(&format!("The newest offers nothing for {PLATFORM_LABEL}")),
            "{error}"
        );
    }

    fn tree_json(paths: &[&str], total_count: usize) -> String {
        let entries: Vec<serde_json::Value> = paths
            .iter()
            .map(|path| serde_json::json!({ "path": path, "type": "blob", "size": 4096 }))
            .collect();
        serde_json::json!({ "tree": entries, "total_count": total_count, "truncated": true })
            .to_string()
    }

    fn version_font(version: &str) -> Vec<u8> {
        crate::font_file::tests::font_bytes(&[(3, &format!("Version {version}"))])
    }

    #[tokio::test]
    async fn test_forgejo_reads_a_committed_font_when_there_are_no_releases() {
        let (address, requests) = mock_forge_serving(vec![
            MockResponse::Json(404, "{}".to_string()),
            MockResponse::Json(200, "[]".to_string()),
            MockResponse::Json(
                200,
                tree_json(&["README.md", "fonts/My Font-Regular.ttf"], 2),
            ),
            MockResponse::File(version_font("1.107")),
            MockResponse::File(version_font("1.107")),
        ])
        .await;

        let adapter = ForgejoAdapter::new(ForgeCredentials::new(
            Some("alice".to_string()),
            Some("key123".to_string()),
        ));
        let release = adapter
            .get_latest_release(&format!("{}/owner/repo", address), None, None)
            .await
            .unwrap();

        assert_eq!(release.version, "1.107");
        assert_eq!(release.file_name, "My Font-Regular.ttf");
        assert_eq!(release.file_size, Some(4096));
        assert_eq!(
            release.download_url,
            format!("{address}/api/v1/repos/owner/repo/raw/fonts/My%20Font-Regular.ttf")
        );

        let requests = requests.lock().unwrap();
        assert_eq!(
            requests[2].target,
            "/api/v1/repos/owner/repo/git/trees/HEAD?recursive=true&per_page=1000&page=1"
        );
        // The version comes from two small reads, not a download, and they
        // authenticate like the download will.
        assert_eq!(requests[3].range.as_deref(), Some("bytes=0-4095"));
        assert!(requests[4].range.is_some());
        assert_eq!(requests.len(), 5);
        assert!(requests[3..]
            .iter()
            .all(|request| request.authorization.is_some()));
    }

    #[tokio::test]
    async fn test_forgejo_reads_the_files_of_a_repository_with_releases_turned_off() {
        // Turned-off releases 404 like a missing repository; the listing of
        // its files, paged here, tells them apart.
        let (address, requests) = mock_forge_serving(vec![
            MockResponse::Json(404, "{}".to_string()),
            MockResponse::Json(404, "{}".to_string()),
            MockResponse::Json(200, tree_json(&["Abacus-Regular.otf", "OFL.txt"], 3)),
            MockResponse::Json(200, tree_json(&["Abacus-Bold.otf"], 3)),
            MockResponse::File(version_font("2.0")),
            MockResponse::File(version_font("2.0")),
        ])
        .await;

        let programs = ForgejoAdapter::new(ForgeCredentials::default())
            .get_release_programs(&format!("{}/owner/repo", address))
            .await
            .unwrap();

        assert_eq!(programs.version, "2.0");
        assert_eq!(programs.programs, ["abacus-bold", "abacus-regular"]);
        assert_eq!(programs.default_program.as_deref(), Some("abacus-bold"));
        assert!(requests.lock().unwrap()[3].target.ends_with("&page=2"));
    }

    #[tokio::test]
    async fn test_forgejo_reads_font_versions_from_servers_that_ignore_ranges() {
        let font = version_font("3.2");
        let (address, _) = mock_forge_serving(vec![
            MockResponse::Json(404, "{}".to_string()),
            MockResponse::Json(200, "[]".to_string()),
            MockResponse::Json(200, tree_json(&["Font.otf"], 1)),
            MockResponse::WholeFile(font.clone()),
            MockResponse::WholeFile(font),
        ])
        .await;

        let release = ForgejoAdapter::new(ForgeCredentials::default())
            .get_latest_release(&format!("{}/owner/repo", address), None, None)
            .await
            .unwrap();

        assert_eq!(release.version, "3.2");
    }

    fn font_release_json(tag: &str, asset: &str) -> String {
        serde_json::json!({
            "tag_name": tag,
            "body": null,
            "draft": false,
            "prerelease": false,
            "assets": [{
                "name": asset,
                "size": 4096,
                "browser_download_url": format!("{{address}}/owner/repo/releases/download/{tag}/{asset}"),
            }],
        })
        .to_string()
    }

    /// An installed font is compared by the version it declares, so a
    /// released font is too, whatever the tag says.
    #[tokio::test]
    async fn test_forgejo_released_fonts_take_the_version_they_declare() {
        let (address, requests) = mock_forge_serving(vec![
            MockResponse::Json(200, font_release_json("r2024-01", "Font-Regular.ttf")),
            MockResponse::File(version_font("1.107")),
            MockResponse::File(version_font("1.107")),
        ])
        .await;

        let release = ForgejoAdapter::new(ForgeCredentials::new(
            Some("alice".to_string()),
            Some("key123".to_string()),
        ))
        .get_latest_release(&format!("{}/owner/repo", address), None, None)
        .await
        .unwrap();

        assert_eq!(release.version, "1.107");
        assert_eq!(release.file_name, "Font-Regular.ttf");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        // Read on the instance, so with its credentials.
        assert!(requests[1].authorization.is_some());
    }

    #[tokio::test]
    async fn test_forgejo_an_unreadable_released_font_keeps_the_tag() {
        let (address, _) = mock_forge_serving(vec![
            MockResponse::Json(200, font_release_json("v2.0", "Font-Regular.ttf")),
            MockResponse::File(b"version https://git-lfs.github.com/spec/v1".to_vec()),
        ])
        .await;

        let release = ForgejoAdapter::new(ForgeCredentials::default())
            .get_latest_release(&format!("{}/owner/repo", address), None, None)
            .await
            .unwrap();

        assert_eq!(release.version, "2.0");
    }

    #[tokio::test]
    async fn test_forgejo_releases_turned_off_without_fonts_are_named_as_such() {
        // The files are listed, so the repository is visible and the
        // credentials are not the problem.
        let (address, _) = mock_forge_serving(vec![
            // releases/latest
            MockResponse::Json(404, "{}".to_string()),
            // releases?limit=10
            MockResponse::Json(404, "{}".to_string()),
            // git/trees/HEAD
            MockResponse::Json(200, tree_json(&["README.md"], 1)),
        ])
        .await;

        let error = ForgejoAdapter::new(ForgeCredentials::default())
            .get_latest_release(&format!("{}/owner/repo", address), None, None)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("releases turned off"), "{error}");
        assert!(!error.contains("application key"), "{error}");
    }

    #[tokio::test]
    async fn test_forgejo_an_empty_repository_with_releases_turned_off_is_found() {
        let (address, requests) = mock_forge_serving(vec![
            // releases/latest
            MockResponse::Json(404, "{}".to_string()),
            // releases?limit=10
            MockResponse::Json(404, "{}".to_string()),
            // git/trees/HEAD: an empty repository has nothing to list.
            MockResponse::Json(404, "{}".to_string()),
            // The repository itself.
            MockResponse::Json(200, "{}".to_string()),
        ])
        .await;

        let error = ForgejoAdapter::new(ForgeCredentials::default())
            .get_latest_release(&format!("{}/owner/repo", address), None, None)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("releases turned off"), "{error}");
        assert_eq!(
            requests.lock().unwrap()[3].target,
            "/api/v1/repos/owner/repo"
        );
    }

    #[test]
    fn repository_file_paths_cannot_leave_the_repository() {
        let url = repository_file_url(
            GITHUB_RAW_ORIGIN,
            &["owner", "repo", "HEAD"],
            "../../other/repo/HEAD/Font.ttf",
        )
        .unwrap();

        // The url crate drops "." and ".." segments rather than encoding
        // them, so none can reach a server that decodes and resolves them.
        assert_eq!(
            url,
            "https://raw.githubusercontent.com/owner/repo/HEAD/other/repo/HEAD/Font.ttf"
        );
    }

    #[test]
    fn repository_file_urls_encode_each_segment() {
        assert_eq!(
            repository_file_url(
                GITHUB_RAW_ORIGIN,
                &["szabadkai", "c64-keyboard-font", "HEAD"],
                "fonts/C64 Keyboard#1.ttf"
            )
            .unwrap(),
            "https://raw.githubusercontent.com/szabadkai/c64-keyboard-font/HEAD/fonts/C64%20Keyboard%231.ttf"
        );
        assert_eq!(
            repository_file_url(
                "http://127.0.0.1:3000/",
                &["api", "v1", "repos", "owner", "repo", "raw"],
                "A.otf"
            )
            .unwrap(),
            "http://127.0.0.1:3000/api/v1/repos/owner/repo/raw/A.otf"
        );
    }

    #[test]
    fn listed_programs_are_summarised_past_the_limit() {
        let programs: Vec<String> = ["a", "b", "c", "d", "e", "f", "g"]
            .iter()
            .map(|name| name.to_string())
            .collect();

        assert_eq!(list_programs(&programs[..2]), "a, b");
        assert_eq!(list_programs(&programs[..5]), "a, b, c, d, e");
        assert_eq!(list_programs(&programs[..6]), "a, b, c, d, e and 1 more");
        assert_eq!(list_programs(&programs), "a, b, c, d, e and 2 more");
    }
}
