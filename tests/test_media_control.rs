//! Port of daemon/tests/test_media_control.c: pause/resume on ear detection,
//! against fake MPRIS players on a private bus. Each fake player answers from
//! its own thread, so that a slow or frozen one can be simulated.
//!
//! The cases share one private bus (gio::TestDBus) and the default main
//! context, so they run in sequence inside one #[test], like the C runner.

#[path = "support/wait.rs"]
mod wait;

use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gio::prelude::*;
use rustpods::media_control::{EarPauseMode, MediaControl};
use wait::{run_for, wait_for};

const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";

const PLAYER_XML: &str = concat!(
    "<node>",
    "  <interface name='org.mpris.MediaPlayer2.Player'>",
    "    <method name='Play'/>",
    "    <method name='Pause'/>",
    "    <method name='Next'/>",
    "    <method name='Previous'/>",
    "    <method name='Seek'><arg name='Offset' type='x' direction='in'/></method>",
    "    <property name='PlaybackStatus' type='s' access='read'/>",
    "  </interface>",
    "</node>",
);

/* ============================================================================
 * Fake MPRIS player
 * ========================================================================== */

#[derive(Default)]
struct PlayerData {
    status: String, /* "Playing", "Paused", "Stopped" */
    plays: i32,
    pauses: i32,
    nexts: i32,
    previouses: i32,
    seek_offset: i64,
}

struct FakePlayer {
    thread: Option<JoinHandle<()>>,
    main_loop: glib::MainLoop,
    connection: gio::DBusConnection,
    data: Arc<Mutex<PlayerData>>,
}

impl FakePlayer {
    fn new_delayed(address: &str, id: &str, status: &str, delay_ms: u64) -> FakePlayer {
        let name = format!("org.mpris.MediaPlayer2.{id}");
        let data = Arc::new(Mutex::new(PlayerData {
            status: status.to_owned(),
            ..Default::default()
        }));
        let context = glib::MainContext::new();
        let main_loop = glib::MainLoop::new(Some(&context), false);
        let (ready_tx, ready_rx) = mpsc::channel::<gio::DBusConnection>();

        let thread_data = data.clone();
        let thread_loop = main_loop.clone();
        let address = address.to_owned();
        let thread = std::thread::Builder::new()
            .name(id.to_owned())
            .spawn(move || {
                context
                    .with_thread_default(|| {
                        let connection = gio::DBusConnection::for_address_sync(
                            &address,
                            gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                                | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                            None,
                            gio::Cancellable::NONE,
                        )
                        .expect("fake player connects to the test bus");

                        let info = gio::DBusNodeInfo::for_xml(PLAYER_XML).unwrap();
                        let method_data = thread_data.clone();
                        let prop_data = thread_data.clone();
                        let _registration = connection
                            .register_object(MPRIS_PATH, &info.interfaces()[0])
                            .method_call(move |_c, _s, _p, _i, method, params, invocation| {
                                if delay_ms > 0 {
                                    std::thread::sleep(Duration::from_millis(delay_ms));
                                }
                                {
                                    let mut d = method_data.lock().unwrap();
                                    match method {
                                        "Seek" => d.seek_offset = params.get::<(i64,)>().unwrap().0,
                                        "Next" => d.nexts += 1,
                                        "Previous" => d.previouses += 1,
                                        "Play" => {
                                            d.plays += 1;
                                            d.status = "Playing".into();
                                        }
                                        _ => {
                                            d.pauses += 1;
                                            d.status = "Paused".into();
                                        }
                                    }
                                }
                                invocation.return_value(None);
                            })
                            .property(move |_c, _s, _p, _i, _prop| {
                                if delay_ms > 0 {
                                    std::thread::sleep(Duration::from_millis(delay_ms));
                                }
                                prop_data.lock().unwrap().status.to_variant()
                            })
                            .build()
                            .unwrap();

                        let ready_conn = connection.clone();
                        let owner = gio::bus_own_name_on_connection(
                            &connection,
                            &name,
                            gio::BusNameOwnerFlags::NONE,
                            move |_, _| {
                                let _ = ready_tx.send(ready_conn.clone());
                            },
                            |_, _| {},
                        );

                        thread_loop.run();

                        gio::bus_unown_name(owner);
                        let _ = connection.flush_sync(gio::Cancellable::NONE);
                        let _ = connection.close_sync(gio::Cancellable::NONE);
                    })
                    .unwrap();
            })
            .unwrap();

        let connection = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("fake player owns its name");
        FakePlayer {
            thread: Some(thread),
            main_loop,
            connection,
            data,
        }
    }

