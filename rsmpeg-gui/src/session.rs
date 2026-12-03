//! Pure mapping between persisted [`Settings`] strings and in-memory UI state enums.

use crate::i18n::Locale;
use crate::playlist::RepeatMode;
use crate::settings::Settings;
use crate::state::{AspectMode, PlaybackUiState, SubtitleSize};

/// Interval between periodic resume-position updates while playing.
pub const POSITION_SAVE_INTERVAL_SECS: u64 = 5;

/// Minimum interval between debounced settings writes.
pub const SETTINGS_SAVE_DEBOUNCE_SECS: u64 = 3;

pub fn repeat_from_str(s: &str) -> RepeatMode {
    match s.trim().to_ascii_lowercase().as_str() {
        "all" => RepeatMode::All,
        "one" => RepeatMode::One,
        _ => RepeatMode::Off,
    }
}

pub const fn repeat_to_str(mode: RepeatMode) -> &'static str {
    match mode {
        RepeatMode::Off => "off",
        RepeatMode::All => "all",
        RepeatMode::One => "one",
    }
}

pub fn aspect_from_str(s: &str) -> AspectMode {
    match s.trim().to_ascii_lowercase().as_str() {
        "cover" => AspectMode::Cover,
        "fill" => AspectMode::Fill,
        _ => AspectMode::Contain,
    }
}

pub const fn aspect_to_str(mode: AspectMode) -> &'static str {
    match mode {
        AspectMode::Contain => "contain",
        AspectMode::Cover => "cover",
        AspectMode::Fill => "fill",
    }
}

pub fn subtitle_size_from_str(s: &str) -> SubtitleSize {
    match s.trim().to_ascii_lowercase().as_str() {
        "small" => SubtitleSize::Small,
        "large" => SubtitleSize::Large,
        _ => SubtitleSize::Medium,
    }
}

pub const fn subtitle_size_to_str(size: SubtitleSize) -> &'static str {
    match size {
        SubtitleSize::Small => "small",
        SubtitleSize::Medium => "medium",
        SubtitleSize::Large => "large",
    }
}

/// Parse a locale tag (`"en"`, `"en-US"`, `"zh"`, ...); anything not English maps to zh-TW.
pub fn locale_from_str(s: &str) -> Locale {
    if s.trim().to_ascii_lowercase().starts_with("en") {
        Locale::EnUs
    } else {
        Locale::ZhTw
    }
}

pub const fn locale_to_str(locale: Locale) -> &'static str {
    match locale {
        Locale::ZhTw => "zh",
        Locale::EnUs => "en",
    }
}

/// Pick the startup locale: an explicit CLI value wins over the saved one.
pub fn resolve_locale(cli_lang: Option<&str>, settings: &Settings) -> Locale {
    match cli_lang {
        Some(lang) => locale_from_str(lang),
        None => locale_from_str(&settings.locale),
    }
}

/// Apply persisted preferences to a fresh UI state.
pub fn apply_settings(settings: &Settings, state: &mut PlaybackUiState) {
    let vol = if settings.volume.is_finite() {
        settings.volume.clamp(0.0, 1.0)
    } else {
        0.8
    };
    state.volume = vol;
    state.muted = settings.muted;
    state.pre_mute_volume = if vol > 0.001 { vol } else { 0.8 };
    state.repeat_mode = repeat_from_str(&settings.repeat);
    state.shuffle = settings.shuffle;
    state.aspect_mode = aspect_from_str(&settings.aspect);
    state.subtitle_size = subtitle_size_from_str(&settings.subtitle_size);
    state.subtitles_enabled = settings.subtitles_enabled;
    state.resume_enabled = settings.resume_playback;
}

/// Copy the current preferences from UI state into `settings` (recent files untouched).
///
/// `persisted_locale` is the locale to store: it differs from the session locale when a
/// `--lang` CLI override is active and the user has not toggled the language in-app.
/// Returns `true` when anything changed.
pub fn store_preferences(
    state: &PlaybackUiState,
    persisted_locale: Locale,
    settings: &mut Settings,
) -> bool {
    let before = settings.clone();
    settings.volume = state.volume.clamp(0.0, 1.0);
    settings.muted = state.muted;
    settings.locale = locale_to_str(persisted_locale).to_string();
    settings.repeat = repeat_to_str(state.repeat_mode).to_string();
    settings.shuffle = state.shuffle;
    settings.aspect = aspect_to_str(state.aspect_mode).to_string();
    settings.subtitle_size = subtitle_size_to_str(state.subtitle_size).to_string();
    settings.subtitles_enabled = state.subtitles_enabled;
    settings.resume_playback = state.resume_enabled;
    *settings != before
}

/// Preferred initial window size (logical pixels).
pub const DEFAULT_WINDOW_SIZE: (f32, f32) = (1120.0, 680.0);
/// Minimum window size (logical pixels).
pub const MIN_WINDOW_SIZE: (f32, f32) = (720.0, 460.0);

