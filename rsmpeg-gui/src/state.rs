//! Pure UI playback state machine and pixel/layout math.
//!
//! Kept completely independent of GPUI window handles so all transitions,
//! edge cases, and math can be unit-tested headlessly in CI.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rsmpeg::codec::SubtitleTrack;
use rsmpeg_player::{
    PlayerError, PlayerEvent, PlayerTrackInfo, MAX_PLAYBACK_RATE, MIN_PLAYBACK_RATE,
};

use crate::format_time::{format_channels_for, format_sample_rate};
use crate::i18n::Locale;
use crate::media_info::MediaInfo;
use crate::playlist::{
    is_subtitle_extension, is_supported_media_extension, Playlist, RepeatMode, SUBTITLE_EXTENSIONS,
};
use crate::video::{ForcedAspect, VideoTransform, ZOOM_MIN};

/// Preset playback speed steps offered by the UI and `[` / `]` shortcuts.
pub const PLAYBACK_RATES: &[f64] = &[0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 3.0, 4.0];

/// Number of historical audio amplitude bars displayed on the audio-only stage.
pub const WAVEFORM_BARS: usize = 48;

/// How video frames are fitted inside the viewport stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AspectMode {
    #[default]
    Contain,
    Cover,
    Fill,
}

impl AspectMode {
    pub const fn cycle(self) -> Self {
        match self {
            Self::Contain => Self::Cover,
            Self::Cover => Self::Fill,
            Self::Fill => Self::Contain,
        }
    }
}

/// Overlay subtitle font size preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubtitleSize {
    Small,
    #[default]
    Medium,
    Large,
}

impl SubtitleSize {
    pub const fn cycle(self) -> Self {
        match self {
            Self::Small => Self::Medium,
            Self::Medium => Self::Large,
            Self::Large => Self::Small,
        }
    }

    pub const fn font_px(self) -> f32 {
        match self {
            Self::Small => 15.0,
            Self::Medium => 19.0,
            Self::Large => 24.0,
        }
    }
}

/// A-B segment loop markers (`[point_a, point_b]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AbLoopState {
    pub point_a: Option<Duration>,
    pub point_b: Option<Duration>,
}

impl AbLoopState {
    /// Advance through the 3-step A-B cycle: unset -> set A -> set B -> clear.
    pub fn cycle_at(&mut self, pos: Duration) {
        match (self.point_a, self.point_b) {
            (None, _) => {
                self.point_a = Some(pos);
                self.point_b = None;
            }
            (Some(a), None) => {
                if pos > a {
                    self.point_b = Some(pos);
                } else if pos < a {
                    self.point_a = Some(pos);
                    self.point_b = Some(a);
                } else {
                    self.clear();
                }
            }
            (Some(_), Some(_)) => {
                self.clear();
            }
        }
    }

    pub fn clear(&mut self) {
        self.point_a = None;
        self.point_b = None;
    }

    pub fn is_active(&self) -> bool {
        matches!((self.point_a, self.point_b), (Some(a), Some(b)) if b > a)
    }

    pub fn should_loop_at(&self, pos: Duration) -> Option<Duration> {
        match (self.point_a, self.point_b) {
            (Some(a), Some(b)) if b > a && pos >= b => Some(a),
            _ => None,
        }
    }
}

/// Active demuxer and decoder summary reported by `rsmpeg-player`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderSummary {
    pub demuxer: String,
    pub video_decoder: Option<String>,
    pub audio_decoder: Option<String>,
}

/// High-level playback lifecycle displayed in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackStatus {
    #[default]
    Idle,
    Opening,
    Playing,
    Paused,
    Seeking,
    Stopped,
    Ended,
    Error,
}

/// Collapsible right-hand inspector drawer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidePanel {
    #[default]
    None,
    MediaInfo,
    Playlist,
}

/// Active track switcher or tools dropdown menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackMenu {
    #[default]
    None,
    Video,
    Audio,
    Tools,
}

/// Side effect returned by [`PlaybackUiState::apply_player_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventOutcome {
    None,
    /// Current track reached natural EOF and playlist should advance.
    AutoAdvanceNext,
    /// Current track reached natural EOF with `RepeatMode::One` active.
    ReplayCurrent,
}

/// Candidate volume/mute transition waiting for worker confirmation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VolumeIntent {
    pub volume: f32,
    pub muted: bool,
    pub pre_mute_volume: f32,
    pub effective: f32,
}

/// Complete headless UI state for the media player.
#[derive(Debug, Clone)]
pub struct PlaybackUiState {
    pub locale: Locale,
    pub status: PlaybackStatus,
    pub position: Duration,
    pub duration: Duration,
    /// Unmuted volume level (`0.0..=1.0`).
    pub volume: f32,
    pub muted: bool,
    pub pre_mute_volume: f32,
    pub playback_rate: f64,
    pending_volume: Option<VolumeIntent>,
    pending_playback_rate: Option<f64>,
    pub scrubbing: bool,
    pub scrub_fraction: f64,
    pub waveform: VecDeque<f32>,
    pub current_rms: f32,
    pub current_peak: f32,
    pub has_video_frame: bool,
    pub video_unsupported: bool,
    pub video_resolution: Option<(usize, usize)>,
    pub error_message: Option<String>,
    pub warning_message: Option<String>,
    raw_error_message: Option<String>,
    raw_warning_message: Option<String>,
    pub active_panel: SidePanel,
    pub open_track_menu: TrackMenu,
    pub video_tracks: Vec<PlayerTrackInfo>,
    pub audio_tracks: Vec<PlayerTrackInfo>,
    pub active_video_track: Option<usize>,
    pub active_audio_track: Option<usize>,
    last_event_generation: u64,
    pub is_fullscreen: bool,
    pub is_probing: bool,
    pub playlist: Playlist,
    pub media_info: Option<MediaInfo>,
    pub repeat_mode: RepeatMode,
    pub shuffle: bool,
    pub shuffle_seed: u64,
    pub ab_loop: AbLoopState,
    pub aspect_mode: AspectMode,
    pub video_transform: VideoTransform,
    pub show_remaining_time: bool,
    pub seek_hover_fraction: Option<f64>,
    pub subtitle_track: Option<SubtitleTrack>,
    pub subtitle_name: Option<String>,
    pub subtitles_enabled: bool,
    pub subtitle_offset_ms: i64,
    pub subtitle_size: SubtitleSize,
    pub decoder_info: Option<DecoderSummary>,
    pub osd_message: Option<String>,
    pub osd_expires_at: Option<Instant>,
    pub show_shortcuts_help: bool,
    /// Fullscreen chrome (top bar, controls, cursor) currently auto-hidden.
    pub chrome_hidden: bool,
    /// Open stage context menu anchored at a window position (already clamped).
    pub context_menu: Option<(f32, f32)>,
    /// Text of the open "Go to time" dialog (`None` = closed).
    pub goto_input: Option<String>,
    /// Playlist search filter text.
    pub playlist_filter: String,
    /// Whether key presses are captured by the playlist filter field.
    pub playlist_filter_focused: bool,
    /// IME composing range (UTF-8 bytes) inside the active text field.
    pub text_marked: Option<std::ops::Range<usize>>,
    /// Statistics overlay visibility.
    pub show_stats: bool,
    /// Forced display aspect ratio.
    pub forced_aspect: ForcedAspect,
    /// Video zoom in percent ([`crate::video::ZOOM_MIN`]..=[`crate::video::ZOOM_MAX`]).
    pub zoom_percent: u16,
    /// Remember and resume playback positions.
    pub resume_enabled: bool,
}

