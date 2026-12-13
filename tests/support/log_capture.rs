//! Captures `log` records in tests (the Rust side of C's
//! g_test_expect_message). Records are kept per thread, as cargo runs tests
//! in parallel threads.
#![allow(dead_code)]

use std::sync::Mutex;
use std::thread::{self, ThreadId};

use log::{Level, LevelFilter, Log, Metadata, Record};

static RECORDS: Mutex<Vec<(ThreadId, Level, String)>> = Mutex::new(Vec::new());

struct Capture;

impl Log for Capture {
    fn enabled(&self, _: &Metadata) -> bool {
        true
    }
    fn log(&self, record: &Record) {
        RECORDS
            .lock()
            .unwrap()
            .push((thread::current().id(), record.level(), record.args().to_string()));
    }
    fn flush(&self) {}
}

static CAPTURE: Capture = Capture;

/// Installs the capturing logger (once per test binary) and forgets this
/// thread's earlier records.
pub fn init() {
    let _ = log::set_logger(&CAPTURE);
    log::set_max_level(LevelFilter::Trace);
    take();
}

/// This thread's records since the last call, oldest first.
pub fn take() -> Vec<(Level, String)> {
    let me = thread::current().id();
    let mut all = RECORDS.lock().unwrap();
    let mut mine = Vec::new();
    all.retain(|(t, l, m)| {
        if *t == me {
            mine.push((*l, m.clone()));
            false
        } else {
            true
        }
    });
    mine
}

/// This thread's records at `level` since the last call.
pub fn take_level(level: Level) -> Vec<String> {
    take().into_iter().filter(|(l, _)| *l == level).map(|(_, m)| m).collect()
}
