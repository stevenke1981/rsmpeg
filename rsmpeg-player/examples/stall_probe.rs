//! Headless playback stall probe: plays a file, logs player events and flags
//! any stretch with no frame/position progress. Usage:
//! cargo run -p rsmpeg-player --example stall_probe -- <file> [seconds] [rate]
//! Set `REPRO_VERBOSE=1` to print every frame and position event.
use rsmpeg_player::{Player, PlayerEvent};
use std::time::{Duration, Instant};

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("path");
    let secs: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(20);
    let rate: f64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1.0);
    let verbose = std::env::var("REPRO_VERBOSE").is_ok();
    let mut p = Player::builder()
        .input(&path)
        .playback_rate(rate)
        .autoplay(true)
        .build()
        .unwrap();
    let t0 = Instant::now();
    let mut last_progress = Instant::now();
    let mut last_pos = Duration::ZERO;
    let mut last_pts = Duration::ZERO;
    let mut frames = 0u64;
    let mut stalled = false;
    let mut last_frame_at = Instant::now();
    let mut ring: std::collections::VecDeque<String> = Default::default();
    while t0.elapsed() < Duration::from_secs(secs) {
        while let Some(ev) = p.poll_event() {
            let t = t0.elapsed().as_secs_f64();
            let line = match &ev {
                PlayerEvent::VideoFrame {
                    pts, width, height, ..
                } => {
                    frames += 1;
                    let gap = last_frame_at.elapsed();
                    last_frame_at = Instant::now();
                    if *pts != last_pts {
                        last_pts = *pts;
                        last_progress = Instant::now();
                    }
                    Some(format!(
                        "{t:8.3} FRAME #{frames} pts={:.3} {width}x{height} gap={:.0}ms",
                        pts.as_secs_f64(),
                        gap.as_secs_f64() * 1e3
                    ))
                }
                PlayerEvent::PositionChanged { position, .. } => {
                    if *position != last_pos {
                        last_pos = *position;
                        last_progress = Instant::now();
                    }
                    Some(format!("{t:8.3} POS {:.3}", position.as_secs_f64()))
                }
                PlayerEvent::AudioLevel { .. } => None,
                other => Some(format!("{t:8.3} {other:?}")),
            };
            if let Some(l) = line {
                let important = !l.contains(" FRAME ") && !l.contains(" POS ");
                if verbose || important {
                    println!("{l}");
                }
                ring.push_back(l);
                if ring.len() > 60 {
                    ring.pop_front();
                }
            }
        }
        if !stalled && last_progress.elapsed() > Duration::from_secs(1) {
            stalled = true;
            println!(
                "==== STALL at t={:.3}s: last pos={:.3} last pts={:.3} frames={frames} state={:?}",
                t0.elapsed().as_secs_f64(),
                last_pos.as_secs_f64(),
                last_pts.as_secs_f64(),
                p.state()
            );
            println!("---- last events:");
            for l in &ring {
                println!("  {l}");
            }
        } else if stalled && last_progress.elapsed() < Duration::from_secs(1) {
            stalled = false;
            println!(
                "==== RESUMED at t={:.3}s pos={:.3} pts={:.3}",
                t0.elapsed().as_secs_f64(),
                last_pos.as_secs_f64(),
                last_pts.as_secs_f64()
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    println!(
        "END t={:.3} frames={frames} pos={:.3} pts={:.3} state={:?}",
        t0.elapsed().as_secs_f64(),
        last_pos.as_secs_f64(),
        last_pts.as_secs_f64(),
        p.state()
    );
    let _ = p.shutdown();
}
