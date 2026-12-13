//! Port of daemon/tests/test_battery_estimator.c: remaining listening time

use rustpods::battery_estimator::{BatteryEstimator, BatteryPod};

/// Left pod level changes (seconds since the session start, level) logged by
/// the daemon with AirPods Pro 2 USB-C, noise cancellation on (2026-09-28)
const REAL_SESSION: [(i64, i32); 18] = [
    (0, 100),
    (40, 99),
    (162, 98),
    (345, 97),
    (527, 96),
    (769, 95),
    (1012, 94),
    (1194, 93),
    (1376, 92),
    (1558, 91),
    (1801, 90),
    (1983, 89),
    (2044, 88),
    (2165, 87),
    (2408, 86),
    (2590, 85),
    (2772, 84),
    (3015, 83),
];

fn feed_real_session(e: &mut BatteryEstimator, offset: i64) {
    for (sec, level) in REAL_SESSION {
        e.update(BatteryPod::Left, offset + sec, level, true);
    }
}

fn assert_close(a: f64, b: f64, eps: f64) {
    assert!((a - b).abs() <= eps, "{a} != {b} (±{eps})");
}

#[test]
fn first_session_sets_rate() {
    let mut e = BatteryEstimator::new(0.0); // Never seen these AirPods
    feed_real_session(&mut e, 1000);
    assert!(e.finish());
    // Regression slope from the first drop: 19.35 %/h
    assert_close(e.drain_rate, 19.349, 0.001);
}

#[test]
fn session_blends_into_learned_rate() {
    let mut e = BatteryEstimator::new(25.0);
    feed_real_session(&mut e, 1000);
    assert!(e.finish());
    // 49.6 min session: weight 0.4 * 49.6/60 = 0.33
    let w = 0.4 * (2975.0 / 3600.0);
    assert_close(e.drain_rate, (1.0 - w) * 25.0 + w * 19.349, 0.001);
}

#[test]
fn estimate_before_anything_learned() {
    let mut e = BatteryEstimator::new(0.0);
    // First 10 minutes: not enough to say anything
    for (sec, level) in REAL_SESSION.iter().copied().take_while(|(s, _)| *s <= 600) {
        e.update(BatteryPod::Left, sec, level, true);
    }
    assert_eq!(e.minutes_left(96), -1);

    // After 20 minutes, the running session gives an estimate
    feed_real_session(&mut e, 0);
    let minutes = e.minutes_left(83);
    assert!(minutes > 83 * 60 / 25);
    assert!(minutes < 83 * 60 / 15);
}

#[test]
fn charging_ends_session() {
    let mut e = BatteryEstimator::new(20.0);
    feed_real_session(&mut e, 0);
    // Back in the case: the session is over and teaches the rate
    assert!(e.update(BatteryPod::Left, 3100, 83, false));
    assert!(!e.pods[BatteryPod::Left as usize].active);
    assert_ne!(e.drain_rate, 20.0);
}

#[test]
fn short_session_is_ignored() {
    let mut e = BatteryEstimator::new(20.0);
    // 10 minutes, 3%: too short to be reliable
    e.update(BatteryPod::Right, 0, 80, true);
    e.update(BatteryPod::Right, 60, 79, true);
    e.update(BatteryPod::Right, 360, 78, true);
    e.update(BatteryPod::Right, 660, 77, true);
    assert!(!e.finish());
    assert_eq!(e.drain_rate, 20.0);
}

#[test]
fn level_increase_restarts_session() {
    let mut e = BatteryEstimator::new(20.0);
    e.update(BatteryPod::Left, 0, 60, true);
    e.update(BatteryPod::Left, 600, 58, true);
    // Charged briefly between two reports: start over, learn nothing
    e.update(BatteryPod::Left, 4000, 70, true);
    assert_eq!(e.pods[BatteryPod::Left as usize].last_level, 70);
    assert_eq!(e.pods[BatteryPod::Left as usize].first_change_sec, -1);
    assert!(!e.finish());
    assert_eq!(e.drain_rate, 20.0);
}

#[test]
fn bogus_rate_is_ignored() {
    let mut e = BatteryEstimator::new(20.0);
    // 50% in 21 minutes (~143 %/h) cannot be a real listening session
    e.update(BatteryPod::Left, 0, 90, true);
    e.update(BatteryPod::Left, 60, 89, true);
    e.update(BatteryPod::Left, 700, 60, true);
    e.update(BatteryPod::Left, 60 + 21 * 60, 39, true);
    assert!(!e.finish());
    assert_eq!(e.drain_rate, 20.0);
}

#[test]
fn minutes_left() {
    let e = BatteryEstimator::new(20.0);
    assert_eq!(e.minutes_left(50), 150);
    assert_eq!(e.minutes_left(0), 0);
    assert_eq!(e.minutes_left(-1), -1);
}
