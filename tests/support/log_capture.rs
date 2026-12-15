//! Log capture for tests, standing in for GLib's g_test_expect_message and for
//! GLib tests making warnings fatal.
//!
//! `init()` installs a `log` logger (once per test process) that records every
//! record from the `rustpods` crate at info level and above (debug passes, as
//! GLib lets debug messages through expectations) and echoes it to stderr.
#![allow(dead_code)]

use std::sync::{Mutex, Once};

use log::{Level, LevelFilter, Log, Metadata, Record};

/// (thread, level, message): tests in one binary run on parallel threads, each
/// only sees what its own thread logged.
static RECORDS: Mutex<Vec<(std::thread::ThreadId, Level, String)>> = Mutex::new(Vec::new());
static INIT: Once = Once::new();

struct Capture;

impl Log for Capture {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= Level::Debug
    }

    fn log(&self, record: &Record) {
        if !record.target().starts_with("rustpods") {
            return;
        }
        let message = record.args().to_string();
        eprintln!("[{}] {}: {}", record.level(), record.target(), message);
        {
            RECORDS
                .lock()
                .unwrap()
                .push((std::thread::current().id(), record.level(), message));
        }
    }

    fn flush(&self) {}
}

pub fn init() {
    INIT.call_once(|| {
        log::set_boxed_logger(Box::new(Capture)).unwrap();
        log::set_max_level(LevelFilter::Debug);
    });
}

/// Takes (and forgets) what this thread logged (debug included)
pub fn take() -> Vec<(Level, String)> {
    let me = std::thread::current().id();
    let mut all = RECORDS.lock().unwrap();
    let (mine, rest): (Vec<_>, Vec<_>) = all.drain(..).partition(|(t, _, _)| *t == me);
    *all = rest;
    mine.into_iter().map(|(_, l, m)| (l, m)).collect()
}

pub fn clear() {
    take();
}

/// GLib-like simple pattern: '*' matches any run, '?' any one character
pub fn pattern_match(pattern: &str, text: &str) -> bool {
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => (0..=t.len()).any(|i| go(&p[1..], &t[i..])),
            Some('?') => !t.is_empty() && go(&p[1..], &t[1..]),
            Some(c) => t.first() == Some(c) && go(&p[1..], &t[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    go(&p, &t)
}

/// g_test_expect_message + g_test_assert_expected_messages: since the last
/// take/clear, the messages logged at info level and above were exactly these
/// (level, pattern), in order
pub fn assert_exactly(expected: &[(Level, &str)]) {
    let got: Vec<_> = take()
        .into_iter()
        .filter(|(l, _)| *l <= Level::Info)
        .collect();
    assert_eq!(
        got.len(),
        expected.len(),
        "expected messages {:?}, got {:?}",
        expected,
        got
    );
    for ((level, message), (exp_level, pattern)) in got.iter().zip(expected) {
        assert!(
            level == exp_level && pattern_match(pattern, message),
            "expected {:?} {:?}, got {:?} {:?}",
            exp_level,
            pattern,
            level,
            message
        );
    }
}

/// GLib tests abort on any unexpected warning: none since the last take/clear
/// (and forget the rest)
pub fn assert_no_warnings() {
    let warnings: Vec<_> = take()
        .into_iter()
        .filter(|(level, _)| *level <= Level::Warn)
        .collect();
    assert!(warnings.is_empty(), "unexpected warnings: {:?}", warnings);
}

/// This thread's records at `level` since the last call.
pub fn take_level(level: Level) -> Vec<String> {
    take()
        .into_iter()
        .filter(|(l, _)| *l == level)
        .map(|(_, m)| m)
        .collect()
}
