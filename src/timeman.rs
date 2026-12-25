//! Decides how long to think.
use std::time::Instant;

#[derive(Clone, Copy, Default)]
pub struct Clock {
    pub time: Option<u64>,
    pub inc: u64,
    pub moves_to_go: Option<u64>,
    pub move_time: Option<u64>,
    pub nodes: Option<u64>,
}

#[derive(Clone)]
pub struct TimeManager {
    start: Instant,
    /// Target time in ms; scaled by how settled the search looks.
    soft: f64,
    hard: u64,
    fixed: bool,
    pub node_limit: u64,
}

impl TimeManager {
    pub fn unlimited() -> Self {
        TimeManager { start: Instant::now(), soft: f64::MAX, hard: u64::MAX, fixed: true, node_limit: u64::MAX }
    }

    /// `move_number` is the full-move number of the game, starting at 1.
    pub fn new(c: &Clock, overhead: u64, move_number: u32) -> Self {
        let mut tm = Self::unlimited();
        tm.node_limit = c.nodes.unwrap_or(u64::MAX);
        if let Some(t) = c.move_time {
            tm.hard = t.saturating_sub(overhead).max(1);
        } else if let Some(t) = c.time {
            let t = t.saturating_sub(overhead).max(1) as f64;
            let inc = c.inc as f64;
            let (soft, hard) = match c.moves_to_go {
                Some(n) => {
                    let n = n.clamp(1, 40) as f64;
                    let base = t / n + 0.75 * inc;
                    (0.8 * base, if n < 2.0 { 0.9 * t } else { (4.0 * base).min(0.7 * t) })
                }
                None => {
                    // A share of what remains, so it can never run out. The share
                    // grows from 0.6 to 1.3 times 1/18 as the game goes on: the
                    // middlegame needs the time more than the opening does.
                    let phase = 1.3 - 0.75 * (-(move_number as f64) / 22.0).exp();
                    let base = phase * t / 18.0 + 0.85 * inc;
                    (0.7 * base, (4.0 * base).min(0.5 * t))
                }
            };
            tm.fixed = false;
            tm.hard = hard.max(1.0) as u64;
            tm.soft = soft.min(hard);
        }
        tm
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    #[inline]
    pub fn hard_limit_reached(&self) -> bool {
        self.hard != u64::MAX && self.elapsed_ms() >= self.hard
    }

    /// Called after each finished iteration.
    /// `effort` is the share of nodes spent on the best move, `drop` how much
    /// the score fell since the last iteration.
    pub fn should_stop(&self, depth: i32, stability: i32, effort: f64, drop: i32, legal: usize) -> bool {
        if self.fixed {
            return false;
        }
        if legal == 1 {
            return true;
        }
        if depth < 5 {
            return self.elapsed_ms() as f64 >= self.soft * 2.0;
        }
        let stable = 1.45 - 0.09 * stability.min(8) as f64;
        let effort = (2.1 - 1.55 * effort).clamp(0.55, 1.8);
        let falling = (1.0 + drop as f64 / 120.0).clamp(0.8, 1.6);
        self.elapsed_ms() as f64 >= (self.soft * stable * effort * falling).min(self.hard as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spends_more_later_but_never_too_much() {
        let at = |time, inc, n| {
            TimeManager::new(&Clock { time: Some(time), inc, ..Clock::default() }, 30, n)
        };
        let (opening, middle, late) = (at(300_000, 3000, 1), at(300_000, 3000, 25), at(300_000, 3000, 60));
        assert!(opening.soft < 0.7 * middle.soft && middle.soft < late.soft);
        for time in [0, 1, 20, 50, 200, 1000, 60_000] {
            for inc in [0, 10, 5000] {
                for n in [0, 1, 40, 500, u32::MAX] {
                    let tm = at(time, inc, n);
                    let left = time.saturating_sub(30).max(1);
                    assert!(tm.hard >= 1 && tm.hard <= (left / 2).max(1), "{time} {inc} {n}");
                    assert!(tm.soft <= tm.hard as f64 + 1.0);
                }
            }
        }
    }
}
