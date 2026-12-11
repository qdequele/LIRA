//! The search load of the instance, as seen by the indexer.
//!
//! The search queue records how many search requests are in the instance at once (running
//! and waiting); the indexer reads the highest of these numbers over the last minute to choose
//! how many indexing threads a batch uses (`--experimental-adaptive-indexing-threads`).

use std::sync::{Mutex, PoisonError};
use std::time::Instant;

/// The length of the window, in seconds.
const WINDOW_SECS: u64 = 60;

/// The peak number of search requests in the instance at once over the last 60 seconds,
/// with a resolution of one second.
#[derive(Debug)]
pub struct SearchLoad {
    created_at: Instant,
    window: Mutex<Window>,
}

#[derive(Debug)]
struct Window {
    /// The highest level of each of the last 60 seconds, the second `s` at `s % 60`.
    peaks: [usize; WINDOW_SECS as usize],
    /// The second, counted from the creation, of the last record.
    last_second: u64,
    /// The level given by the last record. It holds until the next record.
    level: usize,
}

impl Window {
    /// Moves the window to `now`. The seconds after the last record, up to `now`, take the
    /// current level, since it held during all of them.
    fn advance(&mut self, now: u64) {
        if now <= self.last_second {
            return;
        }
        // Older seconds would be overwritten anyway: at most one full turn of the ring.
        let elapsed = (now - self.last_second).min(WINDOW_SECS);
        for second in now + 1 - elapsed..=now {
            self.peaks[(second % WINDOW_SECS) as usize] = self.level;
        }
        self.last_second = now;
    }
}

impl SearchLoad {
    pub fn new() -> Self {
        SearchLoad {
            created_at: Instant::now(),
            window: Mutex::new(Window {
                peaks: [0; WINDOW_SECS as usize],
                last_second: 0,
                level: 0,
            }),
        }
    }

    /// Records the number of search requests in the instance. Call it every time it changes.
    pub fn record(&self, level: usize) {
        self.record_at(self.created_at.elapsed().as_secs(), level)
    }

    /// The highest number of search requests in the instance at once during the last 60
    /// seconds, the current number included.
    pub fn peak(&self) -> usize {
        self.peak_at(self.created_at.elapsed().as_secs())
    }

    fn record_at(&self, now: u64, level: usize) {
        let mut window = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        window.advance(now);
        let peak = &mut window.peaks[(now % WINDOW_SECS) as usize];
        *peak = (*peak).max(level);
        window.level = level;
    }

    fn peak_at(&self, now: u64) -> usize {
        let mut window = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        window.advance(now);
        // The slot of `now` holds the current level, or more.
        window.peaks.iter().copied().max().unwrap_or_default()
    }
}

impl Default for SearchLoad {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty() {
        let load = SearchLoad::new();
        assert_eq!(load.peak_at(0), 0);
        assert_eq!(load.peak_at(1_000), 0);
        assert_eq!(load.peak(), 0);
    }

    #[test]
    fn burst_is_seen_for_sixty_seconds() {
        let load = SearchLoad::new();
        load.record_at(10, 5);
        load.record_at(10, 0);
        assert_eq!(load.peak_at(10), 5);
        assert_eq!(load.peak_at(69), 5);
        assert_eq!(load.peak_at(70), 0);
    }

    #[test]
    fn burst_is_gone_after_sixty_seconds_without_reads() {
        let load = SearchLoad::new();
        load.record_at(10, 5);
        load.record_at(10, 0);
        assert_eq!(load.peak_at(500), 0);
    }

    #[test]
    fn persistent_level_is_carried_forward() {
        let load = SearchLoad::new();
        // A single search of five seconds, no other event.
        load.record_at(0, 1);
        for second in 0..5 {
            assert_eq!(load.peak_at(second), 1);
        }
        load.record_at(5, 0);
        assert_eq!(load.peak_at(64), 1);
        assert_eq!(load.peak_at(65), 0);

        // A level held for longer than the window is still seen.
        load.record_at(100, 3);
        assert_eq!(load.peak_at(1_000), 3);
    }

    #[test]
    fn level_zero_for_sixty_seconds_gives_zero() {
        let load = SearchLoad::new();
        load.record_at(0, 2);
        load.record_at(1, 0);
        assert_eq!(load.peak_at(60), 2);
        assert_eq!(load.peak_at(61), 0);
    }

    #[test]
    fn current_level_is_counted() {
        let load = SearchLoad::new();
        load.record_at(3, 4);
        assert_eq!(load.peak_at(3), 4);
        load.record_at(3, 2);
        // The burst of four is in the same second.
        assert_eq!(load.peak_at(3), 4);
        // Later, the level of two still holds.
        assert_eq!(load.peak_at(200), 2);
        load.record_at(200, 7);
        assert_eq!(load.peak_at(200), 7);
    }
}