impl Default for PlaybackUiState {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackUiState {
    pub fn new() -> Self {
        Self {
            locale: Locale::ZhTw,
            status: PlaybackStatus::Idle,
            position: Duration::ZERO,
            duration: Duration::ZERO,
            volume: 0.8,
            muted: false,
            pre_mute_volume: 0.8,
            playback_rate: 1.0,
            pending_volume: None,
            pending_playback_rate: None,
            scrubbing: false,
            scrub_fraction: 0.0,
            waveform: VecDeque::from(vec![0.0; WAVEFORM_BARS]),
            current_rms: 0.0,
            current_peak: 0.0,
            has_video_frame: false,
            video_unsupported: false,
            video_resolution: None,
            error_message: None,
            warning_message: None,
            raw_error_message: None,
            raw_warning_message: None,
            active_panel: SidePanel::None,
            open_track_menu: TrackMenu::None,
            video_tracks: Vec::new(),
            audio_tracks: Vec::new(),
            active_video_track: None,
            active_audio_track: None,
            last_event_generation: 0,
            is_fullscreen: false,
            is_probing: false,
            playlist: Playlist::new(),
            media_info: None,
            repeat_mode: RepeatMode::Off,
            shuffle: false,
            shuffle_seed: 1,
            ab_loop: AbLoopState::default(),
            aspect_mode: AspectMode::Contain,
            video_transform: VideoTransform::default(),
            show_remaining_time: false,
            seek_hover_fraction: None,
            subtitle_track: None,
            subtitle_name: None,
            subtitles_enabled: true,
            subtitle_offset_ms: 0,
            subtitle_size: SubtitleSize::Medium,
            decoder_info: None,
            osd_message: None,
            osd_expires_at: None,
            show_shortcuts_help: false,
            chrome_hidden: false,
            context_menu: None,
            goto_input: None,
            playlist_filter: String::new(),
            playlist_filter_focused: false,
            text_marked: None,
            show_stats: false,
            forced_aspect: ForcedAspect::Auto,
            zoom_percent: ZOOM_MIN,
            resume_enabled: true,
        }
    }

    /// Whether a text-entry field currently captures the keyboard.
    pub fn has_text_entry_focus(&self) -> bool {
        self.goto_input.is_some() || self.playlist_filter_focused
    }

    /// Whether any menu, modal, popover or side panel is open.
    pub fn overlay_open(&self) -> bool {
        self.open_track_menu != TrackMenu::None
            || self.show_shortcuts_help
            || self.active_panel != SidePanel::None
            || self.context_menu.is_some()
            || self.goto_input.is_some()
    }

    /// Snapshot of the inputs that decide fullscreen chrome visibility.
    pub fn chrome_context(&self) -> ChromeContext {
        ChromeContext {
            fullscreen: self.is_fullscreen,
            playing: self.status == PlaybackStatus::Playing,
            overlay_open: self.overlay_open(),
            scrubbing: self.scrubbing,
        }
    }

    /// Prepare state for loading a new file.
    pub fn begin_loading(&mut self) {
        self.status = PlaybackStatus::Opening;
        self.position = Duration::ZERO;
        self.duration = Duration::ZERO;
        self.scrubbing = false;
        self.scrub_fraction = 0.0;
        self.seek_hover_fraction = None;
        self.has_video_frame = false;
        self.video_unsupported = false;
        self.video_resolution = None;
        self.error_message = None;
        self.warning_message = None;
        self.raw_error_message = None;
        self.raw_warning_message = None;
        self.media_info = None;
        self.decoder_info = None;
        self.ab_loop.clear();
        self.subtitle_track = None;
        self.subtitle_name = None;
        self.subtitle_offset_ms = 0;
        self.open_track_menu = TrackMenu::None;
        self.pending_volume = None;
        self.pending_playback_rate = None;
        self.video_tracks.clear();
        self.audio_tracks.clear();
        self.active_video_track = None;
        self.active_audio_track = None;
        self.last_event_generation = 0;
        self.is_probing = true;
        self.reset_waveform();
    }

    pub fn reset_waveform(&mut self) {
        self.waveform.clear();
        self.waveform.resize(WAVEFORM_BARS, 0.0);
        self.current_rms = 0.0;
        self.current_peak = 0.0;
    }

    pub fn push_audio_level(&mut self, rms: f32, peak: f32) {
        let rms = rms.clamp(0.0, 1.0);
        let peak = peak.clamp(0.0, 1.0);
        self.current_rms = rms;
        self.current_peak = peak;
        // Blend RMS and peak for a responsive yet smooth bar height.
        let bar = (rms * 0.65 + peak * 0.35).clamp(0.0, 1.0);
        if self.waveform.len() >= WAVEFORM_BARS {
            self.waveform.pop_front();
        }
        self.waveform.push_back(bar);
    }

    /// Effective volume sent to [`rsmpeg_player::Player`].
    pub fn effective_volume(&self) -> f32 {
        if self.muted {
            0.0
        } else {
            self.volume.clamp(0.0, 1.0)
        }
    }

    /// Compute a candidate volume transition without mutating displayed UI state yet.
    pub fn preview_volume(&self, volume: f32) -> VolumeIntent {
        let base_vol = self.pending_volume.map_or(self.volume, |p| p.volume);
        let base_pre = self
            .pending_volume
            .map_or(self.pre_mute_volume, |p| p.pre_mute_volume);
        let v = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            base_vol
        };
        let (muted, pre_mute_volume) = if v > 0.0 {
            (false, v)
        } else {
            (true, base_pre)
        };
        VolumeIntent {
            volume: v,
            muted,
            pre_mute_volume,
            effective: if muted { 0.0 } else { v },
        }
    }

    /// Compute a relative volume adjustment without mutating displayed UI state yet.
    pub fn preview_adjust_volume(&self, delta: f32) -> VolumeIntent {
        let (cur_vol, cur_muted) = self
            .pending_volume
            .map_or((self.volume, self.muted), |p| (p.volume, p.muted));
        let base = if cur_muted { 0.0 } else { cur_vol };
        self.preview_volume(base + delta)
    }

    /// Compute a mute toggle without mutating displayed UI state yet.
    pub fn preview_toggle_mute(&self) -> VolumeIntent {
        let (cur_vol, cur_muted, cur_pre) = self
            .pending_volume
            .map_or((self.volume, self.muted, self.pre_mute_volume), |p| {
                (p.volume, p.muted, p.pre_mute_volume)
            });
        if cur_muted {
            let restored = if cur_vol <= 0.001 {
                if cur_pre > 0.001 {
                    cur_pre
                } else {
                    0.5
                }
            } else {
                cur_vol
            };
            VolumeIntent {
                volume: restored,
                muted: false,
                pre_mute_volume: cur_pre,
                effective: restored.clamp(0.0, 1.0),
            }
        } else {
            let saved_pre = if cur_vol > 0.001 { cur_vol } else { cur_pre };
            VolumeIntent {
                volume: cur_vol,
                muted: true,
                pre_mute_volume: saved_pre,
                effective: 0.0,
            }
        }
    }

    /// Commit a volume/mute transition (either offline without a player or after worker confirmation).
    pub fn apply_volume_intent(&mut self, intent: VolumeIntent) {
        self.volume = intent.volume.clamp(0.0, 1.0);
        self.muted = intent.muted;
        self.pre_mute_volume = intent.pre_mute_volume.clamp(0.0, 1.0);
    }

    /// Record a volume/mute intent after the command was accepted by `Player::set_volume`.
    pub fn queue_volume_intent(&mut self, intent: VolumeIntent) {
        self.pending_volume = Some(intent);
    }

    /// Set volume (`0.0..=1.0`), automatically unmuting if non-zero.
    /// Returns the effective volume to forward to the player core.
    pub fn set_volume(&mut self, volume: f32) -> f32 {
        let intent = self.preview_volume(volume);
        self.apply_volume_intent(intent);
        self.effective_volume()
    }

    /// Adjust volume by `delta` (e.g. `+0.05` / `-0.05`).
    pub fn adjust_volume(&mut self, delta: f32) -> f32 {
        let intent = self.preview_adjust_volume(delta);
        self.apply_volume_intent(intent);
        self.effective_volume()
    }

    /// Toggle mute while remembering the previous non-zero volume.
    pub fn toggle_mute(&mut self) -> f32 {
        let intent = self.preview_toggle_mute();
        self.apply_volume_intent(intent);
        self.effective_volume()
    }

    /// Compute the next cycled playback rate without mutating displayed state yet.
    pub fn next_cycle_rate(&self) -> f64 {
        let current = self.pending_playback_rate.unwrap_or(self.playback_rate);
        let next_idx = PLAYBACK_RATES
            .iter()
            .position(|&r| r > current + 0.01)
            .unwrap_or(0);
        PLAYBACK_RATES[next_idx]
    }

    /// Compute the next higher preset playback rate without mutating displayed state yet.
    pub fn next_step_rate_up(&self) -> f64 {
        let current = self.pending_playback_rate.unwrap_or(self.playback_rate);
        PLAYBACK_RATES
            .iter()
            .copied()
            .find(|&r| r > current + 0.01)
            .unwrap_or(current)
            .clamp(MIN_PLAYBACK_RATE, MAX_PLAYBACK_RATE)
    }

    /// Compute the next lower preset playback rate without mutating displayed state yet.
    pub fn next_step_rate_down(&self) -> f64 {
        let current = self.pending_playback_rate.unwrap_or(self.playback_rate);
        PLAYBACK_RATES
            .iter()
            .rev()
            .copied()
            .find(|&r| r < current - 0.01)
            .unwrap_or(current)
            .clamp(MIN_PLAYBACK_RATE, MAX_PLAYBACK_RATE)
    }

