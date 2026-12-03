//! Persistent player settings, recent files and resume-playback positions.
//!
//! Everything here is pure logic plus small filesystem helpers; no UI types
//! are involved. Loading never panics: a missing, corrupt or partial settings
//! file silently falls back to defaults.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Maximum number of entries kept in the recent-files list.
pub const MAX_RECENT: usize = 20;

/// Positions earlier than this are not worth resuming.
const MIN_RESUME: Duration = Duration::from_secs(5);
/// Positions this close to the end are treated as "finished".
const END_MARGIN: Duration = Duration::from_secs(10);

/// One recently opened media file together with its resume information.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecentEntry {
    /// Path of the media file.
    pub path: PathBuf,
    /// Last known playback position in milliseconds.
    pub position_ms: u64,
    /// Last known duration in milliseconds (0 = unknown).
    pub duration_ms: u64,
    /// Time the file was last opened, in seconds since the Unix epoch.
    pub last_opened_unix: u64,
}

impl Default for RecentEntry {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            position_ms: 0,
            duration_ms: 0,
            last_opened_unix: 0,
        }
    }
}

/// User-visible player settings that persist between sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Output volume, `0.0..=2.0` (1.0 = unity).
    pub volume: f32,
    /// Whether audio is muted.
    pub muted: bool,
    /// UI language: `"zh"` or `"en"`.
    pub locale: String,
    /// Repeat mode: `"off"`, `"all"` or `"one"`.
    pub repeat: String,
    /// Whether playlist shuffle is on.
    pub shuffle: bool,
    /// Video aspect mode: `"contain"`, `"cover"` or `"fill"`.
    pub aspect: String,
    /// Subtitle size: `"small"`, `"medium"` or `"large"`.
    pub subtitle_size: String,
    /// Whether subtitles are shown.
    pub subtitles_enabled: bool,
    /// Whether to offer/resume the last position when reopening a file.
    pub resume_playback: bool,
    /// Recently opened files, most recent first, unique by path,
    /// capped at [`MAX_RECENT`].
    pub recent: Vec<RecentEntry>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
            locale: "zh".to_string(),
            repeat: "off".to_string(),
            shuffle: false,
            aspect: "contain".to_string(),
            subtitle_size: "medium".to_string(),
            subtitles_enabled: true,
            resume_playback: true,
            recent: Vec::new(),
        }
    }
}

/// Compares two paths exactly, or case-insensitively on Windows.
fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

