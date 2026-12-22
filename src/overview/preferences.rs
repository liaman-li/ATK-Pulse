// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    Result,
    input::{F1_MODEL, Link, legacy_bindings},
    live::observe::{Catalog, Profile},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    env, fs,
    io::{self, Write},
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::atomic::{AtomicU64, Ordering},
};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR},
    Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        MoveFileExW,
    },
    System::Registry::*,
};

pub(super) const INTERVALS: [u32; 4] = [30, 60, 120, 300];
pub(super) const MIN_THRESHOLD: i32 = 5;
pub(super) const MAX_THRESHOLD: i32 = 50;

const SETTINGS: &str = "settings.json";
const QUIET_FULLSCREEN: &str = "quiet_fullscreen.json";
const LEGACY_F1: &str = "legacy_f1.json";
const LEGACY_QT_KEY: &str = "Software\\PersonalTools\\ATKBatteryMonitorV02";
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "ATK-Pulse Rust Preview";
static TEMP_SUFFIX: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Preferences {
    pub interval: u32,
    pub alerts: bool,
    pub threshold: i32,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            interval: 300,
            alerts: true,
            threshold: 20,
        }
    }
}

impl Preferences {
    fn validated(self) -> Self {
        Self {
            interval: if INTERVALS.contains(&self.interval) {
                self.interval
            } else {
                Self::default().interval
            },
            threshold: self.threshold.clamp(MIN_THRESHOLD, MAX_THRESHOLD),
            ..self
        }
    }

    fn imported() -> Self {
        let mut prefs = Self::default();
        if let Some(interval) = legacy_pref("interval").and_then(|s| s.parse().ok()) {
            prefs.interval = interval;
        }
        if let Some(threshold) = legacy_pref("threshold").and_then(|s| s.parse().ok()) {
            prefs.threshold = threshold;
        }
        if let Some(alerts) = legacy_pref("alerts") {
            match alerts.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => prefs.alerts = true,
                "false" | "0" => prefs.alerts = false,
                _ => {}
            }
        }
        prefs.validated()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct BadgePrefs {
    pub enabled: bool,
    pub offset: Option<i32>,
}

impl Default for BadgePrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            offset: None,
        }
    }
}

impl BadgePrefs {
    fn imported() -> Self {
        let enabled = legacy_pref("taskbar_badge").is_none_or(|value| {
            !matches!(value.trim().to_ascii_lowercase().as_str(), "false" | "0")
        });
        let offset = legacy_pref("badge_position_mode")
            .filter(|mode| mode.trim().eq_ignore_ascii_case("custom"))
            .and_then(|_| legacy_pref("badge_custom_x"))
            .and_then(|value| value.trim().parse::<i32>().ok())
            .map(|value| value.max(0));
        Self { enabled, offset }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct State {
    pub prefs: Preferences,
    pub links: Vec<Link>,
    pub selected: Option<String>,
    pub badge: Option<BadgePrefs>,
    pub bindings: BTreeMap<String, String>,
    // Keep settings.json compatible with previews which reject unknown fields.
    #[serde(skip)]
    pub reconfirmed_f1: BTreeSet<String>,
    #[serde(skip)]
    pub import_warnings: Vec<String>,
    pub picture: Option<PathBuf>,
}

impl State {
    pub fn profiles(&self, catalog: &Catalog) -> Vec<Profile> {
        catalog.profiles_with_legacy(&self.links, |uid| {
            self.bindings.get(uid).is_some_and(|id| id == F1_MODEL)
                && (catalog.imported_history(uid) != Some(false)
                    || self.reconfirmed_f1.contains(uid))
        })
    }

    pub fn set_binding(&mut self, uid: String, model: Option<String>, catalog: &Catalog) {
        // Reconfirming a previously excluded radio supersedes its imported flag.
        // A new receiver already inherits the legacy rows from its F1 binding.
        self.reconfirmed_f1.remove(&uid);
        if let Some(id) = model {
            if id == F1_MODEL
                && catalog.imported_history(&uid) == Some(false)
                && catalog.endpoints.iter().any(|e| e.uid == uid && !e.wired)
            {
                self.reconfirmed_f1.insert(uid.clone());
            }
            self.bindings.insert(uid, id);
        } else {
            self.bindings.remove(&uid);
        }
    }

    pub fn badge(&self) -> BadgePrefs {
        self.badge.unwrap_or_default()
    }

    fn import_bindings(&mut self, old_data: &Path) {
        let bindings = legacy_bindings(old_data, &mut self.import_warnings);
        let count = bindings.len();
        // A saved preview pair takes precedence over a conflicting old binding.
        self.bindings = bindings
            .into_iter()
            .filter(|(uid, b)| {
                self.links.iter().all(|link| {
                    link.model_for(uid)
                        .is_none_or(|model| model == b.selected_model_id)
                })
            })
            .map(|(uid, b)| (uid, b.selected_model_id))
            .collect();
        let skipped = count - self.bindings.len();
        if skipped > 0 {
            self.import_warnings.push(format!(
                "device_bindings.json 已跳过 {skipped} 条与已存关联冲突的绑定"
            ));
        }
    }

    fn validate_links(&self) -> io::Result<()> {
        let mut used = HashSet::new();
        for link in &self.links {
            if !link.valid() || !used.insert(&link.wired_uid) || !used.insert(&link.wireless_uid) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "设置中的档案关联无效或重复",
                ));
            }
        }
        Ok(())
    }
}