    /// Record a playback-rate change after `Player::set_playback_rate` succeeded.
    pub fn queue_playback_rate(&mut self, rate: f64) {
        self.pending_playback_rate = Some(rate.clamp(MIN_PLAYBACK_RATE, MAX_PLAYBACK_RATE));
    }

    /// Clear any unconfirmed control intents (e.g. when resetting to idle).
    pub fn clear_pending_controls(&mut self) {
        self.pending_volume = None;
        self.pending_playback_rate = None;
        self.last_event_generation = 0;
    }

    /// Whether an event generation is current (not older than an already-applied control reply).
    pub fn is_fresh_generation(&self, generation: u64) -> bool {
        generation == 0 || generation >= self.last_event_generation
    }

    /// Surface a failed player command as a localized warning banner without altering playback state.
    pub fn report_command_error(&mut self, err: &PlayerError) {
        let raw = err.to_string();
        self.warning_message = Some(localize_player_warning_for(self.locale, &raw));
        self.raw_warning_message = Some(raw);
    }

    /// Cycle through [`PLAYBACK_RATES`] (e.g. `1.0 -> 1.25 -> ... -> 2.0 -> 0.5`).
    pub fn cycle_rate(&mut self) -> f64 {
        let next = self.next_cycle_rate();
        self.playback_rate = next;
        self.pending_playback_rate = None;
        self.playback_rate
    }

    /// Step playback rate up to the next preset in [`PLAYBACK_RATES`].
    pub fn step_rate_up(&mut self) -> f64 {
        let next = self.next_step_rate_up();
        self.playback_rate = next;
        self.pending_playback_rate = None;
        self.playback_rate
    }

    /// Step playback rate down to the previous preset in [`PLAYBACK_RATES`].
    pub fn step_rate_down(&mut self) -> f64 {
        let next = self.next_step_rate_down();
        self.playback_rate = next;
        self.pending_playback_rate = None;
        self.playback_rate
    }

    /// Compute clamped target position for a relative seek (`+/- delta_secs`).
    pub fn seek_relative_target(&self, delta_secs: f64) -> Duration {
        let base = self.displayed_position().as_secs_f64();
        let mut target = (base + delta_secs).max(0.0);
        let dur = self.duration.as_secs_f64();
        if dur > 0.0 {
            target = target.min(dur);
        }
        Duration::from_secs_f64(target)
    }

    /// Position shown to the user (follows scrub preview while dragging the seek bar).
    pub fn displayed_position(&self) -> Duration {
        if self.scrubbing && !self.duration.is_zero() {
            Duration::from_secs_f64(
                self.duration.as_secs_f64() * self.scrub_fraction.clamp(0.0, 1.0),
            )
        } else {
            self.position
        }
    }

    /// Progress fraction (`0.0..=1.0`) for rendering the seek bar.
    pub fn progress_fraction(&self) -> f64 {
        if self.scrubbing {
            return self.scrub_fraction.clamp(0.0, 1.0);
        }
        let dur = self.duration.as_secs_f64();
        if dur <= 0.0 {
            0.0
        } else {
            (self.position.as_secs_f64() / dur).clamp(0.0, 1.0)
        }
    }

    /// Toggle a collapsible side panel (clicking the active panel closes it).
    pub fn toggle_panel(&mut self, panel: SidePanel) {
        if self.active_panel == panel {
            self.active_panel = SidePanel::None;
        } else {
            self.active_panel = panel;
        }
    }

    /// Toggle a track selection dropdown menu.
    pub fn toggle_track_menu(&mut self, menu: TrackMenu) {
        if self.open_track_menu == menu {
            self.open_track_menu = TrackMenu::None;
        } else {
            self.open_track_menu = menu;
        }
    }

    /// Toggle active UI locale and re-localize any active error/warning banners.
    pub fn toggle_locale(&mut self) -> Locale {
        self.set_locale(self.locale.toggle());
        self.locale
    }

    /// Switch UI locale explicitly and refresh localized banners.
    pub fn set_locale(&mut self, locale: Locale) {
        self.locale = locale;
        if let Some(ref raw) = self.raw_error_message {
            self.error_message = Some(localize_player_error_for(locale, raw));
        }
        if let Some(ref raw) = self.raw_warning_message {
            self.warning_message = Some(localize_player_warning_for(locale, raw));
        }
    }

    pub fn clear_error(&mut self) {
        self.error_message = None;
        self.raw_error_message = None;
    }

    pub fn clear_warning(&mut self) {
        self.warning_message = None;
        self.raw_warning_message = None;
    }

    /// Whether the stage should show the audio-only visualizer instead of video.
    pub fn is_audio_only_stage(&self) -> bool {
        if self.has_video_frame {
            return false;
        }
        self.video_unsupported
            || self
                .media_info
                .as_ref()
                .is_some_and(MediaInfo::is_audio_only)
    }

    /// Display a short-lived OSD toast message on the video stage.
    pub fn set_osd(&mut self, msg: String) {
        self.osd_message = Some(msg);
        self.osd_expires_at = Some(Instant::now() + Duration::from_millis(1600));
    }

    /// Expire the OSD toast if its deadline has passed; returns `true` if state changed.
    pub fn expire_osd(&mut self) -> bool {
        if let Some(deadline) = self.osd_expires_at {
            if Instant::now() >= deadline {
                self.osd_message = None;
                self.osd_expires_at = None;
                return true;
            }
        }
        false
    }

    /// Return the active subtitle text at the displayed playback position, if enabled.
    pub fn active_subtitle_text(&self) -> Option<String> {
        if !self.subtitles_enabled {
            return None;
        }
        let track = self.subtitle_track.as_ref()?;
        track.active_text_at(self.displayed_position(), self.subtitle_offset_ms)
    }

    /// Return `Some(point_a)` when the A-B loop is active and playback has reached `point_b`.
    pub fn check_ab_loop(&self) -> Option<Duration> {
        self.ab_loop.should_loop_at(self.position)
    }

