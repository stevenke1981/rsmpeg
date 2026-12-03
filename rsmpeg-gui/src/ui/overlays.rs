//! Floating overlays: stage context menu, "Go to time" modal, statistics box, recent files list.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    div, prelude::*, px, AnyElement, Context, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Styled, Window,
};

use crate::format_time::{format_duration, truncate_start};
use crate::i18n::UiStrings;
use crate::settings::RecentEntry;
use crate::state::{PlaybackStatus, PlaybackUiState, SidePanel};
use crate::timecode::{parse_time_target, resolve_time_target};
use crate::ui::{theme, PlayerView, CONTEXT_MENU_ITEM_HEIGHT, CONTEXT_MENU_WIDTH};

/// Maximum number of recent files listed on the welcome screen.
pub const WELCOME_RECENT_LIMIT: usize = 8;
/// Folder paths longer than this are shortened from the start.
const RECENT_FOLDER_MAX_CHARS: usize = 46;
/// Height cap of the scrollable recent list.
const RECENT_LIST_MAX_HEIGHT: f32 = 168.0;

type MenuAction = fn(&mut PlayerView, &mut Window, &mut Context<PlayerView>);

/// Item indices after which a group separator is drawn (playback / files / view / panels).
pub const CONTEXT_MENU_SEPARATORS: [usize; 3] = [3, 6, 9];
/// Total height of one separator row (1 px rule + vertical margins).
pub const CONTEXT_MENU_SEPARATOR_HEIGHT: f32 = 9.0;

fn menu_separator() -> AnyElement {
    div()
        .flex_none()
        .h(px(CONTEXT_MENU_SEPARATOR_HEIGHT))
        .flex()
        .items_center()
        .px_1()
        .child(div().w_full().h(px(1.0)).bg(theme::border_subtle()))
        .into_any_element()
}

fn menu_item(
    idx: usize,
    label: String,
    hint: &'static str,
    cx: &mut Context<PlayerView>,
    action: MenuAction,
) -> AnyElement {
    div()
        .id(("ctx-menu-item", idx))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .h(px(CONTEXT_MENU_ITEM_HEIGHT))
        .px_2p5()
        .rounded_sm()
        .hover(|s| s.bg(theme::bg_hover()))
        .cursor_pointer()
        .text_xs()
        .text_color(theme::text_primary())
        .on_click(cx.listener(move |this, _, window, cx| {
            this.focus_root(window);
            this.close_context_menu(cx);
            action(this, window, cx);
        }))
        .child(div().truncate().child(label))
        .child(
            div()
                .flex_none()
                .font_family(theme::MONO_FONT_FAMILY)
                .text_color(theme::text_muted())
                .child(hint),
        )
        .into_any_element()
}

