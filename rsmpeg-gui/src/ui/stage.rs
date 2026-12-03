//! Video viewport, audio-only visualizer stage, welcome screen, and alert banners.

use std::cell::Cell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    canvas, div, img, prelude::*, px, rgba, AnyElement, Bounds, Context, InteractiveElement,
    IntoElement, MouseButton, ObjectFit, ParentElement, Pixels, RenderImage, ScrollWheelEvent,
    Styled,
};

use crate::format_time::{format_channels_for, format_sample_rate};
use crate::i18n::UiStrings;
use crate::settings::RecentEntry;
use crate::state::{AspectMode, PlaybackStatus, PlaybackUiState};
use crate::ui::{overlays, theme, PlayerView};
use crate::video::{compute_display_size, ForcedAspect, ZOOM_MIN};

/// Extra view data the stage needs beyond [`PlaybackUiState`].
pub struct StageExtras<'a> {
    pub recent: &'a [RecentEntry],
    pub recent_missing: &'a HashSet<PathBuf>,
    pub stats_lines: Option<Vec<(&'static str, String)>>,
    pub stage_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Input-handler anchor for the "Go to time" field (when it is open).
    pub text_anchor: Option<AnyElement>,
}

/// Render the central media viewport (video canvas, audio stage, welcome screen, overlays, or error view).
pub fn render_stage(
    state: &PlaybackUiState,
    current_frame: Option<&Arc<RenderImage>>,
    strings: &UiStrings,
    extras: StageExtras<'_>,
    cx: &mut Context<PlayerView>,
) -> AnyElement {
    let has_loaded_item = state.playlist.current_item().is_some();
    let object_fit = match state.aspect_mode {
        AspectMode::Contain => ObjectFit::Contain,
        AspectMode::Cover => ObjectFit::Cover,
        AspectMode::Fill => ObjectFit::Fill,
    };

    let body: AnyElement = if !has_loaded_item && state.error_message.is_none() {
        let recent =
            overlays::render_recent_list(extras.recent, extras.recent_missing, strings, cx);
        render_welcome(strings, recent, cx)
    } else if let Some(frame) = current_frame {
        let bounds = extras.stage_bounds.get();
        let size = frame.size(0);
        let display = if state.forced_aspect == ForcedAspect::Auto && state.zoom_percent <= ZOOM_MIN
        {
            None
        } else {
            let (w, h) = compute_display_size(
                size.width.0 as f32,
                size.height.0 as f32,
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
                state.aspect_mode,
                state.forced_aspect,
                state.zoom_percent,
            );
            (w > 0.0 && h > 0.0).then_some((w, h))
        };
        render_video_canvas(frame.clone(), object_fit, display, cx)
    } else if state.status == PlaybackStatus::Error {
        render_error_stage(state, strings, cx)
    } else if state.is_audio_only_stage() {
        render_audio_stage(state, strings)
    } else {
        render_loading_stage(state, strings)
    };

    let subtitle_overlay = state
        .active_subtitle_text()
        .map(|text| render_subtitle_overlay(text, state.subtitle_size.font_px()));
    let osd_toast = state.osd_message.clone().map(render_osd_toast);
    let goto_modal = overlays::render_goto_modal(state, strings, extras.text_anchor, cx);
    let stats_overlay = extras
        .stats_lines
        .map(|lines| overlays::render_stats_overlay(lines, strings.stats_title));
    let stage_bounds = extras.stage_bounds;
    let help_modal = if state.show_shortcuts_help {
        Some(render_shortcuts_modal(strings, cx))
    } else {
        None
    };

    div()
        .id("media-stage")
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .bg(theme::bg_canvas())
        .overflow_hidden()
        .on_scroll_wheel(cx.listener(|this, ev: &ScrollWheelEvent, _window, cx| {
            this.handle_scroll_wheel(ev, cx);
        }))
        .on_mouse_move(
            cx.listener(|this, _ev: &gpui::MouseMoveEvent, _window, cx| {
                this.clear_seek_hover(cx);
            }),
        )
        .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
            if !*hovered {
                this.clear_seek_hover(cx);
            }
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, ev: &gpui::MouseDownEvent, window, cx| {
                this.focus_root(window);
                this.open_context_menu(ev.position, window, cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(|this, _ev: &gpui::MouseDownEvent, window, cx| {
                this.toggle_fullscreen(window, cx);
            }),
        )
        .when(
            state.error_message.is_some() && current_frame.is_some(),
            |el| {
                let msg = state.error_message.clone().unwrap_or_default();
                el.child(render_inline_banner(
                    strings.error_title,
                    msg,
                    true,
                    strings.dismiss,
                    cx,
                ))
            },
        )
        .when_some(state.warning_message.clone(), |el, msg| {
            el.child(render_inline_banner(
                strings.warning_title,
                msg,
                false,
                strings.dismiss,
                cx,
            ))
        })
        .child(
            div()
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .child(
                    canvas(
                        move |bounds, _window, _cx| {
                            stage_bounds.set(bounds);
                        },
                        |_bounds, (), _window, _cx| {},
                    )
                    .absolute()
                    .size_full(),
                )
                .child(body)
                .when_some(stats_overlay, |el, stats| el.child(stats))
                .when_some(subtitle_overlay, |el, sub| el.child(sub))
                .when_some(osd_toast, |el, toast| el.child(toast))
                .when_some(goto_modal, |el, modal| el.child(modal))
                .when_some(help_modal, |el, modal| el.child(modal)),
        )
        .into_any_element()
}

fn render_video_canvas(
    frame: Arc<RenderImage>,
    object_fit: ObjectFit,
    display_size: Option<(f32, f32)>,
    cx: &mut Context<PlayerView>,
) -> AnyElement {
    let image = match display_size {
        Some((w, h)) => img(frame)
            .flex_none()
            .w(px(w))
            .h(px(h))
            .object_fit(ObjectFit::Fill)
            .into_any_element(),
        None => img(frame)
            .size_full()
            .object_fit(object_fit)
            .into_any_element(),
    };
    div()
        .id("video-canvas")
        .flex()
        .size_full()
        .items_center()
        .justify_center()
        .bg(theme::bg_canvas())
        .overflow_hidden()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, ev: &gpui::MouseDownEvent, window, cx| {
                this.focus_root(window);
                this.close_track_menu(cx);
                if ev.click_count >= 2 {
                    this.toggle_fullscreen(window, cx);
                }
            }),
        )
        .child(image)
        .into_any_element()
}