    /// Look for a matching sidecar `.srt` / `.vtt` subtitle file next to `media_path`.
    pub fn find_sidecar_subtitle(media_path: &Path) -> Option<PathBuf> {
        if is_subtitle_extension(media_path) {
            return None;
        }
        for ext in SUBTITLE_EXTENSIONS {
            let candidate = media_path.with_extension(ext);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    /// Apply a [`PlayerEvent`] emitted by `rsmpeg-player`.
    pub fn apply_player_event(&mut self, ev: &PlayerEvent) -> EventOutcome {
        let ev_gen = ev.generation();
        let is_stale = ev_gen > 0 && ev_gen < self.last_event_generation;
        if ev_gen > self.last_event_generation {
            self.last_event_generation = ev_gen;
        }

        match ev {
            PlayerEvent::Snapshot(snap) => {
                if !snap.duration.is_zero() {
                    self.duration = snap.duration;
                    if let Some(info) = self.media_info.as_mut() {
                        info.update_duration_if_missing(snap.duration);
                    }
                }
                if !self.scrubbing && !is_stale {
                    self.position = snap.position;
                }
                if snap.status == "rate" {
                    if let Some(rate) = self.pending_playback_rate.take() {
                        self.playback_rate = rate;
                    }
                }
                if snap.status == "volume" {
                    if let Some(intent) = self.pending_volume.take() {
                        self.apply_volume_intent(intent);
                        if !self.muted {
                            self.volume = snap.volume.clamp(0.0, 1.0);
                        }
                    } else if !self.muted {
                        self.volume = snap.volume.clamp(0.0, 1.0);
                    }
                }
                if snap.playing {
                    self.status = PlaybackStatus::Playing;
                } else if matches!(
                    snap.status.as_str(),
                    "paused" | "seeked" | "rate" | "volume" | "audio-track" | "video-track"
                ) {
                    self.status = PlaybackStatus::Paused;
                } else if snap.status == "stopped" {
                    self.status = PlaybackStatus::Stopped;
                } else if snap.status.starts_with("opening") {
                    self.status = PlaybackStatus::Opening;
                }
                EventOutcome::None
            }
            PlayerEvent::PositionChanged { position, .. } => {
                if !self.scrubbing && !is_stale {
                    self.position = *position;
                }
                EventOutcome::None
            }
            PlayerEvent::VideoFrame {
                width, height, pts, ..
            } => {
                if is_stale {
                    return EventOutcome::None;
                }
                self.has_video_frame = true;
                self.video_resolution = Some((*width, *height));
                if !self.scrubbing
                    && !matches!(self.status, PlaybackStatus::Ended | PlaybackStatus::Error)
                {
                    self.position = *pts;
                }
                if self.status == PlaybackStatus::Opening {
                    self.status = PlaybackStatus::Playing;
                }
                EventOutcome::None
            }
            PlayerEvent::SeekCompleted { position, .. } => {
                if !self.scrubbing {
                    self.position = *position;
                }
                if self.status == PlaybackStatus::Seeking {
                    self.status = PlaybackStatus::Playing;
                }
                EventOutcome::None
            }
            PlayerEvent::Ended { .. } => {
                self.status = PlaybackStatus::Ended;
                if !self.duration.is_zero() {
                    self.position = self.duration;
                }
                match self.repeat_mode {
                    RepeatMode::One => EventOutcome::ReplayCurrent,
                    RepeatMode::All => {
                        if self.playlist.is_empty() {
                            EventOutcome::None
                        } else {
                            EventOutcome::AutoAdvanceNext
                        }
                    }
                    RepeatMode::Off => {
                        if self.playlist.has_next() || (self.shuffle && self.playlist.len() > 1) {
                            EventOutcome::AutoAdvanceNext
                        } else {
                            EventOutcome::None
                        }
                    }
                }
            }
            PlayerEvent::Error { message, .. } => {
                self.status = PlaybackStatus::Error;
                self.raw_error_message = Some(message.clone());
                self.error_message = Some(localize_player_error_for(self.locale, message));
                EventOutcome::None
            }
            PlayerEvent::Warning { message, .. } => {
                if message.contains("Unsupported video codec")
                    || message.contains("failed to open OpenH264")
                {
                    self.video_unsupported = true;
                }
                // Keep internal pipeline info warnings quiet; surface codec/decoder issues.
                if !message.starts_with("using native demux")
                    && !message.starts_with("native pipeline unavailable")
                {
                    self.raw_warning_message = Some(message.clone());
                    self.warning_message = Some(localize_player_warning_for(self.locale, message));
                }
                EventOutcome::None
            }
            PlayerEvent::AudioLevel { rms, peak, .. } => {
                self.push_audio_level(*rms, *peak);
                EventOutcome::None
            }
            PlayerEvent::Tracks {
                video_tracks,
                audio_tracks,
                active_video,
                active_audio,
                ..
            } => {
                self.video_tracks = video_tracks.clone();
                self.audio_tracks = audio_tracks.clone();
                self.active_video_track = *active_video;
                self.active_audio_track = *active_audio;
                if let Some(idx) = *active_video {
                    if video_tracks.iter().any(|t| t.index == idx && t.supported) {
                        self.video_unsupported = false;
                    }
                }
                EventOutcome::None
            }
            PlayerEvent::DecoderInfo {
                demuxer,
                video_decoder,
                audio_decoder,
                ..
            } => {
                if !is_stale {
                    self.decoder_info = Some(DecoderSummary {
                        demuxer: demuxer.clone(),
                        video_decoder: video_decoder.clone(),
                        audio_decoder: audio_decoder.clone(),
                    });
                }
                EventOutcome::None
            }
        }
    }
}

/// Map a horizontal pointer position onto `[0.0, 1.0]` inside a slider track.
pub fn fraction_from_pointer(mouse_x: f32, track_left: f32, track_width: f32) -> f64 {
    if !track_width.is_finite() || track_width <= 0.0 {
        return 0.0;
    }
    f64::from(((mouse_x - track_left) / track_width).clamp(0.0, 1.0))
}

/// Convert packed RGBA8 pixels into BGRA8 pixel order expected by `gpui::RenderImage`.
pub fn rgba_to_bgra_bytes(rgba: &[u8]) -> Vec<u8> {
    // One bulk copy plus an in-place R/B swap (much cheaper than per-byte pushes).
    let whole = rgba.len() - rgba.len() % 4;
    let mut bgra = rgba[..whole].to_vec();
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    bgra
}

/// Compute aspect-ratio-preserving fitted dimensions inside a viewport box.
pub fn compute_aspect_fit(src_w: f32, src_h: f32, dst_w: f32, dst_h: f32) -> (f32, f32) {
    if src_w <= 0.0 || src_h <= 0.0 || dst_w <= 0.0 || dst_h <= 0.0 {
        return (0.0, 0.0);
    }
    let scale = (dst_w / src_w).min(dst_h / src_h);
    (src_w * scale, src_h * scale)
}

/// Convert raw engine errors into clear Traditional Chinese messages while preserving technical detail.
pub fn localize_player_error(raw: &str) -> String {
    localize_player_error_for(Locale::ZhTw, raw)
}

/// Convert raw engine errors into localized messages for the given [`Locale`].
pub fn localize_player_error_for(locale: Locale, raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let is_not_found = lower.contains("no such file")
        || lower.contains("cannot find the file")
        || lower.contains("not found")
        || lower.contains("os error 2");
    let is_unsupported = lower.contains("unsupported")
        || lower.contains("no playable")
        || lower.contains("no tracks");
    let is_corrupt = lower.contains("eof")
        || lower.contains("end of stream")
        || lower.contains("corrupt")
        || lower.contains("invalid")
        || lower.contains("malformed");

    match locale {
        Locale::ZhTw => {
            if is_not_found {
                format!("找不到指定的媒體檔案（{raw}）")
            } else if is_unsupported {
                format!("不支援此媒體格式或無可播放串流（{raw}）")
            } else if is_corrupt {
                format!("檔案格式無效或已損毀（{raw}）")
            } else {
                format!("播放失敗：{raw}")
            }
        }
        Locale::EnUs => {
            if is_not_found {
                format!("Media file not found ({raw})")
            } else if is_unsupported {
                format!("Unsupported media format or no playable streams ({raw})")
            } else if is_corrupt {
                format!("Invalid or corrupted media file ({raw})")
            } else {
                format!("Playback failed: {raw}")
            }
        }
    }
}

/// Format non-fatal engine warnings into user-friendly Traditional Chinese text.
pub fn localize_player_warning(raw: &str) -> String {
    localize_player_warning_for(Locale::ZhTw, raw)
}

/// Format non-fatal engine warnings for the given [`Locale`].
pub fn localize_player_warning_for(locale: Locale, raw: &str) -> String {
    match locale {
        Locale::ZhTw => {
            if raw.contains("Unsupported video codec") {
                format!("視訊編碼不受支援，已改以純音訊模式播放（{raw}）")
            } else if raw.contains("failed to open Symphonia audio decoder") {
                format!("音訊解碼初始化失敗，目前僅播放視訊（{raw}）")
            } else if raw.contains("audio muted") {
                format!("音訊解碼器不可用，將以靜音模式播放（{raw}）")
            } else if raw.contains("command queue full") {
                format!("播放器指令佇列已滿，請稍後再試（{raw}）")
            } else if raw.contains("player already shut down") {
                format!("播放工作執行緒已停止，無法套用指令（{raw}）")
            } else {
                raw.to_string()
            }
        }
        Locale::EnUs => {
            if raw.contains("Unsupported video codec") {
                format!("Unsupported video codec; continuing in audio-only mode ({raw})")
            } else if raw.contains("failed to open Symphonia audio decoder") {
                format!("Audio decoder failed to initialize; playing video only ({raw})")
            } else if raw.contains("audio muted") {
                format!("No audio decoder available; playing muted ({raw})")
            } else if raw.contains("command queue full") {
                format!("Player command queue is full; please try again ({raw})")
            } else if raw.contains("player already shut down") {
                format!("Playback worker has stopped; command could not be applied ({raw})")
            } else {
                raw.to_string()
            }
        }
    }
}

/// Format a human-readable track label for dropdown menus (defaults to `zh-TW`).
pub fn format_track_label(track: &PlayerTrackInfo, unsupported_label: &str) -> String {
    format_track_label_for(Locale::ZhTw, track, unsupported_label)
}

/// Format a human-readable track label localized for `locale`.
pub fn format_track_label_for(
    locale: Locale,
    track: &PlayerTrackInfo,
    unsupported_label: &str,
) -> String {
    let mut parts = vec![
        format!("#{}", track.index),
        track.codec.to_ascii_uppercase(),
    ];
    if track.is_video {
        if let (Some(w), Some(h)) = (track.width, track.height) {
            parts.push(format!("{w}×{h}"));
        }
    } else {
        if let Some(sr) = track.sample_rate {
            parts.push(format_sample_rate(sr));
        }
        if let Some(ch) = track.channels {
            parts.push(format_channels_for(locale, ch));
        }
    }
    if !track.supported {
        parts.push(format!("[{unsupported_label}]"));
    }
    parts.join(" · ")
}

fn collect_dir_media(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut child_media: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_file() && is_supported_media_extension(p))
            .collect();
        child_media.sort();
        out.extend(child_media);
    }
}

