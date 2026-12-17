use crate::errors::*;
use crate::notifications::*;
use crate::toml_utils::*;
use crate::utils;
use elan_dist::dist::ToolchainDesc;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use toml;

pub const SUPPORTED_METADATA_VERSIONS: [&str; 2] = ["2", "12"];
pub const DEFAULT_METADATA_VERSION: &str = "12";

#[derive(Clone, Debug, PartialEq)]
pub struct SettingsFile {
    path: PathBuf,
    cache: RefCell<Option<Settings>>,
}

impl SettingsFile {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            cache: RefCell::new(None),
        }
    }
    fn read_settings(&self) -> Result<()> {
        let mut b = self.cache.borrow_mut();
        if b.is_none() {
            // A missing file means the default settings; only `with_mut` creates it
            *b = Some(if utils::is_file(&self.path) {
                let mut file = File::open(&self.path).chain_err(|| self.reading())?;
                // Wait for a concurrent `with_mut`
                lock_best_effort(|| file.lock_shared());
                self.read(&mut file)?
            } else {
                Default::default()
            });
        }
        Ok(())
    }
    pub fn with<T, F: FnOnce(&Settings) -> Result<T>>(&self, f: F) -> Result<T> {
        self.read_settings()?;

        // Settings can no longer be None so it's OK to unwrap
        f(self.cache.borrow().as_ref().unwrap())
    }
    pub fn with_mut<T, F: FnOnce(&mut Settings) -> Result<T>>(&self, f: F) -> Result<T> {
        // Keep the file locked from reading to writing so that concurrent changes are not lost
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.path)
            .chain_err(|| self.writing())?;
        lock_best_effort(|| file.lock());
        let mut settings = self.read(&mut file)?;
        let result = f(&mut settings)?;
        overwrite(&mut file, &settings.clone().stringify()).chain_err(|| self.writing())?;
        *self.cache.borrow_mut() = Some(settings);
        Ok(result)
    }
    fn read(&self, file: &mut File) -> Result<Settings> {
        let mut content = String::new();
        file.read_to_string(&mut content)
            .chain_err(|| self.reading())?;
        // An empty file is left by a `with_mut` that has not written yet or was interrupted
        if content.is_empty() {
            return Ok(Default::default());
        }
        Settings::parse(&content)
    }
    fn reading(&self) -> elan_utils::ErrorKind {
        elan_utils::ErrorKind::ReadingFile {
            name: "settings",
            path: self.path.clone(),
        }
    }
    fn writing(&self) -> elan_utils::ErrorKind {
        elan_utils::ErrorKind::WritingFile {
            name: "settings",
            path: self.path.clone(),
        }
    }
}

fn overwrite(file: &mut File, contents: &str) -> io::Result<()> {
    // Truncate last: an empty file would read as the defaults
    file.rewind()?;
    file.write_all(contents.as_bytes())?;
    file.set_len(contents.len() as u64)?;
    file.sync_data()
}