fn render_subtitle_overlay(text: String, font_px: f32) -> AnyElement {
    div()
        .id("subtitle-overlay")
        .absolute()
        .bottom(px(22.0))
        .left_6()
        .right_6()
        .flex()
        .justify_center()
        .child(
            div()
                .max_w(px(780.0))
                .px_4()
                .py_1p5()
                .rounded_lg()
                .bg(rgba(0x090c11cc))
                .border_1()
                .border_color(rgba(0x36456180))
                .text_size(px(font_px))
                .text_color(theme::text_primary())
                .text_center()
                .child(text),
        )
        .into_any_element()
}

fn render_osd_toast(message: String) -> AnyElement {
    div()
        .id("osd-toast")
        .absolute()
        .top(px(16.0))
        .left_0()
        .right_0()
        .flex()
        .justify_center()
        .child(
            div()
                .px_3p5()
                .py_1p5()
                .rounded_full()
                .bg(theme::surface_overlay())
                .border_1()
                .border_color(theme::border_strong())
                .shadow_md()
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme::text_primary())
                .child(message),
        )
        .into_any_element()
}

fn render_shortcuts_modal(strings: &UiStrings, cx: &mut Context<PlayerView>) -> AnyElement {
    let rows = strings
        .shortcuts_rows
        .iter()
        .enumerate()
        .map(|(idx, (key, desc))| {
            div()
                .id(("shortcut-row", idx))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_3()
                .px_2p5()
                .py_1p5()
                .rounded_md()
                .bg(if idx.is_multiple_of(2) {
                    theme::bg_surface()
                } else {
                    theme::bg_elevated()
                })
                .child(
                    div()
                        .flex_none()
                        .px_2()
                        .py_0p5()
                        .rounded_sm()
                        .bg(theme::bg_canvas())
                        .border_1()
                        .border_color(theme::border_subtle())
                        .font_family(theme::MONO_FONT_FAMILY)
                        .text_xs()
                        .text_color(theme::accent())
                        .child(*key),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_right()
                        .text_xs()
                        .text_color(theme::text_primary())
                        .child(*desc),
                )
        });

    div()
        .id("shortcuts-help-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(rgba(0x090c11b8))
        .flex()
        .items_center()
        .justify_center()
        .p_6()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.focus_root(window);
                this.close_shortcuts_help(cx);
            }),
        )
        .child(
            div()
                .id("shortcuts-help-modal")
                .occlude()
                .flex()
                .flex_col()
                .w(px(520.0))
                .max_w_full()
                .max_h(px(480.0))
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
                        .flex()
                        .flex_none()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px_4()
                        .py_3()
                        .border_b_1()
                        .border_color(theme::border_subtle())
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme::accent())
                                .child(strings.shortcuts_title),
                        )
                        .child(
                            div()
                                .id("close-shortcuts-modal")
                                .px_2()
                                .py_0p5()
                                .rounded_sm()
                                .bg(theme::bg_surface())
                                .hover(|s| s.bg(theme::bg_hover()))
                                .text_xs()
                                .text_color(theme::text_secondary())
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.focus_root(window);
                                    this.close_shortcuts_help(cx);
                                }))
                                .child("✕"),
                        ),
                )
                .child(
                    div()
                        .id("shortcuts-help-scroll")
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p_3()
                        .gap_1()
                        .children(rows),
                ),
        )
        .into_any_element()
}