fn duration_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl Settings {
    /// Loads settings from [`settings_path`]; any failure yields defaults.
    pub fn load() -> Self {
        match settings_path() {
            Some(p) => Self::load_from(&p),
            None => Self::default(),
        }
    }

    /// Saves settings to [`settings_path`].
    ///
    /// Returns a `NotFound` error when no config directory can be determined.
    pub fn save(&self) -> io::Result<()> {
        match settings_path() {
            Some(p) => self.save_to(&p),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no configuration directory available",
            )),
        }
    }

    /// Loads settings from `path`.
    ///
    /// Missing or corrupt files give defaults; unknown fields are ignored and
    /// missing fields defaulted. The result is sanitized.
    pub fn load_from(path: &Path) -> Self {
        let mut s = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Settings>(&text).ok())
            .unwrap_or_default();
        s.sanitize();
        s
    }

    /// Saves settings to `path`, creating parent directories.
    ///
    /// The write is atomic: a sibling temporary file is written and then
    /// renamed over the destination.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let json = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        let mut tmp_name = path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| "settings.json".into());
        tmp_name.push(".tmp");
        let tmp = path.with_file_name(tmp_name);
        std::fs::write(&tmp, json)?;
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    /// Clamps values into range, fixes unknown enum strings and normalizes
    /// the recent list (drops empty/duplicate paths, caps the length).
    fn sanitize(&mut self) {
        self.volume = if self.volume.is_finite() {
            self.volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        let defaults = Settings::default();
        if !matches!(self.locale.as_str(), "zh" | "en") {
            self.locale = defaults.locale;
        }
        if !matches!(self.repeat.as_str(), "off" | "all" | "one") {
            self.repeat = defaults.repeat;
        }
        if !matches!(self.aspect.as_str(), "contain" | "cover" | "fill") {
            self.aspect = defaults.aspect;
        }
        if !matches!(self.subtitle_size.as_str(), "small" | "medium" | "large") {
            self.subtitle_size = defaults.subtitle_size;
        }
        let mut unique: Vec<RecentEntry> = Vec::with_capacity(self.recent.len().min(MAX_RECENT));
        for e in std::mem::take(&mut self.recent) {
            if e.path.as_os_str().is_empty() || unique.iter().any(|u| same_path(&u.path, &e.path)) {
                continue;
            }
            unique.push(e);
            if unique.len() == MAX_RECENT {
                break;
            }
        }
        self.recent = unique;
    }

    fn find_mut(&mut self, path: &Path) -> Option<&mut RecentEntry> {
        self.recent.iter_mut().find(|e| same_path(&e.path, path))
    }

    /// Records that `path` was opened at `now_unix`.
    ///
    /// Moves or inserts the entry at the front, keeping any existing
    /// position and duration, and truncates the list to [`MAX_RECENT`].
    pub fn record_opened(&mut self, path: &Path, now_unix: u64) {
        let mut entry = match self.recent.iter().position(|e| same_path(&e.path, path)) {
            Some(i) => self.recent.remove(i),
            None => RecentEntry {
                path: path.to_path_buf(),
                ..RecentEntry::default()
            },
        };
        entry.last_opened_unix = now_unix;
        self.recent.insert(0, entry);
        self.recent.truncate(MAX_RECENT);
    }

    /// Updates the stored position (and duration) of an existing entry.
    ///
    /// No-op if the path is not in the recent list. A zero `duration` keeps
    /// the previously stored duration.
    pub fn update_position(&mut self, path: &Path, position: Duration, duration: Duration) {
        if let Some(e) = self.find_mut(path) {
            e.position_ms = duration_ms(position);
            if !duration.is_zero() {
                e.duration_ms = duration_ms(duration);
            }
        }
    }

    /// Returns the position to resume from for `path`, if any.
    ///
    /// `None` when resume is disabled, the entry is missing, the position is
    /// under 5 s, or (with a known duration) the position is within 10 s of
    /// the end or at least 95% through.
    pub fn resume_position(&self, path: &Path) -> Option<Duration> {
        if !self.resume_playback {
            return None;
        }
        let e = self.recent.iter().find(|e| same_path(&e.path, path))?;
        let pos = Duration::from_millis(e.position_ms);
        if pos < MIN_RESUME {
            return None;
        }
        if e.duration_ms > 0 {
            let dur = Duration::from_millis(e.duration_ms);
            if pos >= dur.saturating_sub(END_MARGIN) {
                return None;
            }
            if u128::from(e.position_ms) * 100 >= u128::from(e.duration_ms) * 95 {
                return None;
            }
        }
        Some(pos)
    }

    /// Marks `path` as played to the end by resetting its stored position.
    pub fn mark_finished(&mut self, path: &Path) {
        if let Some(e) = self.find_mut(path) {
            e.position_ms = 0;
        }
    }

    /// Removes `path` from the recent list; returns whether it was present.
    pub fn remove_recent(&mut self, path: &Path) -> bool {
        match self.recent.iter().position(|e| same_path(&e.path, path)) {
            Some(i) => {
                self.recent.remove(i);
                true
            }
            None => false,
        }
    }

    /// Clears the whole recent list.
    pub fn clear_recent(&mut self) {
        self.recent.clear();
    }
}

/// Target operating-system family for config directory resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    Windows,
    MacOs,
    Other,
}

impl Platform {
    fn current() -> Self {
        if cfg!(windows) {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::MacOs
        } else {
            Platform::Other
        }
    }
}

