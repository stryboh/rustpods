//! Port of daemon/tests/test_hd_mic.c: the automatic gain, and the system's
//! FFmpeg opening the AAC-ELD decoder (a distribution package fails here,
//! not on users). No PipeWire: package builders don't run it.
#![cfg(feature = "hd-mic")]

use rustpods::hd_mic::{hd_mic_can_decode, hd_mic_next_gain};

/// Soft speech gets the full +24 dB; a frame that would clip lowers the gain
/// at once, never under x1; it comes back slowly
#[test]
fn gain() {
    assert_eq!(hd_mic_next_gain(16.0, 0.005), 16.0);
    assert_eq!(hd_mic_next_gain(16.0, 0.0), 16.0);

    let loud = hd_mic_next_gain(16.0, 0.25);
    assert!((loud - 2.0).abs() <= 1e-6);
    assert!(0.25 * loud <= 1.0);
    assert_eq!(hd_mic_next_gain(16.0, 0.9), 1.0);

    let mut gain = loud;
    let mut frames = 0;
    while gain < 16.0 && frames < 1000 {
        gain = hd_mic_next_gain(gain, 0.005);
        frames += 1;
    }
    // 7.5 ms frames: from x2 to x16 in about 1.5 s
    assert!(frames > 150);
    assert!(frames < 250);
}

#[test]
fn decoder() {
    assert!(hd_mic_can_decode());
}
