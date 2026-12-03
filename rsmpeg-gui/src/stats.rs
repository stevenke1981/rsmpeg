//! Sliding-window playback statistics for the on-screen stats overlay.
//!
//! Time is supplied by the caller as a monotonic [`Duration`] (for example
//! `Instant::elapsed` since app start), which keeps the logic unit-testable.

use std::collections::VecDeque;
use std::time::Duration;

/// Maximum number of frame timestamps retained in the window.
const MAX_TIMESTAMPS: usize = 600;

/// Sliding-window render statistics.
#[derive(Debug, Clone, Default)]
pub struct PlaybackStats {
    /// Presentation timestamps of recent frames, oldest first.
    timestamps: VecDeque<Duration>,
    /// Total frames recorded since creation or the last reset.
    total: u64,
}

impl PlaybackStats {
    /// Length of the sliding window over which rates are measured.
    pub const WINDOW: Duration = Duration::from_secs(1);

    /// Create empty statistics.
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear all recorded frames and the total counter.
    pub fn reset(&mut self) {
        self.timestamps.clear();
        self.total = 0;
    }

    /// Record that a video frame was presented at monotonic time `now`.
    ///
    /// Timestamps older than [`Self::WINDOW`] are evicted, and the buffer is
    /// capped at 600 entries. Out-of-order timestamps are accepted without
    /// panicking.
    pub fn record_frame(&mut self, now: Duration) {
        self.total = self.total.saturating_add(1);
        self.timestamps.push_back(now);
        while let Some(&front) = self.timestamps.front() {
            if now.saturating_sub(front) > Self::WINDOW {
                self.timestamps.pop_front();
            } else {
                break;
            }
        }
        while self.timestamps.len() > MAX_TIMESTAMPS {
            self.timestamps.pop_front();
        }
    }

    /// Frames presented within the last [`Self::WINDOW`] ending at `now`,
    /// expressed as frames per second.
    pub fn rendered_fps(&self, now: Duration) -> f64 {
        let count = self.window_timestamps(now).count();
        count as f64 / Self::WINDOW.as_secs_f64()
    }

    /// Total frames recorded since [`Self::new`] or the last [`Self::reset`].
    pub fn total_frames(&self) -> u64 {
        self.total
    }

    /// Mean interval in milliseconds between consecutive frames inside the
    /// window ending at `now`.
    ///
    /// Returns `None` when fewer than two frames fall inside the window.
    pub fn mean_frame_interval_ms(&self, now: Duration) -> Option<f64> {
        let mut times: Vec<Duration> = self.window_timestamps(now).collect();
        if times.len() < 2 {
            return None;
        }
        times.sort_unstable();
        let span = times[times.len() - 1].saturating_sub(times[0]);
        let intervals = (times.len() - 1) as f64;
        Some(span.as_secs_f64() * 1000.0 / intervals)
    }

