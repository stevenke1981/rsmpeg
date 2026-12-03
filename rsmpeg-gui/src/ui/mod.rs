//! Main GPUI view hosting the `rsmpeg-player` session, polling loop, and UI composition.

pub mod controls;
pub mod overlays;
pub mod panels;
pub mod stage;
pub mod theme;

use std::cell::Cell;
use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    canvas, div, prelude::*, px, AnyElement, Bounds, Context, CursorStyle, ElementInputHandler,
    EntityInputHandler, ExternalPaths, FocusHandle, Focusable, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point,
    Render, RenderImage, ScrollDelta, ScrollWheelEvent, Styled, Task, UTF16Selection, Window,
};
use rsmpeg_player::{Player, PlayerEvent};

use crate::format_time::{format_duration, format_rate, format_volume_percent};
use crate::i18n::{strings, Locale, UiStrings};
use crate::media_info::probe_file;
use crate::playlist::{RemoveOutcome, RepeatMode, MEDIA_EXTENSIONS, SUBTITLE_EXTENSIONS};
use crate::playlist_io::{
    collect_media_recursive, is_playlist_extension, load_playlist_file, save_playlist_file,
};
use crate::session::{
    apply_settings, locale_from_str, store_preferences, POSITION_SAVE_INTERVAL_SECS,
    SETTINGS_SAVE_DEBOUNCE_SECS,
};
use crate::settings::{unix_now, Settings};
use crate::shortcuts::{
    map_key_to_action, KeyInput, ShortcutAction, SEEK_FINE_STEP_SECS, SEEK_LONG_STEP_SECS,
    SEEK_STEP_SECS, VOLUME_STEP,
};
use crate::state::{
    chrome_visible, clamp_menu_position, expand_dropped_items, fraction_from_pointer,
    frame_back_target, AspectMode, EventOutcome, PlaybackStatus, PlaybackUiState, SidePanel,
    SubtitleSize, TrackMenu,
};
use crate::stats::PlaybackStats;
use crate::text_input::{self, backspace, replace_and_mark, replace_text};
use crate::timecode::{is_timecode_char, parse_time_target, resolve_time_target, MAX_TIMECODE_LEN};
use crate::video::{
    build_render_image_transformed, clamp_zoom, save_screenshot_png, ForcedAspect, ZOOM_MIN,
    ZOOM_STEP,
};

/// Fallback poll cadence. On Windows gpui timers use WinRT `ThreadPoolTimer`, which is bound
/// to the ~15.6 ms system tick, so this effectively fires every ~31 ms; frame pickup during
/// playback is therefore driven by vsync (`Window::on_next_frame`) instead, and this timer only
/// services paused/idle states and minimised windows.
const POLL_INTERVAL: Duration = Duration::from_millis(16);
const AB_LOOP_COOLDOWN: Duration = Duration::from_millis(250);
/// Height of the top bar in logical pixels.
const TOP_BAR_HEIGHT: f32 = 44.0;
/// Folder scan limits for opened / dropped directories.
const FOLDER_SCAN_DEPTH: usize = 4;
const FOLDER_SCAN_MAX_FILES: usize = 2000;
/// Maximum length of the playlist search text.
const PLAYLIST_FILTER_MAX_LEN: usize = 64;
/// Context menu geometry used for clamping inside the window.
pub(crate) const CONTEXT_MENU_WIDTH: f32 = 230.0;
pub(crate) const CONTEXT_MENU_ITEM_HEIGHT: f32 = 27.0;
pub(crate) const CONTEXT_MENU_ITEMS: usize = 14;

/// Expand dropped/opened paths: folders are scanned recursively, `.m3u/.m3u8` files are
/// loaded, everything else goes through the regular media/subtitle split.
/// Performs disk I/O: call from a background task.
pub(crate) fn expand_media_inputs(paths: Vec<PathBuf>) -> (Vec<PathBuf>, Option<PathBuf>) {
    let mut media = Vec::new();
    let mut rest = Vec::new();
    for p in paths {
        if p.is_dir() {
            media.extend(collect_media_recursive(
                &p,
                FOLDER_SCAN_DEPTH,
                FOLDER_SCAN_MAX_FILES,
            ));
        } else if is_playlist_extension(&p) {
            media.extend(load_playlist_file(&p).unwrap_or_default());
        } else {
            rest.push(p);
        }
    }
    let (more, subtitle) = expand_dropped_items(rest);
    media.extend(more);
    (media, subtitle)
}

pub(crate) fn forced_aspect_label(s: &UiStrings, forced: ForcedAspect) -> &'static str {
    match forced {
        ForcedAspect::Auto => s.forced_aspect_auto,
        other => other.label(),
    }
}

pub(crate) fn repeat_mode_label(s: &UiStrings, mode: RepeatMode) -> &'static str {
    match mode {
        RepeatMode::Off => s.repeat_off,
        RepeatMode::All => s.repeat_all,
        RepeatMode::One => s.repeat_one,
    }
}

pub(crate) fn aspect_mode_label(s: &UiStrings, mode: AspectMode) -> &'static str {
    match mode {
        AspectMode::Contain => s.aspect_contain,
        AspectMode::Cover => s.aspect_cover,
        AspectMode::Fill => s.aspect_fill,
    }
}

pub(crate) fn subtitle_size_label(s: &UiStrings, size: SubtitleSize) -> &'static str {
    match size {
        SubtitleSize::Small => s.subtitle_size_small,
        SubtitleSize::Medium => s.subtitle_size_medium,
        SubtitleSize::Large => s.subtitle_size_large,
    }
}

/// Picture adjustment targeted by the tools popover steppers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PictureAdjust {
    Saturation,
    Hue,
    Gamma,
}

/// Recent entries whose files no longer exist (performs one `stat` per entry).
fn missing_recent_paths(settings: &Settings) -> HashSet<PathBuf> {
    settings
        .recent
        .iter()
        .filter(|e| !e.path.exists())
        .map(|e| e.path.clone())
        .collect()
}

/// Root GPUI view for `rsmpeg-gui`.
pub struct PlayerView {
    pub(crate) state: PlaybackUiState,
    focus_handle: FocusHandle,
    player: Option<Player>,
    current_frame: Option<Arc<RenderImage>>,
    last_raw_frame: Option<(usize, usize, Arc<Vec<u8>>)>,
    ab_loop_last_jump: Option<Instant>,
    /// Incremented on each file load so stale background probes/subtitles are ignored.
    load_nonce: u64,
    _poll_task: Task<()>,
    probe_task: Option<Task<()>>,
    subtitle_task: Option<Task<()>>,
    screenshot_task: Option<Task<()>>,
    dialog_task: Option<Task<()>>,
    seek_track_bounds: Rc<Cell<Bounds<Pixels>>>,
    volume_track_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub(crate) stage_bounds: Rc<Cell<Bounds<Pixels>>>,
    dragging_volume: bool,
    pub(crate) settings: Settings,
    settings_dirty: bool,
    last_settings_save: Instant,
    last_position_save: Instant,
    current_media: Option<PathBuf>,
    pub(crate) recent_missing: HashSet<PathBuf>,
    epoch: Instant,
    last_activity: Duration,
    pub(crate) stats: PlaybackStats,
    _quit_subscription: gpui::Subscription,
    /// Locale written to settings (a `--lang` override only affects the session).
    persisted_locale: Locale,
    /// A vsync-driven `on_next_frame` poll is pending.
    frame_driver_armed: bool,
}

impl Focusable for PlayerView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for PlayerView {
    fn drop(&mut self) {
        self.save_settings_blocking();
        if let Some(mut p) = self.player.take() {
            let _ = p.shutdown();
        }
    }
}

impl PlayerView {
    pub fn new(
        initial_files: Vec<PathBuf>,
        initial_locale: Locale,
        settings: Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window);