pub(super) fn import_legacy(old_data: &Path) -> State {
    let mut state = State::default();
    state.import_bindings(old_data);
    state.links = Link::import_legacy(old_data, &state.bindings, &mut state.import_warnings);
    state
}

pub(super) struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn load(&self, old_data: &Path, import_os_defaults: bool) -> Result<State> {
        if let Some(dir) = self.open_dir()? {
            let state = self.read_state(Some(old_data))?;
            drop(dir);
            if let Some(mut state) = state {
                if import_os_defaults && state.badge.is_none() {
                    state.badge = Some(BadgePrefs::imported());
                }
                return Ok(state);
            }
        }
        let mut state = import_legacy(old_data);
        if import_os_defaults {
            state.prefs = Preferences::imported();
            state.badge = Some(BadgePrefs::imported());
            // A saved preview, including an explicitly cleared picture, won above.
            state.picture = legacy_picture(legacy_pref("card_custom_image").as_deref());
        }
        Ok(state)
    }

    // 0.9.0 rejects unknown settings fields. This option must survive a rollback.
    pub fn quiet_fullscreen(&self) -> Result<bool> {
        let Some(_dir) = self.open_dir()? else {
            return Ok(true);
        };
        self.read_quiet()
    }

    fn read_quiet(&self) -> Result<bool> {
        match self.read_bytes(QUIET_FULLSCREEN)? {
            Some(bytes) => Ok(serde_json::from_slice(&bytes)?),
            None => Ok(true),
        }
    }

    pub fn save_quiet(&self, enabled: bool) -> Result<()> {
        if self.open_dir()?.is_none() {
            fs::create_dir_all(&self.dir)?;
        }
        let _dir = self
            .open_dir()?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        self.read_quiet()?;
        self.replace_json(QUIET_FULLSCREEN, &enabled)
    }

    pub fn save(&self, state: &State) -> Result<()> {
        state.validate_links()?;
        if self.open_dir()?.is_none() {
            fs::create_dir_all(&self.dir)?;
        }
        // The directory handle denies deletion or replacement while the path is in use.
        let _dir = self
            .open_dir()?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        // An unreadable or malformed saved state is preserved.
        let previous = match self.read_state(None)? {
            Some(state) => state.reconfirmed_f1,
            None => self.read_permissions()?,
        };
        let stored = State {
            prefs: state.prefs.validated(),
            ..state.clone()
        };
        if previous == stored.reconfirmed_f1 {
            return self.replace_json(SETTINGS, &stored);
        }
        // Never commit a new binding if its exceptional history permission failed.
        self.replace_json(LEGACY_F1, &stored.reconfirmed_f1)?;
        if let Err(error) = self.replace_json(SETTINGS, &stored) {
            self.replace_json(LEGACY_F1, &previous)?;
            return Err(error);
        }
        Ok(())
    }

    fn replace_json(&self, name: &str, value: &impl Serialize) -> Result<()> {
        let suffix = TEMP_SUFFIX.fetch_add(1, Ordering::Relaxed);
        let pending = self
            .dir
            .join(format!(".settings-{}-{suffix}.tmp", std::process::id()));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)?;
        let target = self.dir.join(name);
        let moved = (|| -> Result<()> {
            {
                let mut file = file;
                serde_json::to_writer_pretty(&mut file, value)?;
                file.write_all(b"\n")?;
                file.sync_all()?;
            }
            let from = path_wide(&pending);
            let to = path_wide(&target);
            let ok = unsafe {
                MoveFileExW(
                    from.as_ptr(),
                    to.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(())
        })();
        if moved.is_err() {
            let _ = fs::remove_file(pending);
        }
        moved
    }

    fn open_dir(&self) -> io::Result<Option<fs::File>> {
        let opened = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(&self.dir);
        let dir = match opened {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = dir.metadata()?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("设置目录必须是独立的普通目录"));
        }
        Ok(Some(dir))
    }

    fn read_bytes(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let path = self.dir.join(name);
        // Reject directories, junctions and symlinks before deserializing a settings file.
        let opened = fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path);
        let file = match opened {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("设置必须是普通文件").into());
        }
        let mut bytes = Vec::new();
        io::Read::read_to_end(&mut &file, &mut bytes)?;
        Ok(Some(bytes))
    }

    fn read_permissions(&self) -> Result<BTreeSet<String>> {
        match self.read_bytes(LEGACY_F1)? {
            Some(bytes) => Ok(serde_json::from_slice(&bytes)?),
            None => Ok(BTreeSet::new()),
        }
    }

    fn read_state(&self, legacy: Option<&Path>) -> Result<Option<State>> {
        let Some(bytes) = self.read_bytes(SETTINGS)? else {
            return Ok(None);
        };
        let mut state: State = serde_json::from_slice(&bytes)?;
        state.reconfirmed_f1 = self.read_permissions()?;
        // Only migrate a missing key. An explicitly empty map must stay empty after unbinding.
        if let Some(data) = legacy
            && state.bindings.is_empty()
            && serde_json::from_slice::<serde_json::Value>(&bytes)?
                .get("bindings")
                .is_none()
        {
            state.import_bindings(data);
        }
        state.validate_links()?;
        state.prefs = state.prefs.validated();
        Ok(Some(state))
    }
}