    /// Timestamps `t` with `now - WINDOW < t <= now`.
    fn window_timestamps(&self, now: Duration) -> impl Iterator<Item = Duration> + '_ {
        let lower = now.saturating_sub(Self::WINDOW);
        self.timestamps
            .iter()
            .copied()
            .filter(move |&t| lower < t && t <= now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Record `count` frames at `fps` starting at `start`, returning the last
    /// frame time.
    fn feed(stats: &mut PlaybackStats, fps: u64, start_frame: u64, count: u64) -> Duration {
        let mut last = Duration::ZERO;
        for k in start_frame..start_frame + count {
            last = Duration::from_micros(k * 1_000_000 / fps);
            stats.record_frame(last);
        }
        last
    }

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn new_is_empty() {
        let stats = PlaybackStats::new();
        assert_eq!(stats.total_frames(), 0);
        assert!(approx(stats.rendered_fps(Duration::from_secs(5)), 0.0));
        assert_eq!(stats.mean_frame_interval_ms(Duration::from_secs(5)), None);
    }

    #[test]
    fn fps_at_30() {
        let mut stats = PlaybackStats::new();
        // Frames 0..=60 cover two seconds; those in (1s, 2s] number 30.
        let now = feed(&mut stats, 30, 0, 61);
        assert_eq!(now, Duration::from_secs(2));
        assert!(approx(stats.rendered_fps(now), 30.0));
        assert_eq!(stats.total_frames(), 61);
    }

    #[test]
    fn fps_at_60() {
        let mut stats = PlaybackStats::new();
        // Frames 0..=120 cover two seconds; those in (1s, 2s] number 60.
        let now = feed(&mut stats, 60, 0, 121);
        assert_eq!(now, Duration::from_secs(2));
        assert!(approx(stats.rendered_fps(now), 60.0));
    }

    #[test]
    fn mean_interval_at_30() {
        let mut stats = PlaybackStats::new();
        let now = feed(&mut stats, 30, 0, 6);
        let mean = stats.mean_frame_interval_ms(now).expect("interval");
        assert!((mean - 1000.0 / 30.0).abs() < 0.01, "mean was {mean}");
    }

    #[test]
    fn mean_interval_needs_two_frames() {
        let mut stats = PlaybackStats::new();
        stats.record_frame(Duration::from_secs(1));
        assert_eq!(stats.mean_frame_interval_ms(Duration::from_secs(1)), None);
        stats.record_frame(Duration::from_millis(1500));
        let mean = stats
            .mean_frame_interval_ms(Duration::from_millis(1500))
            .expect("interval");
        assert!(approx(mean, 500.0));
    }

    #[test]
    fn frames_outside_window_do_not_count() {
        let mut stats = PlaybackStats::new();
        stats.record_frame(Duration::from_millis(100));
        stats.record_frame(Duration::from_millis(200));
        // Both frames are at or before now - WINDOW, so they do not count.
        let now = Duration::from_millis(1200);
        assert!(approx(stats.rendered_fps(now), 0.0));
        assert_eq!(stats.mean_frame_interval_ms(now), None);
    }

    #[test]
    fn window_boundary_is_exclusive_below_inclusive_above() {
        let mut stats = PlaybackStats::new();
        stats.record_frame(Duration::from_secs(1)); // exactly now - WINDOW: excluded
        stats.record_frame(Duration::from_secs(2)); // exactly now: included
        assert!(approx(stats.rendered_fps(Duration::from_secs(2)), 1.0));
    }

    #[test]
    fn eviction_drops_old_timestamps() {
        let mut stats = PlaybackStats::new();
        stats.record_frame(Duration::ZERO);
        stats.record_frame(Duration::from_millis(500));
        assert_eq!(stats.timestamps.len(), 2);
        stats.record_frame(Duration::from_millis(2000));
        // Frames at 0 and 500ms are more than WINDOW older than 2000ms.
        assert_eq!(stats.timestamps.len(), 1);
        assert_eq!(stats.total_frames(), 3);
    }

    #[test]
    fn eviction_keeps_frames_within_window() {
        let mut stats = PlaybackStats::new();
        stats.record_frame(Duration::from_millis(900));
        stats.record_frame(Duration::from_millis(1500));
        assert_eq!(stats.timestamps.len(), 2);
    }

    #[test]
    fn reset_clears_everything() {
        let mut stats = PlaybackStats::new();
        let now = feed(&mut stats, 60, 0, 30);
        assert!(stats.rendered_fps(now) > 0.0);
        stats.reset();
        assert_eq!(stats.total_frames(), 0);
        assert!(approx(stats.rendered_fps(now), 0.0));
        assert_eq!(stats.mean_frame_interval_ms(now), None);
        assert!(stats.timestamps.is_empty());
    }

    #[test]
    fn cap_limits_buffer_but_not_total() {
        let mut stats = PlaybackStats::new();
        // 1000 frames 1 microsecond apart all fall inside one window.
        for k in 0..1000u64 {
            stats.record_frame(Duration::from_micros(k));
        }
        assert_eq!(stats.timestamps.len(), MAX_TIMESTAMPS);
        assert_eq!(stats.total_frames(), 1000);
        // The oldest retained frame is the 400th (index 1000 - 600).
        assert_eq!(
            stats.timestamps.front().copied(),
            Some(Duration::from_micros(400))
        );
    }

    #[test]
    fn out_of_order_input_does_not_panic() {
        let mut stats = PlaybackStats::new();
        stats.record_frame(Duration::from_secs(2));
        stats.record_frame(Duration::from_secs(1));
        stats.record_frame(Duration::from_millis(1500));
        assert_eq!(stats.total_frames(), 3);

        // now earlier than every timestamp: nothing is in the window.
        assert!(approx(stats.rendered_fps(Duration::ZERO), 0.0));
        assert_eq!(stats.mean_frame_interval_ms(Duration::ZERO), None);

        // Frames at 1s, 1.5s and 2s are all within (1s, 2s] minus the 1s one.
        let fps = stats.rendered_fps(Duration::from_secs(2));
        assert!(approx(fps, 2.0));
        let mean = stats
            .mean_frame_interval_ms(Duration::from_secs(2))
            .expect("interval");
        assert!(approx(mean, 500.0));
    }

    #[test]
    fn rewinding_now_after_recording_does_not_panic() {
        let mut stats = PlaybackStats::new();
        feed(&mut stats, 30, 0, 31);
        assert!(stats.rendered_fps(Duration::ZERO).is_finite());
        assert!(stats
            .mean_frame_interval_ms(Duration::from_millis(10))
            .is_none_or(f64::is_finite));
    }
}