        let poll_task = cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(POLL_INTERVAL).await;
            let res = this.update_in(cx, |view, window, cx| {
                view.poll_player(window, cx);
            });
            if res.is_err() {
                break;
            }
        });

        let mut state = PlaybackUiState::new();
        apply_settings(&settings, &mut state);
        state.set_locale(initial_locale);
        let recent_missing = missing_recent_paths(&settings);
        let persisted_locale = locale_from_str(&settings.locale);
        let now = Instant::now();
        // Final save when the application quits (Drop also saves as a fallback).
        let quit_subscription = cx.on_app_quit(|view: &mut Self, _cx| {
            view.save_settings_blocking();
            async {}
        });

        let mut view = Self {
            state,
            focus_handle,
            player: None,
            current_frame: None,
            last_raw_frame: None,
            ab_loop_last_jump: None,
            load_nonce: 0,
            _poll_task: poll_task,
            probe_task: None,
            subtitle_task: None,
            screenshot_task: None,
            dialog_task: None,
            seek_track_bounds: Rc::new(Cell::new(Bounds::default())),
            volume_track_bounds: Rc::new(Cell::new(Bounds::default())),
            stage_bounds: Rc::new(Cell::new(Bounds::default())),
            dragging_volume: false,
            settings,
            settings_dirty: false,
            last_settings_save: now,
            last_position_save: now,
            current_media: None,
            recent_missing,
            epoch: now,
            last_activity: Duration::ZERO,
            stats: PlaybackStats::new(),
            _quit_subscription: quit_subscription,
            persisted_locale,
            frame_driver_armed: false,
        };

        if !initial_files.is_empty() {
            let (media, subtitle) = expand_media_inputs(initial_files);
            if !media.is_empty() {
                view.enqueue_and_play(media, true, window, cx);
            }
            if let Some(sub) = subtitle {
                view.load_subtitle_path(sub, window, cx);
            }
        }

        view
    }

    pub(crate) fn strings(&self) -> &'static UiStrings {
        strings(self.state.locale)
    }

    /// Record user activity (mouse move / key press) for fullscreen chrome auto-hide.
    pub(crate) fn note_activity(&mut self, cx: &mut Context<Self>) {
        self.last_activity = self.epoch.elapsed();
        if self.state.chrome_hidden {
            self.state.chrome_hidden = false;
            cx.notify();
        }
    }

    /// Store the current file's playback position in the recent list (in memory).
    fn persist_position(&mut self) {
        if let Some(path) = self.current_media.clone() {
            if !self.state.position.is_zero() {
                self.settings
                    .update_position(&path, self.state.position, self.state.duration);
                self.settings_dirty = true;
            }
        }
        self.last_position_save = Instant::now();
    }

    /// Persist position + preferences synchronously (quit / drop only).
    fn save_settings_blocking(&mut self) {
        self.persist_position();
        store_preferences(&self.state, self.persisted_locale, &mut self.settings);
        let _ = self.settings.save();
        self.settings_dirty = false;
    }

    /// Write settings to disk on a background thread.
    fn save_settings_background(&mut self, cx: &mut Context<Self>) {
        store_preferences(&self.state, self.persisted_locale, &mut self.settings);
        let snapshot = self.settings.clone();
        cx.background_executor()
            .spawn(async move {
                let _ = snapshot.save();
            })
            .detach();
        self.settings_dirty = false;
        self.last_settings_save = Instant::now();
    }

    pub(crate) fn toggle_resume_playback(&mut self, cx: &mut Context<Self>) {
        self.state.resume_enabled = !self.state.resume_enabled;
        self.settings.resume_playback = self.state.resume_enabled;
        self.settings_dirty = true;
        let s = self.strings();
        let state_txt = if self.state.resume_enabled {
            s.subtitle_on
        } else {
            s.subtitle_off
        };
        self.state
            .set_osd(format!("{}: {state_txt}", s.resume_toggle));
        cx.notify();
    }

    pub(crate) fn clear_recent_files(&mut self, cx: &mut Context<Self>) {
        self.settings.clear_recent();
        self.recent_missing.clear();
        self.settings_dirty = true;
        cx.notify();
    }

    pub(crate) fn open_recent(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !path.exists() {
            self.recent_missing.insert(path);
            cx.notify();
            return;
        }
        self.enqueue_and_play(vec![path], true, window, cx);
    }

    pub(crate) fn open_context_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let viewport = window.viewport_size();
        // Items + group separators + p_1 padding (2 x 4 px) + 1 px border on both sides.
        let menu_h = CONTEXT_MENU_ITEM_HEIGHT * CONTEXT_MENU_ITEMS as f32
            + overlays::CONTEXT_MENU_SEPARATOR_HEIGHT
                * overlays::CONTEXT_MENU_SEPARATORS.len() as f32
            + 10.0;
        let pos = clamp_menu_position(
            f32::from(position.x),
            f32::from(position.y),
            CONTEXT_MENU_WIDTH,
            menu_h,
            f32::from(viewport.width),
            f32::from(viewport.height),
        );
        self.state.open_track_menu = TrackMenu::None;
        self.state.context_menu = Some(pos);
        self.note_activity(cx);
        cx.notify();
    }

    pub(crate) fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.state.context_menu.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn open_goto_dialog(&mut self, cx: &mut Context<Self>) {
        self.state.context_menu = None;
        self.state.open_track_menu = TrackMenu::None;
        self.state.playlist_filter_focused = false;
        self.state.goto_input = Some(String::new());
        self.state.text_marked = None;
        cx.notify();
    }

    pub(crate) fn close_goto_dialog(&mut self, cx: &mut Context<Self>) {
        self.state.text_marked = None;
        if self.state.goto_input.take().is_some() {
            cx.notify();
        }
    }

    fn submit_goto(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.state.goto_input.clone() else {
            return;
        };
        let Some(target) = parse_time_target(&input) else {
            // Keep the dialog open; the preview line already shows the invalid hint.
            cx.notify();
            return;
        };
        let pos = resolve_time_target(target, self.state.duration);
        self.state.goto_input = None;
        self.state.set_osd(format!(
            "{} / {}",
            format_duration(pos),
            format_duration(self.state.duration)
        ));
        self.seek_to_mode(pos, true, window, cx);
        cx.notify();
    }

    pub(crate) fn focus_playlist_filter(&mut self, cx: &mut Context<Self>) {
        self.state.playlist_filter_focused = true;
        self.state.text_marked = None;
        cx.notify();
    }

    pub(crate) fn clear_playlist_filter(&mut self, cx: &mut Context<Self>) {
        self.state.playlist_filter.clear();
        self.state.playlist_filter_focused = false;
        self.state.text_marked = None;
        cx.notify();
    }

    /// Run `f` on the active text field (buffer, composing range, char filter, max chars).
    fn with_active_field<R>(
        &mut self,
        f: impl FnOnce(&mut String, &mut Option<Range<usize>>, fn(char) -> bool, usize) -> R,
    ) -> Option<R> {
        let st = &mut self.state;
        if let Some(buf) = st.goto_input.as_mut() {
            return Some(f(
                buf,
                &mut st.text_marked,
                is_timecode_char,
                MAX_TIMECODE_LEN,
            ));
        }
        if st.playlist_filter_focused {
            return Some(f(
                &mut st.playlist_filter,
                &mut st.text_marked,
                accept_search_char,
                PLAYLIST_FILTER_MAX_LEN,
            ));
        }
        None
    }

    fn active_field_text(&self) -> Option<&str> {
        if let Some(buf) = self.state.goto_input.as_deref() {
            return Some(buf);
        }
        self.state
            .playlist_filter_focused
            .then_some(self.state.playlist_filter.as_str())
    }

    /// Route a key press to an open text field. Returns `true` when consumed.
    ///
    /// Only control keys (Enter / Esc / Backspace / Ctrl+V) are handled here; printable text
    /// arrives exclusively through the platform input handler ([`EntityInputHandler`]), so
    /// physical typing, IME commits and synthesized Unicode share one insertion path.
    fn handle_text_entry_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.state.has_text_entry_focus() {
            return false;
        }
        let mods = ev.keystroke.modifiers;
        let key = ev.keystroke.key.to_ascii_lowercase();
        if (mods.control || mods.platform) && key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                self.with_active_field(|buf, marked, accept, max| {
                    replace_text(buf, marked, None, &text, accept, max)
                });
            }
            cx.stop_propagation();
            cx.notify();
            return true;
        }
        if mods.control || mods.alt || mods.platform {
            // Swallow other chords so global shortcuts never fire while typing.
            cx.stop_propagation();
            return true;
        }
        match key.as_str() {
            "enter" | "return" => {
                cx.stop_propagation();
                self.state.text_marked = None;
                if self.state.goto_input.is_some() {
                    self.submit_goto(window, cx);
                } else {
                    self.state.playlist_filter_focused = false;
                    cx.notify();
                }
            }
            "escape" | "esc" => {
                cx.stop_propagation();
                self.state.text_marked = None;
                if self.state.goto_input.is_some() {
                    self.close_goto_dialog(cx);
                } else {
                    self.clear_playlist_filter(cx);
                }
            }
            "backspace" => {
                cx.stop_propagation();
                self.with_active_field(|buf, marked, _, _| backspace(buf, marked));
                cx.notify();
            }
            // Printable keys: leave propagation alone so the platform translates them into
            // character input delivered to the input handler.
            _ => {}
        }
        true
    }

    /// Invisible element that registers the platform input handler while a field is active.
    fn text_input_anchor(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.state.has_text_entry_focus() {
            return None;
        }
        let entity = cx.entity();
        let focus = self.focus_handle.clone();
        Some(
            canvas(
                |_bounds, _window, _cx| {},
                move |bounds, (), window, cx| {
                    window.handle_input(&focus, ElementInputHandler::new(bounds, entity), cx);
                },
            )
            .absolute()
            .size_full()
            .into_any_element(),
        )
    }

    pub(crate) fn toggle_stats(&mut self, cx: &mut Context<Self>) {
        self.state.show_stats = !self.state.show_stats;
        cx.notify();
    }

    pub(crate) fn step_frame_backward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.player.is_none() || !self.state.has_video_frame {
            return;
        }
        if self.state.status == PlaybackStatus::Playing {
            if let Some(p) = self.player.as_mut() {
                if let Err(err) = p.pause() {
                    self.state.report_command_error(&err);
                    cx.notify();
                    return;
                }
            }
        }
        let fps = self
            .state
            .media_info
            .as_ref()
            .and_then(|i| i.primary_video())
            .and_then(|v| v.fps);
        let target = frame_back_target(self.state.position, fps);
        self.state.set_osd(self.strings().step_back_osd.to_string());
        self.seek_to_mode(target, true, window, cx);
    }

    pub(crate) fn cycle_forced_aspect(&mut self, cx: &mut Context<Self>) {
        self.state.forced_aspect = self.state.forced_aspect.next();
        let s = self.strings();
        self.state.set_osd(format!(
            "{}: {}",
            s.forced_aspect_label,
            forced_aspect_label(s, self.state.forced_aspect)
        ));
        cx.notify();
    }

    pub(crate) fn adjust_zoom(&mut self, delta: i32, cx: &mut Context<Self>) {
        self.state.zoom_percent = clamp_zoom(i32::from(self.state.zoom_percent) + delta);
        self.state.set_osd(format!(
            "{}: {}%",
            self.strings().zoom_label,
            self.state.zoom_percent
        ));
        cx.notify();
    }

    pub(crate) fn zoom_step() -> i32 {
        i32::from(ZOOM_STEP)
    }

    pub(crate) fn adjust_picture(
        &mut self,
        kind: PictureAdjust,
        delta: i16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let s = self.strings();
        let vt = &mut self.state.video_transform;
        let msg = match kind {
            PictureAdjust::Saturation => {
                vt.adjust_saturation(delta);
                format!("{}: {}%", s.saturation_label, vt.saturation)
            }
            PictureAdjust::Hue => {
                vt.adjust_hue(delta);
                format!("{}: {:+}°", s.hue_label, vt.hue)
            }
            PictureAdjust::Gamma => {
                vt.adjust_gamma(delta);
                format!("{}: {:.2}", s.gamma_label, f32::from(vt.gamma) / 100.0)
            }
        };
        self.state.set_osd(msg);
        self.refresh_transformed_frame(window, cx);
    }

    /// Save the current playlist as M3U8 via a native save dialog (off the UI thread).
    pub(crate) fn save_playlist_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = self
            .state
            .playlist
            .items()
            .iter()
            .map(|it| it.path.clone())
            .collect();
        if paths.is_empty() {
            return;
        }
        let title = self.strings().playlist_save_dialog_title;
        let filter = self.strings().playlist_file_filter;
        self.dialog_task = Some(cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let target = rfd::FileDialog::new()
                        .set_title(title)
                        .add_filter(filter, &["m3u8", "m3u"])
                        .set_file_name("playlist.m3u8")
                        .save_file()?;
                    Some(save_playlist_file(&target, &paths))
                })
                .await;
            if let Some(res) = res {
                let _ = this.update_in(cx, |view, _window, cx| {
                    let s = view.strings();
                    let msg = match res {
                        Ok(()) => s.playlist_saved.to_string(),
                        Err(err) => format!("{}: {err}", s.playlist_save_failed),
                    };
                    view.state.set_osd(msg);
                    cx.notify();
                });
            }
        }));
    }

    /// Load an M3U/M3U8 playlist via a native open dialog (off the UI thread).
    pub(crate) fn load_playlist_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.strings().playlist_load_dialog_title;
        let filter = self.strings().playlist_file_filter;
        self.dialog_task = Some(cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let picked = rfd::FileDialog::new()
                        .set_title(title)
                        .add_filter(filter, &["m3u8", "m3u"])
                        .pick_file()?;
                    Some(load_playlist_file(&picked))
                })
                .await;
            if let Some(res) = res {
                let _ = this.update_in(cx, |view, window, cx| match res {
                    Ok(paths) if !paths.is_empty() => {
                        view.enqueue_and_play(paths, false, window, cx);
                    }
                    Ok(_) => {
                        view.state
                            .set_osd(view.strings().playlist_load_failed.to_string());
                        cx.notify();
                    }
                    Err(err) => {
                        view.state
                            .set_osd(format!("{}: {err}", view.strings().playlist_load_failed));
                        cx.notify();
                    }
                });
            }
        }));
    }

    pub(crate) fn toggle_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.toggle_locale();
        self.persisted_locale = self.state.locale;
        self.sync_window_title(window);
        cx.notify();
    }

    fn sync_window_title(&self, window: &mut Window) {
        let title = self
            .state
            .playlist
            .current_item()
            .map(|it| format!("{} — {}", it.display_name, self.strings().app_title))
            .unwrap_or_else(|| self.strings().app_title.to_string());
        window.set_window_title(&title);
    }

    pub(crate) fn focus_root(&self, window: &mut Window) {
        self.focus_handle.focus(window);
    }

    pub(crate) fn dismiss_banner(&mut self, is_error: bool, cx: &mut Context<Self>) {
        if is_error {
            self.state.clear_error();
        } else {
            self.state.clear_warning();
        }
        cx.notify();
    }

    pub(crate) fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.toggle_fullscreen();
        self.state.is_fullscreen = window.is_fullscreen();
        cx.notify();
    }

    pub(crate) fn toggle_play_pause(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.state.status {
            PlaybackStatus::Playing | PlaybackStatus::Opening => {
                self.persist_position();
                if let Some(p) = self.player.as_mut() {
                    if let Err(err) = p.pause() {
                        self.state.report_command_error(&err);
                    }
                    cx.notify();
                } else {
                    self.state.status = PlaybackStatus::Paused;
                    cx.notify();
                }
            }
            PlaybackStatus::Paused | PlaybackStatus::Seeking => {
                if let Some(p) = self.player.as_mut() {
                    if let Err(err) = p.play() {
                        self.state.report_command_error(&err);
                    }
                    cx.notify();
                } else if let Some(item) = self.state.playlist.current_item().cloned() {
                    let resume_at = if self.state.position.is_zero() {
                        None
                    } else {
                        Some(self.state.position)
                    };
                    self.load_path(item.path, true, resume_at, window, cx);
                }
            }
            PlaybackStatus::Stopped | PlaybackStatus::Ended | PlaybackStatus::Error => {
                if let Some(item) = self.state.playlist.current_item().cloned() {
                    self.load_path(item.path, true, None, window, cx);
                } else {
                    self.open_file_dialog(window, cx);
                }
            }
            PlaybackStatus::Idle => {
                if let Some(item) = self.state.playlist.current_item().cloned() {
                    self.load_path(item.path, true, None, window, cx);
                } else {
                    self.open_file_dialog(window, cx);
                }
            }
        }
    }

    pub(crate) fn stop_playback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.persist_position();
        self.save_settings_background(cx);
        if let Some(mut p) = self.player.take() {
            let _ = p.stop();
            let _ = p.shutdown();
        }
        if let Some(old_img) = self.current_frame.take() {
            let _ = window.drop_image(old_img);
        }
        self.last_raw_frame = None;
        self.ab_loop_last_jump = None;
        self.state.has_video_frame = false;
        self.state.position = Duration::ZERO;
        self.state.scrubbing = false;
        self.state.scrub_fraction = 0.0;
        self.state.seek_hover_fraction = None;
        self.state.reset_waveform();
        self.state.status = if self.state.playlist.current_item().is_some() {
            PlaybackStatus::Stopped
        } else {
            PlaybackStatus::Idle
        };
        cx.notify();
    }

    pub(crate) fn seek_to(
        &mut self,
        target: Duration,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.seek_to_mode(target, false, window, cx);
    }

    pub(crate) fn seek_to_mode(
        &mut self,
        target: Duration,
        precise: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let clamped = if !self.state.duration.is_zero() {
            target.min(self.state.duration)
        } else {
            target
        };

        if let Some(p) = self.player.as_mut() {
            let res = if precise {
                p.seek_precise(clamped)
            } else {
                p.seek(clamped)
            };
            if let Err(err) = res {
                self.state.report_command_error(&err);
            }
            cx.notify();
        } else if let Some(item) = self.state.playlist.current_item().cloned() {
            let autoplay = self.state.status == PlaybackStatus::Playing;
            self.load_path(item.path, autoplay, Some(clamped), window, cx);
        }
    }

    pub(crate) fn seek_relative_mode(
        &mut self,
        delta_secs: f64,
        precise: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.playlist.current_item().is_none() {
            return;
        }
        let target = self.state.seek_relative_target(delta_secs);
        self.state.set_osd(format!(
            "{} / {}",
            format_duration(target),
            format_duration(self.state.duration)
        ));
        self.seek_to_mode(target, precise, window, cx);
    }

    pub(crate) fn begin_seek_drag(&mut self, mouse_x: Pixels, cx: &mut Context<Self>) {
        if self.state.duration.is_zero() {
            return;
        }
        let bounds = self.seek_track_bounds.get();
        let frac = fraction_from_pointer(
            f32::from(mouse_x),
            f32::from(bounds.origin.x),
            f32::from(bounds.size.width),
        );
        self.state.scrubbing = true;
        self.state.scrub_fraction = frac;
        cx.notify();
    }

    pub(crate) fn update_seek_drag(&mut self, mouse_x: Pixels, cx: &mut Context<Self>) {
        if !self.state.scrubbing {
            return;
        }
        let bounds = self.seek_track_bounds.get();
        let frac = fraction_from_pointer(
            f32::from(mouse_x),
            f32::from(bounds.origin.x),
            f32::from(bounds.size.width),
        );
        self.state.scrub_fraction = frac;
        cx.notify();
    }

    pub(crate) fn finish_seek_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.scrubbing {
            return;
        }
        let target = self.state.displayed_position();
        self.state.scrubbing = false;
        self.seek_to(target, window, cx);
    }

    pub(crate) fn update_seek_hover(&mut self, mouse_x: Pixels, cx: &mut Context<Self>) {
        if self.state.duration.is_zero() {
            if self.state.seek_hover_fraction.take().is_some() {
                cx.notify();
            }
            return;
        }
        let bounds = self.seek_track_bounds.get();
        let frac = fraction_from_pointer(
            f32::from(mouse_x),
            f32::from(bounds.origin.x),
            f32::from(bounds.size.width),
        );
        self.state.seek_hover_fraction = Some(frac);
        cx.notify();
    }

    pub(crate) fn clear_seek_hover(&mut self, cx: &mut Context<Self>) {
        if self.state.seek_hover_fraction.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn begin_volume_drag(&mut self, mouse_x: Pixels, cx: &mut Context<Self>) {
        self.dragging_volume = true;
        self.apply_volume_from_x(mouse_x, cx);
    }

    fn apply_volume_from_x(&mut self, mouse_x: Pixels, cx: &mut Context<Self>) {
        let bounds = self.volume_track_bounds.get();
        let frac = fraction_from_pointer(
            f32::from(mouse_x),
            f32::from(bounds.origin.x),
            f32::from(bounds.size.width),
        );
        let intent = self.state.preview_volume(frac as f32);
        if let Some(p) = self.player.as_mut() {
            match p.set_volume(intent.effective) {
                Ok(()) => self.state.queue_volume_intent(intent),
                Err(err) => self.state.report_command_error(&err),
            }
        } else {
            self.state.apply_volume_intent(intent);
        }
        cx.notify();
    }

    pub(crate) fn adjust_volume(&mut self, delta: f32, cx: &mut Context<Self>) {
        let intent = self.state.preview_adjust_volume(delta);
        let mut ok = true;
        if let Some(p) = self.player.as_mut() {
            match p.set_volume(intent.effective) {
                Ok(()) => self.state.queue_volume_intent(intent),
                Err(err) => {
                    self.state.report_command_error(&err);
                    ok = false;
                }
            }
        } else {
            self.state.apply_volume_intent(intent);
        }
        if ok {
            self.state.set_osd(format!(
                "{}: {}",
                self.strings().volume_osd,
                format_volume_percent(intent.effective)
            ));
        }
        cx.notify();
    }

    pub(crate) fn handle_scroll_wheel(&mut self, ev: &ScrollWheelEvent, cx: &mut Context<Self>) {
        let dy = match ev.delta {
            ScrollDelta::Lines(pt) => pt.y,
            ScrollDelta::Pixels(pt) => f32::from(pt.y) / 20.0,
        };
        if dy.abs() < 0.01 {
            return;
        }
        let step = if dy > 0.0 { VOLUME_STEP } else { -VOLUME_STEP };
        self.adjust_volume(step, cx);
    }

    /// Mouse wheel over the seek bar: seek ±5 s.
    pub(crate) fn handle_seek_wheel(
        &mut self,
        ev: &ScrollWheelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dy = match ev.delta {
            ScrollDelta::Lines(pt) => pt.y,
            ScrollDelta::Pixels(pt) => f32::from(pt.y) / 20.0,
        };
        if dy.abs() < 0.01 || self.state.duration.is_zero() {
            return;
        }
        let step = if dy > 0.0 {
            SEEK_STEP_SECS
        } else {
            -SEEK_STEP_SECS
        };
        self.seek_relative_mode(step, false, window, cx);
    }

    pub(crate) fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        let intent = self.state.preview_toggle_mute();
        let mut ok = true;
        if let Some(p) = self.player.as_mut() {
            match p.set_volume(intent.effective) {
                Ok(()) => self.state.queue_volume_intent(intent),
                Err(err) => {
                    self.state.report_command_error(&err);
                    ok = false;
                }
            }
        } else {
            self.state.apply_volume_intent(intent);
        }
        if ok {
            let msg = if intent.muted {
                self.strings().mute.to_string()
            } else {
                format!(
                    "{}: {}",
                    self.strings().volume_osd,
                    format_volume_percent(intent.effective)
                )
            };
            self.state.set_osd(msg);
        }
        cx.notify();
    }

    fn apply_playback_rate(&mut self, rate: f64, cx: &mut Context<Self>) {
        let mut ok = true;
        if let Some(p) = self.player.as_mut() {
            match p.set_playback_rate(rate) {
                Ok(()) => self.state.queue_playback_rate(rate),
                Err(err) => {
                    self.state.report_command_error(&err);
                    ok = false;
                }
            }
        } else {
            self.state.playback_rate = rate;
        }
        if ok {
            self.state
                .set_osd(format!("{}: {}", self.strings().speed, format_rate(rate)));
        }
        cx.notify();
    }

    pub(crate) fn cycle_playback_rate(&mut self, cx: &mut Context<Self>) {
        let rate = self.state.next_cycle_rate();
        self.apply_playback_rate(rate, cx);
    }

    pub(crate) fn step_playback_rate(&mut self, up: bool, cx: &mut Context<Self>) {
        let rate = if up {
            self.state.next_step_rate_up()
        } else {
            self.state.next_step_rate_down()
        };
        self.apply_playback_rate(rate, cx);
    }

    pub(crate) fn reset_playback_rate(&mut self, cx: &mut Context<Self>) {
        self.apply_playback_rate(1.0, cx);
    }

    pub(crate) fn step_frame_forward(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = self.player.as_mut() {
            match p.step_forward() {
                Ok(()) => {
                    self.state.status = PlaybackStatus::Paused;
                    self.state
                        .set_osd(self.strings().step_frame_osd.to_string());
                }
                Err(err) => self.state.report_command_error(&err),
            }
            cx.notify();
        }
    }

    pub(crate) fn cycle_repeat_mode(&mut self, cx: &mut Context<Self>) {
        self.state.repeat_mode = self.state.repeat_mode.cycle();
        let label = repeat_mode_label(self.strings(), self.state.repeat_mode);
        self.state.set_osd(label.to_string());
        cx.notify();
    }

    pub(crate) fn toggle_shuffle(&mut self, cx: &mut Context<Self>) {
        self.state.shuffle = !self.state.shuffle;
        let label = if self.state.shuffle {
            self.strings().shuffle_on
        } else {
            self.strings().shuffle_off
        };
        self.state.set_osd(label.to_string());
        cx.notify();
    }

    pub(crate) fn cycle_ab_loop(&mut self, cx: &mut Context<Self>) {
        let pos = self.state.displayed_position();
        self.state.ab_loop.cycle_at(pos);
        let s = self.strings();
        let msg = match (self.state.ab_loop.point_a, self.state.ab_loop.point_b) {
            (Some(a), None) => format!("{}: {}", s.ab_loop_set_a, format_duration(a)),
            (Some(a), Some(b)) => format!(
                "{}: {} – {}",
                s.ab_loop_set_b,
                format_duration(a),
                format_duration(b)
            ),
            _ => s.ab_loop_clear.to_string(),
        };
        self.state.set_osd(msg);
        cx.notify();
    }

    pub(crate) fn clear_ab_loop(&mut self, cx: &mut Context<Self>) {
        self.state.ab_loop.clear();
        self.state.set_osd(self.strings().ab_loop_clear.to_string());
        cx.notify();
    }

    pub(crate) fn cycle_aspect_mode(&mut self, cx: &mut Context<Self>) {
        self.state.aspect_mode = self.state.aspect_mode.cycle();
        let s = self.strings();
        self.state.set_osd(format!(
            "{}: {}",
            s.aspect_mode,
            aspect_mode_label(s, self.state.aspect_mode)
        ));
        cx.notify();
    }

    fn refresh_transformed_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((w, h, ref rgba)) = self.last_raw_frame {
            if let Some(next_img) =
                build_render_image_transformed(w, h, rgba, self.state.video_transform)
            {
                if let Some(old_img) = self.current_frame.replace(next_img) {
                    let _ = window.drop_image(old_img);
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn rotate_video(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.video_transform.rotate_cw();
        self.state.set_osd(format!(
            "{}: {}°",
            self.strings().rotate_btn,
            self.state.video_transform.rotation_deg
        ));
        self.refresh_transformed_frame(window, cx);
    }

    pub(crate) fn toggle_mirror(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.video_transform.mirror_horizontal =
            !self.state.video_transform.mirror_horizontal;
        let s = self.strings();
        let state_txt = if self.state.video_transform.mirror_horizontal {
            s.subtitle_on
        } else {
            s.subtitle_off
        };
        self.state.set_osd(format!("{}: {state_txt}", s.mirror_btn));
        self.refresh_transformed_frame(window, cx);
    }

    pub(crate) fn toggle_grayscale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.video_transform.grayscale = !self.state.video_transform.grayscale;
        let s = self.strings();
        let state_txt = if self.state.video_transform.grayscale {
            s.subtitle_on
        } else {
            s.subtitle_off
        };
        self.state
            .set_osd(format!("{}: {state_txt}", s.grayscale_btn));
        self.refresh_transformed_frame(window, cx);
    }

    pub(crate) fn adjust_brightness(
        &mut self,
        delta: i16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.video_transform.adjust_brightness(delta);
        self.state.set_osd(format!(
            "{}: {:+}",
            self.strings().brightness_label,
            self.state.video_transform.brightness
        ));
        self.refresh_transformed_frame(window, cx);
    }

    pub(crate) fn adjust_contrast(
        &mut self,
        delta: i16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.video_transform.adjust_contrast(delta);
        self.state.set_osd(format!(
            "{}: {}%",
            self.strings().contrast_label,
            self.state.video_transform.contrast_pct
        ));
        self.refresh_transformed_frame(window, cx);
    }

    pub(crate) fn reset_video_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.video_transform.reset();
        self.state.zoom_percent = ZOOM_MIN;
        self.state.forced_aspect = ForcedAspect::Auto;
        self.state
            .set_osd(self.strings().reset_filters_btn.to_string());
        self.refresh_transformed_frame(window, cx);
    }

    pub(crate) fn take_screenshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((w, h, rgba)) = self.last_raw_frame.clone() else {
            self.state
                .set_osd(self.strings().screenshot_failed.to_string());
            cx.notify();
            return;
        };

        let secs = self.state.displayed_position().as_secs();
        let mins = secs / 60;
        let rem_secs = secs % 60;
        let timestamp = format!("{mins:02}m{rem_secs:02}s");
        let (dir, stem) = self
            .state
            .playlist
            .current_item()
            .map(|it| {
                let parent = it
                    .path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                let stem = it
                    .path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("rsmpeg")
                    .to_string();
                (parent, stem)
            })
            .unwrap_or_else(|| (PathBuf::from("."), "rsmpeg".to_string()));
        let transform = self.state.video_transform;

        self.screenshot_task = Some(cx.spawn_in(window, async move |this, cx| {
            let (file_name, res) = cx
                .background_executor()
                .spawn(async move {
                    let mut out_path = dir.join(format!("{stem}_{timestamp}.png"));
                    if out_path.exists() {
                        for suffix in 1..=99u32 {
                            let candidate = dir.join(format!("{stem}_{timestamp}_{suffix}.png"));
                            if !candidate.exists() {
                                out_path = candidate;
                                break;
                            }
                        }
                    }
                    let file_name = out_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("screenshot.png")
                        .to_string();
                    let res = save_screenshot_png(&out_path, w, h, &rgba, transform);
                    (file_name, res)
                })
                .await;

            let _ = this.update_in(cx, |view, _window, cx| {
                let msg = match res {
                    Ok(()) => format!("{}: {file_name}", view.strings().screenshot_saved),
                    Err(err) => format!("{}: {err}", view.strings().screenshot_failed),
                };
                view.state.set_osd(msg);
                cx.notify();
            });
        }));
    }

    pub(crate) fn toggle_subtitles(&mut self, cx: &mut Context<Self>) {
        self.state.subtitles_enabled = !self.state.subtitles_enabled;
        let s = self.strings();
        let state_txt = if self.state.subtitles_enabled {
            s.subtitle_on
        } else {
            s.subtitle_off
        };
        self.state
            .set_osd(format!("{}: {state_txt}", s.subtitle_toggle_btn));
        cx.notify();
    }

    pub(crate) fn adjust_subtitle_offset(&mut self, delta_ms: i64, cx: &mut Context<Self>) {
        self.state.subtitle_offset_ms = self
            .state
            .subtitle_offset_ms
            .saturating_add(delta_ms)
            .clamp(-60_000, 60_000);
        self.state.set_osd(format!(
            "{}: {:+} ms",
            self.strings().subtitle_offset_label,
            self.state.subtitle_offset_ms
        ));
        cx.notify();
    }

    pub(crate) fn cycle_subtitle_size(&mut self, cx: &mut Context<Self>) {
        self.state.subtitle_size = self.state.subtitle_size.cycle();
        let s = self.strings();
        self.state.set_osd(format!(
            "{}: {}",
            s.subtitle_size_label,
            subtitle_size_label(s, self.state.subtitle_size)
        ));
        cx.notify();
    }

    pub(crate) fn toggle_remaining_time(&mut self, cx: &mut Context<Self>) {
        self.state.show_remaining_time = !self.state.show_remaining_time;
        cx.notify();
    }

    pub(crate) fn toggle_shortcuts_help(&mut self, cx: &mut Context<Self>) {
        self.state.show_shortcuts_help = !self.state.show_shortcuts_help;
        cx.notify();
    }

    pub(crate) fn close_shortcuts_help(&mut self, cx: &mut Context<Self>) {
        if self.state.show_shortcuts_help {
            self.state.show_shortcuts_help = false;
            cx.notify();
        }
    }

    pub(crate) fn move_playlist_item(&mut self, index: usize, up: bool, cx: &mut Context<Self>) {
        let moved = if up {
            self.state.playlist.move_up(index)
        } else {
            self.state.playlist.move_down(index)
        };
        if moved {
            cx.notify();
        }
    }

    pub(crate) fn play_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.shuffle_seed = self.state.shuffle_seed.wrapping_add(1);
        let manual_repeat = if self.state.repeat_mode == RepeatMode::One {
            RepeatMode::All
        } else {
            self.state.repeat_mode
        };
        if let Some(item) = self
            .state
            .playlist
            .advance_with_mode(manual_repeat, self.state.shuffle, self.state.shuffle_seed)
            .cloned()
        {
            self.load_path(item.path, true, None, window, cx);
        }
    }

    pub(crate) fn play_prev(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(item) = self
            .state
            .playlist
            .step_prev_with_mode(self.state.repeat_mode)
            .cloned()
        {
            self.load_path(item.path, true, None, window, cx);
        }
    }

    pub(crate) fn toggle_panel(&mut self, panel: SidePanel, cx: &mut Context<Self>) {
        self.state.toggle_panel(panel);
        cx.notify();
    }

    pub(crate) fn close_side_panel(&mut self, cx: &mut Context<Self>) {
        self.state.active_panel = SidePanel::None;
        cx.notify();
    }

    pub(crate) fn toggle_track_menu(&mut self, menu: TrackMenu, cx: &mut Context<Self>) {
        self.state.toggle_track_menu(menu);
        cx.notify();
    }

    pub(crate) fn close_track_menu(&mut self, cx: &mut Context<Self>) {
        if self.state.open_track_menu != TrackMenu::None {
            self.state.open_track_menu = TrackMenu::None;
            cx.notify();
        }
    }

    pub(crate) fn select_audio_track(&mut self, index: usize, cx: &mut Context<Self>) {
        self.state.open_track_menu = TrackMenu::None;
        if let Some(p) = self.player.as_mut() {
            if let Err(err) = p.select_audio_track(index) {
                self.state.report_command_error(&err);
            }
        }
        cx.notify();
    }

    pub(crate) fn select_video_track(&mut self, index: usize, cx: &mut Context<Self>) {
        self.state.open_track_menu = TrackMenu::None;
        if let Some(p) = self.player.as_mut() {
            if let Err(err) = p.select_video_track(index) {
                self.state.report_command_error(&err);
            }
        }
        cx.notify();
    }

    pub(crate) fn remove_playlist_item(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.state.playlist.remove(index) {
            RemoveOutcome::ActiveUnchanged => cx.notify(),
            RemoveOutcome::ActiveReplaced(Some(next_path)) => {
                self.load_path(next_path, true, None, window, cx);
            }
            RemoveOutcome::ActiveReplaced(None) => {
                self.reset_to_idle(window, cx);
            }
        }
    }

    pub(crate) fn clear_playlist(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.playlist.clear();
        self.reset_to_idle(window, cx);
    }

    fn reset_to_idle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.persist_position();
        self.current_media = None;
        self.stats.reset();
        self.recent_missing = missing_recent_paths(&self.settings);
        self.save_settings_background(cx);
        if let Some(mut p) = self.player.take() {
            let _ = p.stop();
            let _ = p.shutdown();
        }
        if let Some(old_img) = self.current_frame.take() {
            let _ = window.drop_image(old_img);
        }
        self.last_raw_frame = None;
        self.ab_loop_last_jump = None;
        self.load_nonce = self.load_nonce.wrapping_add(1);
        self.probe_task = None;
        self.subtitle_task = None;
        self.state.status = PlaybackStatus::Idle;
        self.state.position = Duration::ZERO;
        self.state.duration = Duration::ZERO;
        self.state.scrub_fraction = 0.0;
        self.state.seek_hover_fraction = None;
        self.state.has_video_frame = false;
        self.state.video_unsupported = false;
        self.state.video_resolution = None;
        self.state.media_info = None;
        self.state.decoder_info = None;
        self.state.ab_loop.clear();
        self.state.subtitle_track = None;
        self.state.subtitle_name = None;
        self.state.subtitle_offset_ms = 0;
        self.state.open_track_menu = TrackMenu::None;
        self.state.clear_pending_controls();
        self.state.video_tracks.clear();
        self.state.audio_tracks.clear();
        self.state.active_video_track = None;
        self.state.active_audio_track = None;
        self.state.clear_error();
        self.state.clear_warning();
        self.state.is_probing = false;
        self.state.reset_waveform();
        window.set_window_title(self.strings().app_title);
        cx.notify();
    }

    fn handle_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.note_activity(cx);
        if self.handle_text_entry_key(ev, window, cx) {
            return;
        }
        let key_input = KeyInput {
            key: &ev.keystroke.key,
            ctrl: ev.keystroke.modifiers.control,
            alt: ev.keystroke.modifiers.alt,
            shift: ev.keystroke.modifiers.shift,
            meta: ev.keystroke.modifiers.platform,
        };
        let Some(action) = map_key_to_action(key_input) else {
            return;
        };

        match action {
            ShortcutAction::TogglePlayPause => self.toggle_play_pause(window, cx),
            ShortcutAction::SeekBackward => {
                self.seek_relative_mode(-SEEK_STEP_SECS, false, window, cx)
            }
            ShortcutAction::SeekForward => {
                self.seek_relative_mode(SEEK_STEP_SECS, false, window, cx)
            }
            ShortcutAction::SeekBackwardLong => {
                self.seek_relative_mode(-SEEK_LONG_STEP_SECS, false, window, cx)
            }
            ShortcutAction::SeekForwardLong => {
                self.seek_relative_mode(SEEK_LONG_STEP_SECS, false, window, cx)
            }
            ShortcutAction::SeekBackwardFine => {
                self.seek_relative_mode(-SEEK_FINE_STEP_SECS, true, window, cx)
            }
            ShortcutAction::SeekForwardFine => {
                self.seek_relative_mode(SEEK_FINE_STEP_SECS, true, window, cx)
            }
            ShortcutAction::JumpToPercent(pct) => {
                if !self.state.duration.is_zero() {
                    let target = Duration::from_secs_f64(
                        self.state.duration.as_secs_f64() * (f64::from(pct) / 10.0),
                    );
                    self.state.set_osd(format!("{}%", u16::from(pct) * 10));
                    self.seek_to_mode(target, false, window, cx);
                }
            }
            ShortcutAction::VolumeUp => self.adjust_volume(VOLUME_STEP, cx),
            ShortcutAction::VolumeDown => self.adjust_volume(-VOLUME_STEP, cx),
            ShortcutAction::ToggleFullscreen => self.toggle_fullscreen(window, cx),
            ShortcutAction::ExitFullscreen => {
                if self.state.context_menu.is_some() {
                    self.state.context_menu = None;
                    cx.notify();
                } else if self.state.show_shortcuts_help {
                    self.state.show_shortcuts_help = false;
                    cx.notify();
                } else if self.state.open_track_menu != TrackMenu::None {
                    self.state.open_track_menu = TrackMenu::None;
                    cx.notify();
                } else if window.is_fullscreen() {
                    self.toggle_fullscreen(window, cx);
                } else if self.state.active_panel != SidePanel::None {
                    self.state.active_panel = SidePanel::None;
                    cx.notify();
                }
            }
            ShortcutAction::ToggleMute => self.toggle_mute(cx),
            ShortcutAction::OpenFile => self.open_file_dialog(window, cx),
            ShortcutAction::Stop => self.stop_playback(window, cx),
            ShortcutAction::NextTrack => self.play_next(window, cx),
            ShortcutAction::PrevTrack => self.play_prev(window, cx),
            ShortcutAction::ToggleInfoPanel => {
                self.state.toggle_panel(SidePanel::MediaInfo);
                cx.notify();
            }
            ShortcutAction::TogglePlaylistPanel => {
                self.state.toggle_panel(SidePanel::Playlist);
                cx.notify();
            }
            ShortcutAction::ToggleVideoTrackMenu => {
                if !self.state.video_tracks.is_empty() {
                    self.state.toggle_track_menu(TrackMenu::Video);
                    cx.notify();
                }
            }
            ShortcutAction::ToggleAudioTrackMenu => {
                if !self.state.audio_tracks.is_empty() {
                    self.state.toggle_track_menu(TrackMenu::Audio);
                    cx.notify();
                }
            }
            ShortcutAction::ToggleLocale => self.toggle_locale(window, cx),
            ShortcutAction::SpeedDown => self.step_playback_rate(false, cx),
            ShortcutAction::SpeedUp => self.step_playback_rate(true, cx),
            ShortcutAction::ResetSpeed => self.reset_playback_rate(cx),
            ShortcutAction::CycleRepeatMode => self.cycle_repeat_mode(cx),
            ShortcutAction::RotateVideo => self.rotate_video(window, cx),
            ShortcutAction::ToggleShuffle => self.toggle_shuffle(cx),
            ShortcutAction::CycleAbLoop => self.cycle_ab_loop(cx),
            ShortcutAction::StepFrameForward => self.step_frame_forward(cx),
            ShortcutAction::ToggleSubtitles => self.toggle_subtitles(cx),
            ShortcutAction::LoadSubtitle => self.open_subtitle_dialog(window, cx),
            ShortcutAction::CycleAspectMode => self.cycle_aspect_mode(cx),
            ShortcutAction::ToggleToolsMenu => {
                self.state.toggle_track_menu(TrackMenu::Tools);
                cx.notify();
            }
            ShortcutAction::TakeScreenshot => self.take_screenshot(window, cx),
            ShortcutAction::ToggleShortcutsHelp => self.toggle_shortcuts_help(cx),
            ShortcutAction::GoToTime => {
                if self.state.playlist.current_item().is_some() {
                    self.open_goto_dialog(cx);
                }
            }
            ShortcutAction::CycleForcedAspect => self.cycle_forced_aspect(cx),
            ShortcutAction::ZoomIn => self.adjust_zoom(Self::zoom_step(), cx),
            ShortcutAction::ZoomOut => self.adjust_zoom(-Self::zoom_step(), cx),
            ShortcutAction::ToggleStats => self.toggle_stats(cx),
            ShortcutAction::StepFrameBackward => self.step_frame_backward(window, cx),
        }
    }

    /// Open a native multi-file picker off the UI thread and load/enqueue selected files.
    pub fn open_file_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_file_dialog_inner(true, window, cx);
    }

    pub(crate) fn open_file_dialog_inner(
        &mut self,
        play_immediately: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let filter_label = self.strings().media_filter_label;
        let dialog_title = self.strings().open_files_dialog_title;
        let playlist_label = self.strings().playlist_file_filter;

        self.dialog_task = Some(cx.spawn_in(window, async move |this, cx| {
            let picked = cx
                .background_executor()
                .spawn(async move {
                    let picked = rfd::FileDialog::new()
                        .set_title(dialog_title)
                        .add_filter(filter_label, MEDIA_EXTENSIONS)
                        .add_filter(playlist_label, &["m3u8", "m3u"])
                        .pick_files()?;
                    Some(expand_media_inputs(picked))
                })
                .await;

            if let Some((paths, subtitle)) = picked {
                let _ = this.update_in(cx, |view, window, cx| {
                    if !paths.is_empty() {
                        view.enqueue_and_play(paths, play_immediately, window, cx);
                    }
                    if let Some(sub) = subtitle {
                        view.load_subtitle_path(sub, window, cx);
                    }
                });
            }
        }));
    }

    /// Open a native subtitle file picker off the UI thread and parse the chosen `.srt` / `.vtt`.
    pub(crate) fn open_subtitle_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let filter_label = self.strings().subtitle_filter_label;
        let dialog_title = self.strings().subtitle_dialog_title;

        self.dialog_task = Some(cx.spawn_in(window, async move |this, cx| {
            let picked = cx
                .background_executor()
                .spawn(async move {
                    rfd::FileDialog::new()
                        .set_title(dialog_title)
                        .add_filter(filter_label, SUBTITLE_EXTENSIONS)
                        .pick_file()
                })
                .await;

            if let Some(path) = picked {
                let _ = this.update_in(cx, |view, window, cx| {
                    view.load_subtitle_path(path, window, cx);
                });
            }
        }));
    }

    /// Open a native folder picker off the UI thread and queue all supported media inside.
    pub(crate) fn open_folder_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dialog_title = self.strings().folder_dialog_title;

        self.dialog_task = Some(cx.spawn_in(window, async move |this, cx| {
            let expanded = cx
                .background_executor()
                .spawn(async move {
                    rfd::FileDialog::new()
                        .set_title(dialog_title)
                        .pick_folder()
                        .map(|folder| {
                            collect_media_recursive(
                                &folder,
                                FOLDER_SCAN_DEPTH,
                                FOLDER_SCAN_MAX_FILES,
                            )
                        })
                        .unwrap_or_default()
                })
                .await;

            if !expanded.is_empty() {
                let _ = this.update_in(cx, |view, window, cx| {
                    view.enqueue_and_play(expanded, false, window, cx);
                });
            }
        }));
    }

    pub(crate) fn load_subtitle_path(
        &mut self,
        sub_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let nonce = self.load_nonce;
        self.subtitle_task = Some(cx.spawn_in(window, async move |this, cx| {
            let (name, res) = cx
                .background_executor()
                .spawn(async move {
                    let name = sub_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| sub_path.to_string_lossy().into_owned());
                    let res = rsmpeg::codec::parse_subtitle_file(&sub_path);
                    (name, res)
                })
                .await;

            let _ = this.update_in(cx, |view, _window, cx| {
                if view.load_nonce != nonce {
                    return;
                }
                match res {
                    Ok(track) => {
                        view.state.subtitle_track = Some(track);
                        view.state.subtitle_name = Some(name.clone());
                        view.state.subtitles_enabled = true;
                        view.state.subtitle_offset_ms = 0;
                        view.state
                            .set_osd(format!("{}: {name}", view.strings().subtitle_loaded));
                    }
                    Err(err) => {
                        view.state
                            .set_osd(format!("{}: {err}", view.strings().subtitle_failed));
                    }
                }
                cx.notify();
            });
        }));
    }

    /// Handle OS drag-and-drop onto the window (file scanning runs off the UI thread).
    pub(crate) fn handle_external_drop(
        &mut self,
        external: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw_paths = external.paths().to_vec();
        if raw_paths.is_empty() {
            return;
        }
        self.dialog_task = Some(cx.spawn_in(window, async move |this, cx| {
            let (media, subtitle) = cx
                .background_executor()
                .spawn(async move { expand_media_inputs(raw_paths) })
                .await;
            if !media.is_empty() || subtitle.is_some() {
                let _ = this.update_in(cx, |view, window, cx| {
                    if !media.is_empty() {
                        view.enqueue_and_play(media, true, window, cx);
                    }
                    if let Some(sub_path) = subtitle {
                        view.load_subtitle_path(sub_path, window, cx);
                    }
                });
            }
        }));
    }

    /// Add one or more paths to the playlist; optionally start playing the first added track.
    pub(crate) fn enqueue_and_play(
        &mut self,
        paths: Vec<PathBuf>,
        play_immediately: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_idle = self.state.playlist.current_item().is_none();
        if let Some(first_idx) = self.state.playlist.add_paths(paths) {
            if play_immediately || was_idle {
                self.play_index(first_idx, window, cx);
            } else {
                cx.notify();
            }
        }
    }

    /// Select a playlist index and start playback.
    pub(crate) fn play_index(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.state.playlist.select(index).cloned() else {
            return;
        };
        self.load_path(item.path, true, None, window, cx);
    }

    /// Open a media path through `rsmpeg-player` and probe metadata in the background.
    pub(crate) fn load_path(
        &mut self,
        path: PathBuf,
        autoplay: bool,
        initial_seek: Option<Duration>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Remember where the previous file stopped before switching.
        self.persist_position();
        let mut initial_seek = initial_seek;
        let mut resumed_at = None;
        if initial_seek.is_none() && self.state.resume_enabled {
            if let Some(pos) = self.settings.resume_position(&path) {
                initial_seek = Some(pos);
                resumed_at = Some(pos);
            }
        }
        self.settings.record_opened(&path, unix_now());
        self.recent_missing.remove(&path);
        self.save_settings_background(cx);
        self.current_media = Some(path.clone());
        self.stats.reset();
        if let Some(mut prev) = self.player.take() {
            let _ = prev.shutdown();
        }
        if let Some(old_img) = self.current_frame.take() {
            let _ = window.drop_image(old_img);
        }
        self.last_raw_frame = None;
        self.ab_loop_last_jump = None;

        self.load_nonce = self.load_nonce.wrapping_add(1);
        let nonce = self.load_nonce;

        self.state.begin_loading();
        if let Some(pos) = resumed_at {
            self.state.set_osd(format!(
                "{} {}",
                self.strings().resumed_from,
                format_duration(pos)
            ));
        }

        let title = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|name| format!("{name} — {}", self.strings().app_title))
            .unwrap_or_else(|| self.strings().app_title.to_string());
        window.set_window_title(&title);

        let probe_path = path.clone();
        self.probe_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { probe_file(&probe_path) })
                .await;

            let _ = this.update_in(cx, |view, _window, cx| {
                if view.load_nonce != nonce {
                    return;
                }
                view.state.is_probing = false;
                match result {
                    Ok(mut info) => {
                        if view.state.duration.is_zero() && !info.duration.is_zero() {
                            view.state.duration = info.duration;
                        } else {
                            info.update_duration_if_missing(view.state.duration);
                        }
                        view.state.media_info = Some(info);
                    }
                    Err(err) => {
                        if view.state.error_message.is_none() {
                            view.state.warning_message = Some(err);
                        }
                    }
                }
                cx.notify();
            });
        }));

        let sidecar_media = path.clone();
        self.subtitle_task = Some(cx.spawn_in(window, async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let sub_path = PlaybackUiState::find_sidecar_subtitle(&sidecar_media)?;
                    let name = sub_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| sub_path.to_string_lossy().into_owned());
                    Some((name, rsmpeg::codec::parse_subtitle_file(&sub_path)))
                })
                .await;

            if let Some((name, res)) = loaded {
                let _ = this.update_in(cx, |view, _window, cx| {
                    if view.load_nonce != nonce {
                        return;
                    }
                    match res {
                        Ok(track) => {
                            view.state.subtitle_track = Some(track);
                            view.state.subtitle_name = Some(name);
                            cx.notify();
                        }
                        Err(err) => {
                            view.state.warning_message =
                                Some(format!("{}: {err}", view.strings().subtitle_failed));
                            cx.notify();
                        }
                    }
                });
            }
        }));

        match Player::builder()
            .input(&path)
            .prefer_native_pipeline(true)
            .volume(self.state.effective_volume())
            .playback_rate(self.state.playback_rate)
            .autoplay(autoplay)
            .build()
        {
            Ok(mut player) => {
                if let Some(target) = initial_seek {
                    // Precise: resume / go-to targets must not snap to the previous keyframe.
                    if let Err(err) = player.seek_precise(target) {
                        self.state.report_command_error(&err);
                    }
                }
                self.state.status = if autoplay {
                    PlaybackStatus::Opening
                } else {
                    PlaybackStatus::Paused
                };
                self.player = Some(player);
            }
            Err(err) => {
                self.state.status = PlaybackStatus::Error;
                self.state.error_message =
                    Some(format!("{}：{err}", self.strings().error_open_failed));
            }
        }

        self.ensure_frame_driver(window, cx);
        cx.notify();
    }

    /// Poll `rsmpeg-player` without blocking the UI thread and upload the newest RGBA frame.
    fn poll_player(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = self.state.expire_osd();
        let mut should_clear_player = false;
        let mut auto_advance = false;
        let mut replay_current = false;

        let fullscreen_now = window.is_fullscreen();
        if fullscreen_now != self.state.is_fullscreen {
            self.state.is_fullscreen = fullscreen_now;
            self.last_activity = self.epoch.elapsed();
            changed = true;
        }

        let visible = chrome_visible(
            self.epoch.elapsed(),
            self.last_activity,
            self.state.chrome_context(),
        );
        if self.state.chrome_hidden == visible {
            self.state.chrome_hidden = !visible;
            changed = true;
        }

        if self.state.status == PlaybackStatus::Playing
            && self.last_position_save.elapsed() >= Duration::from_secs(POSITION_SAVE_INTERVAL_SECS)
        {
            self.persist_position();
        }
        if self.last_settings_save.elapsed() >= Duration::from_secs(SETTINGS_SAVE_DEBOUNCE_SECS) {
            let prefs_changed =
                store_preferences(&self.state, self.persisted_locale, &mut self.settings);
            if prefs_changed || self.settings_dirty {
                self.save_settings_background(cx);
            } else {
                self.last_settings_save = Instant::now();
            }
        }

        if let Some(player) = self.player.as_mut() {
            let (events, latest_frame) = player.poll_all();

            for ev in &events {
                changed = true;
                match self.state.apply_player_event(ev) {
                    EventOutcome::AutoAdvanceNext => {
                        auto_advance = true;
                        should_clear_player = true;
                    }
                    EventOutcome::ReplayCurrent => {
                        replay_current = true;
                        should_clear_player = true;
                    }
                    EventOutcome::None => {}
                }
                if matches!(ev, PlayerEvent::Ended { .. }) {
                    if let Some(path) = self.current_media.take() {
                        self.settings.mark_finished(&path);
                        self.settings_dirty = true;
                    }
                }
                if matches!(ev, PlayerEvent::Ended { .. } | PlayerEvent::Error { .. }) {
                    should_clear_player = true;
                }
            }

            if let Some(frame_ev) = latest_frame {
                if self.state.is_fresh_generation(frame_ev.generation()) {
                    changed = true;
                    self.state.apply_player_event(&frame_ev);
                    self.stats.record_frame(self.epoch.elapsed());
                    if let PlayerEvent::VideoFrame {
                        width,
                        height,
                        rgba,
                        ..
                    } = frame_ev
                    {
                        if let Some(next_img) = build_render_image_transformed(
                            width,
                            height,
                            &rgba,
                            self.state.video_transform,
                        ) {
                            if let Some(old_img) = self.current_frame.replace(next_img) {
                                let _ = window.drop_image(old_img);
                            }
                        }
                        self.last_raw_frame = Some((width, height, rgba));
                    }
                }
            }
        }

        if should_clear_player {
            if let Some(mut p) = self.player.take() {
                let _ = p.shutdown();
            }
        }

        if replay_current {
            if let Some(item) = self.state.playlist.current_item().cloned() {
                self.load_path(item.path, true, None, window, cx);
                return;
            }
        }

        if auto_advance {
            self.state.shuffle_seed = self.state.shuffle_seed.wrapping_add(1);
            if let Some(item) = self
                .state
                .playlist
                .advance_with_mode(
                    self.state.repeat_mode,
                    self.state.shuffle,
                    self.state.shuffle_seed,
                )
                .cloned()
            {
                self.load_path(item.path, true, None, window, cx);
                return;
            }
        }

        if !self.state.scrubbing && self.state.status == PlaybackStatus::Playing {
            if let Some(target_a) = self.state.check_ab_loop() {
                let cooldown_ok = self
                    .ab_loop_last_jump
                    .is_none_or(|t| t.elapsed() >= AB_LOOP_COOLDOWN);
                if cooldown_ok {
                    self.ab_loop_last_jump = Some(Instant::now());
                    self.seek_to_mode(target_a, true, window, cx);
                    return;
                }
            }
        }

        if changed {
            cx.notify();
        }
        self.ensure_frame_driver(window, cx);
    }

    /// Whether frames should be picked up at display refresh rate.
    fn wants_frame_driver(&self) -> bool {
        self.player.is_some()
            && matches!(
                self.state.status,
                PlaybackStatus::Playing | PlaybackStatus::Opening | PlaybackStatus::Seeking
            )
    }

    /// Arm a one-shot next-frame (vsync) callback that polls the player and re-arms itself
    /// while playback is active. Paused/idle states fall back to the 16 ms timer loop.
    fn ensure_frame_driver(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.frame_driver_armed || !self.wants_frame_driver() {
            return;
        }
        self.frame_driver_armed = true;
        // Weak handle: a pending callback must not keep a closed view alive.
        let weak = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _ = weak.update(cx, |view, cx| {
                view.frame_driver_armed = false;
                // `poll_player` re-arms via `ensure_frame_driver` when still playing.
                view.poll_player(window, cx);
            });
        });
    }

    fn stats_lines(&self) -> Vec<(&'static str, String)> {
        let s = self.strings();
        let now = self.epoch.elapsed();
        let mut lines = Vec::new();
        lines.push((
            s.stats_resolution,
            self.state
                .video_resolution
                .map(|(w, h)| format!("{w}×{h}"))
                .unwrap_or_else(|| "—".to_string()),
        ));
        lines.push((
            s.stats_fps,
            format_fps_line(
                self.stats.rendered_fps(now),
                self.stats.mean_frame_interval_ms(now),
            ),
        ));
        lines.push((s.stats_frames, self.stats.total_frames().to_string()));
        if let Some(dec) = self.state.decoder_info.as_ref() {
            lines.push((s.info_demuxer, dec.demuxer.clone()));
            lines.push((
                s.info_video_decoder,
                dec.video_decoder
                    .clone()
                    .unwrap_or_else(|| s.info_decoder_none.to_string()),
            ));
            lines.push((
                s.info_audio_decoder,
                dec.audio_decoder
                    .clone()
                    .unwrap_or_else(|| s.info_decoder_none.to_string()),
            ));
        }
        lines.push((s.speed, format_rate(self.state.playback_rate)));
        lines.push((
            s.volume,
            format_volume_percent(self.state.effective_volume()),
        ));
        lines.push((
            s.stats_position,
            format!(
                "{} / {}",
                format_duration(self.state.position),
                format_duration(self.state.duration)
            ),
        ));
        lines
    }

    fn status_badge(&self) -> (&'static str, gpui::Rgba) {
        let s = self.strings();
        match self.state.status {
            PlaybackStatus::Idle => (s.status_idle, theme::text_muted()),
            PlaybackStatus::Opening => (s.status_opening, theme::accent()),
            PlaybackStatus::Playing => (s.status_playing, theme::status_playing()),
            PlaybackStatus::Paused => (s.status_paused, theme::status_paused()),
            PlaybackStatus::Seeking => (s.status_seeking, theme::accent()),
            PlaybackStatus::Stopped => (s.status_stopped, theme::text_muted()),
            PlaybackStatus::Ended => (s.status_ended, theme::text_secondary()),
            PlaybackStatus::Error => (s.status_error, theme::error_border()),
        }
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> gpui::Div {
        let s = self.strings();
        let (status_label, status_color) = self.status_badge();
        let track_title = self
            .state
            .playlist
            .current_item()
            .map(|it| it.display_name.clone())
            .unwrap_or_else(|| s.no_file_loaded.to_string());

        let resolution_chip = self.state.video_resolution.map(|(w, h)| format!("{w}×{h}"));
        let decoder_chip = self.state.decoder_info.as_ref().map(|d| {
            d.video_decoder
                .clone()
                .or_else(|| d.audio_decoder.clone())
                .unwrap_or_else(|| d.demuxer.clone())
        });
        let playlist_pos_chip = if self.state.playlist.len() > 1 {
            self.state
                .playlist
                .current_index()
                .map(|i| format!("{} / {}", i + 1, self.state.playlist.len()))
        } else {
            None
        };

        div()
            .flex()
            .flex_none()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(TOP_BAR_HEIGHT))
            .px_4()
            .gap_3()
            .bg(theme::bg_surface())
            .border_b_1()
            .border_color(theme::border_subtle())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2p5()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(theme::accent_soft())
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(theme::accent())
                            .child("rsmpeg"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme::text_primary())
                            .truncate()
                            .child(track_title),
                    )
                    .when_some(resolution_chip, |el, res| {
                        el.child(
                            div()
                                .flex_none()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(theme::bg_elevated())
                                .text_xs()
                                .text_color(theme::text_secondary())
                                .child(res),
                        )
                    })
                    .when_some(decoder_chip, |el, dec| {
                        el.child(
                            div()
                                .flex_none()
                                .max_w(px(180.0))
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(theme::bg_elevated())
                                .font_family(theme::MONO_FONT_FAMILY)
                                .text_xs()
                                .text_color(theme::accent())
                                .truncate()
                                .child(dec),
                        )
                    })
                    .when_some(playlist_pos_chip, |el, pos| {
                        el.child(
                            div()
                                .flex_none()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(theme::bg_elevated())
                                .font_family(theme::MONO_FONT_FAMILY)
                                .text_xs()
                                .text_color(theme::text_secondary())
                                .child(pos),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(theme::bg_elevated())
                            .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(status_color))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::text_secondary())
                                    .child(status_label),
                            ),
                    )
                    .child(
                        div()
                            .id("topbar-info-btn")
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .bg(if self.state.active_panel == SidePanel::MediaInfo {
                                theme::accent_soft()
                            } else {
                                theme::bg_elevated()
                            })
                            .hover(|st| st.bg(theme::bg_hover()))
                            .border_1()
                            .border_color(if self.state.active_panel == SidePanel::MediaInfo {
                                theme::accent()
                            } else {
                                theme::border_subtle()
                            })
                            .text_xs()
                            .text_color(if self.state.active_panel == SidePanel::MediaInfo {
                                theme::accent()
                            } else {
                                theme::text_primary()
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.focus_root(window);
                                this.toggle_panel(SidePanel::MediaInfo, cx);
                            }))
                            .child(s.info_panel_btn),
                    )
                    .child(
                        div()
                            .id("topbar-playlist-btn")
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .bg(if self.state.active_panel == SidePanel::Playlist {
                                theme::accent_soft()
                            } else {
                                theme::bg_elevated()
                            })
                            .hover(|st| st.bg(theme::bg_hover()))
                            .border_1()
                            .border_color(if self.state.active_panel == SidePanel::Playlist {
                                theme::accent()
                            } else {
                                theme::border_subtle()
                            })
                            .text_xs()
                            .text_color(if self.state.active_panel == SidePanel::Playlist {
                                theme::accent()
                            } else {
                                theme::text_primary()
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.focus_root(window);
                                this.toggle_panel(SidePanel::Playlist, cx);
                            }))
                            .child(format!(
                                "{} ({})",
                                s.playlist_panel_btn,
                                self.state.playlist.len()
                            )),
                    )
                    .child(
                        div()
                            .id("topbar-help-btn")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(if self.state.show_shortcuts_help {
                                theme::accent_soft()
                            } else {
                                theme::bg_elevated()
                            })
                            .hover(|st| st.bg(theme::bg_hover()))
                            .border_1()
                            .border_color(if self.state.show_shortcuts_help {
                                theme::accent()
                            } else {
                                theme::border_subtle()
                            })
                            .font_family(theme::MONO_FONT_FAMILY)
                            .text_xs()
                            .text_color(if self.state.show_shortcuts_help {
                                theme::accent()
                            } else {
                                theme::text_secondary()
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.focus_root(window);
                                this.toggle_shortcuts_help(cx);
                            }))
                            .child("?"),
                    )
                    .child(
                        div()
                            .id("topbar-locale-btn")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(theme::bg_elevated())
                            .hover(|st| st.bg(theme::bg_hover()))
                            .border_1()
                            .border_color(theme::border_subtle())
                            .font_family(theme::MONO_FONT_FAMILY)
                            .text_xs()
                            .text_color(theme::text_secondary())
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.focus_root(window);
                                this.toggle_locale(window, cx);
                            }))
                            .child(self.state.locale.short_label()),
                    )
                    .child(
                        div()
                            .id("topbar-open-btn")
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .bg(theme::bg_elevated())
                            .hover(|st| st.bg(theme::bg_hover()))
                            .border_1()
                            .border_color(theme::border_subtle())
                            .text_xs()
                            .text_color(theme::text_primary())
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_file_dialog(window, cx);
                            }))
                            .child(s.open_short_btn),
                    ),
            )
    }
}