/// Right-click context menu at an already-clamped window position.
pub fn render_context_menu(
    state: &PlaybackUiState,
    strings: &UiStrings,
    cx: &mut Context<PlayerView>,
) -> Option<AnyElement> {
    let (x, y) = state.context_menu?;
    let playing = matches!(
        state.status,
        PlaybackStatus::Playing | PlaybackStatus::Opening
    );
    let s = strings;
    let fullscreen_label = if state.is_fullscreen {
        s.fullscreen_exit
    } else {
        s.fullscreen_enter
    };
    let items: Vec<(String, &'static str, MenuAction)> = vec![
        (
            (if playing { s.pause } else { s.play }).to_string(),
            "Space",
            |this, window, cx| this.toggle_play_pause(window, cx),
        ),
        (s.stop.to_string(), "S", |this, window, cx| {
            this.stop_playback(window, cx)
        }),
        (s.prev_track.to_string(), "P", |this, window, cx| {
            this.play_prev(window, cx)
        }),
        (s.next_track.to_string(), "N", |this, window, cx| {
            this.play_next(window, cx)
        }),
        (
            format!("{}…", s.open_file_btn),
            "Ctrl+O",
            |this, window, cx| this.open_file_dialog(window, cx),
        ),
        (
            format!("{}…", s.subtitle_load_btn),
            "Shift+C",
            |this, window, cx| this.open_subtitle_dialog(window, cx),
        ),
        (format!("{}…", s.goto_title), "Ctrl+G", |this, _, cx| {
            this.open_goto_dialog(cx)
        }),
        (
            s.forced_aspect_label.to_string(),
            "Shift+A",
            |this, _, cx| this.cycle_forced_aspect(cx),
        ),
        (
            s.screenshot_btn.to_string(),
            "Shift+S",
            |this, window, cx| this.take_screenshot(window, cx),
        ),
        (fullscreen_label.to_string(), "F", |this, window, cx| {
            this.toggle_fullscreen(window, cx)
        }),
        (s.playlist_panel_btn.to_string(), "L", |this, _, cx| {
            this.toggle_panel(SidePanel::Playlist, cx)
        }),
        (s.info_panel_btn.to_string(), "I", |this, _, cx| {
            this.toggle_panel(SidePanel::MediaInfo, cx)
        }),
        (s.stats_title.to_string(), "Shift+I", |this, _, cx| {
            this.toggle_stats(cx)
        }),
        (s.help_btn.to_string(), "?", |this, _, cx| {
            this.toggle_shortcuts_help(cx)
        }),
    ];
    debug_assert_eq!(items.len(), crate::ui::CONTEXT_MENU_ITEMS);

    let mut rows: Vec<AnyElement> = Vec::with_capacity(items.len() + CONTEXT_MENU_SEPARATORS.len());
    for (idx, (label, hint, action)) in items.into_iter().enumerate() {
        rows.push(menu_item(idx, label, hint, cx, action));
        if CONTEXT_MENU_SEPARATORS.contains(&idx) {
            rows.push(menu_separator());
        }
    }

    Some(
        div()
            .id("stage-context-menu")
            .occlude()
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(CONTEXT_MENU_WIDTH))
            .flex()
            .flex_col()
            .p_1()
            .rounded_lg()
            .bg(theme::bg_elevated())
            .border_1()
            .border_color(theme::border_strong())
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down(MouseButton::Right, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.close_context_menu(cx);
            }))
            .children(rows)
            .into_any_element(),
    )
}

/// Live preview text for the "Go to time" field.
pub fn goto_preview(input: &str, duration: Duration, strings: &UiStrings) -> (String, bool) {
    if input.trim().is_empty() {
        return (strings.goto_hint.to_string(), true);
    }
    match parse_time_target(input) {
        Some(target) => (
            format!(
                "→ {}",
                format_duration(resolve_time_target(target, duration))
            ),
            true,
        ),
        None => (strings.goto_invalid.to_string(), false),
    }
}

/// Small modal for typing a seek target; key capture happens in `PlayerView`.
pub fn render_goto_modal(
    state: &PlaybackUiState,
    strings: &UiStrings,
    text_anchor: Option<AnyElement>,
    cx: &mut Context<PlayerView>,
) -> Option<AnyElement> {
    let input = state.goto_input.as_ref()?;
    let (preview, valid) = goto_preview(input, state.duration, strings);
    let shown_input = if input.is_empty() {
        strings.goto_placeholder.to_string()
    } else {
        format!("{input}▏")
    };

    Some(
        div()
            .id("goto-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.focus_root(window);
                    this.close_goto_dialog(cx);
                }),
            )
            .child(
                div()
                    .id("goto-modal")
                    .occlude()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .w(px(360.0))
                    .max_w_full()
                    .p_4()
                    .rounded_xl()
                    .bg(theme::bg_elevated())
                    .border_1()
                    .border_color(theme::border_strong())
                    .shadow_lg()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::accent())
                            .child(strings.goto_title),
                    )
                    .child(
                        div()
                            .relative()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(theme::bg_canvas())
                            .border_1()
                            .border_color(theme::accent())
                            .when_some(text_anchor, |el, anchor| el.child(anchor))
                            .font_family(theme::MONO_FONT_FAMILY)
                            .text_sm()
                            .text_color(if input.is_empty() {
                                theme::text_muted()
                            } else {
                                theme::text_primary()
                            })
                            .child(shown_input),
                    )
                    .child(
                        div()
                            .font_family(theme::MONO_FONT_FAMILY)
                            .text_xs()
                            .text_color(if valid {
                                theme::text_secondary()
                            } else {
                                theme::error_text()
                            })
                            .child(preview),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .child(format!(
                                "{} / {}",
                                format_duration(state.position),
                                format_duration(state.duration)
                            )),
                    ),
            )
            .into_any_element(),
    )
}