/// Clamp the default window size to a display: width <= 90 %, height <= 80 % of the display's
/// logical size, but never below [`MIN_WINDOW_SIZE`]. Unknown/invalid displays keep the default.
pub fn initial_window_size(display: Option<(f32, f32)>) -> (f32, f32) {
    let (dw, dh) = DEFAULT_WINDOW_SIZE;
    let (mw, mh) = MIN_WINDOW_SIZE;
    match display {
        Some((w, h)) if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 => (
            dw.min(w * 0.9).max(mw).floor(),
            dh.min(h * 0.8).max(mh).floor(),
        ),
        _ => (dw, dh),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_string_round_trips() {
        for m in [RepeatMode::Off, RepeatMode::All, RepeatMode::One] {
            assert_eq!(repeat_from_str(repeat_to_str(m)), m);
        }
        for m in [AspectMode::Contain, AspectMode::Cover, AspectMode::Fill] {
            assert_eq!(aspect_from_str(aspect_to_str(m)), m);
        }
        for m in [
            SubtitleSize::Small,
            SubtitleSize::Medium,
            SubtitleSize::Large,
        ] {
            assert_eq!(subtitle_size_from_str(subtitle_size_to_str(m)), m);
        }
        for l in [Locale::ZhTw, Locale::EnUs] {
            assert_eq!(locale_from_str(locale_to_str(l)), l);
        }
        assert_eq!(repeat_from_str("bogus"), RepeatMode::Off);
        assert_eq!(aspect_from_str(" FILL "), AspectMode::Fill);
        assert_eq!(subtitle_size_from_str(""), SubtitleSize::Medium);
        assert_eq!(locale_from_str("en-US"), Locale::EnUs);
        assert_eq!(locale_from_str("zh-TW"), Locale::ZhTw);
    }

    #[test]
    fn cli_locale_overrides_saved_locale() {
        let s = Settings {
            locale: "en".into(),
            ..Settings::default()
        };
        assert_eq!(resolve_locale(None, &s), Locale::EnUs);
        assert_eq!(resolve_locale(Some("zh"), &s), Locale::ZhTw);
    }

    #[test]
    fn apply_and_store_preferences_round_trip() {
        let s = Settings {
            volume: 0.4,
            muted: true,
            locale: "en".into(),
            repeat: "one".into(),
            shuffle: true,
            aspect: "cover".into(),
            subtitle_size: "large".into(),
            subtitles_enabled: false,
            resume_playback: false,
            ..Settings::default()
        };
        let mut st = PlaybackUiState::new();
        apply_settings(&s, &mut st);
        st.set_locale(Locale::EnUs);
        assert!((st.volume - 0.4).abs() < 1e-6);
        assert!(st.muted);
        assert_eq!(st.effective_volume(), 0.0);
        assert_eq!(st.repeat_mode, RepeatMode::One);
        assert!(st.shuffle);
        assert_eq!(st.aspect_mode, AspectMode::Cover);
        assert_eq!(st.subtitle_size, SubtitleSize::Large);
        assert!(!st.subtitles_enabled);
        assert!(!st.resume_enabled);

        let mut out = Settings::default();
        assert!(store_preferences(&st, Locale::EnUs, &mut out));
        assert_eq!(out, s);
        assert!(!store_preferences(&st, Locale::EnUs, &mut out));
    }

    #[test]
    fn cli_session_locale_is_not_persisted() {
        // Saved "zh", launched with --lang en: the session is English but "zh" stays on disk.
        let saved = Settings::default();
        let mut st = PlaybackUiState::new();
        apply_settings(&saved, &mut st);
        st.set_locale(resolve_locale(Some("en"), &saved));
        assert_eq!(st.locale, Locale::EnUs);
        let persisted = locale_from_str(&saved.locale);
        let mut out = saved.clone();
        assert!(!store_preferences(&st, persisted, &mut out));
        assert_eq!(out.locale, "zh");
        // An in-app toggle updates the persisted locale.
        assert!(store_preferences(&st, Locale::EnUs, &mut out));
        assert_eq!(out.locale, "en");
    }

    #[test]
    fn initial_window_size_fits_small_displays() {
        assert_eq!(initial_window_size(None), DEFAULT_WINDOW_SIZE);
        assert_eq!(
            initial_window_size(Some((2560.0, 1440.0))),
            DEFAULT_WINDOW_SIZE
        );
        // 1920x1080 @150% => 1280x720 logical.
        assert_eq!(initial_window_size(Some((1280.0, 720.0))), (1120.0, 576.0));
        // Tiny displays never go below the minimum window size.
        assert_eq!(initial_window_size(Some((800.0, 500.0))), MIN_WINDOW_SIZE);
        assert_eq!(
            initial_window_size(Some((f32::NAN, 700.0))),
            DEFAULT_WINDOW_SIZE
        );
    }

    #[test]
    fn out_of_range_volume_is_clamped() {
        let s = Settings {
            volume: 1.8,
            ..Settings::default()
        };
        let mut st = PlaybackUiState::new();
        apply_settings(&s, &mut st);
        assert!((st.volume - 1.0).abs() < 1e-6);
        let s = Settings {
            volume: f32::NAN,
            ..Settings::default()
        };
        apply_settings(&s, &mut st);
        assert!((st.volume - 0.8).abs() < 1e-6);
    }
}