/// Resolves the config directory using `get` to look up environment values.
/// Empty values are treated as unset.
fn resolve_config_dir(get: &dyn Fn(&str) -> Option<String>, os: Platform) -> Option<PathBuf> {
    let get = |k: &str| get(k).filter(|v| !v.is_empty());
    if let Some(dir) = get("RSMPEG_GUI_CONFIG_DIR") {
        return Some(PathBuf::from(dir));
    }
    let base = match os {
        Platform::Windows => PathBuf::from(get("APPDATA")?),
        Platform::MacOs => PathBuf::from(get("HOME")?).join("Library/Application Support"),
        Platform::Other => match get("XDG_CONFIG_HOME") {
            Some(x) => PathBuf::from(x),
            None => PathBuf::from(get("HOME")?).join(".config"),
        },
    };
    Some(base.join("rsmpeg-gui"))
}

/// Directory holding the player's configuration.
///
/// `RSMPEG_GUI_CONFIG_DIR` overrides; otherwise `%APPDATA%\rsmpeg-gui` on
/// Windows, `~/Library/Application Support/rsmpeg-gui` on macOS and
/// `$XDG_CONFIG_HOME/rsmpeg-gui` or `~/.config/rsmpeg-gui` elsewhere.
pub fn config_dir() -> Option<PathBuf> {
    resolve_config_dir(&|k| std::env::var(k).ok(), Platform::current())
}

/// Full path of the settings file (`config_dir()/settings.json`).
pub fn settings_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("settings.json"))
}