    fn new(address: &str, id: &str, status: &str) -> FakePlayer {
        FakePlayer::new_delayed(address, id, status, 0)
    }

    /* The player quits: it leaves the bus, its counts stay readable */
    fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.main_loop.quit();
            thread.join().unwrap();
        }
    }

    fn set_status(&self, status: &str) {
        self.data.lock().unwrap().status = status.to_owned();
    }

    fn status(&self) -> String {
        self.data.lock().unwrap().status.clone()
    }

    /* The player changes its status and tells it, as real players do; with_volume:
     * another property changes in the same signal */
    fn announce(&self, status: &str, with_volume: bool) {
        self.set_status(status);
        let mut entries = vec![glib::Variant::from_dict_entry(
            &"PlaybackStatus".to_variant(),
            &glib::Variant::from_variant(&status.to_variant()),
        )];
        if with_volume {
            entries.push(glib::Variant::from_dict_entry(
                &"Volume".to_variant(),
                &glib::Variant::from_variant(&0.5f64.to_variant()),
            ));
        }
        let changed = glib::Variant::array_from_iter_with_type(
            glib::VariantTy::new("{sv}").unwrap(),
            entries,
        );
        let params = glib::Variant::tuple_from_iter([
            PLAYER_INTERFACE.to_variant(),
            changed,
            Vec::<String>::new().to_variant(),
        ]);
        self.connection
            .emit_signal(
                None,
                MPRIS_PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                Some(&params),
            )
            .unwrap();
    }

    fn start(&self) {
        self.announce("Playing", false);
    }

    fn plays(&self) -> i32 {
        self.data.lock().unwrap().plays
    }

    fn pauses(&self) -> i32 {
        self.data.lock().unwrap().pauses
    }

    fn skips(&self, next: bool) -> i32 {
        let d = self.data.lock().unwrap();
        if next {
            d.nexts
        } else {
            d.previouses
        }
    }
}

impl Drop for FakePlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

/* ============================================================================
 * Tests
 * ========================================================================== */

/* The pods move, and the players have time to answer */
fn ears(mc: &MediaControl, left: bool, right: bool) {
    mc.on_ear_detection_changed(left, right);
    run_for(50);
}

fn new_mc() -> MediaControl {
    MediaControl::new().expect("media control on the test bus")
}

fn test_one_out(bus: &str) {
    let player = FakePlayer::new(bus, "one", "Playing");
    let mc = new_mc();

    ears(&mc, true, true);
    ears(&mc, false, true);
    assert_eq!(player.pauses(), 1);

    ears(&mc, true, true);
    assert_eq!(player.plays(), 1);

    drop(mc);
}

/* Not in C: the AirPods play from another device (an iPhone call): a bud
 * out and back in leaves the players here alone. 2026-12-15, the music
 * resumed this way took the AirPods from the call. */
fn test_elsewhere(bus: &str) {
    let player = FakePlayer::new(bus, "elsewhere", "Playing");
    let mc = new_mc();

    ears(&mc, true, true);
    mc.set_elsewhere(true);
    ears(&mc, false, true);
    ears(&mc, true, true);
    assert_eq!(player.pauses(), 0);
    assert_eq!(player.plays(), 0);

    /* Back here: ear detection works again, from the buds' current state */
    mc.set_elsewhere(false);
    ears(&mc, false, true);
    assert_eq!(player.pauses(), 1);
    ears(&mc, true, true);
    assert_eq!(player.plays(), 1);

    drop(mc);
}

