use crate::errors::*;
use crate::notifications::Notification;
use dirs;
use json;
use std::cmp::Ord;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use url::Url;
#[cfg(windows)]
use winreg;

use crate::raw;

pub use crate::raw::{
    find_cmd, has_cmd, if_not_empty, is_directory, is_file, path_exists, prefix_arg, random_string,
};

pub fn ensure_dir_exists(
    name: &'static str,
    path: &Path,
    notify_handler: &dyn Fn(Notification<'_>),
) -> Result<bool> {
    raw::ensure_dir_exists(path, |p| {
        notify_handler(Notification::CreatingDirectory(name, p))
    })
    .chain_err(|| ErrorKind::CreatingDirectory {
        name,
        path: PathBuf::from(path),
    })
}

pub fn read_file(name: &'static str, path: &Path) -> Result<String> {
    raw::read_file(path).chain_err(|| ErrorKind::ReadingFile {
        name,
        path: PathBuf::from(path),
    })
}

pub fn write_file(name: &'static str, path: &Path, contents: &str) -> Result<()> {
    raw::write_file(path, contents).chain_err(|| ErrorKind::WritingFile {
        name,
        path: PathBuf::from(path),
    })
}

pub fn append_file(name: &'static str, path: &Path, line: &str) -> Result<()> {
    raw::append_file(path, line).chain_err(|| ErrorKind::WritingFile {
        name,
        path: PathBuf::from(path),
    })
}

pub fn write_line(name: &'static str, file: &mut File, path: &Path, line: &str) -> Result<()> {
    writeln!(file, "{}", line).chain_err(|| ErrorKind::WritingFile {
        name,
        path: path.to_path_buf(),
    })
}

pub fn write_str(name: &'static str, file: &mut File, path: &Path, s: &str) -> Result<()> {
    write!(file, "{}", s).chain_err(|| ErrorKind::WritingFile {
        name,
        path: path.to_path_buf(),
    })
}

pub fn rename_file(name: &'static str, src: &Path, dest: &Path) -> Result<()> {
    fs::rename(src, dest).chain_err(|| ErrorKind::RenamingFile {
        name,
        src: PathBuf::from(src),
        dest: PathBuf::from(dest),
    })
}

pub fn rename_dir(name: &'static str, src: &Path, dest: &Path) -> Result<()> {
    fs::rename(src, dest).chain_err(|| ErrorKind::RenamingDirectory {
        name,
        src: PathBuf::from(src),
        dest: PathBuf::from(dest),
    })
}

pub fn filter_file<F: FnMut(&str) -> bool>(
    name: &'static str,
    src: &Path,
    dest: &Path,
    filter: F,
) -> Result<usize> {
    raw::filter_file(src, dest, filter).chain_err(|| ErrorKind::FilteringFile {
        name,
        src: PathBuf::from(src),
        dest: PathBuf::from(dest),
    })
}

pub fn match_file<T, F: FnMut(&str) -> Option<T>>(
    name: &'static str,
    src: &Path,
    f: F,
) -> Result<Option<T>> {
    raw::match_file(src, f).chain_err(|| ErrorKind::ReadingFile {
        name,
        path: PathBuf::from(src),
    })
}

pub fn canonicalize_path(path: &Path, notify_handler: &dyn Fn(Notification<'_>)) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        notify_handler(Notification::NoCanonicalPath(path));
        PathBuf::from(path)
    })
}

pub fn tee_file<W: io::Write>(name: &'static str, path: &Path, w: &mut W) -> Result<()> {
    raw::tee_file(path, w).chain_err(|| ErrorKind::ReadingFile {
        name,
        path: PathBuf::from(path),
    })
}