/// Takes a file lock, retrying when a signal interrupts the wait. Other errors are ignored so that
/// elan keeps working where file locks are not supported.
fn lock_best_effort(lock: impl Fn() -> io::Result<()>) {
    while let Err(e) = lock() {
        if e.kind() != io::ErrorKind::Interrupted {
            break;
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum TelemetryMode {
    On,
    Off,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub version: String,
    pub default_toolchain: Option<String>,
    pub overrides: BTreeMap<String, ToolchainDesc>,
    pub telemetry: TelemetryMode,
    /// Where to look for a GitHub access token apart from the environment: `gh` (the default) or
    /// `none`.
    pub github_token_source: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: DEFAULT_METADATA_VERSION.to_owned(),
            default_toolchain: None,
            overrides: BTreeMap::new(),
            telemetry: TelemetryMode::Off,
            github_token_source: None,
        }
    }
}

impl Settings {
    fn path_to_key(path: &Path, notify_handler: &dyn Fn(Notification<'_>)) -> String {
        if path.exists() {
            utils::canonicalize_path(path, &|n| notify_handler(n.into()))
                .display()
                .to_string()
        } else {
            path.display().to_string()
        }
    }

    pub fn remove_override(
        &mut self,
        path: &Path,
        notify_handler: &dyn Fn(Notification<'_>),
    ) -> bool {
        let key = Self::path_to_key(path, notify_handler);
        self.overrides.remove(&key).is_some()
    }

    pub fn add_override(
        &mut self,
        path: &Path,
        toolchain: ToolchainDesc,
        notify_handler: &dyn Fn(Notification<'_>),
    ) {
        let key = Self::path_to_key(path, notify_handler);
        notify_handler(Notification::SetOverrideToolchain(path, &toolchain));
        self.overrides.insert(key, toolchain);
    }

    pub fn dir_override(
        &self,
        dir: &Path,
        notify_handler: &dyn Fn(Notification<'_>),
    ) -> Option<ToolchainDesc> {
        let key = Self::path_to_key(dir, notify_handler);
        self.overrides.get(&key).cloned()
    }

    pub fn parse(data: &str) -> Result<Self> {
        let value = toml::from_str(data).map_err(ErrorKind::ParsingSettings)?;
        Self::from_toml(value, "")
    }
    pub fn stringify(self) -> String {
        toml::Value::Table(self.to_toml()).to_string()
    }

    pub fn from_toml(mut table: toml::value::Table, path: &str) -> Result<Self> {
        let version = get_string(&mut table, "version", path)?;
        if !SUPPORTED_METADATA_VERSIONS.contains(&&*version) {
            return Err(ErrorKind::UnknownMetadataVersion(version).into());
        }
        Ok(Self {
            version,
            default_toolchain: get_opt_string(&mut table, "default_toolchain", path)?,
            overrides: Self::table_to_overrides(&mut table, path)?,
            telemetry: if get_opt_bool(&mut table, "telemetry", path)?.unwrap_or(false) {
                TelemetryMode::On
            } else {
                TelemetryMode::Off
            },
            github_token_source: get_opt_string(
                &mut table,
                utils::GITHUB_TOKEN_SOURCE,
                path,
            )?,
        })
    }
    pub fn to_toml(self) -> toml::value::Table {
        let mut result = toml::value::Table::new();

        result.insert("version".to_owned(), toml::Value::String(self.version));

        if let Some(v) = self.default_toolchain {
            result.insert("default_toolchain".to_owned(), toml::Value::String(v));
        }

        let overrides = Self::overrides_to_table(self.overrides);
        result.insert("overrides".to_owned(), toml::Value::Table(overrides));

        let telemetry = self.telemetry == TelemetryMode::On;
        result.insert("telemetry".to_owned(), toml::Value::Boolean(telemetry));

        if let Some(v) = self.github_token_source {
            result.insert(utils::GITHUB_TOKEN_SOURCE.to_owned(), toml::Value::String(v));
        }

        result
    }

    fn table_to_overrides(
        table: &mut toml::value::Table,
        path: &str,
    ) -> Result<BTreeMap<String, ToolchainDesc>> {
        let mut result = BTreeMap::new();
        let pkg_table = get_table(table, "overrides", path)?;

        for (k, v) in pkg_table {
            if let toml::Value::String(t) = v {
                result.insert(k, ToolchainDesc::from_resolved_str(&t)?);
            }
        }

        Ok(result)
    }

    fn overrides_to_table(overrides: BTreeMap<String, ToolchainDesc>) -> toml::value::Table {
        let mut result = toml::value::Table::new();
        for (k, v) in overrides {
            result.insert(k, toml::Value::String(v.to_string()));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn read(path: &Path) -> Settings {
        SettingsFile::new(path.to_owned())
            .with(|s| Ok(s.clone()))
            .unwrap()
    }

    // Regression test for #225: an elan process that read the settings file while another one
    // was creating it failed with "missing key: 'version'"
    #[test]
    fn empty_or_missing_settings_read_as_defaults_without_writing() {
        let elan = TempDir::new().unwrap();
        let path = elan.path().join("settings.toml");
        fs::write(&path, "").unwrap();
        assert_eq!(read(&path), Settings::default());

        fs::remove_file(&path).unwrap();
        assert_eq!(read(&path), Settings::default());
        assert!(!path.exists());
    }

    // A process that has read the settings must not undo a change made by another one since
    #[test]
    fn with_mut_keeps_changes_made_by_other_processes() {
        let elan = TempDir::new().unwrap();
        let path = elan.path().join("settings.toml");
        let ours = SettingsFile::new(path.clone());
        ours.with(|_| Ok(())).unwrap();
        SettingsFile::new(path.clone())
            .with_mut(|s| {
                s.default_toolchain = Some("leanprover/lean4:stable".to_owned());
                Ok(())
            })
            .unwrap();
        ours.with_mut(|s| {
            s.github_token_source = Some("none".to_owned());
            Ok(())
        })
        .unwrap();

        let settings = read(&path);
        assert_eq!(
            settings.default_toolchain.as_deref(),
            Some("leanprover/lean4:stable")
        );
        assert_eq!(settings.github_token_source.as_deref(), Some("none"));

        // Removing both shortens the file, which must not keep the end of the longer one
        ours.with_mut(|s| {
            s.default_toolchain = None;
            s.github_token_source = None;
            Ok(())
        })
        .unwrap();
        assert_eq!(read(&path), Settings::default());
    }
}