/* A player the user had paused stays paused */
fn test_resumes_only_what_it_paused(bus: &str) {
    let music = FakePlayer::new(bus, "music", "Playing");
    let video = FakePlayer::new(bus, "video", "Paused");
    let mc = new_mc();

    ears(&mc, true, true);
    ears(&mc, true, false);
    ears(&mc, true, true);

    assert_eq!(music.pauses(), 1);
    assert_eq!(music.plays(), 1);
    assert_eq!(video.pauses(), 0);
    assert_eq!(video.plays(), 0);
}

fn test_both_out(bus: &str) {
    let player = FakePlayer::new(bus, "both", "Playing");
    let mc = new_mc();
    mc.set_ear_pause_mode(EarPauseMode::BothOut);

    ears(&mc, true, true);
    ears(&mc, false, true);
    assert_eq!(player.pauses(), 0);

    ears(&mc, false, false);
    assert_eq!(player.pauses(), 1);

    /* One back in is enough to listen again */
    ears(&mc, false, true);
    assert_eq!(player.plays(), 1);
}

fn test_disabled(bus: &str) {
    let player = FakePlayer::new(bus, "disabled", "Playing");
    let mc = new_mc();
    mc.set_ear_pause_mode(EarPauseMode::Disabled);

    ears(&mc, true, true);
    ears(&mc, false, false);
    ears(&mc, true, true);
    assert_eq!(player.pauses(), 0);
    assert_eq!(player.plays(), 0);
}

/* Only changes count: AirPods connecting with a pod out don't pause */
fn test_first_state_is_not_a_change(bus: &str) {
    let player = FakePlayer::new(bus, "first", "Playing");
    let mc = new_mc();

    ears(&mc, false, true);
    assert_eq!(player.pauses(), 0);
}

/* A new session doesn't continue the last one: AirPods that left in the
 * ears and come back in their case pause nothing, and what was paused
 * before is not resumed */
fn test_session_ended(bus: &str) {
    let player = FakePlayer::new(bus, "session", "Playing");
    let mc = new_mc();

    ears(&mc, true, true);
    mc.session_ended();
    ears(&mc, false, false);
    assert_eq!(player.pauses(), 0);

    ears(&mc, true, true);
    ears(&mc, false, true);
    assert_eq!(player.pauses(), 1);
    mc.session_ended();
    ears(&mc, false, true);
    ears(&mc, true, true);
    assert_eq!(player.plays(), 0);
}

/* Taken out again after the user resumed by hand: paused again */
fn test_pause_after_manual_resume(bus: &str) {
    let player = FakePlayer::new(bus, "manual", "Playing");
    let mc = new_mc();

    ears(&mc, true, true);
    ears(&mc, false, true);
    player.set_status("Playing"); /* Resumed by hand, pod still out */
    ears(&mc, true, true);
    ears(&mc, false, true);
    assert_eq!(player.pauses(), 2);
}

fn counting_callback(mc: &MediaControl) -> std::rc::Rc<std::cell::Cell<i32>> {
    let started = std::rc::Rc::new(std::cell::Cell::new(0));
    let s = started.clone();
    mc.set_playback_started_callback(Some(Box::new(move || s.set(s.get() + 1))));
    started
}

fn test_playback_started(bus: &str) {
    let player = FakePlayer::new(bus, "started", "Stopped");
    let mc = new_mc();
    let started = counting_callback(&mc);

    player.start();
    wait_for(|| started.get() >= 1);
    assert_eq!(started.get(), 1);
}

/* Players say "Playing" again when the audio route changes: only a change
 * to "Playing" is a start, or the AirPods are taken back from the phone */
fn test_playing_again_is_not_a_start(bus: &str) {
    let player = FakePlayer::new(bus, "again", "Stopped");
    let mc = new_mc();
    let started = counting_callback(&mc);

    player.announce("Playing", false);
    wait_for(|| started.get() >= 1);

    player.announce("Playing", true);
    run_for(100);
    assert_eq!(started.get(), 1);

    player.announce("Paused", false);
    player.announce("Playing", false);
    wait_for(|| started.get() >= 2);
    run_for(100);
    assert_eq!(started.get(), 2);
}