impl Render for PlayerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.strings();
        let fullscreen = self.state.is_fullscreen;
        let text_anchor = self.text_input_anchor(cx);
        let (goto_anchor, filter_anchor) = if self.state.goto_input.is_some() {
            (text_anchor, None)
        } else {
            (None, text_anchor)
        };
        let extras = stage::StageExtras {
            recent: &self.settings.recent,
            recent_missing: &self.recent_missing,
            stats_lines: self.state.show_stats.then(|| self.stats_lines()),
            stage_bounds: self.stage_bounds.clone(),
            text_anchor: goto_anchor,
        };
        let stage_el = stage::render_stage(&self.state, self.current_frame.as_ref(), s, extras, cx);
        let context_menu = overlays::render_context_menu(&self.state, s, cx);
        let chrome_hidden = self.state.chrome_hidden;
        let side_panel = panels::render_side_panel(&self.state, s, filter_anchor, cx);
        let track_popover = controls::render_track_menu_popover(&self.state, s, cx);
        // Room between the top bar (44 px) and the popover's bottom anchor (86 px) + margin.
        let tools_max_h = f32::from(window.viewport_size().height) - TOP_BAR_HEIGHT - 86.0 - 8.0;
        let tools_popover = controls::render_tools_popover(&self.state, s, tools_max_h, cx);
        let controls_el = controls::render_controls(
            &self.state,
            self.seek_track_bounds.clone(),
            self.volume_track_bounds.clone(),
            s,
            fullscreen,
            cx,
        );
        let top_bar = self.render_top_bar(cx);
        let main_row = div()
            .flex()
            .flex_row()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(stage_el)
            .when_some(side_panel, |el, panel| el.child(panel));

        let root = div()
            .id("rsmpeg-root")
            .relative()
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .size_full()
            .bg(theme::bg_window())
            .text_color(theme::text_primary())
            .font_family(theme::UI_FONT_FAMILY)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                this.handle_key_down(ev, window, cx);
            }))
            .when(chrome_hidden, |el| el.cursor(CursorStyle::None))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseDownEvent, _window, cx| {
                    this.close_context_menu(cx);
                    if this.state.playlist_filter_focused {
                        this.state.playlist_filter_focused = false;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _window, cx| {
                this.note_activity(cx);
                if this.state.scrubbing {
                    this.update_seek_drag(ev.position.x, cx);
                } else if this.dragging_volume {
                    this.apply_volume_from_x(ev.position.x, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseUpEvent, window, cx| {
                    if this.state.scrubbing {
                        this.finish_seek_drag(window, cx);
                    }
                    this.dragging_volume = false;
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseUpEvent, window, cx| {
                    if this.state.scrubbing {
                        this.finish_seek_drag(window, cx);
                    }
                    this.dragging_volume = false;
                }),
            )
            .drag_over::<ExternalPaths>(|style, _, _, _| {
                style.border_2().border_color(theme::accent())
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.handle_external_drop(paths, window, cx);
            }));

        // Fullscreen: the bars float over the stage so the video rect never changes when they
        // auto-hide. Windowed: classic stacked layout.
        let root = if fullscreen {
            root.child(main_row).when(!chrome_hidden, |el| {
                el.child(
                    div()
                        .id("fs-top-bar")
                        .occlude()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .child(top_bar.bg(theme::surface_overlay())),
                )
                .child(
                    div()
                        .id("fs-controls")
                        .occlude()
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .child(controls_el),
                )
            })
        } else {
            root.child(top_bar).child(main_row).child(controls_el)
        };

        root.when_some(track_popover, |el, popover| el.child(popover))
            .when_some(tools_popover, |el, popover| el.child(popover))
            .when_some(context_menu, |el, menu| el.child(menu))
    }
}

/// Rendered-fps line for the statistics overlay; "—" when no frames arrived in the window.
pub(crate) fn format_fps_line(fps: f64, mean_interval_ms: Option<f64>) -> String {
    match mean_interval_ms {
        Some(ms) if fps.is_finite() && fps > 0.0 => format!("{fps:.1} ({ms:.1} ms)"),
        _ if fps.is_finite() && fps > 0.0 => format!("{fps:.1}"),
        _ => "—".to_string(),
    }
}

fn accept_search_char(c: char) -> bool {
    !c.is_control()
}

impl EntityInputHandler for PlayerView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let text = self.active_field_text()?;
        let (out, actual) = text_input::text_for_range(text, range);
        *adjusted_range = Some(actual);
        Some(out)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let text = self.active_field_text()?;
        let caret = text_input::cursor_utf16(text, &self.state.text_marked);
        Some(UTF16Selection {
            range: caret..caret,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        let text = self.active_field_text()?;
        text_input::marked_utf16(text, &self.state.text_marked)
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.state.text_marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.with_active_field(|buf, marked, accept, max| {
            replace_text(buf, marked, range, text, accept, max)
        });
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.with_active_field(|buf, marked, accept, max| {
            replace_and_mark(buf, marked, range, new_text, accept, max)
        });
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Anchor the IME candidate window to the field itself.
        Some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let text = self.active_field_text()?;
        Some(text_input::cursor_utf16(text, &self.state.text_marked))
    }
}

#[cfg(test)]
mod tests {
    use super::format_fps_line;

    #[test]
    fn fps_line_shows_dash_without_frames() {
        assert_eq!(format_fps_line(0.0, None), "—");
        assert_eq!(format_fps_line(0.0, Some(10.0)), "—");
        assert_eq!(format_fps_line(f64::NAN, None), "—");
        assert_eq!(format_fps_line(29.97, Some(33.4)), "30.0 (33.4 ms)");
        assert_eq!(format_fps_line(5.0, None), "5.0");
    }
}