/// Translucent statistics box anchored to the stage's top-left corner.
pub fn render_stats_overlay(lines: Vec<(&'static str, String)>, title: &'static str) -> AnyElement {
    let rows = lines.into_iter().map(|(label, value)| {
        div()
            .flex()
            .flex_row()
            .gap_2()
            .child(
                div()
                    .w(px(118.0))
                    .flex_none()
                    .text_color(theme::text_secondary())
                    .child(label),
            )
            .child(div().text_color(theme::text_primary()).child(value))
    });
    div()
        .id("stats-overlay")
        .absolute()
        .top(px(12.0))
        .left(px(12.0))
        .flex()
        .flex_col()
        .gap_0p5()
        .p_2()
        .rounded_md()
        .bg(theme::bg_surface())
        .opacity(0.88)
        .border_1()
        .border_color(theme::border_strong())
        .font_family(theme::MONO_FONT_FAMILY)
        .text_xs()
        .child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme::accent())
                .child(title),
        )
        .children(rows)
        .into_any_element()
}

/// Recent files card shown below the welcome prompt.
pub fn render_recent_list(
    recent: &[RecentEntry],
    missing: &HashSet<PathBuf>,
    strings: &UiStrings,
    cx: &mut Context<PlayerView>,
) -> Option<AnyElement> {
    if recent.is_empty() {
        return None;
    }
    let rows: Vec<AnyElement> = recent
        .iter()
        .take(WELCOME_RECENT_LIMIT)
        .enumerate()
        .map(|(idx, entry)| {
            let path = entry.path.clone();
            let exists = !missing.contains(&path);
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            let folder = path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .map(|folder| truncate_start(&folder, RECENT_FOLDER_MAX_CHARS))
                .unwrap_or_default();
            let progress = if !exists {
                strings.recent_missing.to_string()
            } else if entry.position_ms > 0 && entry.duration_ms > 0 {
                format!(
                    "{} / {}",
                    format_duration(Duration::from_millis(entry.position_ms)),
                    format_duration(Duration::from_millis(entry.duration_ms))
                )
            } else if entry.duration_ms > 0 {
                format_duration(Duration::from_millis(entry.duration_ms))
            } else {
                String::new()
            };
            div()
                .id(("recent-row", idx))
                .flex()
                .flex_row()
                .items_center()
                .gap_3()
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .when(exists, |el| {
                    el.hover(|s| s.bg(theme::bg_hover()))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.focus_root(window);
                            this.open_recent(path.clone(), window, cx);
                        }))
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_sm()
                                .truncate()
                                .text_color(if exists {
                                    theme::text_primary()
                                } else {
                                    theme::text_muted()
                                })
                                .child(name),
                        )
                        .child(
                            div()
                                .text_xs()
                                .truncate()
                                .text_color(theme::text_muted())
                                .child(folder),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .font_family(theme::MONO_FONT_FAMILY)
                        .text_xs()
                        .text_color(theme::text_secondary())
                        .child(progress),
                )
                .into_any_element()
        })
        .collect();

    Some(
        div()
            .flex()
            .flex_col()
            .gap_1()
            .w_full()
            .mt_2()
            .pt_3()
            .border_t_1()
            .border_color(theme::border_subtle())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text_secondary())
                            .child(strings.recent_title),
                    )
                    .child(
                        div()
                            .id("recent-clear-btn")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .hover(|s| s.bg(theme::bg_hover()))
                            .text_xs()
                            .text_color(theme::text_muted())
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.focus_root(window);
                                this.clear_recent_files(cx);
                            }))
                            .child(strings.recent_clear),
                    ),
            )
            .child(
                div()
                    .id("recent-scroll")
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .max_h(px(RECENT_LIST_MAX_HEIGHT))
                    .overflow_y_scroll()
                    .children(rows),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{strings, Locale};

    #[test]
    fn goto_preview_reports_hint_target_and_invalid() {
        let s = strings(Locale::EnUs);
        let dur = Duration::from_secs(3600);
        assert_eq!(goto_preview("", dur, s), (s.goto_hint.to_string(), true));
        let (txt, ok) = goto_preview("1:30", dur, s);
        assert!(ok);
        assert!(txt.starts_with('→'));
        let (txt, ok) = goto_preview("::x", dur, s);
        assert!(!ok);
        assert_eq!(txt, s.goto_invalid);
    }
}