fn path_wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn startup_command(exe: &Path) -> Vec<u16> {
    ['"' as u16]
        .into_iter()
        .chain(exe.as_os_str().encode_wide())
        .chain("\" --minimized".encode_utf16())
        .chain([0])
        .collect()
}

fn checked(status: WIN32_ERROR) -> io::Result<()> {
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status as i32))
    }
}

fn missing(status: WIN32_ERROR) -> bool {
    matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)
}

fn query_string(key: &str, name: &str) -> io::Result<Option<Vec<u16>>> {
    let key = super::wide(key);
    let name = super::wide(name);
    let mut byte_count = 0;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut byte_count,
        )
    };
    if missing(status) {
        return Ok(None);
    }
    checked(status)?;
    if byte_count > 65_536 || byte_count % 2 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "无效的设置值长度",
        ));
    }
    let mut value = vec![0u16; (byte_count / 2) as usize + 1];
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            value.as_mut_ptr().cast(),
            &mut byte_count,
        )
    };
    if missing(status) {
        return Ok(None);
    }
    checked(status)?;
    let end = value
        .iter()
        .position(|word| *word == 0)
        .unwrap_or(value.len());
    value.truncate(end);
    Ok(Some(value))
}

fn legacy_picture(value: Option<&str>) -> Option<PathBuf> {
    use std::path::{Component, Prefix};
    let path = Path::new(value?.trim());
    // The Qt picker stores absolute paths. Do not initiate a network share
    // lookup or open a device path during migration.
    let Component::Prefix(prefix) = path.components().next()? else {
        return None;
    };
    (path.is_absolute() && matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        .then(|| path.to_owned())
}

fn legacy_pref(name: &str) -> Option<String> {
    if let Ok(Some(value)) = query_string(LEGACY_QT_KEY, name) {
        return String::from_utf16(&value).ok();
    }
    let key = super::wide(LEGACY_QT_KEY);
    let name = super::wide(name);
    let mut value = 0u32;
    let mut byte_count = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut value as *mut u32).cast(),
            &mut byte_count,
        )
    };
    (status == ERROR_SUCCESS && byte_count as usize == size_of::<u32>()).then(|| value.to_string())
}

pub(super) fn autostart_enabled() -> io::Result<bool> {
    let Some(value) = query_string(RUN_KEY, RUN_VALUE)? else {
        return Ok(false);
    };
    let mut expected = startup_command(&env::current_exe()?);
    expected.pop();
    Ok(value == expected)
}

struct RegistryHandle(HKEY);