/// Current time in seconds since the Unix epoch (0 if the clock is broken).
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rsmpeg-gui-settings-test-{}-{}-{}",
            std::process::id(),
            tag,
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn defaults() {
        let s = Settings::default();
        assert_eq!(s.volume, 1.0);
        assert!(!s.muted);
        assert_eq!(s.locale, "zh");
        assert_eq!(s.repeat, "off");
        assert!(!s.shuffle);
        assert_eq!(s.aspect, "contain");
        assert_eq!(s.subtitle_size, "medium");
        assert!(s.subtitles_enabled);
        assert!(s.resume_playback);
        assert!(s.recent.is_empty());
    }

    #[test]
    fn round_trip_save_load() {
        let dir = temp_dir("rt");
        let file = dir.join("nested").join("settings.json");
        let mut s = Settings {
            volume: 1.5,
            muted: true,
            locale: "en".into(),
            repeat: "all".into(),
            shuffle: true,
            aspect: "cover".into(),
            subtitle_size: "large".into(),
            subtitles_enabled: false,
            resume_playback: false,
            ..Settings::default()
        };
        s.record_opened(Path::new("/a/b.mkv"), 100);
        s.update_position(Path::new("/a/b.mkv"), secs(42), secs(600));
        s.save_to(&file).unwrap();
        assert!(!dir.join("nested").join("settings.json.tmp").exists());
        assert_eq!(Settings::load_from(&file), s);
        // Overwrite existing file works too.
        s.muted = false;
        s.save_to(&file).unwrap();
        assert_eq!(Settings::load_from(&file), s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_gives_default() {
        let dir = temp_dir("missing");
        assert_eq!(
            Settings::load_from(&dir.join("nope.json")),
            Settings::default()
        );
    }

    #[test]
    fn corrupt_json_gives_default() {
        let dir = temp_dir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        for junk in ["{ not json", "", "[1,2,3]", "\u{0}\u{1}"] {
            std::fs::write(&file, junk).unwrap();
            assert_eq!(Settings::load_from(&file), Settings::default());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_json_fills_defaults_and_ignores_unknown() {
        let dir = temp_dir("partial");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        std::fs::write(
            &file,
            r#"{"volume":0.5,"locale":"en","future_field":{"x":1},
                "recent":[{"path":"/x.mp4","position_ms":9000}]}"#,
        )
        .unwrap();
        let s = Settings::load_from(&file);
        assert_eq!(s.volume, 0.5);
        assert_eq!(s.locale, "en");
        assert_eq!(s.repeat, "off");
        assert!(s.resume_playback);
        assert_eq!(s.recent.len(), 1);
        assert_eq!(s.recent[0].position_ms, 9000);
        assert_eq!(s.recent[0].duration_ms, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitizes_volume_and_enums() {
        let dir = temp_dir("sanitize");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        for (json, want) in [
            (r#"{"volume":9.0}"#, 2.0),
            (r#"{"volume":-3.0}"#, 0.0),
            (r#"{"volume":1.25}"#, 1.25),
        ] {
            std::fs::write(&file, json).unwrap();
            assert_eq!(Settings::load_from(&file).volume, want);
        }
        std::fs::write(&file, r#"{"volume":null,"locale":"xx","repeat":"zzz"}"#).unwrap();
        let s = Settings::load_from(&file);
        assert_eq!(s.volume, 1.0);
        assert_eq!(s.locale, "zh");
        assert_eq!(s.repeat, "off");
        let mut s = Settings {
            volume: f32::NAN,
            ..Settings::default()
        };
        s.sanitize();
        assert_eq!(s.volume, 1.0);
        s.volume = f32::INFINITY;
        s.sanitize();
        assert_eq!(s.volume, 1.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitizes_recent_list() {
        let mut s = Settings::default();
        for i in 0..(MAX_RECENT + 10) {
            s.recent.push(RecentEntry {
                path: p(&format!("/m/{i}.mp4")),
                ..RecentEntry::default()
            });
        }
        s.recent.insert(
            1,
            RecentEntry {
                path: p("/m/0.mp4"),
                position_ms: 77,
                ..RecentEntry::default()
            },
        );
        s.recent.push(RecentEntry::default()); // empty path
        s.sanitize();
        assert_eq!(s.recent.len(), MAX_RECENT);
        assert_eq!(s.recent[0].path, p("/m/0.mp4"));
        assert_eq!(s.recent[0].position_ms, 0, "first duplicate wins");
        assert_eq!(s.recent[1].path, p("/m/1.mp4"));
    }

    #[test]
    fn record_opened_orders_dedups_and_caps() {
        let mut s = Settings::default();
        s.record_opened(Path::new("/a"), 1);
        s.record_opened(Path::new("/b"), 2);
        s.record_opened(Path::new("/c"), 3);
        let order: Vec<_> = s.recent.iter().map(|e| e.path.clone()).collect();
        assert_eq!(order, vec![p("/c"), p("/b"), p("/a")]);

        s.update_position(Path::new("/a"), secs(30), secs(300));
        s.record_opened(Path::new("/a"), 10);
        assert_eq!(s.recent.len(), 3);
        assert_eq!(s.recent[0].path, p("/a"));
        assert_eq!(s.recent[0].last_opened_unix, 10);
        assert_eq!(s.recent[0].position_ms, 30_000);
        assert_eq!(s.recent[0].duration_ms, 300_000);

        for i in 0..50 {
            s.record_opened(Path::new(&format!("/f/{i}")), 100 + i);
        }
        assert_eq!(s.recent.len(), MAX_RECENT);
        assert_eq!(s.recent[0].path, p("/f/49"));
    }

    #[test]
    #[cfg(windows)]
    fn windows_paths_case_insensitive() {
        let mut s = Settings::default();
        s.record_opened(Path::new(r"C:\Videos\A.mkv"), 1);
        s.record_opened(Path::new(r"c:\videos\a.MKV"), 2);
        assert_eq!(s.recent.len(), 1);
        assert!(s.remove_recent(Path::new(r"C:\VIDEOS\a.mkv")));
    }

    #[test]
    #[cfg(not(windows))]
    fn unix_paths_case_sensitive() {
        let mut s = Settings::default();
        s.record_opened(Path::new("/V/A.mkv"), 1);
        s.record_opened(Path::new("/v/a.mkv"), 2);
        assert_eq!(s.recent.len(), 2);
    }

    #[test]
    fn update_position_behaviour() {
        let mut s = Settings::default();
        s.update_position(Path::new("/none"), secs(10), secs(100));
        assert!(s.recent.is_empty(), "no-op for unknown path");

        s.record_opened(Path::new("/a"), 1);
        s.update_position(Path::new("/a"), secs(20), secs(200));
        s.update_position(Path::new("/a"), secs(25), Duration::ZERO);
        assert_eq!(s.recent[0].position_ms, 25_000);
        assert_eq!(s.recent[0].duration_ms, 200_000);
    }

    #[test]
    fn resume_position_thresholds() {
        let a = Path::new("/a");
        let mut s = Settings::default();
        // Missing entry.
        assert_eq!(s.resume_position(a), None);
        s.record_opened(a, 1);

        // Under 5 s.
        s.update_position(a, Duration::from_millis(4_999), secs(1000));
        assert_eq!(s.resume_position(a), None);

        // Exactly 5 s is OK.
        s.update_position(a, secs(5), secs(1000));
        assert_eq!(s.resume_position(a), Some(secs(5)));

        // Mid-file.
        s.update_position(a, secs(500), secs(1000));
        assert_eq!(s.resume_position(a), Some(secs(500)));

        // 95% boundary (duration 1000 s, 10 s margin is not binding here
        // because 95% = 950 s < 990 s).
        s.update_position(a, secs(949), secs(1000));
        assert_eq!(s.resume_position(a), Some(secs(949)));
        s.update_position(a, secs(950), secs(1000));
        assert_eq!(s.resume_position(a), None);

        // 10 s margin binding: duration 60 s, 95% = 57 s, margin = 50 s.
        s.update_position(a, secs(49), secs(60));
        assert_eq!(s.resume_position(a), Some(secs(49)));
        s.update_position(a, secs(50), secs(60));
        assert_eq!(s.resume_position(a), None);

        // Unknown duration: only the 5 s floor applies.
        s.recent[0].duration_ms = 0;
        s.recent[0].position_ms = 3_600_000;
        assert_eq!(s.resume_position(a), Some(secs(3600)));

        // Disabled.
        s.resume_playback = false;
        assert_eq!(s.resume_position(a), None);
    }

    #[test]
    fn mark_finished_resets_position() {
        let a = Path::new("/a");
        let mut s = Settings::default();
        s.mark_finished(a); // no-op, no panic
        s.record_opened(a, 1);
        s.update_position(a, secs(100), secs(200));
        s.mark_finished(a);
        assert_eq!(s.recent[0].position_ms, 0);
        assert_eq!(s.recent[0].duration_ms, 200_000);
        assert_eq!(s.resume_position(a), None);
    }

    #[test]
    fn remove_and_clear() {
        let mut s = Settings::default();
        s.record_opened(Path::new("/a"), 1);
        s.record_opened(Path::new("/b"), 2);
        assert!(s.remove_recent(Path::new("/a")));
        assert!(!s.remove_recent(Path::new("/a")));
        assert_eq!(s.recent.len(), 1);
        s.clear_recent();
        assert!(s.recent.is_empty());
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn config_dir_resolution() {
        // Override wins on every platform.
        for os in [Platform::Windows, Platform::MacOs, Platform::Other] {
            let e = env(&[("RSMPEG_GUI_CONFIG_DIR", "/override"), ("HOME", "/h")]);
            assert_eq!(resolve_config_dir(&e, os), Some(p("/override")));
        }
        // Empty override is ignored.
        let e = env(&[("RSMPEG_GUI_CONFIG_DIR", ""), ("APPDATA", "/ad")]);
        assert_eq!(
            resolve_config_dir(&e, Platform::Windows),
            Some(p("/ad").join("rsmpeg-gui"))
        );
        // Windows.
        assert_eq!(
            resolve_config_dir(&env(&[("HOME", "/h")]), Platform::Windows),
            None
        );
        // macOS.
        let e = env(&[("HOME", "/Users/u")]);
        assert_eq!(
            resolve_config_dir(&e, Platform::MacOs),
            Some(p("/Users/u/Library/Application Support/rsmpeg-gui"))
        );
        assert_eq!(resolve_config_dir(&env(&[]), Platform::MacOs), None);
        // Other: XDG first, then HOME/.config.
        let e = env(&[("XDG_CONFIG_HOME", "/xdg"), ("HOME", "/h")]);
        assert_eq!(
            resolve_config_dir(&e, Platform::Other),
            Some(p("/xdg").join("rsmpeg-gui"))
        );
        let e = env(&[("XDG_CONFIG_HOME", ""), ("HOME", "/h")]);
        assert_eq!(
            resolve_config_dir(&e, Platform::Other),
            Some(p("/h/.config").join("rsmpeg-gui"))
        );
        assert_eq!(resolve_config_dir(&env(&[]), Platform::Other), None);
    }

    #[test]
    fn unix_now_is_sane() {
        assert!(unix_now() > 1_600_000_000);
    }
}