fn render_welcome(
    strings: &UiStrings,
    recent: Option<AnyElement>,
    cx: &mut Context<PlayerView>,
) -> AnyElement {
    // With recent files shown, drop the decorative icon and the secondary hints so the card
    // fits the stage even at the minimum window size; the card itself also scrolls.
    let compact = recent.is_some();
    div()
        .flex()
        .flex_col()
        .size_full()
        .items_center()
        .justify_center()
        .p_4()
        .child(
            div()
                .id("welcome-card")
                .flex()
                .flex_col()
                .items_center()
                .gap(px(if compact { 10.0 } else { 16.0 }))
                .w(px(520.0))
                .max_w_full()
                .max_h_full()
                .overflow_y_scroll()
                .p(px(if compact { 20.0 } else { 32.0 }))
                .rounded_xl()
                .bg(theme::bg_surface())
                .border_1()
                .border_color(theme::border_subtle())
                .when(!compact, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .w(px(64.0))
                            .h(px(64.0))
                            .rounded_full()
                            .bg(theme::accent_soft())
                            .border_1()
                            .border_color(theme::accent())
                            .text_2xl()
                            .text_color(theme::accent())
                            .child("▶"),
                    )
                })
                .child(
                    div()
                        .text_xl()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::text_primary())
                        .child(strings.welcome_title),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(theme::text_secondary())
                        .text_center()
                        .child(strings.welcome_hint),
                )
                .child(
                    div()
                        .id("welcome-open-btn")
                        .flex_none()
                        .mt_1()
                        .px_6()
                        .py_2p5()
                        .rounded_lg()
                        .bg(theme::accent())
                        .hover(|s| s.bg(theme::accent_hover()))
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::accent_text_on_fill())
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_file_dialog(window, cx);
                        }))
                        .child(strings.open_file_btn),
                )
                .when(!compact, |el| {
                    el.child(
                        div()
                            .mt_1()
                            .text_xs()
                            .text_color(theme::text_muted())
                            .text_center()
                            .child(strings.drop_overlay_hint),
                    )
                    .child(
                        div()
                            .mt_2()
                            .pt_3()
                            .w_full()
                            .border_t_1()
                            .border_color(theme::border_subtle())
                            .text_xs()
                            .text_color(theme::text_muted())
                            .text_center()
                            .child(strings.shortcuts_hint),
                    )
                })
                .when_some(recent, |el, list| el.child(list)),
        )
        .into_any_element()
}

fn render_audio_stage(state: &PlaybackUiState, strings: &UiStrings) -> AnyElement {
    let title = state
        .playlist
        .current_item()
        .map(|it| it.display_name.clone())
        .unwrap_or_else(|| strings.no_file_loaded.to_string());

    let detail_line = build_audio_detail_line(state, strings);

    let waveform_bars = state
        .waveform
        .iter()
        .copied()
        .enumerate()
        .map(|(i, level)| {
            // Ensure a subtle baseline floor so silence still reads as an active meter.
            let bar_height = 8.0 + level.clamp(0.0, 1.0) * 108.0;
            div()
                .id(("wave-bar", i))
                .w(px(6.0))
                .h(px(bar_height))
                .rounded_full()
                .bg(theme::waveform_bar_color(level))
        });

    div()
        .flex()
        .flex_col()
        .size_full()
        .items_center()
        .justify_center()
        .p_6()
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_5()
                .w(px(560.0))
                .max_w_full()
                .p_6()
                .rounded_xl()
                .bg(theme::bg_surface())
                .border_1()
                .border_color(theme::border_subtle())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_4()
                        .w_full()
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .w(px(72.0))
                                .h(px(72.0))
                                .rounded_xl()
                                .bg(theme::bg_elevated())
                                .border_1()
                                .border_color(theme::border_strong())
                                .text_3xl()
                                .text_color(theme::accent())
                                .child("♪"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .gap_1p5()
                                .child(
                                    div().flex().items_center().gap_2().child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(theme::accent_soft())
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme::accent())
                                            .child(strings.audio_only_badge),
                                    ),
                                )
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme::text_primary())
                                        .truncate()
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme::text_secondary())
                                        .truncate()
                                        .child(detail_line),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_end()
                        .justify_center()
                        .gap(px(4.0))
                        .w_full()
                        .h(px(136.0))
                        .px_4()
                        .py_3()
                        .rounded_lg()
                        .bg(theme::bg_canvas())
                        .border_1()
                        .border_color(theme::border_subtle())
                        .children(waveform_bars),
                ),
        )
        .into_any_element()
}