impl Drop for RegistryHandle {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

pub(super) fn set_autostart(enabled: bool) -> io::Result<()> {
    let key = super::wide(RUN_KEY);
    let name = super::wide(RUN_VALUE);
    let mut handle = null_mut();
    if enabled {
        let command = startup_command(&env::current_exe()?);
        if command.len() > 261 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "程序路径太长，无法加入登录启动项",
            ));
        }
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                0,
                null_mut(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                null(),
                &mut handle,
                null_mut(),
            )
        };
        checked(status)?;
        let handle = RegistryHandle(handle);
        checked(unsafe {
            RegSetValueExW(
                handle.0,
                name.as_ptr(),
                0,
                REG_SZ,
                command.as_ptr().cast(),
                (command.len() * size_of::<u16>()) as u32,
            )
        })
    } else {
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut handle,
            )
        };
        if missing(status) {
            return Ok(());
        }
        checked(status)?;
        let handle = RegistryHandle(handle);
        let status = unsafe { RegDeleteValueW(handle.0, name.as_ptr()) };
        if missing(status) {
            Ok(())
        } else {
            checked(status)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> io::Result<Self> {
            let suffix = TEMP_SUFFIX.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "atk-native-preferences-{}-{suffix}",
                std::process::id()
            ));
            fs::create_dir(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0.join(SETTINGS));
            let _ = fs::remove_file(self.0.join(LEGACY_F1));
            let _ = fs::remove_file(self.0.join(QUIET_FULLSCREEN));
            let _ = fs::remove_file(self.0.join("device_links.json"));
            let _ = fs::remove_file(self.0.join("device_bindings.json"));
            let _ = fs::remove_file(self.0.join("battery_history.csv"));
            let _ = fs::remove_file(self.0.join("battery_samples.v1.csv"));
            let _ = fs::remove_file(self.0.join("battery_samples.v2.csv"));
            let _ = fs::remove_dir(self.0.join("preview"));
            let _ = fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn quiet_preference_does_not_modify_v090_settings_even_when_damaged() -> Result<()> {
        let fixture = Fixture::new()?;
        let store = Store::new(fixture.0.clone());
        let original = br#"{"prefs":{"interval":120,"alerts":false,"threshold":17}}"#;
        fs::write(fixture.0.join(SETTINGS), original)?;
        assert!(store.quiet_fullscreen()?);
        store.save_quiet(false)?;
        assert!(!store.quiet_fullscreen()?);
        let option = fixture.0.join(QUIET_FULLSCREEN);
        fs::write(&option, b"invalid")?;
        assert!(store.quiet_fullscreen().is_err());
        assert!(store.save_quiet(true).is_err());
        assert_eq!(fs::read(option)?, b"invalid");
        assert_eq!(store.load(&fixture.0, false)?.prefs.threshold, 17);
        assert_eq!(fs::read(fixture.0.join(SETTINGS))?, original);
        Ok(())
    }

    #[test]
    fn starts_from_read_only_links_and_persists_a_separate_override() -> Result<()> {
        let old = Fixture::new()?;
        let new = Fixture::new()?;
        let target = new.0.join("preview");
        // Drop checks these known fixture files and cleans the independent preview directory.
        let store = Store::new(target.clone());
        let links = old.0.join("device_links.json");
        let csv = old.0.join("battery_samples.v2.csv");
        let original_links =
            br#"[{"wired_uid":"usb","wireless_uid":"radio","wired_model_id":"atk_f1_v2_ultimate","wireless_model_id":"atk_f1_v2_ultimate"}]"#;
        fs::write(&links, original_links)?;
        fs::write(&csv, "sample fixture")?;
        let checks = (|| -> Result<()> {
            let mut state = store.load(&old.0, false)?;
            assert_eq!(state.links.len(), 1);
            assert_eq!(state.prefs, Preferences::default());
            assert!(!target.exists(), "import should be read only");
            state.selected = Some("radio".into());
            state.links.clear();
            state.prefs = Preferences {
                interval: 60,
                alerts: false,
                threshold: 15,
            };
            store.save(&state)?;
            state.prefs.threshold = 99;
            store.save(&state)?;
            let loaded = store.load(&old.0, false)?;
            assert!(loaded.links.is_empty());
            assert_eq!(loaded.selected.as_deref(), Some("radio"));
            assert_eq!(
                loaded.prefs,
                Preferences {
                    interval: 60,
                    alerts: false,
                    threshold: MAX_THRESHOLD
                }
            );
            assert_eq!(fs::read(&links)?, original_links);
            assert_eq!(fs::read_to_string(&csv)?, "sample fixture");
            assert_eq!(fs::read_dir(&target)?.count(), 1);
            Ok(())
        })();
        if target.join(SETTINGS).is_file() {
            fs::remove_file(target.join(SETTINGS))?;
        }
        checks
    }

    #[test]
    fn malformed_preview_state_is_not_replaced() -> Result<()> {
        let fixture = Fixture::new()?;
        let target = fixture.0.join(SETTINGS);
        fs::write(&target, b"{broken")?;
        let store = Store::new(fixture.0.clone());
        assert!(store.load(&fixture.0, false).is_err());
        assert!(store.save(&State::default()).is_err());
        assert_eq!(fs::read(target)?, b"{broken");
        Ok(())
    }

    #[test]
    fn an_endpoint_cannot_be_saved_in_two_profiles() -> Result<()> {
        let fixture = Fixture::new()?;
        let store = Store::new(fixture.0.clone());
        let link = Link {
            wired_uid: "usb".into(),
            wired_model_id: "atk_f1_v2_ultimate".into(),
            wireless_uid: "radio".into(),
            wireless_model_id: "atk_f1_v2_ultimate".into(),
        };
        let other = Link {
            wired_uid: "usb2".into(),
            ..link.clone()
        };
        let state = State {
            links: vec![link, other],
            ..State::default()
        };
        assert!(store.save(&state).is_err());
        assert!(!fixture.0.join(SETTINGS).exists());
        Ok(())
    }

    #[test]
    fn schema_defaults_and_bounds_are_safe() -> Result<()> {
        let mut state: State = serde_json::from_str(r#"{"prefs":{"interval":9,"threshold":0}}"#)?;
        state.prefs = state.prefs.validated();
        assert_eq!(state.prefs.interval, 300);
        assert_eq!(state.prefs.threshold, MIN_THRESHOLD);
        assert!(state.prefs.alerts);
        Ok(())
    }

    #[test]
    fn older_preview_config_and_saved_badge_preferences_are_compatible() -> Result<()> {
        let fixture = Fixture::new()?;
        let old = Fixture::new()?;
        let store = Store::new(fixture.0.clone());
        let previous = fixture.0.join(SETTINGS);
        fs::write(
            &previous,
            br#"{"prefs":{"interval":120,"alerts":false,"threshold":18},"links":[]}"#,
        )?;
        let mut state = store.load(&old.0, false)?;
        assert_eq!(state.prefs.interval, 120);
        assert_eq!(state.badge(), BadgePrefs::default());
        state.badge = Some(BadgePrefs {
            enabled: false,
            offset: Some(420),
        });
        store.save(&state)?;
        let restored = store.load(&old.0, false)?;
        assert_eq!(restored.badge, state.badge);
        assert_eq!(restored.prefs, state.prefs);
        Ok(())
    }

    #[test]
    fn initial_binding_import_and_explicit_unbind_survive_restart() -> Result<()> {
        let fixture = Fixture::new()?;
        let old = Fixture::new()?;
        let original = old.0.join("device_bindings.json");
        let raw = br#"{"bindings":{"radio":{"selected_model_id":"example"}}}"#;
        fs::write(&original, raw)?;
        let store = Store::new(fixture.0.clone());
        assert_eq!(store.load(&old.0, false)?.bindings["radio"], "example");
        fs::write(fixture.0.join(SETTINGS), r#"{"links":[]}"#)?;
        let mut state = store.load(&old.0, false)?;
        assert_eq!(state.bindings["radio"], "example");
        state.bindings.clear();
        state.picture = Some(fixture.0.join("图片.png"));
        store.save(&state)?;
        let restored = store.load(&old.0, false)?;
        assert!(restored.bindings.is_empty());
        assert_eq!(restored.picture, state.picture);
        assert_eq!(fs::read(original)?, raw);
        Ok(())
    }

    #[test]
    fn legacy_picture_preserves_unicode_and_stays_cleared_after_restart() -> Result<()> {
        for invalid in [
            "",
            "  ",
            "relative.png",
            r"\\server\share\a.jpg",
            r"\\.\pipe\test",
        ] {
            assert!(legacy_picture(Some(invalid)).is_none());
        }
        let old = Fixture::new()?;
        let preview = Fixture::new()?;
        let store = Store::new(preview.0.clone());
        let mut state = store.load(&old.0, false)?;
        assert!(state.picture.is_none());
        let path = old.0.join("图 片.webp");
        state.picture = legacy_picture(Some(&format!("  {}  ", path.display())));
        assert_eq!(state.picture.as_ref(), Some(&path));
        store.save(&state)?;
        let mut reloaded = store.load(&old.0, false)?;
        assert_eq!(reloaded.picture, Some(path));
        reloaded.picture = None;
        store.save(&reloaded)?;
        assert!(store.load(&old.0, false)?.picture.is_none());
        Ok(())
    }

    #[test]
    fn partial_legacy_import_keeps_disjoint_pairs_and_history_exclusions() -> Result<()> {
        let old = Fixture::new()?;
        let preview = Fixture::new()?;
        let settings = Store::new(preview.0.clone());
        let bindings = old.0.join("device_bindings.json");
        let links = old.0.join("device_links.json");
        let raw_bindings = br#"{"bindings":{
            "radio":{"vid_pid":"373B:11D9","selected_model_id":"atk_f1_v2_ultimate","include_legacy_v1_v01_v02":false},
            "missing":{"vid_pid":"0000:0000"},
            "broken":null,
            "blank":{"selected_model_id":"  "},
            "array":["atk_f1_v2_ultimate",true],
            "bad_flag":{"selected_model_id":"atk_f1_v2_ultimate","include_legacy_v1_v01_v02":"no"}
        }}"#;
        let raw_links = br#"[
            {"wired_uid":"stale","wireless_uid":"radio","wired_model_id":"other","wireless_model_id":"other"},
            {"wired_uid":"usb","wireless_uid":"radio","wired_model_id":"atk_f1_v2_ultimate","wireless_model_id":"atk_f1_v2_ultimate"},
            {"wired_uid":"usb2","wireless_uid":"radio","wired_model_id":"atk_f1_v2_ultimate","wireless_model_id":"atk_f1_v2_ultimate"},
            {"wired_uid":"usb","wireless_uid":"radio2","wired_model_id":"atk_f1_v2_ultimate","wireless_model_id":"atk_f1_v2_ultimate"},
            ["usb3","radio3","atk_f1_v2_ultimate","atk_f1_v2_ultimate"],
            {"wired_uid":"incomplete"}
        ]"#;
        fs::write(&bindings, raw_bindings)?;
        fs::write(&links, raw_links)?;
        let state = settings.load(&old.0, false)?;
        assert_eq!(state.bindings.len(), 1);
        assert_eq!(state.bindings["radio"], F1_MODEL);
        assert_eq!(state.links.len(), 1);
        assert_eq!(state.links[0].wired_uid, "usb");
        assert_eq!(state.links[0].wireless_uid, "radio");
        assert_eq!(
            state.import_warnings,
            [
                "device_bindings.json 已跳过 5 条无效绑定",
                "device_links.json 已跳过 5 条无效或冲突关联",
            ]
        );
        let catalog = Catalog::load(&old.0, &state.links)?;
        assert_eq!(catalog.imported_history("radio"), Some(false));
        assert!(!preview.0.join(SETTINGS).exists());
        settings.save(&state)?;
        let restored = settings.load(&old.0, false)?;
        assert!(restored.import_warnings.is_empty());
        assert_eq!(restored.bindings, state.bindings);
        assert_eq!(restored.links, state.links);
        assert_eq!(fs::read(bindings)?, raw_bindings);
        assert_eq!(fs::read(links)?, raw_links);
        Ok(())
    }

    #[test]
    fn broken_or_locked_legacy_files_warn_and_retry_before_first_save() -> Result<()> {
        let old = Fixture::new()?;
        let preview = Fixture::new()?;
        let settings = Store::new(preview.0.clone());
        assert!(settings.load(&old.0, false)?.import_warnings.is_empty());
        let bindings = old.0.join("device_bindings.json");
        let links = old.0.join("device_links.json");
        let good = br#"{"bindings":{"radio":{"selected_model_id":"example"}}}"#;
        fs::write(&bindings, good)?;
        fs::write(&links, b"[{")?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&bindings)?;
        let state = settings.load(&old.0, false)?;
        drop(lock);
        assert!(state.bindings.is_empty());
        assert!(state.links.is_empty());
        assert_eq!(
            state.import_warnings,
            [
                "device_bindings.json 读取失败，已跳过",
                "device_links.json 格式无效，已跳过"
            ]
        );
        assert_eq!(fs::read(&bindings)?, good);
        assert_eq!(fs::read(&links)?, b"[{");
        assert!(Link::read_all(&links).is_err());
        assert!(!preview.0.join(SETTINGS).exists());
        fs::write(&links, "[]")?;
        let retry = settings.load(&old.0, false)?;
        assert_eq!(retry.bindings["radio"], "example");
        assert!(retry.import_warnings.is_empty());
        Ok(())
    }

    #[test]
    fn older_preview_import_fills_only_missing_bindings_and_respects_saved_pairs() -> Result<()> {
        let old = Fixture::new()?;
        let preview = Fixture::new()?;
        let settings = Store::new(preview.0.clone());
        let saved = br#"{"links":[{"wired_uid":"usb","wireless_uid":"radio","wired_model_id":"old","wireless_model_id":"old"}]}"#;
        fs::write(preview.0.join(SETTINGS), saved)?;
        fs::write(old.0.join("device_links.json"), b"[")?;
        fs::write(old.0.join("device_bindings.json"),
            br#"{"bindings":{"radio":{"selected_model_id":"other"},"valid":{"selected_model_id":"old"},"bad":{}}}"#)?;
        let state = settings.load(&old.0, false)?;
        assert_eq!(state.links[0].wireless_model_id, "old");
        assert_eq!(state.bindings.len(), 1);
        assert_eq!(state.bindings["valid"], "old");
        assert_eq!(
            state.import_warnings,
            [
                "device_bindings.json 已跳过 1 条无效绑定",
                "device_bindings.json 已跳过 1 条与已存关联冲突的绑定"
            ]
        );
        assert_eq!(fs::read(preview.0.join(SETTINGS))?, saved);
        fs::write(old.0.join("device_bindings.json"), b"{")?;
        let state = settings.load(&old.0, false)?;
        assert!(state.bindings.is_empty());
        assert_eq!(
            state.import_warnings,
            ["device_bindings.json 格式无效，已跳过"]
        );
        fs::write(preview.0.join(SETTINGS), br#"{"bindings":{}}"#)?;
        assert!(settings.load(&old.0, false)?.import_warnings.is_empty());
        Ok(())
    }

    #[test]
    fn new_f1_binding_replays_legacy_rows_only_for_the_confirmed_radio() -> Result<()> {
        use crate::{
            input::F1_MODEL,
            live::observe::{ExportScope, export_rows},
            storage::Store as Records,
        };
        let v01 = Fixture::new()?;
        let old = Fixture::new()?;
        let preview = Fixture::new()?;
        let settings = Store::new(preview.0.clone());
        let records = Records::new(old.0.clone(), Some(v01.0.clone()), None);
        for (root, minute) in [(&v01.0, 1), (&old.0, 2)] {
            fs::write(
                root.join("battery_history.csv"),
                format!(
                    "timestamp_local,percent_reported,voltage_mv,model\n2026-01-01T12:0{minute}:00+08:00,50,3900,ATK\n"
                ),
            )?;
        }
        fs::write(
            old.0.join("battery_samples.v1.csv"),
            concat!(
                "schema_version,query_id,timestamp_local,device_id,percent_reported,packet_valid,percent_valid\n",
                "1,old,2026-01-01T12:03:00+08:00,373b:11d9:old,49,1,1\n",
                "1,other,2026-01-01T12:03:01+08:00,other,49,1,1\n",
            ),
        )?;
        fs::write(
            old.0.join("battery_samples.v2.csv"),
            concat!(
                "schema_version,query_id,timestamp_local,device_uid,model_id,link_mode,percent_reported,packet_valid,percent_valid\n",
                "2,r,2026-01-01T12:04:00+08:00,radio,atk_f1_v2_ultimate,wireless_dongle,48,1,1\n",
                "2,u,2026-01-01T12:05:00+08:00,usb,atk_f1_v2_ultimate,wired_usb,48,1,1\n",
                "2,s,2026-01-01T12:06:00+08:00,second,atk_f1_v2_ultimate,wireless_dongle,48,1,1\n",
            ),
        )?;
        let rows = records.read()?;
        let sources = |state: &State, uid: &str| -> Result<Vec<String>> {
            let catalog = Catalog::load_store(&records, &state.links)?;
            let mut selected = state.clone();
            selected.selected = Some(uid.into());
            let profile = super::super::active_profile(&catalog, &selected).unwrap();
            Ok(export_rows(&rows, &profile, ExportScope::Profile)
                .into_iter()
                .map(|(r, _)| r.source_name.clone())
                .collect())
        };
        let mut state = settings.load(&old.0, false)?;
        assert_eq!(sources(&state, "radio")?, ["V0.8"]);
        let catalog = Catalog::load_store(&records, &[])?;
        state.set_binding("radio".into(), Some(F1_MODEL.into()), &catalog);
        state.set_binding("usb".into(), Some(F1_MODEL.into()), &catalog);
        let all = ["V0.1", "V0.2", "V0.2.1", "V0.8"];
        assert_eq!(sources(&state, "radio")?, all);
        assert_eq!(sources(&state, "usb")?, ["V0.8"]);
        assert_eq!(sources(&state, "second")?, ["V0.8"]);
        settings.save(&state)?;
        assert!(!preview.0.join(LEGACY_F1).exists());
        let mut restored = settings.load(&old.0, false)?;
        assert_eq!(sources(&restored, "radio")?, all);
        restored
            .links
            .push(Catalog::load_store(&records, &[])?.link(&[], "usb", "radio")?);
        assert_eq!(sources(&restored, "radio")?, ["V0.8", "V0.8"]);
        restored.links.clear();
        assert_eq!(sources(&restored, "radio")?, all);
        restored.set_binding("radio".into(), Some("other".into()), &catalog);
        assert_eq!(sources(&restored, "radio")?, ["V0.8"]);
        restored.set_binding("radio".into(), None, &catalog);
        settings.save(&restored)?;
        assert_eq!(sources(&settings.load(&old.0, false)?, "radio")?, ["V0.8"]);
        assert!(!old.0.join("device_bindings.json").exists());
        Ok(())
    }

    #[test]
    fn imported_history_permission_does_not_restore_an_unbound_receiver() -> Result<()> {
        use crate::{input::F1_MODEL, live::observe::Endpoint};
        let old = Fixture::new()?;
        let preview = Fixture::new()?;
        let settings = Store::new(preview.0.clone());
        let raw = br#"{"bindings":{"radio":{"selected_model_id":"atk_f1_v2_ultimate","include_legacy_v1_v01_v02":true},"disabled":{"selected_model_id":"atk_f1_v2_ultimate","include_legacy_v1_v01_v02":false}}}"#;
        fs::write(old.0.join("device_bindings.json"), raw)?;
        let mut catalog = Catalog::load(&old.0, &[])?;
        for uid in ["radio", "disabled"] {
            catalog.endpoints.push(Endpoint {
                uid: uid.into(),
                model_id: F1_MODEL.into(),
                model_name: "F1".into(),
                wired: false,
                last_at: None,
            });
        }
        let mut state = settings.load(&old.0, false)?;
        let profiles = state.profiles(&catalog);
        assert!(profiles[0].include_legacy);
        assert!(!profiles[1].include_legacy);
        settings.save(&state)?;
        let main_path = preview.0.join(SETTINGS);
        let original_state = fs::read(&main_path)?;
        state.set_binding("disabled".into(), Some(F1_MODEL.into()), &catalog);
        assert!(state.profiles(&catalog)[1].include_legacy);
        // Deny replacement of the main settings. The companion must roll back too.
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&main_path)?;
        assert!(settings.save(&state).is_err());
        drop(lock);
        assert!(!settings.load(&old.0, false)?.profiles(&catalog)[1].include_legacy);
        settings.save(&state)?;
        assert_eq!(fs::read(&main_path)?, original_state);
        let mut state = settings.load(&old.0, false)?;
        assert!(state.profiles(&catalog)[1].include_legacy);
        // A locked companion must not allow a partial change in the main settings.
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(preview.0.join(LEGACY_F1))?;
        state.set_binding("disabled".into(), None, &catalog);
        state.set_binding("radio".into(), None, &catalog);
        assert!(settings.save(&state).is_err());
        drop(lock);
        assert_eq!(fs::read(&main_path)?, original_state);
        settings.save(&state)?;
        let restored = settings.load(&old.0, false)?;
        assert!(restored.reconfirmed_f1.is_empty());
        assert!(
            restored
                .profiles(&catalog)
                .iter()
                .all(|p| !p.include_legacy)
        );
        assert_eq!(fs::read(old.0.join("device_bindings.json"))?, raw);
        Ok(())
    }

    #[test]
    fn startup_quotes_current_executable_and_uses_preview_value() {
        let exe = Path::new(r"C:\Program Files\示例\ATK-Pulse.exe");
        let command = startup_command(exe);
        assert_eq!(command.last(), Some(&0));
        assert_eq!(
            String::from_utf16(&command[..command.len() - 1]).unwrap(),
            r#""C:\Program Files\示例\ATK-Pulse.exe" --minimized"#
        );
        assert_ne!(RUN_VALUE, "ATK_Battery_Monitor_V02");
    }
}
