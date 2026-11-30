use crate::config::Cfg;
use crate::env_var;
use crate::errors::*;
use crate::install::{self, InstallMethod};
use crate::notifications::*;
use elan_dist::dist::ToolchainDesc;
use elan_dist::download::DownloadCfg;
use elan_dist::manifest::Component;
use elan_dist::manifestation::get_json_uri_for_releases;
use elan_dist::manifestation::DEFAULT_ORIGIN;
use elan_utils::utils;
use elan_utils::utils::fetch_github;
use itertools::Itertools;

use serde_derive::Serialize;
use std::env;
use std::env::consts::EXE_SUFFIX;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A fully resolved reference to a toolchain which may or may not exist
pub struct Toolchain<'a> {
    cfg: &'a Cfg,
    pub desc: ToolchainDesc,
    path: PathBuf,
    dist_handler: Box<dyn Fn(elan_dist::Notification<'_>) + 'a>,
}

/// Used by the `list_component` function
pub struct ComponentStatus {
    pub component: Component,
    pub required: bool,
    pub installed: bool,
    pub available: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnresolvedToolchainDesc(pub ToolchainDesc);

pub fn lookup_unresolved_toolchain_desc(
    cfg: &Cfg,
    name: &str,
    base_dir: Option<&Path>,
) -> Result<UnresolvedToolchainDesc> {
    // Try parsing as a relative file path first (needs base_dir context)
    let base_dir = base_dir.unwrap_or_else(|| Path::new("."));
    if let Some(path_desc) = try_parse_path_toolchain(name, base_dir)? {
        return Ok(UnresolvedToolchainDesc(path_desc));
    }

    // Parse the base descriptor (handles absolute paths, origin:release, and bare names)
    let desc = ToolchainDesc::from_resolved_str(name)?;

    // Path toolchains (absolute paths) are returned as-is
    if matches!(desc, ToolchainDesc::Path { .. }) {
        return Ok(UnresolvedToolchainDesc(desc));
    }

    // Extract the release/name portion for local toolchain check
    let release_name = match &desc {
        ToolchainDesc::Local { name } => name.clone(),
        ToolchainDesc::Remote { release, .. } => release.clone(),
        _ => unreachable!(),
    };

    // Check if it matches an existing linked (custom) toolchain
    let local_tc = Toolchain::from(
        cfg,
        &ToolchainDesc::Local {
            name: release_name.clone(),
        },
    );
    if local_tc.exists() && local_tc.is_custom() {
        return Ok(UnresolvedToolchainDesc(ToolchainDesc::Local {
            name: release_name,
        }));
    }

    // Build a Remote descriptor with unresolved-specific transformations
    let (mut origin, mut release) = match desc {
        ToolchainDesc::Remote { origin, release, .. } => (origin, release),
        ToolchainDesc::Local { name } => (DEFAULT_ORIGIN.to_owned(), name),
        _ => unreachable!(),
    };

    if release.starts_with("nightly") && !origin.ends_with("-nightly") {
        origin = format!("{}-nightly", origin);
    }
    let mut from_channel = None;
    if release == "lean-toolchain"
        || release == "stable"
        || release == "beta"
        || release == "nightly"
    {
        from_channel = Some(release.to_string());
    }
    if release.starts_with(char::is_numeric) {
        release = format!("v{}", release)
    }
    Ok(UnresolvedToolchainDesc(ToolchainDesc::Remote {
        origin,
        release,
        from_channel,
    }))
}

fn find_latest_local_toolchain(cfg: &Cfg, channel: &str) -> Option<ToolchainDesc> {
    let toolchains = cfg.list_toolchains().ok()?;
    let toolchains = toolchains.into_iter().filter_map(|tc| match tc {
        ToolchainDesc::Remote { release: ref r, .. } => Some((tc.to_owned(), r.to_string())),
        _ => None,
    });
    let toolchains: Vec<_> = match channel {
        "nightly" => toolchains
            .filter(|t| t.1.starts_with("nightly-"))
            .sorted_by_key(|t| t.1.to_string())
            .map(|t| t.0)
            .collect(),
        _ => toolchains
            .filter_map(|t| {
                semver::Version::parse(t.1.trim_start_matches("v"))
                    .ok()
                    .filter(|v| (channel == "stable") == v.pre.is_empty())
                    .map(|v| (t.0, v))
            })
            .sorted_by_key(|t| t.1.clone())
            .map(|t| t.0)
            .collect(),
    };
    toolchains.into_iter().last()
}

pub fn resolve_toolchain_desc_ext(
    cfg: &Cfg,
    unresolved_tc: &UnresolvedToolchainDesc,
    no_net: bool,
    use_cache: bool,
) -> Result<ToolchainDesc> {
    if let ToolchainDesc::Remote {
        ref origin,
        ref release,
        from_channel: Some(ref channel),
    } = unresolved_tc.0
    {
        if release == "lean-toolchain" {
            let toolchain_url = format!(
                "https://raw.githubusercontent.com/{}/HEAD/lean-toolchain",
                origin
            );
            let (toolchain, _) = fetch_github(
                &toolchain_url,
                &format!("repos/{}/contents/lean-toolchain", origin),
                "application/vnd.github.raw+json",
                utils::GithubTokenLookup::EnvOrGhCli,
            )?;
            resolve_toolchain_desc_ext(
                cfg,
                &lookup_unresolved_toolchain_desc(cfg, toolchain.trim(), None)?,
                no_net,
                use_cache,
            )
        } else if release == "stable" || release == "beta" || release == "nightly" {
            let fetch = if let Some(uri) = get_json_uri_for_releases(origin) {
                utils::fetch_latest_release_json(uri, release, no_net)
            } else {
                if release == "beta" {
                    return Err(Error::from(format!(
                        "channel 'beta' is not supported for custom origin '{}'",
                        origin
                    )));
                }
                utils::fetch_latest_release_tag(
                    origin,
                    no_net,
                    utils::GithubTokenLookup::EnvOrGhCli,
                )
            };
            match fetch {
                Ok(release) => Ok(ToolchainDesc::Remote {
                    origin: origin.clone(),
                    release,
                    from_channel: Some(channel.clone()),
                }),
                Err(e) => {
                    if let (true, Some(tc)) = (use_cache, find_latest_local_toolchain(cfg, release))
                    {
                        if !no_net {
                            (cfg.notify_handler)(Notification::UsingExistingRelease(&tc));
                        }
                        Ok(tc)
                    } else {
                        Err(e)?
                    }
                }
            }
        } else {
            Ok(unresolved_tc.0.clone())
        }
    } else {
        Ok(unresolved_tc.0.clone())
    }
}

pub fn resolve_toolchain_desc(
    cfg: &Cfg,
    unresolved_tc: &UnresolvedToolchainDesc,
) -> Result<ToolchainDesc> {
    resolve_toolchain_desc_ext(cfg, unresolved_tc, false, true)
}

pub fn lookup_toolchain_desc(cfg: &Cfg, name: &str) -> Result<ToolchainDesc> {
    resolve_toolchain_desc(cfg, &lookup_unresolved_toolchain_desc(cfg, name, None)?)
}

/// Try to parse a string as a file path, validating it contains a Lean toolchain
fn try_parse_path_toolchain(
    path_str: &str,
    toolchain_file_dir: &Path,
) -> Result<Option<ToolchainDesc>> {
    // Try to resolve the path relative to the lean-toolchain file's directory
    let path = if Path::new(path_str).is_absolute() {
        PathBuf::from(path_str)
    } else {
        toolchain_file_dir.join(path_str)
    };

    // Validate that bin/lean exists
    let lean_binary = path.join("bin").join(format!("lean{}", EXE_SUFFIX));
    if lean_binary.is_file() {
        return Ok(Some(ToolchainDesc::Path { path }));
    }

    // Error on path-like input rather than falling through to toolchain-name parsing, which would
    // silently attempt to download a default toolchain.
    if looks_like_explicit_path(path_str) {
        return Err(Error::from(format!(
            "no Lean toolchain found at '{}': expected '{}' to exist",
            path.display(),
            lean_binary.display()
        )));
    }

    Ok(None)
}

fn looks_like_explicit_path(s: &str) -> bool {
    Path::new(s).is_absolute()
        || s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with(".\\")
        || s.starts_with("..\\")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Create a minimal fake Lean toolchain directory: just `bin/lean[.exe]`.
    /// Only needs to exist as a file — `try_parse_path_toolchain` checks `is_file()`, not executability.
    fn make_fake_lean(root: &Path) {
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let lean = bin.join(format!("lean{}", EXE_SUFFIX));
        fs::write(&lean, b"").unwrap();
    }

    #[test]
    fn absolute_path_resolves_to_itself() {
        let tc_dir = TempDir::new().unwrap();
        make_fake_lean(tc_dir.path());

        let result = try_parse_path_toolchain(
            tc_dir.path().to_str().unwrap(),
            Path::new("/irrelevant"),
        )
        .unwrap();

        if let Some(ToolchainDesc::Path { path }) = result {
            assert_eq!(path, tc_dir.path());
        } else {
            panic!("expected Some(Path)");
        }
    }

    #[test]
    fn relative_path_resolved_from_base_dir() {
        let base = TempDir::new().unwrap();
        make_fake_lean(&base.path().join("mytc"));

        let result = try_parse_path_toolchain("mytc", base.path()).unwrap();

        if let Some(ToolchainDesc::Path { path }) = result {
            assert!(path.is_absolute(), "path should be absolute");
            assert_eq!(path, base.path().join("mytc"));
        } else {
            panic!("expected Some(Path)");
        }
    }

    #[test]
    fn relative_path_resolves_against_base_not_cwd() {
        // Put the toolchain one level up from a subdir — relative path only works
        // if resolved against the base, not the process CWD.
        let base = TempDir::new().unwrap();
        make_fake_lean(&base.path().join("tc"));
        let subdir = base.path().join("project");
        fs::create_dir(&subdir).unwrap();

        // Relative from subdir/../tc — only resolves correctly when base=base.path()
        let result = try_parse_path_toolchain("tc", base.path()).unwrap();
        assert!(matches!(result, Some(ToolchainDesc::Path { .. })));
    }

    #[test]
    fn absolute_path_without_lean_binary_errors() {
        let tc_dir = TempDir::new().unwrap();
        fs::create_dir(tc_dir.path().join("bin")).unwrap();
        // bin/lean is intentionally absent

        let result = try_parse_path_toolchain(
            tc_dir.path().to_str().unwrap(),
            Path::new("/irrelevant"),
        );

        assert!(result.is_err(), "explicit path with no bin/lean should error");
    }

    #[test]
    fn nonexistent_absolute_path_errors() {
        // TempDir gives us a platform-absolute path; the joined subpath doesn't exist.
        let base = TempDir::new().unwrap();
        let nonexistent = base.path().join("does-not-exist");
        let result = try_parse_path_toolchain(nonexistent.to_str().unwrap(), Path::new("/"));

        assert!(result.is_err());
    }

    #[test]
    fn nonexistent_relative_path_with_dot_prefix_errors() {
        // Regression test for #197: `../foo` in lean-toolchain should error
        // when the path doesn't contain bin/lean, not silently fall back to a
        // default toolchain download.
        let base = TempDir::new().unwrap();
        let result = try_parse_path_toolchain("../nope/build/stage1", base.path());
        assert!(result.is_err(), "{result:?}");

        let result = try_parse_path_toolchain("./nope", base.path());
        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    fn toolchain_name_not_mistaken_for_path() {
        // Standard toolchain names must not be treated as paths
        for name in &[
            "leanprover/lean4:v4.3.0",
            "v4.3.0",
            "nightly-2024-01-01",
            "stable",
        ] {
            let result =
                try_parse_path_toolchain(name, Path::new("/irrelevant")).unwrap();
            assert!(result.is_none(), "{name} should not parse as a path");
        }
    }
}

pub fn read_unresolved_toolchain_desc_from_file(
    cfg: &Cfg,
    toolchain_file: &Path,
) -> Result<UnresolvedToolchainDesc> {
    let s = utils::read_file("toolchain file", toolchain_file)?;
    if let Some(s) = s.lines().next() {
        let toolchain_name = s.trim();

        let toolchain_file_dir = toolchain_file
            .parent()
            .unwrap(); // Every file should have a parent

        lookup_unresolved_toolchain_desc(cfg, toolchain_name, Some(toolchain_file_dir))
    } else {
        Err(Error::from(format!(
            "empty toolchain file '{}'",
            toolchain_file.display()
        )))
    }
}

pub fn read_toolchain_desc_from_file(cfg: &Cfg, toolchain_file: &Path) -> Result<ToolchainDesc> {
    resolve_toolchain_desc(
        cfg,
        &read_unresolved_toolchain_desc_from_file(cfg, toolchain_file)?,
    )
}

impl<'a> Toolchain<'a> {
    pub fn from(cfg: &'a Cfg, desc: &ToolchainDesc) -> Self {
        let path = match desc {
            ToolchainDesc::Path { path } => path.clone(),
            _ => {
                //We need to replace ":" and "/" with "-" in the toolchain name in order to make a name which is a valid
                //name for a directory.
                let dir_name = desc.to_string().replace("/", "--").replace(":", "---");
                cfg.toolchains_dir.join(&dir_name[..])
            }
        };

        Self {
            cfg,
            desc: desc.clone(),
            path: path.clone(),
            dist_handler: Box::new(move |n| (cfg.notify_handler)(n.into())),
        }
    }
    pub fn name(&self) -> String {
        self.desc.to_string()
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    fn is_symlink(&self) -> bool {
        use std::fs;
        fs::symlink_metadata(&self.path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
    }
    pub fn symlink_target(&self) -> Result<Option<PathBuf>> {
        Ok(utils::read_link(&self.path)?)
    }
    pub fn exists(&self) -> bool {
        // HACK: linked toolchains are symlinks, and, contrary to what std docs
        // lead me to believe `fs::metadata`, used by `is_directory` does not
        // seem to follow symlinks on windows.
        utils::is_directory(&self.path) || self.is_symlink()
    }
    pub fn is_custom(&self) -> bool {
        assert!(self.exists());
        match &self.desc {
            ToolchainDesc::Path { .. } => true,
            ToolchainDesc::Local { .. } => self.is_symlink(),
            _ => false,
        }
    }
    pub fn verify(&self) -> Result<()> {
        Ok(utils::assert_is_directory(&self.path)?)
    }
    pub fn remove(&self) -> Result<()> {
        if matches!(self.desc, ToolchainDesc::Path { .. }) {
            return Err(Error::from(
                "cannot remove a path toolchain, remove the directory manually instead",
            ));
        }
        if self.exists() || self.is_symlink() {
            (self.cfg.notify_handler)(Notification::UninstallingToolchain(&self.desc));
        } else {
            (self.cfg.notify_handler)(Notification::ToolchainNotInstalled(&self.desc));
            return Ok(());
        }
        let result = install::uninstall(&self.path, &|n| (self.cfg.notify_handler)(n.into()));
        if !self.exists() {
            (self.cfg.notify_handler)(Notification::UninstalledToolchain(&self.desc));
        }
        result
    }
    fn install(&self, install_method: InstallMethod<'_>) -> Result<()> {
        let exists = self.exists();
        if exists {
            return Err(format!("'{}' is already installed", self.desc).into());
        } else {
            (self.cfg.notify_handler)(Notification::InstallingToolchain(&self.desc));
        }
        (self.cfg.notify_handler)(Notification::ToolchainDirectory(&self.path, &self.desc));
        install_method.run(&self.path, &|n| (self.cfg.notify_handler)(n.into()))?;

        (self.cfg.notify_handler)(Notification::InstalledToolchain(&self.desc));

        Ok(())
    }
    fn install_if_not_installed(&self, install_method: InstallMethod<'_>) -> Result<()> {
        (self.cfg.notify_handler)(Notification::LookingForToolchain(&self.desc));
        if !self.exists() {
            self.install(install_method)
        } else {
            Ok(())
        }
    }

    fn download_cfg(&self) -> DownloadCfg<'_> {
        DownloadCfg {
            temp_cfg: &self.cfg.temp_cfg,
            notify_handler: &*self.dist_handler,
        }
    }

    pub fn install_from_dist(&self) -> Result<()> {
        self.install(InstallMethod::Dist(&self.desc, self.download_cfg()))
    }

    pub fn install_from_dist_if_not_installed(&self) -> Result<()> {
        self.install_if_not_installed(InstallMethod::Dist(&self.desc, self.download_cfg()))
    }

    pub fn install_from_dir(&self, src: &Path, link: bool) -> Result<()> {
        let mut pathbuf = PathBuf::from(src);

        pathbuf.push("bin");
        utils::assert_is_directory(&pathbuf)?;
        pathbuf.push(format!("lean{}", EXE_SUFFIX));
        utils::assert_is_file(&pathbuf)?;

        if link {
            self.install(InstallMethod::Link(&utils::to_absolute(src)?))?;
        } else {
            self.install(InstallMethod::Copy(src))?;
        }

        Ok(())
    }

    pub fn create_command<T: AsRef<OsStr>>(&self, binary: T) -> Result<Command> {
        self.install_from_dist_if_not_installed()?;

        let bin_path = self.binary_file(&binary);
        let path = if utils::is_file(&bin_path) {
            &bin_path
        } else {
            let recursion_count = env::var("LEAN_RECURSION_COUNT")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if recursion_count > env_var::LEAN_RECURSION_COUNT_MAX - 1 {
                return Err(ErrorKind::BinaryNotFound(
                    self.desc.clone(),
                    bin_path.to_str().unwrap().into(),
                )
                .into());
            }
            Path::new(&binary)
        };
        let mut cmd: Command;
        if cfg!(windows) && path.extension().is_none() {
            cmd = Command::new("sh");
            cmd.arg(format!("'{}'", path.to_str().unwrap()));
        } else {
            cmd = Command::new(path);
        };
        self.set_env(&mut cmd);
        Ok(cmd)
    }

    fn set_env(&self, cmd: &mut Command) {
        self.set_path(cmd);

        env_var::inc("LEAN_RECURSION_COUNT", cmd);

        cmd.env("ELAN_TOOLCHAIN", self.name());
        cmd.env("ELAN_HOME", &self.cfg.elan_dir);
    }

    pub fn set_path(&self, cmd: &mut Command) {
        // Prepend ELAN_HOME/bin to the PATH variable so that we're sure to run
        // lake/lean via the proxy bins. There is no fallback case for if the
        // proxy bins don't exist. We'll just be running whatever happens to
        // be on the PATH.
        let mut path_entries = vec![];
        if let Ok(elan_home) = utils::elan_home() {
            path_entries.push(elan_home.join("bin").to_path_buf());
        }

        if cfg!(target_os = "windows") {
            path_entries.push(self.path.join("bin"));
        }

        env_var::prepend_path("PATH", path_entries, cmd);
    }

    pub fn doc_path(&self, relative: &str) -> Result<PathBuf> {
        self.verify()?;

        let parts = vec!["share", "doc", "lean", "html"];
        let mut doc_dir = self.path.clone();
        for part in parts {
            doc_dir.push(part);
        }
        doc_dir.push(relative);

        Ok(doc_dir)
    }
    pub fn open_docs(&self, relative: &str) -> Result<()> {
        self.verify()?;

        Ok(utils::open_browser(&self.doc_path(relative)?)?)
    }

    pub fn make_override(&self, path: &Path) -> Result<()> {
        self.cfg.settings_file.with_mut(|s| {
            s.add_override(path, self.desc.clone(), self.cfg.notify_handler.as_ref());
            Ok(())
        })
    }

    pub fn binary_file<T: AsRef<OsStr>>(&self, binary: T) -> PathBuf {
        let binary = if let Some(binary_str) = binary.as_ref().to_str() {
            let binary_str = binary_str.to_lowercase();
            let path = Path::new(&binary_str);
            if path.extension().is_some() {
                binary.as_ref().to_owned()
            } else {
                let ext = EXE_SUFFIX;
                OsString::from(format!("{}{}", binary_str, ext))
            }
        } else {
            // Very weird case. Non-unicode command.
            binary.as_ref().to_owned()
        };

        let path = self.path.join("bin").join(&binary);
        if cfg!(windows) && !path.exists() && path.with_extension("bat").exists() {
            // leanpkg.bat
            path.with_extension("bat")
        } else if cfg!(windows) && !path.exists() && path.with_extension("").exists() {
            // leanc (sh script)
            path.with_extension("")
        } else {
            path
        }
    }
}
