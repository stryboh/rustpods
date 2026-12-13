//! Port of daemon/src/battery_estimator.c
//!
//! Remaining listening time estimate.
//!
//! Battery levels drop by 1% every 2-5 minutes, so the discharge rate
//! measured over a few minutes is mostly noise. Instead, each pair of AirPods
//! learns its own typical discharge rate from past listening sessions and
//! the estimate is simply level / learned rate. The rate of a session is the
//! slope of a linear regression over its level changes; sessions are blended
//! into the learned rate with a weight growing with their duration.
//!
//! No rated battery life is needed: until a first session has been learned,
//! the estimate comes from the current session once it is long enough, and
//! is unknown before that.

/// A session teaches the rate (or gives a first estimate) only once it is
/// long enough to be reliable
pub const BATTERY_ESTIMATOR_MIN_SESSION_SEC: i64 = 20 * 60;
pub const BATTERY_ESTIMATOR_MIN_SESSION_DROP: i32 = 3;

/// Weight of the latest session in the learned rate, reached for sessions
/// of BATTERY_ESTIMATOR_FULL_WEIGHT_SEC or more (proportional below)
pub const BATTERY_ESTIMATOR_LEARNING_RATE: f64 = 0.4;
pub const BATTERY_ESTIMATOR_FULL_WEIGHT_SEC: i64 = 60 * 60;

/// Plausible discharge rates (%/h); anything outside is a bogus session
pub const BATTERY_ESTIMATOR_MIN_RATE: f64 = 2.0;
pub const BATTERY_ESTIMATOR_MAX_RATE: f64 = 60.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatteryPod {
    Left = 0,
    Right = 1,
}

pub const BATTERY_POD_COUNT: usize = 2;

/// Discharge session of one pod. Level changes feed running sums for a
/// least-squares fit (time in hours since the first change), so no sample
/// needs to be stored.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DischargeSession {
    pub active: bool,
    pub last_level: i32,
    /// -1 until the level first drops
    pub first_change_sec: i64,
    pub first_change_level: i32,
    pub last_change_sec: i64,
    pub n: i32,
    pub sum_t: f64,
    pub sum_l: f64,
    pub sum_tt: f64,
    pub sum_tl: f64,
}

impl Default for DischargeSession {
    fn default() -> Self {
        Self {
            active: false,
            last_level: 0,
            first_change_sec: -1,
            first_change_level: 0,
            last_change_sec: 0,
            n: 0,
            sum_t: 0.0,
            sum_l: 0.0,
            sum_tt: 0.0,
            sum_tl: 0.0,
        }
    }
}

impl DischargeSession {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Discharge rate (%/h) of a session, None if it is too short or bogus
    fn rate(&self) -> Option<f64> {
        if self.n < 3
            || self.last_change_sec - self.first_change_sec < BATTERY_ESTIMATOR_MIN_SESSION_SEC
            || self.first_change_level - self.last_level < BATTERY_ESTIMATOR_MIN_SESSION_DROP
        {
            return None;
        }

        let n = self.n as f64;
        let denominator = n * self.sum_tt - self.sum_t * self.sum_t;
        if denominator <= 0.0 {
            return None;
        }

        // Least-squares slope of level over time; levels go down
        let slope = -(n * self.sum_tl - self.sum_t * self.sum_l) / denominator;
        if !(BATTERY_ESTIMATOR_MIN_RATE..=BATTERY_ESTIMATOR_MAX_RATE).contains(&slope) {
            return None;
        }
        Some(slope)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct BatteryEstimator {
    /// Learned discharge rate, %/h; 0 = none yet
    pub drain_rate: f64,
    pub pods: [DischargeSession; BATTERY_POD_COUNT],
}

impl BatteryEstimator {
    /// battery_estimator_init
    pub fn new(drain_rate: f64) -> Self {
        Self {
            drain_rate: if drain_rate > 0.0 { drain_rate } else { 0.0 },
            pods: [DischargeSession::default(); BATTERY_POD_COUNT],
        }
    }

    /// Learn from a finished session, then forget it
    fn session_finish(&mut self, pod: usize) -> bool {
        let session = self.pods[pod];
        let mut learned = false;

        if session.active {
            if let Some(rate) = session.rate() {
                if self.drain_rate <= 0.0 {
                    self.drain_rate = rate;
                } else {
                    let duration = (session.last_change_sec - session.first_change_sec) as f64;
                    let weight = BATTERY_ESTIMATOR_LEARNING_RATE
                        * f64::min(1.0, duration / BATTERY_ESTIMATOR_FULL_WEIGHT_SEC as f64);
                    self.drain_rate = (1.0 - weight) * self.drain_rate + weight * rate;
                }
                learned = true;
            }
        }

        self.pods[pod].reset();
        learned
    }

    /// Feed a battery report for one pod (time in seconds, monotonic).
    /// Returns true if a finished session changed the learned rate.
    pub fn update(&mut self, pod: BatteryPod, now_sec: i64, level: i32, discharging: bool) -> bool {
        let p = pod as usize;

        if !discharging || level < 0 {
            return self.session_finish(p);
        }

        if self.pods[p].active && level > self.pods[p].last_level {
            // Charged in between: this is a new session
            let learned = self.session_finish(p);
            self.pods[p].active = true;
            self.pods[p].last_level = level;
            return learned;
        }

        let session = &mut self.pods[p];
        if !session.active {
            session.reset();
            session.active = true;
            session.last_level = level;
            return false;
        }

        if level < session.last_level {
            // Time counts from the first drop: the starting level may have
            // been reached long before the session began
            if session.first_change_sec < 0 {
                session.first_change_sec = now_sec;
                session.first_change_level = level;
            }

            let t = (now_sec - session.first_change_sec) as f64 / 3600.0;
            session.n += 1;
            session.sum_t += t;
            session.sum_l += level as f64;
            session.sum_tt += t * t;
            session.sum_tl += t * level as f64;
            session.last_change_sec = now_sec;
            session.last_level = level;
        }

        false
    }

    /// End every running session, e.g. on disconnection.
    /// Returns true if the learned rate changed.
    pub fn finish(&mut self) -> bool {
        let mut learned = false;
        for i in 0..BATTERY_POD_COUNT {
            learned |= self.session_finish(i);
        }
        learned
    }

    /// Listening time left, in minutes, for a battery level; -1 if unknown
    /// (nothing learned yet and no long enough session running)
    pub fn minutes_left(&self, level: i32) -> i32 {
        if level < 0 {
            return -1;
        }

        let mut rate = self.drain_rate;

        // Nothing learned yet: fall back on a running session if long enough
        if rate <= 0.0 {
            for session in &self.pods {
                if let Some(value) = session.rate() {
                    if value > rate {
                        rate = value; // The faster pod runs out first
                    }
                }
            }
            if rate <= 0.0 {
                return -1;
            }
        }

        (level as f64 / rate * 60.0).round() as i32
    }
}