fn build_audio_detail_line(state: &PlaybackUiState, strings: &UiStrings) -> String {
    let Some(info) = state.media_info.as_ref() else {
        return strings.info_probing.to_string();
    };
    let mut parts = Vec::new();
    if let Some(fmt) = info.container_format.as_deref() {
        parts.push(fmt.to_ascii_uppercase());
    }
    if let Some(audio) = info.primary_audio() {
        parts.push(audio.codec_name.to_ascii_uppercase());
        if let Some(sr) = audio.sample_rate {
            parts.push(format_sample_rate(sr));
        }
        if let Some(ch) = audio.channels {
            parts.push(format_channels_for(state.locale, ch));
        }
    }
    if parts.is_empty() {
        strings.audio_only_badge.to_string()
    } else {
        parts.join(" · ")
    }
}

fn render_loading_stage(state: &PlaybackUiState, strings: &UiStrings) -> AnyElement {
    let title = state
        .playlist
        .current_item()
        .map(|it| it.display_name.clone())
        .unwrap_or_default();

    div()
        .flex()
        .flex_col()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .child(
            div()
                .text_base()
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme::text_primary())
                .child(strings.loading_video),
        )
        .when(!title.is_empty(), |el| {
            el.child(
                div()
                    .text_sm()
                    .text_color(theme::text_secondary())
                    .child(title),
            )
        })
        .into_any_element()
}

fn render_error_stage(
    state: &PlaybackUiState,
    strings: &UiStrings,
    cx: &mut Context<PlayerView>,
) -> AnyElement {
    let detail = state
        .error_message
        .clone()
        .unwrap_or_else(|| strings.error_unsupported_or_corrupt.to_string());
    let file_name = state
        .playlist
        .current_item()
        .map(|it| it.display_name.clone())
        .unwrap_or_default();

    div()
        .flex()
        .flex_col()
        .size_full()
        .items_center()
        .justify_center()
        .p_6()
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .max_w(px(520.0))
                .p_6()
                .rounded_xl()
                .bg(theme::error_bg())
                .border_1()
                .border_color(theme::error_border())
                .child(
                    div()
                        .text_lg()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::error_text())
                        .child(strings.error_title),
                )
                .when(!file_name.is_empty(), |el| {
                    el.child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme::text_primary())
                            .child(file_name),
                    )
                })
                .child(
                    div()
                        .text_sm()
                        .text_color(theme::error_text())
                        .text_center()
                        .child(detail),
                )
                .child(
                    div()
                        .mt_2()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("error-open-btn")
                                .px_5()
                                .py_2()
                                .rounded_lg()
                                .bg(theme::bg_elevated())
                                .hover(|s| s.bg(theme::bg_hover()))
                                .border_1()
                                .border_color(theme::border_strong())
                                .text_sm()
                                .text_color(theme::text_primary())
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_file_dialog(window, cx);
                                }))
                                .child(strings.open_file_btn),
                        )
                        .when(state.playlist.has_next(), |el| {
                            el.child(
                                div()
                                    .id("error-next-btn")
                                    .px_4()
                                    .py_2()
                                    .rounded_lg()
                                    .bg(theme::accent())
                                    .hover(|s| s.bg(theme::accent_hover()))
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme::accent_text_on_fill())
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.play_next(window, cx);
                                    }))
                                    .child(format!("{} ▶|", strings.next_track)),
                            )
                        }),
                ),
        )
        .into_any_element()
}

fn render_inline_banner(
    title: &'static str,
    message: String,
    is_error: bool,
    dismiss_label: &'static str,
    cx: &mut Context<PlayerView>,
) -> AnyElement {
    let (bg, border, text_color) = if is_error {
        (
            theme::error_bg(),
            theme::error_border(),
            theme::error_text(),
        )
    } else {
        (theme::warn_bg(), theme::warn_border(), theme::warn_text())
    };

    div()
        .flex()
        .flex_none()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .px_4()
        .py_2()
        .bg(bg)
        .border_b_1()
        .border_color(border)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(text_color)
                        .child(title),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::text_primary())
                        .truncate()
                        .child(message),
                ),
        )
        .child(
            div()
                .id(if is_error {
                    "dismiss-error-banner"
                } else {
                    "dismiss-warn-banner"
                })
                .px_2()
                .py_0p5()
                .rounded_sm()
                .bg(theme::bg_elevated())
                .hover(|s| s.bg(theme::bg_hover()))
                .text_xs()
                .text_color(theme::text_primary())
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.dismiss_banner(is_error, cx);
                }))
                .child(dismiss_label),
        )
        .into_any_element()
}