pub fn download_file(
    url: &Url,
    path: &Path,
    notify_handler: &dyn Fn(Notification<'_>),
) -> Result<()> {
    download_file_with_headers(url, &[], path, notify_handler)
}

pub fn download_file_with_headers(
    url: &Url,
    headers: &[String],
    path: &Path,
    notify_handler: &dyn Fn(Notification<'_>),
) -> Result<()> {
    let (urls, all_blocked_message) = parse_urls(url.as_str())?;
    if urls.is_empty() {
        let mut message = "all URLs are blocked by downloader config".to_owned();
        if let Some(detail) = all_blocked_message {
            message.push_str(": ");
            message.push_str(&detail);
        }
        return Err(message.into());
    }
    let mut urls = urls.into_iter().peekable();
    let mut last_error = None;
    while let Some(url) = urls.next() {
        match download_file_with_resume(&url, headers, path, false, notify_handler) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if urls.peek().is_some() {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
    Err(last_error.expect("at least one download attempt should have failed"))
}

pub fn download_file_with_resume(
    url: &Url,
    headers: &[String],
    path: &Path,
    resume_from_partial: bool,
    notify_handler: &dyn Fn(Notification<'_>),
) -> Result<()> {
    use download::ErrorKind as DEK;
    match download_file_(url, headers, path, resume_from_partial, notify_handler) {
        Ok(_) => Ok(()),
        Err(e) => {
            let is_client_error = match e.kind() {
                &ErrorKind::Download(DEK::HttpStatus(400..=499)) => true,
                &ErrorKind::Download(DEK::FileNotFound) => true,
                _ => false,
            };

            // On 416 (Range Not Satisfiable) or ResumeNotSupported (server
            // returned 200 instead of 206), fall back to a fresh download.
            let should_restart_fresh = matches!(
                e.kind(),
                &ErrorKind::Download(DEK::HttpStatus(416))
                    | &ErrorKind::Download(DEK::ResumeNotSupported)
            );
            if should_restart_fresh {
                match download_file_(url, headers, path, false, notify_handler) {
                    Ok(_) => return Ok(()),
                    Err(retry_err) => {
                        return Err(retry_err).chain_err(|| ErrorKind::DownloadingFile {
                            url: url.clone(),
                            path: path.to_path_buf(),
                        });
                    }
                }
            }

            // On network errors, retry once with resume from the partial file.
            if !is_client_error && !resume_from_partial {
                match download_file_(url, headers, path, true, notify_handler) {
                    Ok(_) => return Ok(()),
                    Err(retry_err) => {
                        return Err(retry_err).chain_err(|| ErrorKind::DownloadingFile {
                            url: url.clone(),
                            path: path.to_path_buf(),
                        });
                    }
                }
            }

            Err(e).chain_err(|| {
                if is_client_error {
                    ErrorKind::DownloadNotExists {
                        url: url.clone(),
                        path: path.to_path_buf(),
                    }
                } else {
                    ErrorKind::DownloadingFile {
                        url: url.clone(),
                        path: path.to_path_buf(),
                    }
                }
            })
        }
    }
}

fn download_file_(
    url: &Url,
    headers: &[String],
    path: &Path,
    resume_from_partial: bool,
    notify_handler: &dyn Fn(Notification<'_>),
) -> Result<()> {
    use download::download_to_path_with_backend;
    use download::{Backend, Event};

    notify_handler(Notification::DownloadingFile(url, path));

    // This callback will forward the notification up the stack
    let callback: &dyn Fn(Event<'_>) -> download::Result<()> = &|msg| {
        match msg {
            Event::ResumingPartialDownload => {
                notify_handler(Notification::ResumingPartialDownload);
            }
            Event::DownloadContentLengthReceived(len) => {
                notify_handler(Notification::DownloadContentLengthReceived(len));
            }
            Event::DownloadDataReceived(data) => {
                notify_handler(Notification::DownloadDataReceived(data));
            }
        }

        Ok(())
    };

    // Download the file

    let (backend, notification) = (Backend::Curl, Notification::UsingCurl);
    notify_handler(notification);
    download_to_path_with_backend(
        backend,
        url,
        headers,
        path,
        resume_from_partial,
        Some(callback),
    )?;

    notify_handler(Notification::DownloadFinished);

    Ok(())
}

pub fn parse_url(url: &str) -> Result<Url> {
    Url::parse(url).chain_err(|| format!("failed to parse url: {}", url))
}

fn parse_urls(url: &str) -> Result<(Vec<Url>, Option<String>)> {
    let (candidates, all_blocked_message) = crate::downloader_config::rewrite_urls(url)?;
    let urls = candidates
        .into_iter()
        .map(|url| Url::parse(&url).chain_err(|| format!("failed to parse url: {}", url)))
        .collect::<Result<Vec<_>>>()?;
    Ok((urls, all_blocked_message))
}

pub fn cmd_status(name: &'static str, cmd: &mut Command) -> Result<()> {
    raw::cmd_status(cmd).chain_err(|| ErrorKind::RunningCommand {
        name: OsString::from(name),
    })
}

pub fn assert_is_file(path: &Path) -> Result<()> {
    if !is_file(path) {
        Err(ErrorKind::NotAFile {
            path: PathBuf::from(path),
        }
        .into())
    } else {
        Ok(())
    }
}

pub fn assert_is_directory(path: &Path) -> Result<()> {
    if !is_directory(path) {
        Err(ErrorKind::NotADirectory {
            path: PathBuf::from(path),
        }
        .into())
    } else {
        Ok(())
    }
}

pub fn symlink_dir(
    src: &Path,
    dest: &Path,
    notify_handler: &dyn Fn(Notification<'_>),
) -> Result<()> {
    notify_handler(Notification::LinkingDirectory(src, dest));
    raw::symlink_dir(src, dest).chain_err(|| ErrorKind::LinkingDirectory {
        src: PathBuf::from(src),
        dest: PathBuf::from(dest),
    })
}

pub fn hard_or_symlink_file(src: &Path, dest: &Path) -> Result<()> {
    if hardlink_file(src, dest).is_err() {
        symlink_file(src, dest)?;
    }
    Ok(())
}

pub fn hardlink_file(src: &Path, dest: &Path) -> Result<()> {
    raw::hardlink(src, dest).chain_err(|| ErrorKind::LinkingFile {
        src: PathBuf::from(src),
        dest: PathBuf::from(dest),
    })
}

#[cfg(unix)]
pub fn symlink_file(src: &Path, dest: &Path) -> Result<()> {
    ::std::os::unix::fs::symlink(src, dest).chain_err(|| ErrorKind::LinkingFile {
        src: PathBuf::from(src),
        dest: PathBuf::from(dest),
    })
}

#[cfg(windows)]
pub fn symlink_file(src: &Path, dest: &Path) -> Result<()> {
    // we are supposed to not use symlink on windows
    Err(ErrorKind::LinkingFile {
        src: PathBuf::from(src),
        dest: PathBuf::from(dest),
    }
    .into())
}

// If we are on unix, we expect reading the symlink to work,
// and so return Some.
#[cfg(unix)]
pub fn read_link(path: &Path) -> Result<Option<PathBuf>> {
    Ok(Some(::std::fs::read_link(path).chain_err(|| {
        ErrorKind::ReadingSymlink {
            path: PathBuf::from(path),
        }
    })?))
}

// If we are on windows, we don't attempt to read the symlink at all,
// and return None. This is not an error, but merely advice to the
// caller to not even attempt to show the symlink target.
#[cfg(windows)]
pub fn read_link(path: &Path) -> Result<Option<PathBuf>> {
    Ok(None)
}

pub fn copy_dir(src: &Path, dest: &Path, notify_handler: &dyn Fn(Notification<'_>)) -> Result<()> {
    notify_handler(Notification::CopyingDirectory(src, dest));
    raw::copy_dir(src, dest).chain_err(|| ErrorKind::CopyingDirectory {
        src: PathBuf::from(src),
        dest: PathBuf::from(dest),
    })
}

pub fn copy_file(src: &Path, dest: &Path) -> Result<()> {
    fs::copy(src, dest)
        .chain_err(|| ErrorKind::CopyingFile {
            src: PathBuf::from(src),
            dest: PathBuf::from(dest),
        })
        .map(|_| ())
}

pub fn remove_dir(
    name: &'static str,
    path: &Path,
    notify_handler: &dyn Fn(Notification<'_>),
) -> Result<()> {
    notify_handler(Notification::RemovingDirectory(name, path));
    raw::remove_dir(path).chain_err(|| ErrorKind::RemovingDirectory {
        name,
        path: PathBuf::from(path),
    })
}

pub fn remove_file(name: &'static str, path: &Path) -> Result<()> {
    fs::remove_file(path).chain_err(|| ErrorKind::RemovingFile {
        name,
        path: PathBuf::from(path),
    })
}

pub fn read_dir(name: &'static str, path: &Path) -> Result<fs::ReadDir> {
    fs::read_dir(path).chain_err(|| ErrorKind::ReadingDirectory {
        name,
        path: PathBuf::from(path),
    })
}

pub fn open_browser(path: &Path) -> Result<()> {
    match raw::open_browser(path) {
        Ok(true) => Ok(()),
        Ok(false) => Err("no browser installed".into()),
        Err(e) => Err(e).chain_err(|| "could not open browser"),
    }
}

pub fn set_permissions(path: &Path, perms: fs::Permissions) -> Result<()> {
    fs::set_permissions(path, perms).chain_err(|| ErrorKind::SettingPermissions {
        path: PathBuf::from(path),
    })
}

pub fn file_size(path: &Path) -> Result<u64> {
    let metadata = fs::metadata(path).chain_err(|| ErrorKind::ReadingFile {
        name: "metadata for",
        path: PathBuf::from(path),
    })?;
    Ok(metadata.len())
}

pub fn make_executable(path: &Path) -> Result<()> {
    #[cfg(windows)]
    fn inner(_: &Path) -> Result<()> {
        Ok(())
    }
    #[cfg(not(windows))]
    fn inner(path: &Path) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let metadata = fs::metadata(path).chain_err(|| ErrorKind::SettingPermissions {
            path: PathBuf::from(path),
        })?;
        let mut perms = metadata.permissions();
        let new_mode = (perms.mode() & !0o777) | 0o755;
        perms.set_mode(new_mode);

        set_permissions(path, perms)
    }

    inner(path)
}

pub fn current_dir() -> Result<PathBuf> {
    env::current_dir().chain_err(|| ErrorKind::LocatingWorkingDir)
}

pub fn current_exe() -> Result<PathBuf> {
    env::current_exe().chain_err(|| ErrorKind::LocatingWorkingDir)
}

pub fn to_absolute<P: AsRef<Path>>(path: P) -> Result<PathBuf> {
    current_dir().map(|mut v| {
        v.push(path);
        v
    })
}

pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

pub fn elan_home() -> Result<PathBuf> {
    let env_var = env::var_os("ELAN_HOME");

    let cwd = env::current_dir().chain_err(|| ErrorKind::ElanHome)?;
    let elan_home = env_var.clone().map(|home| cwd.join(home));
    let user_home = home_dir().map(|p| p.join(".elan"));
    elan_home.or(user_home).ok_or(ErrorKind::ElanHome.into())
}

pub fn format_path_for_display(path: &str) -> String {
    let unc_present = path.find(r"\\?\");

    match unc_present {
        None => path.to_owned(),
        Some(_) => path[4..].to_owned(),
    }
}

/// Encodes a utf-8 string as a null-terminated UCS-2 string in bytes
#[cfg(windows)]
pub fn string_to_winreg_bytes(s: &str) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    let v: Vec<_> = OsString::from(format!("{}\x00", s)).encode_wide().collect();
    unsafe { ::std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2).to_vec() }
}

// This is used to decode the value of HKCU\Environment\PATH. If that
// key is not unicode (or not REG_SZ | REG_EXPAND_SZ) then this
// returns null.  The winreg library itself does a lossy unicode
// conversion.
#[cfg(windows)]
pub fn string_from_winreg_value(val: &winreg::RegValue) -> Option<String> {
    use std::slice;
    use winreg::enums::RegType;

    match val.vtype {
        RegType::REG_SZ | RegType::REG_EXPAND_SZ => {
            // Copied from winreg
            let words = unsafe {
                slice::from_raw_parts(val.bytes.as_ptr() as *const u16, val.bytes.len() / 2)
            };
            let mut s = if let Ok(s) = String::from_utf16(words) {
                s
            } else {
                return None;
            };
            while s.ends_with('\u{0}') {
                s.pop();
            }
            Some(s)
        }
        _ => None,
    }
}

pub fn toolchain_sort<T: AsRef<str>>(v: &mut Vec<T>) {
    use semver::{Identifier, Version};

    fn special_version(ord: u64, s: &str) -> Version {
        Version {
            major: 0,
            minor: 0,
            patch: 0,
            pre: vec![Identifier::Numeric(ord), Identifier::AlphaNumeric(s.into())],
            build: vec![],
        }
    }

    fn toolchain_sort_key(s: &str) -> Version {
        if s.starts_with("stable") {
            special_version(0, s)
        } else if s.starts_with("beta") {
            special_version(1, s)
        } else if s.starts_with("nightly") {
            special_version(2, s)
        } else {
            Version::parse(&s.replace("_", "-")).unwrap_or_else(|_| special_version(3, s))
        }
    }

    v.sort_by(|a, b| {
        let a_str: &str = a.as_ref();
        let b_str: &str = b.as_ref();
        let a_key = toolchain_sort_key(a_str);
        let b_key = toolchain_sort_key(b_str);
        a_key.cmp(&b_key)
    });
}

pub fn fetch_url(url: &str) -> Result<String> {
    fetch_url_with_headers(url, &[]).map(|(_, body)| body)
}

/// Fetches `url`, returning the HTTP status code and the response body.
fn fetch_url_with_headers(url: &str, headers: &[String]) -> Result<(u32, String)> {
    let (candidates, all_blocked_message) = crate::downloader_config::rewrite_urls(url)?;
    if candidates.is_empty() {
        let mut message = "all URLs are blocked by downloader config".to_owned();
        if let Some(detail) = all_blocked_message {
            message.push_str(": ");
            message.push_str(&detail);
        }
        return Err(message.into());
    }
    let mut urls = candidates.into_iter();
    let mut last_error = None;
    let mut last_response = None;
    while let Some(url) = urls.next() {
        match fetch_url_with_headers_once(&url, headers) {
            Ok((status, body)) if status < 400 => return Ok((status, body)),
            Ok(response) => last_response = Some(response),
            Err(error) => last_error = Some(error),
        }
    }
    if let Some(response) = last_response {
        Ok(response)
    } else {
        Err(last_error.expect("rewrite_urls always returns at least one URL"))
    }
}

fn fetch_url_with_headers_once(url: &str, headers: &[String]) -> Result<(u32, String)> {
    let mut data = Vec::new();
    let code = ::download::curl::EASY.with::<_, Result<u32>>(|handle| {
        let mut handle = handle.borrow_mut();

        if let Some(proxy) = env_proxy::for_url_str(url).to_string() {
            handle.proxy(&proxy).chain_err(|| "failed to set proxy")?;
        }

        handle
            .url(url)
            .chain_err(|| format!("failed to set download URL: {}", url))?;
        ::download::curl::set_headers(&mut handle, headers)?;
        handle
            .follow_location(true)
            .chain_err(|| "failed to enable redirects")?;
        // request transparent compression; the release index in particular is ~25x smaller gzipped
        handle
            .accept_encoding("")
            .chain_err(|| "failed to enable transparent compression")?;
        {
            let mut transfer = handle.transfer();
            transfer
                .write_function(|new_data| {
                    data.extend_from_slice(new_data);
                    Ok(new_data.len())
                })
                .chain_err(|| "failed to set download response handler")?;
            transfer.perform().chain_err(|| "error during download")?;
        }
        handle
            .response_code()
            .chain_err(|| "failed to get response code")
    })?;
    ::std::str::from_utf8(&data)
        .chain_err(|| "failed to decode response")
        .map(|s| (code, s.to_owned()))
}

/// Where `github_token` may look for a token.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum GithubTokenLookup {
    EnvOnly,
    /// Also asks the GitHub CLI if there is no token in the environment, unless disabled by the
    /// user.
    EnvOrGhCli,
}

/// Where `github_token` found the token.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum GithubTokenSource {
    Env,
    GhCli,
}

impl GithubTokenSource {
    fn describe(self) -> &'static str {
        match self {
            Self::Env => "in `GH_TOKEN`/`GITHUB_TOKEN`",
            Self::GhCli => "from `gh auth token`",
        }
    }
}

/// The name of the environment variable and setting that select where to look for a GitHub
/// access token apart from the environment.
pub const GITHUB_TOKEN_SOURCE: &str = "github_token_source";
const GITHUB_TOKEN_SOURCE_ENV: &str = "ELAN_GITHUB_TOKEN_SOURCE";

static GH_CLI_TOKEN_ENABLED: OnceLock<bool> = OnceLock::new();

/// Parses a value of the `github_token_source` setting, returning whether to ask the GitHub CLI.
pub fn parse_github_token_source(source: &str) -> Result<bool> {
    match source {
        "gh" => Ok(true),
        "none" => Ok(false),
        _ => Err(format!(
            "invalid value '{}' for `{}`, expected 'gh' or 'none'",
            source, GITHUB_TOKEN_SOURCE
        )
        .into()),
    }
}

/// Sets whether `github_token` asks the GitHub CLI when `ELAN_GITHUB_TOKEN_SOURCE` is not set.
pub fn set_gh_cli_token_enabled(enabled: bool) {
    let _ = GH_CLI_TOKEN_ENABLED.set(enabled);
}

fn gh_cli_token() -> Option<String> {
    let output = Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!token.is_empty()).then_some(token)
}

/// Returns the GitHub access token found by `lookup`, if any.
pub fn github_token(lookup: GithubTokenLookup) -> Option<(String, GithubTokenSource)> {
    static GH_CLI_TOKEN: OnceLock<Option<String>> = OnceLock::new();

    let env_token = ["GH_TOKEN", "GITHUB_TOKEN"]
        .iter()
        .filter_map(|var| env::var(var).ok())
        .find(|token| !token.is_empty());
    if let Some(token) = env_token {
        return Some((token, GithubTokenSource::Env));
    }
    let enabled = env::var(GITHUB_TOKEN_SOURCE_ENV)
        .ok()
        .and_then(|source| parse_github_token_source(&source).ok())
        .unwrap_or_else(|| GH_CLI_TOKEN_ENABLED.get().copied().unwrap_or(true));
    if lookup == GithubTokenLookup::EnvOnly || !enabled {
        return None;
    }
    GH_CLI_TOKEN
        .get_or_init(gh_cli_token)
        .clone()
        .map(|token| (token, GithubTokenSource::GhCli))
}

/// Returns the headers for an authenticated GitHub API request for the given media type.
pub fn github_api_headers(token: &str, accept: &str) -> Vec<String> {
    vec![
        format!("Authorization: Bearer {}", token),
        format!("Accept: {}", accept),
        "X-GitHub-Api-Version: 2022-11-28".to_owned(),
        "User-Agent: elan".to_owned(),
    ]
}

/// Fetches the equivalent `api_path` from the GitHub API if an access token is available, and
/// otherwise, or if that fails, `url` from GitHub without authentication.
///
/// Returns the response body and whether it came from the API.
pub fn fetch_github(
    url: &str,
    api_path: &str,
    api_accept: &str,
    token_lookup: GithubTokenLookup,
) -> Result<(String, bool)> {
    let mut api_status = None;
    if let Some((token, source)) = github_token(token_lookup) {
        let api_url = format!("https://api.github.com/{}", api_path);
        let (code, body) =
            fetch_url_with_headers(&api_url, &github_api_headers(&token, api_accept))?;
        if code < 400 {
            return Ok((body, true));
        }
        // The token may be stale or not cover this repository, which may still be public
        api_status = Some((code, source.describe()));
    }
    let (code, body) = fetch_url_with_headers(url, &[])?;
    match (code, api_status) {
        // GitHub also reports private repositories as not found
        (404, None) if token_lookup == GithubTokenLookup::EnvOrGhCli => Err(format!(
            "{} not found; if it is in a private repository, log in using `gh auth login` or set `GH_TOKEN` to a GitHub access token that can read it",
            url
        )
        .into()),
        (404, None) => Err(format!("{} not found", url).into()),
        (404, Some((401, source))) => Err(format!(
            "{} not found, and the GitHub access token {} was rejected",
            url, source
        )
        .into()),
        (404, Some((_, source))) => Err(format!(
            "{} not found, also when using the GitHub access token {}",
            url, source
        )
        .into()),
        (400.., _) => Err(format!("failed to fetch {}: HTTP status {}", url, code).into()),
        _ => Ok((body, false)),
    }
}

// without a token, fetch from HTML page instead of Github API to avoid rate limit
pub fn fetch_latest_release_tag(
    repo_slug: &str,
    no_net: bool,
    token_lookup: GithubTokenLookup,
) -> Result<String> {
    use regex::Regex;

    if no_net {
        return Err("Cannot fetch latest release tag under `--no-net`".into());
    }
    let latest_url = format!("https://github.com/{}/releases/latest", repo_slug);
    let (body, from_api) = fetch_github(
        &latest_url,
        &format!("repos/{}/releases/latest", repo_slug),
        "application/vnd.github+json",
        token_lookup,
    )?;
    if from_api {
        let release = json::parse(&body).chain_err(|| "failed to parse latest release data")?;
        return release["tag_name"]
            .as_str()
            .map(|tag| tag.to_owned())
            .ok_or_else(|| "failed to parse latest release tag".into());
    }
    let re = Regex::new(r#"/tag/([-a-z0-9.]+)"#).unwrap();
    match re.captures(&body) {
        Some(cap) => Ok(cap.get(1).unwrap().as_str().to_string()),
        None => Err("failed to parse latest release tag".into()),
    }
}

pub fn fetch_latest_release_json(url: &str, channel: &str, no_net: bool) -> Result<String> {
    let json = if no_net {
        Err(Error::from(
            "Cannot fetch latest release tag under `--no-net`",
        ))
    } else {
        fetch_url(&url)
    }?;

    let releases =
        json::parse(&json).chain_err(|| format!("failed to parse release data: {}", url))?;
    releases[channel][0]["name"]
        .as_str()
        .ok_or_else(|| format!("failed to parse release data: {}", url).into())
        .map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_toochain_sort() {
        let expected = vec![
            "stable-x86_64-unknown-linux-gnu",
            "beta-x86_64-unknown-linux-gnu",
            "nightly-x86_64-unknown-linux-gnu",
            "1.0.0-x86_64-unknown-linux-gnu",
            "1.2.0-x86_64-unknown-linux-gnu",
            "1.8.0-x86_64-unknown-linux-gnu",
            "1.10.0-x86_64-unknown-linux-gnu",
        ];

        let mut v = vec![
            "1.8.0-x86_64-unknown-linux-gnu",
            "1.0.0-x86_64-unknown-linux-gnu",
            "nightly-x86_64-unknown-linux-gnu",
            "stable-x86_64-unknown-linux-gnu",
            "1.10.0-x86_64-unknown-linux-gnu",
            "beta-x86_64-unknown-linux-gnu",
            "1.2.0-x86_64-unknown-linux-gnu",
        ];

        toolchain_sort(&mut v);

        assert_eq!(expected, v);
    }
}