/// Expand dropped paths (files + 1-level directories of supported media) off the UI thread.
pub fn expand_dropped_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut result = Vec::new();
    for path in paths {
        if path.is_file() {
            result.push(path);
        } else if path.is_dir() {
            collect_dir_media(&path, &mut result);
        }
    }
    result.sort_by_key(|p| !is_supported_media_extension(p));
    result
}

/// Expand dropped files/folders into `(media_paths, first_subtitle_path)`.
pub fn expand_dropped_items(paths: Vec<PathBuf>) -> (Vec<PathBuf>, Option<PathBuf>) {
    let mut media = Vec::new();
    let mut subtitle = None;

    for path in paths {
        if path.is_file() {
            if is_subtitle_extension(&path) {
                if subtitle.is_none() {
                    subtitle = Some(path);
                }
            } else {
                media.push(path);
            }
        } else if path.is_dir() {
            collect_dir_media(&path, &mut media);
        }
    }
    media.sort_by_key(|p| !is_supported_media_extension(p));
    (media, subtitle)
}

/// Idle time after which fullscreen chrome auto-hides.
pub const CHROME_HIDE_DELAY: Duration = Duration::from_secs(3);

/// Inputs for the fullscreen chrome auto-hide decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChromeContext {
    pub fullscreen: bool,
    pub playing: bool,
    pub overlay_open: bool,
    pub scrubbing: bool,
}

/// Whether the top bar / controls / cursor should be shown.
///
/// `now` and `last_activity` are monotonic offsets from any common epoch.
pub fn chrome_visible(now: Duration, last_activity: Duration, ctx: ChromeContext) -> bool {
    if !ctx.fullscreen || !ctx.playing || ctx.overlay_open || ctx.scrubbing {
        return true;
    }
    now.saturating_sub(last_activity) < CHROME_HIDE_DELAY
}

/// Place a popup menu's top-left corner: open towards the bottom-right of the click point,
/// flip left / up when it would overflow, then clamp so the box stays inside the window.
pub fn clamp_menu_position(
    x: f32,
    y: f32,
    menu_w: f32,
    menu_h: f32,
    win_w: f32,
    win_h: f32,
) -> (f32, f32) {
    let x = if x + menu_w > win_w && x - menu_w >= 0.0 {
        x - menu_w
    } else {
        x
    };
    let y = if y + menu_h > win_h && y - menu_h >= 0.0 {
        y - menu_h
    } else {
        y
    };
    let max_x = (win_w - menu_w).max(0.0);
    let max_y = (win_h - menu_h).max(0.0);
    (x.clamp(0.0, max_x), y.clamp(0.0, max_y))
}

/// Duration of one video frame for `fps` (falls back to 1/30 s when unknown or invalid).
pub fn frame_duration(fps: Option<f64>) -> Duration {
    match fps {
        Some(f) if f.is_finite() && (1.0..=1000.0).contains(&f) => Duration::from_secs_f64(1.0 / f),
        _ => Duration::from_secs_f64(1.0 / 30.0),
    }
}

/// Target position for stepping one frame backwards.
pub fn frame_back_target(position: Duration, fps: Option<f64>) -> Duration {
    position.saturating_sub(frame_duration(fps))
}

/// Result of feeding one key press into a single-line text field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKeyOutcome {
    /// The buffer changed (or a valid key was consumed).
    Edited,
    /// Enter pressed.
    Submit,
    /// Escape pressed.
    Cancel,
    /// Key not consumed by the field.
    Ignored,
}

