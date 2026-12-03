#![forbid(unsafe_code)]

use std::path::PathBuf;

use clap::Parser;
use gpui::{
    prelude::*, px, size, App, Application, Bounds, TitlebarOptions, WindowBounds, WindowOptions,
};

use rsmpeg_gui::i18n::strings;
use rsmpeg_gui::session::{initial_window_size, resolve_locale, MIN_WINDOW_SIZE};
use rsmpeg_gui::settings::Settings;
use rsmpeg_gui::ui::PlayerView;

#[derive(Debug, Parser)]
#[command(name = "rsmpeg-gui", version, about = "rsmpeg GPUI 桌面影音播放器")]
struct Cli {
    /// 介面語言（zh 或 en）；未指定時沿用上次設定
    #[arg(long)]
    lang: Option<String>,
    /// 啟動時載入並加入播放清單的媒體檔案
    files: Vec<PathBuf>,
}

fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .try_init();

    // Register built-in container demuxers and codecs for rsmpeg probe & native pipeline.
    rsmpeg::format::format_registry::register_builtin_formats();
    rsmpeg::codec::codec_registry::register_builtin_codecs();

    let cli = Cli::parse();
    let settings = Settings::load();
    let initial_locale = resolve_locale(cli.lang.as_deref(), &settings);
    let app_title = strings(initial_locale).app_title;

    Application::new().run(move |cx: &mut App| {
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let display = cx.primary_display().map(|d| {
            let b = d.bounds();
            (f32::from(b.size.width), f32::from(b.size.height))
        });
        let (win_w, win_h) = initial_window_size(display);
        let bounds = Bounds::centered(None, size(px(win_w), px(win_h)), cx);
        let initial_files = cli.files.clone();

        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(MIN_WINDOW_SIZE.0), px(MIN_WINDOW_SIZE.1))),
                titlebar: Some(TitlebarOptions {
                    title: Some(app_title.into()),
                    ..Default::default()
                }),
                focus: true,
                show: true,
                ..Default::default()
            },
            move |window, cx| {
                let settings = settings.clone();
                cx.new(|cx| PlayerView::new(initial_files, initial_locale, settings, window, cx))
            },
        )
        .expect("failed to open rsmpeg-gui window");

        cx.activate(true);
    });
}