/* Something plays here until it pauses, or quits while playing */
fn test_is_playing(bus: &str) {
    let mut player = FakePlayer::new(bus, "is-playing", "Stopped");
    let mc = new_mc();
    let _started = counting_callback(&mc);
    assert!(!mc.is_playing());

    player.start();
    assert!(wait_for(|| mc.is_playing()));
    player.announce("Paused", false);
    assert!(wait_for(|| !mc.is_playing()));

    player.start();
    assert!(wait_for(|| mc.is_playing()));
    player.stop();
    assert!(wait_for(|| !mc.is_playing()));
}

/* Stem presses change the track of the player that plays, else of the last
 * one used; nothing known: nothing happens */
fn test_skip(bus: &str) {
    let music = FakePlayer::new(bus, "skip-music", "Stopped");
    let video = FakePlayer::new(bus, "skip-video", "Stopped");
    let mc = new_mc();

    mc.skip(true);
    run_for(100);
    assert_eq!(music.skips(true) + video.skips(true), 0);

    music.start();
    wait_for(|| mc.is_playing());
    video.announce("Paused", false);
    run_for(100);
    mc.skip(true);
    wait_for(|| music.skips(true) == 1);
    assert_eq!(music.skips(true), 1);
    assert_eq!(video.skips(true), 0);

    /* Nothing plays: the video changed last */
    music.announce("Paused", false);
    wait_for(|| !mc.is_playing());
    video.announce("Paused", false);
    run_for(100);
    mc.skip(false);
    wait_for(|| video.skips(false) == 1);
    assert_eq!(video.skips(false), 1);
    assert_eq!(music.skips(false), 0);
}

/* A frozen player must not hold the daemon nor the other players */
fn test_frozen_player(bus: &str) {
    let frozen = FakePlayer::new_delayed(bus, "frozen", "Playing", 2500);
    let music = FakePlayer::new(bus, "music2", "Playing");
    let mc = new_mc();

    mc.on_ear_detection_changed(true, true);
    let start = Instant::now();
    mc.on_ear_detection_changed(false, true);
    assert!(start.elapsed() < Duration::from_millis(50));

    run_for(200);
    wait_for(|| music.pauses() >= 1);
    assert_eq!(music.pauses(), 1);

    drop(mc);
    drop(music);
    drop(frozen);
}

/* Pod out and back in before the player has paused: it ends up playing */
fn test_back_in_during_pause(bus: &str) {
    let slow = FakePlayer::new_delayed(bus, "slow", "Playing", 150);
    let mc = new_mc();

    mc.on_ear_detection_changed(true, true);
    mc.on_ear_detection_changed(false, true);
    run_for(200); /* Status read, pause sent but not answered yet */
    mc.on_ear_detection_changed(true, true);
    run_for(600);

    assert_eq!(slow.pauses(), 1);
    assert_eq!(slow.plays(), 1);
    assert_eq!(slow.status(), "Playing");
}

/* Another device borrowed the AirPods: paused, then resumed; the ears do
 * not resume it meanwhile */
fn test_handoff(bus: &str) {
    let player = FakePlayer::new(bus, "borrowed", "Playing");
    let mc = new_mc();

    mc.pause_for_handoff();
    run_for(200);
    wait_for(|| player.pauses() >= 1);
    assert_eq!(player.pauses(), 1);
    mc.on_ear_detection_changed(true, true);
    run_for(100);
    assert_eq!(player.plays(), 0);

    mc.resume_handoff();
    run_for(200);
    wait_for(|| player.plays() >= 1);
    assert_eq!(player.plays(), 1);
    assert_eq!(player.status(), "Playing");
}

/* The other device let go before a slow player answered the pause: the
 * player is not left paused */
fn test_handoff_resumed_during_pause(bus: &str) {
    let slow = FakePlayer::new_delayed(bus, "slowhandoff", "Playing", 150);
    let mc = new_mc();

    mc.pause_for_handoff();
    run_for(200); /* Status read, pause sent but not answered yet */
    mc.resume_handoff();
    run_for(600);

    assert_eq!(slow.pauses(), 1);
    assert_eq!(slow.plays(), 1);
    assert_eq!(slow.status(), "Playing");
}