/// Apply a key press to a text buffer. `typed` is the produced character text, if any.
pub fn apply_text_key(
    buf: &mut String,
    key: &str,
    typed: Option<&str>,
    accept: impl Fn(char) -> bool,
    max_len: usize,
) -> TextKeyOutcome {
    match key.to_ascii_lowercase().as_str() {
        "enter" | "return" => return TextKeyOutcome::Submit,
        "escape" | "esc" => return TextKeyOutcome::Cancel,
        "backspace" => {
            buf.pop();
            return TextKeyOutcome::Edited;
        }
        "space" => {
            if accept(' ') && buf.chars().count() < max_len {
                buf.push(' ');
                return TextKeyOutcome::Edited;
            }
            return TextKeyOutcome::Ignored;
        }
        _ => {}
    }
    let text = match typed {
        Some(t) if !t.is_empty() => t,
        _ if key.chars().count() == 1 => key,
        _ => return TextKeyOutcome::Ignored,
    };
    let mut changed = false;
    for c in text.chars() {
        if c.is_control() || !accept(c) || buf.chars().count() >= max_len {
            continue;
        }
        buf.push(c);
        changed = true;
    }
    if changed {
        TextKeyOutcome::Edited
    } else {
        TextKeyOutcome::Ignored
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;

    fn ctx(fullscreen: bool, playing: bool) -> ChromeContext {
        ChromeContext {
            fullscreen,
            playing,
            overlay_open: false,
            scrubbing: false,
        }
    }

    #[test]
    fn chrome_hides_only_in_idle_fullscreen_playback() {
        let t0 = Duration::from_secs(10);
        let later = t0 + CHROME_HIDE_DELAY;
        assert!(chrome_visible(t0, t0, ctx(true, true)));
        assert!(chrome_visible(
            t0 + Duration::from_secs(2),
            t0,
            ctx(true, true)
        ));
        assert!(!chrome_visible(later, t0, ctx(true, true)));
        assert!(chrome_visible(later, t0, ctx(false, true)));
        assert!(chrome_visible(later, t0, ctx(true, false)));
        let mut c = ctx(true, true);
        c.overlay_open = true;
        assert!(chrome_visible(later, t0, c));
        let mut c = ctx(true, true);
        c.scrubbing = true;
        assert!(chrome_visible(later, t0, c));
        // Activity in the "future" (clock skew) keeps chrome visible.
        assert!(chrome_visible(t0, later, ctx(true, true)));
    }

    #[test]
    fn overlay_state_feeds_chrome_context() {
        let mut st = PlaybackUiState::new();
        st.is_fullscreen = true;
        st.status = PlaybackStatus::Playing;
        assert!(!st.chrome_context().overlay_open);
        st.context_menu = Some((1.0, 2.0));
        assert!(st.chrome_context().overlay_open);
        st.context_menu = None;
        st.goto_input = Some(String::new());
        assert!(st.overlay_open());
        assert!(st.has_text_entry_focus());
        st.goto_input = None;
        st.playlist_filter_focused = true;
        assert!(st.has_text_entry_focus());
    }

    #[test]
    fn menu_position_is_clamped_inside_window() {
        assert_eq!(
            clamp_menu_position(10.0, 20.0, 100.0, 50.0, 800.0, 600.0),
            (10.0, 20.0)
        );
        // Flips up/left when opened near the bottom-right corner.
        assert_eq!(
            clamp_menu_position(790.0, 590.0, 100.0, 50.0, 800.0, 600.0),
            (690.0, 540.0)
        );
        // Not enough room to flip: clamped so the whole menu stays visible.
        assert_eq!(
            clamp_menu_position(10.0, 300.0, 100.0, 415.0, 800.0, 576.0),
            (10.0, 161.0)
        );
        assert_eq!(
            clamp_menu_position(-5.0, -5.0, 100.0, 50.0, 800.0, 600.0),
            (0.0, 0.0)
        );
        assert_eq!(
            clamp_menu_position(50.0, 50.0, 900.0, 700.0, 800.0, 600.0),
            (0.0, 0.0)
        );
    }

    #[test]
    fn frame_back_uses_fps_or_fallback() {
        let pos = Duration::from_secs(1);
        let back = frame_back_target(pos, Some(25.0));
        assert_eq!(back, pos - Duration::from_millis(40));
        let back = frame_back_target(pos, None);
        assert!((pos - back).as_secs_f64() - 1.0 / 30.0 < 1e-9);
        assert_eq!(
            frame_back_target(Duration::ZERO, Some(25.0)),
            Duration::ZERO
        );
        assert_eq!(frame_duration(Some(f64::NAN)), frame_duration(None));
        assert_eq!(frame_duration(Some(0.0)), frame_duration(None));
    }

    #[test]
    fn text_key_editing() {
        let accept = |c: char| c.is_ascii_digit() || c == ':';
        let mut buf = String::new();
        assert_eq!(
            apply_text_key(&mut buf, "1", None, accept, 4),
            TextKeyOutcome::Edited
        );
        assert_eq!(
            apply_text_key(&mut buf, ";", Some(":"), accept, 4),
            TextKeyOutcome::Edited
        );
        assert_eq!(buf, "1:");
        assert_eq!(
            apply_text_key(&mut buf, "a", None, accept, 4),
            TextKeyOutcome::Ignored
        );
        assert_eq!(
            apply_text_key(&mut buf, "left", None, accept, 4),
            TextKeyOutcome::Ignored
        );
        apply_text_key(&mut buf, "3", None, accept, 4);
        apply_text_key(&mut buf, "0", None, accept, 4);
        assert_eq!(
            apply_text_key(&mut buf, "5", None, accept, 4),
            TextKeyOutcome::Ignored
        );
        assert_eq!(buf, "1:30");
        assert_eq!(
            apply_text_key(&mut buf, "backspace", None, accept, 4),
            TextKeyOutcome::Edited
        );
        assert_eq!(buf, "1:3");
        assert_eq!(
            apply_text_key(&mut buf, "enter", None, accept, 4),
            TextKeyOutcome::Submit
        );
        assert_eq!(
            apply_text_key(&mut buf, "escape", None, accept, 4),
            TextKeyOutcome::Cancel
        );
        let mut any = String::new();
        assert_eq!(
            apply_text_key(&mut any, "space", None, |_| true, 8),
            TextKeyOutcome::Edited
        );
        assert_eq!(any, " ");
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use rsmpeg_player::PlayerSnapshot;

    use super::*;

    #[test]
    fn volume_and_mute_preserve_previous_level() {
        let mut st = PlaybackUiState::new();
        assert!((st.effective_volume() - 0.8).abs() < 1e-6);

        assert_eq!(st.toggle_mute(), 0.0);
        assert!(st.muted);

        assert!((st.toggle_mute() - 0.8).abs() < 1e-6);
        assert!(!st.muted);

        // Muting at zero restores sensible 0.5 fallback when unmuted.
        st.set_volume(0.0);
        st.pre_mute_volume = 0.0;
        assert!((st.toggle_mute() - 0.5).abs() < 1e-6);

        // Adjusting up from muted unmutes smoothly.
        st.toggle_mute();
        assert!((st.adjust_volume(0.05) - 0.05).abs() < 1e-6);
        assert!(!st.muted);
    }

    #[test]
    fn playback_rate_cycles_and_steps_within_bounds() {
        let mut st = PlaybackUiState::new();
        assert!((st.playback_rate - 1.0).abs() < 1e-6);
        assert!((st.step_rate_up() - 1.25).abs() < 1e-6);
        assert!((st.step_rate_up() - 1.5).abs() < 1e-6);
        assert!((st.step_rate_up() - 1.75).abs() < 1e-6);
        assert!((st.step_rate_up() - 2.0).abs() < 1e-6);
        assert!((st.step_rate_up() - 3.0).abs() < 1e-6);
        assert!((st.step_rate_up() - 4.0).abs() < 1e-6);
        // Saturates at highest preset.
        assert!((st.step_rate_up() - 4.0).abs() < 1e-6);
        // Cycling wraps back to 0.25x.
        assert!((st.cycle_rate() - 0.25).abs() < 1e-6);
        // Step down saturates at lowest preset.
        assert!((st.step_rate_down() - 0.25).abs() < 1e-6);
        assert!(PLAYBACK_RATES
            .iter()
            .all(|r| (MIN_PLAYBACK_RATE..=MAX_PLAYBACK_RATE).contains(r)));
    }

    #[test]
    fn seek_relative_clamps_to_duration_bounds() {
        let mut st = PlaybackUiState::new();
        st.duration = Duration::from_secs(60);
        st.position = Duration::from_secs(3);

        assert_eq!(st.seek_relative_target(-5.0), Duration::ZERO);
        assert_eq!(st.seek_relative_target(5.0), Duration::from_secs(8));

        st.position = Duration::from_secs(58);
        assert_eq!(st.seek_relative_target(5.0), Duration::from_secs(60));
    }

    #[test]
    fn scrubbing_overrides_displayed_position_until_released() {
        let mut st = PlaybackUiState::new();
        st.duration = Duration::from_secs(100);
        st.position = Duration::from_secs(20);
        st.scrubbing = true;
        st.scrub_fraction = 0.75;

        assert_eq!(st.displayed_position(), Duration::from_secs(75));
        assert!((st.progress_fraction() - 0.75).abs() < 1e-6);

        // Incoming player position updates must not fight the user's drag thumb.
        st.apply_player_event(&PlayerEvent::PositionChanged {
            position: Duration::from_secs(21),
            generation: 1,
        });
        assert_eq!(st.displayed_position(), Duration::from_secs(75));
    }

    #[test]
    fn ended_event_triggers_auto_advance_when_playlist_has_next() {
        let mut st = PlaybackUiState::new();
        st.playlist
            .add_paths([PathBuf::from("one.wav"), PathBuf::from("two.wav")]);
        st.playlist.select(0);
        st.duration = Duration::from_secs(10);

        let outcome = st.apply_player_event(&PlayerEvent::Ended { generation: 1 });
        assert_eq!(outcome, EventOutcome::AutoAdvanceNext);
        assert_eq!(st.status, PlaybackStatus::Ended);

        st.playlist.select(1);
        let outcome_last = st.apply_player_event(&PlayerEvent::Ended { generation: 2 });
        assert_eq!(outcome_last, EventOutcome::None);
    }

    #[test]
    fn waveform_ring_buffer_stays_bounded() {
        let mut st = PlaybackUiState::new();
        for i in 0..(WAVEFORM_BARS * 3) {
            let level = (i % 10) as f32 / 10.0;
            st.apply_player_event(&PlayerEvent::AudioLevel {
                rms: level,
                peak: level,
                generation: 1,
            });
        }
        assert_eq!(st.waveform.len(), WAVEFORM_BARS);
    }

    #[test]
    fn error_and_video_events_update_state_cleanly() {
        let mut st = PlaybackUiState::new();
        st.apply_player_event(&PlayerEvent::Snapshot(PlayerSnapshot {
            playing: true,
            position: Duration::from_secs(1),
            duration: Duration::from_secs(30),
            volume: 0.8,
            generation: 1,
            status: "playing".into(),
        }));
        assert_eq!(st.status, PlaybackStatus::Playing);
        assert_eq!(st.duration, Duration::from_secs(30));

        st.apply_player_event(&PlayerEvent::VideoFrame {
            width: 1280,
            height: 720,
            rgba: Arc::new(vec![0; 4]),
            pts: Duration::from_secs(2),
            generation: 1,
        });
        assert!(st.has_video_frame);
        assert_eq!(st.video_resolution, Some((1280, 720)));

        st.apply_player_event(&PlayerEvent::Error {
            message: "unsupported codec".into(),
            generation: 1,
        });
        assert_eq!(st.status, PlaybackStatus::Error);
        assert!(
            st.error_message
                .as_deref()
                .is_some_and(|m| m.contains("unsupported codec") && m.contains("不支援")),
            "got {:?}",
            st.error_message
        );
    }

    #[test]
    fn unsupported_video_warning_switches_stage_to_audio_only() {
        let mut st = PlaybackUiState::new();
        assert!(!st.is_audio_only_stage());

        st.apply_player_event(&PlayerEvent::Warning {
            message: "Unsupported video codec 'hevc' — audio only".into(),
            generation: 1,
        });
        assert!(st.video_unsupported);
        assert!(st.is_audio_only_stage());
        assert!(st
            .warning_message
            .as_deref()
            .is_some_and(|m| m.contains("純音訊模式")));
    }

    #[test]
    fn localize_player_error_categorizes_common_failures() {
        assert!(localize_player_error("os error 2: not found").contains("找不到"));
        assert!(localize_player_error("No playable audio tracks").contains("不支援"));
        assert!(localize_player_error("unexpected EOF in header").contains("損毀"));
        assert!(localize_player_error("end of stream").contains("損毀"));
        assert!(localize_player_error("custom failure").contains("播放失敗"));
    }

    #[test]
    fn expand_dropped_paths_scans_directory_and_prioritizes_media() {
        let dir = std::env::temp_dir().join("rsmpeg_gui_drop_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a_txt = dir.join("notes.txt");
        let b_wav = dir.join("clip.wav");
        let c_mp4 = dir.join("demo.mp4");
        std::fs::write(&a_txt, b"text").unwrap();
        std::fs::write(&b_wav, b"wav").unwrap();
        std::fs::write(&c_mp4, b"mp4").unwrap();

        // Direct drop of txt + directory containing wav & mp4 -> media files sorted first.
        let expanded = expand_dropped_paths(vec![a_txt.clone(), dir.clone()]);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(expanded.len(), 3);
        assert_eq!(expanded[0], b_wav);
        assert_eq!(expanded[1], c_mp4);
        assert_eq!(expanded[2], a_txt);
    }

    #[test]
    fn rgba_to_bgra_swaps_red_and_blue_channels() {
        let rgba = [10u8, 20, 30, 255, 200, 100, 50, 128];
        let bgra = rgba_to_bgra_bytes(&rgba);
        assert_eq!(bgra, vec![30, 20, 10, 255, 50, 100, 200, 128]);
    }

    #[test]
    fn pointer_fraction_and_aspect_fit_math() {
        assert!((fraction_from_pointer(50.0, 0.0, 200.0) - 0.25).abs() < 1e-6);
        assert_eq!(fraction_from_pointer(-10.0, 0.0, 200.0), 0.0);
        assert_eq!(fraction_from_pointer(250.0, 0.0, 200.0), 1.0);
        assert_eq!(fraction_from_pointer(50.0, 0.0, 0.0), 0.0);

        let (w, h) = compute_aspect_fit(1920.0, 1080.0, 960.0, 600.0);
        assert!((w - 960.0).abs() < 1e-3);
        assert!((h - 540.0).abs() < 1e-3);

        let (w2, h2) = compute_aspect_fit(1080.0, 1920.0, 960.0, 600.0);
        assert!((h2 - 600.0).abs() < 1e-3);
        assert!((w2 - 337.5).abs() < 1e-3);
    }

    #[test]
    fn toggle_panel_switches_and_closes() {
        let mut st = PlaybackUiState::new();
        assert_eq!(st.active_panel, SidePanel::None);
        st.toggle_panel(SidePanel::MediaInfo);
        assert_eq!(st.active_panel, SidePanel::MediaInfo);
        st.toggle_panel(SidePanel::Playlist);
        assert_eq!(st.active_panel, SidePanel::Playlist);
        st.toggle_panel(SidePanel::Playlist);
        assert_eq!(st.active_panel, SidePanel::None);
    }

    #[test]
    fn tracks_event_and_track_menu_toggle_work() {
        let mut st = PlaybackUiState::new();
        let video = PlayerTrackInfo {
            index: 0,
            is_video: true,
            codec: "h264".into(),
            width: Some(1280),
            height: Some(720),
            sample_rate: None,
            channels: None,
            language: None,
            supported: true,
        };
        let audio = PlayerTrackInfo {
            index: 2,
            is_video: false,
            codec: "aac".into(),
            width: None,
            height: None,
            sample_rate: Some(48_000),
            channels: Some(2),
            language: Some("zho".into()),
            supported: true,
        };
        st.apply_player_event(&PlayerEvent::Tracks {
            video_tracks: vec![video.clone()],
            audio_tracks: vec![audio.clone()],
            active_video: Some(0),
            active_audio: Some(2),
            generation: 1,
        });
        assert_eq!(st.video_tracks.len(), 1);
        assert_eq!(st.audio_tracks.len(), 1);
        assert_eq!(st.active_video_track, Some(0));
        assert_eq!(st.active_audio_track, Some(2));

        assert_eq!(format_track_label(&video, "不支援"), "#0 · H264 · 1280×720");
        assert_eq!(
            format_track_label(&audio, "不支援"),
            "#2 · AAC · 48.0 kHz · 立體聲 (2)"
        );

        st.toggle_track_menu(TrackMenu::Audio);
        assert_eq!(st.open_track_menu, TrackMenu::Audio);
        st.toggle_track_menu(TrackMenu::Video);
        assert_eq!(st.open_track_menu, TrackMenu::Video);
        st.toggle_track_menu(TrackMenu::Video);
        assert_eq!(st.open_track_menu, TrackMenu::None);

        // Verify EN_US track formatting and live error re-localization on toggle_locale.
        assert_eq!(
            format_track_label_for(Locale::EnUs, &audio, "Unsupported"),
            "#2 · AAC · 48.0 kHz · Stereo (2)"
        );
        st.apply_player_event(&PlayerEvent::Error {
            message: "end of stream".into(),
            generation: 1,
        });
        assert!(st.error_message.as_deref().unwrap().contains("損毀"));
        assert_eq!(st.toggle_locale(), Locale::EnUs);
        assert!(st.error_message.as_deref().unwrap().contains("corrupted"));
        assert_eq!(st.toggle_locale(), Locale::ZhTw);
        assert!(st.error_message.as_deref().unwrap().contains("損毀"));
    }

    #[test]
    fn command_errors_preserve_control_state_and_worker_replies_confirm_updates() {
        let mut st = PlaybackUiState::new();
        st.status = PlaybackStatus::Playing;
        st.position = Duration::from_secs(3);
        st.active_audio_track = Some(2);
        st.active_video_track = Some(0);
        st.playback_rate = 1.0;

        // Failed command (CommandQueueFull) surfaces localized warning and does NOT mutate state.
        st.report_command_error(&PlayerError::CommandQueueFull);
        assert!(st
            .warning_message
            .as_deref()
            .is_some_and(|w| w.contains("佇列已滿")));
        assert_eq!(st.active_audio_track, Some(2));
        assert_eq!(st.position, Duration::from_secs(3));
        assert!((st.playback_rate - 1.0).abs() < 1e-6);

        // Switching locale re-localizes the command error banner.
        st.toggle_locale();
        assert!(st
            .warning_message
            .as_deref()
            .is_some_and(|w| w.contains("command queue is full")));

        // Queued rate / volume changes stay pending until worker replies with Snapshot.
        let next_rate = st.next_cycle_rate();
        assert!((next_rate - 1.25).abs() < 1e-6);
        st.queue_playback_rate(next_rate);
        assert!(
            (st.playback_rate - 1.0).abs() < 1e-6,
            "rate must not change before worker reply"
        );
        st.apply_player_event(&PlayerEvent::Snapshot(PlayerSnapshot {
            playing: true,
            position: Duration::from_secs(3),
            duration: Duration::from_secs(10),
            volume: 0.8,
            generation: 1,
            status: "rate".into(),
        }));
        assert!((st.playback_rate - 1.25).abs() < 1e-6);

        let mute_intent = st.preview_toggle_mute();
        assert!(mute_intent.muted);
        st.queue_volume_intent(mute_intent);
        assert!(!st.muted, "mute must not change before worker reply");
        st.apply_player_event(&PlayerEvent::Snapshot(PlayerSnapshot {
            playing: true,
            position: Duration::from_secs(3),
            duration: Duration::from_secs(10),
            volume: 0.0,
            generation: 1,
            status: "volume".into(),
        }));
        assert!(st.muted);

        // Stale-generation VideoFrame applied after newer SeekCompleted/Snapshot must NOT
        // overwrite confirmed position or status.
        st.apply_player_event(&PlayerEvent::SeekCompleted {
            position: Duration::from_secs(7),
            generation: 2,
        });
        st.apply_player_event(&PlayerEvent::Snapshot(PlayerSnapshot {
            playing: false,
            position: Duration::from_secs(7),
            duration: Duration::from_secs(10),
            volume: 0.25,
            generation: 3,
            status: "volume".into(),
        }));
        assert_eq!(st.status, PlaybackStatus::Paused);
        assert_eq!(st.position, Duration::from_secs(7));
        assert!(!st.is_fresh_generation(1));
        assert!(st.is_fresh_generation(3));

        st.apply_player_event(&PlayerEvent::VideoFrame {
            width: 1280,
            height: 720,
            rgba: Arc::new(vec![0; 4]),
            pts: Duration::from_millis(1875),
            generation: 1,
        });
        assert_eq!(
            st.position,
            Duration::from_secs(7),
            "stale pre-seek VideoFrame must not revert confirmed seek position"
        );
        assert_eq!(st.status, PlaybackStatus::Paused);

        // Fresh-generation paused preview frame updates resolution and stays Paused.
        st.apply_player_event(&PlayerEvent::VideoFrame {
            width: 640,
            height: 360,
            rgba: Arc::new(vec![0; 4]),
            pts: Duration::from_secs(7),
            generation: 3,
        });
        assert_eq!(st.video_resolution, Some((640, 360)));
        assert_eq!(st.position, Duration::from_secs(7));
        assert_eq!(st.status, PlaybackStatus::Paused);

        // VideoFrame applied after Ended in the same poll batch must not clobber Ended position.
        st.duration = Duration::from_secs(10);
        st.apply_player_event(&PlayerEvent::Ended { generation: 3 });
        assert_eq!(st.status, PlaybackStatus::Ended);
        assert_eq!(st.position, Duration::from_secs(10));
        st.apply_player_event(&PlayerEvent::VideoFrame {
            width: 640,
            height: 360,
            rgba: Arc::new(vec![0; 4]),
            pts: Duration::from_secs(9),
            generation: 3,
        });
        assert_eq!(st.status, PlaybackStatus::Ended);
        assert_eq!(st.position, Duration::from_secs(10));
    }

    #[test]
    fn ab_loop_cycles_and_triggers_when_past_point_b() {
        let mut ab = AbLoopState::default();
        assert!(!ab.is_active());
        assert_eq!(ab.should_loop_at(Duration::from_secs(5)), None);

        ab.cycle_at(Duration::from_secs(4));
        assert_eq!(ab.point_a, Some(Duration::from_secs(4)));
        assert_eq!(ab.point_b, None);
        assert!(!ab.is_active());

        ab.cycle_at(Duration::from_secs(9));
        assert_eq!(ab.point_a, Some(Duration::from_secs(4)));
        assert_eq!(ab.point_b, Some(Duration::from_secs(9)));
        assert!(ab.is_active());
        assert_eq!(ab.should_loop_at(Duration::from_secs(8)), None);
        assert_eq!(
            ab.should_loop_at(Duration::from_secs(9)),
            Some(Duration::from_secs(4))
        );
        assert_eq!(
            ab.should_loop_at(Duration::from_secs(10)),
            Some(Duration::from_secs(4))
        );

        ab.cycle_at(Duration::from_secs(10));
        assert_eq!(ab.point_a, None);
        assert_eq!(ab.point_b, None);
        assert!(!ab.is_active());

        // Setting B before A normalizes A < B.
        ab.cycle_at(Duration::from_secs(12));
        ab.cycle_at(Duration::from_secs(3));
        assert_eq!(ab.point_a, Some(Duration::from_secs(3)));
        assert_eq!(ab.point_b, Some(Duration::from_secs(12)));
        assert!(ab.is_active());

        let mut st = PlaybackUiState::new();
        st.ab_loop = ab;
        st.position = Duration::from_secs(12);
        assert_eq!(st.check_ab_loop(), Some(Duration::from_secs(3)));
    }

    #[test]
    fn repeat_modes_and_shuffle_control_ended_event_outcome() {
        let mut st = PlaybackUiState::new();
        st.playlist
            .add_paths([PathBuf::from("a.mp4"), PathBuf::from("b.mp4")]);
        st.playlist.select(1); // last track

        // Repeat::Off without shuffle -> None at last track.
        st.repeat_mode = RepeatMode::Off;
        st.shuffle = false;
        assert_eq!(
            st.apply_player_event(&PlayerEvent::Ended { generation: 1 }),
            EventOutcome::None
        );

        // Repeat::Off with shuffle and >1 tracks -> AutoAdvanceNext.
        st.shuffle = true;
        assert_eq!(
            st.apply_player_event(&PlayerEvent::Ended { generation: 2 }),
            EventOutcome::AutoAdvanceNext
        );

        // Repeat::All -> AutoAdvanceNext even on last track without shuffle.
        st.shuffle = false;
        st.repeat_mode = RepeatMode::All;
        assert_eq!(
            st.apply_player_event(&PlayerEvent::Ended { generation: 3 }),
            EventOutcome::AutoAdvanceNext
        );

        // Repeat::One -> ReplayCurrent.
        st.repeat_mode = RepeatMode::One;
        assert_eq!(
            st.apply_player_event(&PlayerEvent::Ended { generation: 4 }),
            EventOutcome::ReplayCurrent
        );
    }

    #[test]
    fn osd_expires_and_decoder_info_and_subtitles_update_cleanly() {
        let mut st = PlaybackUiState::new();
        st.set_osd("Volume: 85%".to_string());
        assert_eq!(st.osd_message.as_deref(), Some("Volume: 85%"));
        assert!(!st.expire_osd());

        // Force past deadline to test expiration deterministically without sleeping.
        st.osd_expires_at = Some(Instant::now() - Duration::from_millis(10));
        assert!(st.expire_osd());
        assert!(st.osd_message.is_none());
        assert!(st.osd_expires_at.is_none());
        assert!(!st.expire_osd());

        // DecoderInfo event stores demuxer & decoder summary.
        st.apply_player_event(&PlayerEvent::DecoderInfo {
            demuxer: "rsmpeg-format (mp4)".to_string(),
            video_decoder: Some("OpenH264 (H.264)".to_string()),
            audio_decoder: Some("Symphonia (AAC)".to_string()),
            generation: 1,
        });
        assert_eq!(
            st.decoder_info,
            Some(DecoderSummary {
                demuxer: "rsmpeg-format (mp4)".to_string(),
                video_decoder: Some("OpenH264 (H.264)".to_string()),
                audio_decoder: Some("Symphonia (AAC)".to_string()),
            })
        );

        // Subtitle track lookup respects enabled toggle and offset_ms.
        let track = rsmpeg::codec::parse_srt("1\n00:00:02,000 --> 00:00:04,000\nSubtitle line\n")
            .expect("valid SRT");
        st.subtitle_track = Some(track);
        st.position = Duration::from_millis(2500);
        assert_eq!(st.active_subtitle_text().as_deref(), Some("Subtitle line"));

        st.subtitle_offset_ms = 1000; // delayed by 1s -> now [3.0s, 5.0s)
        assert_eq!(st.active_subtitle_text(), None);
        st.position = Duration::from_millis(3200);
        assert_eq!(st.active_subtitle_text().as_deref(), Some("Subtitle line"));

        st.subtitles_enabled = false;
        assert_eq!(st.active_subtitle_text(), None);

        // User preferences persist across begin_loading, while transient per-file state clears.
        st.repeat_mode = RepeatMode::All;
        st.shuffle = true;
        st.aspect_mode = AspectMode::Cover;
        st.video_transform.rotate_cw();
        st.subtitle_size = SubtitleSize::Large;
        st.show_remaining_time = true;
        st.ab_loop.cycle_at(Duration::from_secs(1));
        st.begin_loading();
        assert!(st.decoder_info.is_none());
        assert!(st.subtitle_track.is_none());
        assert!(!st.ab_loop.is_active());
        assert_eq!(st.ab_loop.point_a, None);
        assert_eq!(st.repeat_mode, RepeatMode::All);
        assert!(st.shuffle);
        assert_eq!(st.aspect_mode, AspectMode::Cover);
        assert_eq!(st.video_transform.rotation_deg, 90);
        assert_eq!(st.subtitle_size, SubtitleSize::Large);
        assert!(st.show_remaining_time);
    }

    #[test]
    fn aspect_and_subtitle_size_cycle_and_sidecar_detection() {
        assert_eq!(AspectMode::Contain.cycle(), AspectMode::Cover);
        assert_eq!(AspectMode::Cover.cycle(), AspectMode::Fill);
        assert_eq!(AspectMode::Fill.cycle(), AspectMode::Contain);

        assert_eq!(SubtitleSize::Small.cycle(), SubtitleSize::Medium);
        assert_eq!(SubtitleSize::Medium.cycle(), SubtitleSize::Large);
        assert_eq!(SubtitleSize::Large.cycle(), SubtitleSize::Small);
        assert_eq!(SubtitleSize::Small.font_px(), 15.0);
        assert_eq!(SubtitleSize::Medium.font_px(), 19.0);
        assert_eq!(SubtitleSize::Large.font_px(), 24.0);

        let dir = std::env::temp_dir().join("rsmpeg_gui_sidecar_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let media = dir.join("episode.mp4");
        let vtt = dir.join("episode.vtt");
        let srt = dir.join("episode.srt");
        std::fs::write(&media, b"mp4").unwrap();
        std::fs::write(&vtt, b"WEBVTT\n").unwrap();

        assert_eq!(
            PlaybackUiState::find_sidecar_subtitle(&media),
            Some(vtt.clone())
        );
        std::fs::write(&srt, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();
        assert_eq!(
            PlaybackUiState::find_sidecar_subtitle(&media),
            Some(srt.clone())
        );

        let (dropped_media, dropped_sub) = expand_dropped_items(vec![media.clone(), vtt.clone()]);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(dropped_media, vec![media]);
        assert_eq!(dropped_sub, Some(vtt));
    }
}