/* Another instance of the same app took the player's name while paused:
 * it was not paused here, it must not start playing */
fn test_resume_goes_to_the_paused_owner(bus: &str) {
    let mut first = FakePlayer::new(bus, "same", "Playing");
    let mc = new_mc();

    ears(&mc, true, true);
    ears(&mc, false, true);
    assert_eq!(first.pauses(), 1);

    first.stop();
    let second = FakePlayer::new(bus, "same", "Paused");
    ears(&mc, true, true);
    run_for(100);
    assert_eq!(second.plays(), 0);
    assert_eq!(first.plays(), 0);
}

/* Freed with calls in flight: their answers must not reach it */
fn test_free_with_pending_calls(bus: &str) {
    let slow = FakePlayer::new_delayed(bus, "pending", "Playing", 100);
    let mc = new_mc();

    mc.on_ear_detection_changed(true, true);
    mc.on_ear_detection_changed(false, true);
    drop(mc);
    run_for(400);

    drop(slow);
}

/* Fell asleep: paused and rewound, and not resumed with the ears */
fn test_pause_for_sleep(bus: &str) {
    let player = FakePlayer::new(bus, "asleep", "Playing");
    let mc = new_mc();
    let slept = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let s = slept.clone();
    mc.set_paused_for_sleep_callback(Some(Box::new(move |p| s.borrow_mut().push(p.to_owned()))));

    ears(&mc, true, true);
    mc.pause_for_sleep(30);
    run_for(100);
    wait_for(|| player.pauses() >= 1);
    assert_eq!(player.pauses(), 1);
    wait_for(|| player.data.lock().unwrap().seek_offset != 0);
    assert_eq!(player.data.lock().unwrap().seek_offset, -30 * 1_000_000);
    /* Rust addition: the callback names the player */
    assert_eq!(slept.borrow().as_slice(), ["org.mpris.MediaPlayer2.asleep"]);

    ears(&mc, true, false);
    ears(&mc, true, true);
    assert_eq!(player.plays(), 0);
}

#[test]
fn media_control() {
    let _ = env_logger::builder().is_test(true).try_init();

    let test_bus = gio::TestDBus::new(gio::TestDBusFlags::NONE);
    test_bus.up();
    let bus = test_bus.bus_address().unwrap().to_string();

    #[allow(clippy::type_complexity)]
    let cases: &[(&str, fn(&str))] = &[
        ("/media/one-out", test_one_out),
        ("/media/elsewhere", test_elsewhere),
        (
            "/media/resumes-only-what-it-paused",
            test_resumes_only_what_it_paused,
        ),
        ("/media/both-out", test_both_out),
        ("/media/disabled", test_disabled),
        (
            "/media/first-state-is-not-a-change",
            test_first_state_is_not_a_change,
        ),
        ("/media/session-ended", test_session_ended),
        (
            "/media/pause-after-manual-resume",
            test_pause_after_manual_resume,
        ),
        ("/media/playback-started", test_playback_started),
        (
            "/media/playing-again-is-not-a-start",
            test_playing_again_is_not_a_start,
        ),
        ("/media/is-playing", test_is_playing),
        ("/media/skip", test_skip),
        ("/media/frozen-player", test_frozen_player),
        ("/media/back-in-during-pause", test_back_in_during_pause),
        ("/media/handoff", test_handoff),
        (
            "/media/handoff-resumed-during-pause",
            test_handoff_resumed_during_pause,
        ),
        (
            "/media/free-with-pending-calls",
            test_free_with_pending_calls,
        ),
        ("/media/pause-for-sleep", test_pause_for_sleep),
        (
            "/media/resume-goes-to-the-paused-owner",
            test_resume_goes_to_the_paused_owner,
        ),
    ];
    for (name, case) in cases {
        eprintln!("{name}");
        case(&bus);
        /* Let the players' departures reach the bus before the next case */
        run_for(20);
    }

    test_bus.down();
}
