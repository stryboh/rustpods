//! Port of daemon/src/hd_mic.c
//!
//! HD microphone: while the AirPods are connected and the option is on, a
//! PipeWire source "<their name> (HD)". Their AAC-ELD stream (64 kHz,
//! sent over AAP alongside A2DP, unlike the HFP microphone that degrades
//! playback) runs only while an application records from it: the links
//! leaving the source are counted in the PipeWire registry, the stream's own
//! state never tells when recording stops.
//!
//! Decoded with FFmpeg's AAC decoder, the system's (EarPort ships none).
//! Built only with the `hd-mic` cargo feature (meson option hd_mic); the
//! whole module is absent otherwise. `HdMic::new()` returns None when the
//! AAC decoder or PipeWire context cannot be created.
//!
//! Threading, as in C: everything runs on the GLib main loop thread. The
//! PipeWire loop is not run by a thread of its own: its fd is watched by a
//! GLib source that iterates it (`on_loop_ready`), so every PipeWire callback
//! (registry, core, stream control and process) runs on the GLib thread. The
//! stream is created without PW_STREAM_FLAG_RT_PROCESS, so PipeWire invokes
//! `process` on this (main) loop rather than on its data thread: the ring
//! buffer needs no lock.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ptr;
use std::rc::{Rc, Weak};
use std::time::Duration;

use ffmpeg_sys_next as ff;
use log::{info, warn};
use pipewire as pw;
use pw::spa;

pub use crate::aap_protocol::{AAP_PKT_MIC_START, AAP_PKT_MIC_STOP};

const RATE: u32 = 64000;
/// AudioSpecificConfig: AAC-ELD (object type 39), 48 kHz index, mono, 480
/// samples a frame. The decoder's rate doesn't matter: the AirPods send a
/// frame every 7.5 ms, so the samples are 64 kHz.
const ELD_ASC: [u8; 4] = [0xF8, 0xE6, 0x30, 0x00];
/// The raw stream is quiet (soft speech around -45 dBFS): automatic gain up
/// to +24 dB, aiming the peaks at -6 dBFS. Lowered at once on a frame that
/// would clip (measured before amplifying it), raised back over ~2 s.
const MAX_GAIN: f32 = 16.0;
const TARGET_PEAK: f32 = 0.5;
/// A frame (7.5 ms) each: x16 in 2 s
const GAIN_RELEASE: f32 = 1.0105;
/// The packets come in bursts (4 frames every 30 ms): keep some ahead
const RING_SIZE: usize = (RATE / 2) as usize;
const PRIME_SAMPLES: usize = (RATE * 40 / 1000) as usize;
const MAX_LATENCY_SAMPLES: usize = (RATE * 200 / 1000) as usize;
/// PipeWire went away: try again
const RETRY_S: u32 = 5;
/// No more recording this long before the AirPods' stream stops: an
/// application closing and reopening the source (a video call choosing its
/// input) sent stop/start bursts, then the output restart mid-call, after
/// which the AirPods stopped answering (22/11)
const HD_MIC_STOP_DELAY_MS: u64 = 2000;

const PADDING: usize = ff::AV_INPUT_BUFFER_PADDING_SIZE as usize;

/// Sends a packet to the AirPods
pub type SendFn = Box<dyn Fn(&[u8])>;

pub struct HdMicCallbacks {
    /// Send a packet to the AirPods
    pub send: SendFn,
    /// The AirPods' stream started (an application records) or stopped
    pub capture_changed: Box<dyn Fn(bool)>,
}

// ============================================================================
// FFmpeg decoder
// ============================================================================

struct Decoder {
    codec: *mut ff::AVCodecContext,
    packet: *mut ff::AVPacket,
    frame: *mut ff::AVFrame,
}

impl Decoder {
    /// open_decoder(): None if FFmpeg has no AAC decoder that opens AAC-ELD
    /// as planar float
    fn open() -> Option<Decoder> {
        // SAFETY: plain FFmpeg allocation calls; every pointer is checked
        // before use and owned by `dec`, which frees them all in Drop (also
        // on the early returns below).
        unsafe {
            let aac = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_AAC);
            let dec = Decoder {
                codec: if aac.is_null() {
                    ptr::null_mut()
                } else {
                    ff::avcodec_alloc_context3(aac)
                },
                packet: ff::av_packet_alloc(),
                frame: ff::av_frame_alloc(),
            };
            if dec.codec.is_null() || dec.packet.is_null() || dec.frame.is_null() {
                return None;
            }

            let extradata = ff::av_mallocz(ELD_ASC.len() + PADDING) as *mut u8;
            if extradata.is_null() {
                return None;
            }
            ptr::copy_nonoverlapping(ELD_ASC.as_ptr(), extradata, ELD_ASC.len());
            // Owned by the codec context from here (freed by avcodec_free_context)
            (*dec.codec).extradata = extradata;
            (*dec.codec).extradata_size = ELD_ASC.len() as i32;
            (*dec.codec).sample_rate = 48000;
            ff::av_channel_layout_default(&mut (*dec.codec).ch_layout, 1);
            if ff::avcodec_open2(dec.codec, aac, ptr::null_mut()) != 0
                || (*dec.codec).sample_fmt != ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP
            {
                return None;
            }
            Some(dec)
        }
    }

    fn flush(&self) {
        // SAFETY: codec is a valid, opened context (checked in open())
        unsafe { ff::avcodec_flush_buffers(self.codec) }
    }

    /// Decode one AAC-ELD frame; the samples (planar float, mono), or None for
    /// a lost frame
    fn decode(&self, frame: &[u8], out: &mut Vec<f32>) -> bool {
        let mut buf = [0u8; 256 + PADDING];
        let len = frame.len().min(256);
        buf[..len].copy_from_slice(&frame[..len]);
        // SAFETY: packet/frame/codec are valid (open()). The packet points at
        // `buf`, which outlives the send call and carries the zeroed padding
        // FFmpeg requires; the packet is not reference-counted (buf == NULL)
        // so FFmpeg copies the data. The frame's data[0] holds nb_samples
        // floats for the planar float format checked in open().
        unsafe {
            (*self.packet).data = buf.as_mut_ptr();
            (*self.packet).size = len as i32;
            let sent = ff::avcodec_send_packet(self.codec, self.packet);
            (*self.packet).data = ptr::null_mut();
            (*self.packet).size = 0;
            if sent < 0 || ff::avcodec_receive_frame(self.codec, self.frame) < 0 {
                return false;
            }
            let n = (*self.frame).nb_samples.max(0) as usize;
            let data = (*self.frame).data[0] as *const f32;
            out.clear();
            if !data.is_null() {
                out.extend_from_slice(std::slice::from_raw_parts(data, n));
            }
            true
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: the free functions accept NULL and reset the pointers
        unsafe {
            ff::avcodec_free_context(&mut self.codec);
            ff::av_packet_free(&mut self.packet);
            ff::av_frame_free(&mut self.frame);
        }
    }
}

/// Whether FFmpeg opens the AAC-ELD decoder (exposed for the tests)
pub fn hd_mic_can_decode() -> bool {
    Decoder::open().is_some()
}

/// The gain for a frame with this peak (0-1) after one with `gain`
/// (exposed for the tests)
pub fn hd_mic_next_gain(gain: f32, peak: f32) -> f32 {
    let mut wanted = if peak > TARGET_PEAK / MAX_GAIN {
        TARGET_PEAK / peak
    } else {
        MAX_GAIN
    };
    if wanted < 1.0 {
        wanted = 1.0;
    }
    if wanted < gain {
        wanted
    } else {
        wanted.min(gain * GAIN_RELEASE)
    }
}

// ============================================================================
// State
// ============================================================================

struct State {
    enabled: bool,
    connected: bool,
    /// The AirPods take commands: notifications on
    ready: bool,
    /// "<AirPods' name> (HD)"
    description: String,
    /// Links leaving our source (ids)
    links: HashSet<u32>,
    capturing: bool,
    /// The source's mute, whoever set it
    muted: bool,

    ring: Box<[f32]>,
    ring_read: usize,
    ring_fill: usize,
    primed: bool,
    gain: f32,
}

/// What of the PipeWire graph tells whether a filter behind a passive link
/// records. Not in C.
#[derive(Default)]
struct Graph {
    /// Node -> (owning client, an audio source)
    nodes: HashMap<u32, (u32, bool)>,
    /// Link -> (output node, input node)
    links: HashMap<u32, (u32, u32)>,
    /// Our passive links -> the node they feed (a filter's capture side)
    passive: HashMap<u32, u32>,
}

impl Graph {
    /// A filter fed by a passive link records when its own source, a node
    /// of the same client (a loopback or filter chain is one client), is
    /// linked to something. The passive link's state can't tell: once our
    /// stream runs it drives the filter too, so the link stays active after
    /// the last app stopped recording from the filter, which kept the
    /// AirPods' microphone open for good (the iPhone then lost their sound).
    fn filter_records(&self, filter: u32) -> bool {
        let Some(&(client, _)) = self.nodes.get(&filter) else {
            return false;
        };
        self.links.values().any(|&(out, input)| {
            out != filter
                && input != filter
                && matches!(self.nodes.get(&out), Some(&(c, true)) if c == client)
        })
    }
}

impl State {
    fn ring_push(&mut self, samples: &[f32]) {
        let peak = samples.iter().fold(0.0f32, |p, s| p.max(s.abs()));
        self.gain = hd_mic_next_gain(self.gain, peak);

        for &sample in samples {
            if self.ring_fill == RING_SIZE {
                self.ring_read = (self.ring_read + 1) % RING_SIZE;
                self.ring_fill -= 1;
            }
            let s = sample * self.gain;
            self.ring[(self.ring_read + self.ring_fill) % RING_SIZE] = s.clamp(-1.0, 1.0);
            self.ring_fill += 1;
        }
        // The AirPods' clock runs a little ahead of PipeWire's: drop the excess
        if self.ring_fill > MAX_LATENCY_SAMPLES {
            let drop = self.ring_fill - PRIME_SAMPLES;
            self.ring_read = (self.ring_read + drop) % RING_SIZE;
            self.ring_fill -= drop;
        }
    }
}

/// The PipeWire connection, while the source exists. Field order is the drop
/// order: listeners first, then the stream, the registry, the core.
struct PwConn {
    // Listeners are only held to keep the callbacks registered
    #[allow(dead_code)]
    stream_listener: pw::stream::StreamListener<()>,
    stream: pw::stream::StreamRc,
    registry_listener: Option<pw::registry::Listener>,
    registry: Option<pw::registry::RegistryRc>,
    #[allow(dead_code)]
    core_listener: pw::core::Listener,
    core: pw::core::CoreRc,
}

struct Inner {
    callbacks: HdMicCallbacks,
    state: RefCell<State>,
    decoder: Decoder,
    pw: RefCell<Option<PwConn>>,
    retry_id: RefCell<Option<glib::SourceId>>,
    /// Stopping once nothing records any more
    stop_id: RefCell<Option<glib::SourceId>>,
    loop_source: RefCell<Option<glib::SourceId>>,
    /// Inside a PipeWire callback: the connection is not destroyed from there
    in_pw_callback: Cell<bool>,
    /// Links leaving our source, bound to read link.passive (not in the
    /// registry's global properties). Not in C.
    link_proxies: RefCell<HashMap<u32, (pw::link::Link, pw::link::LinkListener)>>,
    /// Nodes and links, for the filters behind passive links. Not in C.
    graph: RefCell<Graph>,
    // Dropped last (see Drop for HdMic)
    context: pw::context::ContextRc,
    loop_: pw::loop_::LoopRc,
}

/// HD microphone (C: HdMic*); one owner, like C
pub struct HdMic {
    inner: Rc<Inner>,
}

// ============================================================================
// Capture
// ============================================================================

impl Inner {
    /// The stream's mute is the source's: GNOME shows it, the adapter applies it
    fn set_muted(&self, muted: bool) {
        let value = if muted { 1.0f32 } else { 0.0 };
        if let Some(conn) = self.pw.borrow().as_ref() {
            let _ = conn.stream.set_control(spa::sys::SPA_PROP_mute, &[value]);
        }
        self.state.borrow_mut().muted = muted;
    }

    fn start_capture(&self) {
        let ready = {
            let mut st = self.state.borrow_mut();
            st.capturing = true;
            st.ring_fill = 0;
            st.primed = false;
            st.gain = MAX_GAIN;
            st.ready
        };
        self.decoder.flush();
        if ready {
            info!("HD microphone: recording, starting the AirPods' stream");
            (self.callbacks.send)(&AAP_PKT_MIC_START);
        } else {
            info!("HD microphone: recording, waiting for the AirPods to be ready");
        }
        (self.callbacks.capture_changed)(true);
    }

    fn cancel_stop(&self) {
        if let Some(id) = self.stop_id.borrow_mut().take() {
            id.remove();
        }
    }

    fn stop_capture(&self) {
        self.cancel_stop();
        let (muted, send_stop) = {
            let mut st = self.state.borrow_mut();
            if !st.capturing {
                return;
            }
            st.capturing = false;
            (st.muted, st.connected && st.ready)
        };
        info!("HD microphone: no more recording, stopping the AirPods' stream");
        if muted {
            self.set_muted(false);
        }
        if send_stop {
            (self.callbacks.send)(&AAP_PKT_MIC_STOP);
        }
        (self.callbacks.capture_changed)(false);
    }

    // ========================================================================
    // PipeWire
    // ========================================================================

    fn on_process(&self, stream: &pw::stream::Stream) {
        // SAFETY: raw buffer API as in C (the safe Buffer lacks `requested`
        // in this crate configuration). The buffer is dequeued and queued
        // back on this thread within the process callback; datas[0] and its
        // chunk are valid while we own the buffer. The memory was negotiated
        // as F32 mono with MAP_BUFFERS (mapped, float-aligned); only whole
        // floats within maxsize are written.
        unsafe {
            let b = stream.dequeue_raw_buffer();
            if b.is_null() {
                return;
            }
            let buffer = (*b).buffer;
            if buffer.is_null() || (*buffer).n_datas == 0 {
                stream.queue_raw_buffer(b);
                return;
            }
            let d = &mut *(*buffer).datas;
            if d.data.is_null() {
                // C returns here without queuing the buffer back
                return;
            }
            let dst = std::slice::from_raw_parts_mut(
                d.data as *mut f32,
                d.maxsize as usize / std::mem::size_of::<f32>(),
            );

            let mut n = dst.len();
            let requested = (*b).requested as usize;
            if requested > 0 && requested < n {
                n = requested;
            }
            {
                let mut st = self.state.borrow_mut();
                if !st.primed && st.ring_fill >= PRIME_SAMPLES {
                    st.primed = true;
                }
                let got = if st.primed { n.min(st.ring_fill) } else { 0 };
                for (i, out) in dst.iter_mut().take(got).enumerate() {
                    *out = st.ring[(st.ring_read + i) % RING_SIZE];
                }
                st.ring_read = (st.ring_read + got) % RING_SIZE;
                st.ring_fill -= got;
                if got < n {
                    // Ran dry: silence, and wait to have some ahead again
                    dst[got..n].fill(0.0);
                    st.primed = false;
                }
            }

            let chunk = &mut *d.chunk;
            chunk.offset = 0;
            chunk.stride = std::mem::size_of::<f32>() as i32;
            chunk.size = (n * std::mem::size_of::<f32>()) as u32;
            stream.queue_raw_buffer(b);
        }
    }

    /// Muted from GNOME or pactl too: the stem then toggles from there
    fn on_control_info(&self, id: u32, control: *const pw::sys::pw_stream_control) {
        if id != spa::sys::SPA_PROP_mute || control.is_null() {
            return;
        }
        // SAFETY: PipeWire passes a valid control for the duration of the
        // callback; `values` holds n_values floats.
        unsafe {
            let c = &*control;
            if c.n_values > 0 && !c.values.is_null() {
                self.state.borrow_mut().muted = *c.values > 0.5;
            }
        }
    }

    fn stream_node_id(&self) -> Option<u32> {
        self.pw.borrow().as_ref().map(|c| c.stream.node_id())
    }

    /// A link leaving our source? (C: on_global's checks)
    fn is_our_link(&self, output_node: Option<&str>) -> bool {
        let Some(node_id) = self.stream_node_id() else {
            return false;
        };
        // strtoul: leading digits, 0 if none
        let Some(output) = output_node else {
            return false;
        };
        let digits: String = output
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        digits.parse::<u64>().unwrap_or(0) == node_id as u64
    }

    /// Not in C: a passive link (a filter such as a noise-suppression chain
    /// that only runs when something records from *it*) is not a recording
    /// until something records from that filter (see Graph::filter_records).
    /// Counting it kept the AirPods' microphone open for good: the stem then
    /// only muted, and phone calls on the iPhone had no sound. Its
    /// link.passive is only in the link's info, so the link is bound; if
    /// that fails it counts, as in C.
    fn watch_link(
        self: &Rc<Self>,
        global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>,
    ) {
        let id = global.id;
        let registry = self.pw.borrow().as_ref().and_then(|c| c.registry.clone());
        let link = registry.and_then(|r| r.bind::<pw::link::Link, _>(global).ok());
        let Some(link) = link else {
            self.link_counted(id, true);
            return;
        };
        let weak = Rc::downgrade(self);
        // link.passive is only in the first info's properties
        let passive = Cell::new(false);
        let listener = link
            .add_listener_local()
            .info(move |info| {
                let Some(mic) = weak.upgrade() else { return };
                if let Some(v) = info.props().and_then(|p| p.get("link.passive")) {
                    passive.set(v == "true" || v == "1");
                }
                let passive = passive.get();
                log::debug!(
                    "HD microphone: link {id} passive={passive} state={:?}",
                    info.state()
                );
                if passive {
                    // Records while something records from the filter behind it
                    let filter = info.input_node_id();
                    mic.graph.borrow_mut().passive.insert(id, filter);
                    mic.recheck_passive();
                } else {
                    mic.link_counted(id, true);
                }
            })
            .register();
        self.link_proxies.borrow_mut().insert(id, (link, listener));
    }

    /// Count our passive links whose filter records, drop the others
    fn recheck_passive(self: &Rc<Self>) {
        let verdicts: Vec<(u32, bool)> = {
            let graph = self.graph.borrow();
            graph
                .passive
                .iter()
                .map(|(&link, &filter)| (link, graph.filter_records(filter)))
                .collect()
        };
        for (link, records) in verdicts {
            self.link_counted(link, records);
        }
    }

    /// A link that records (or no longer does)
    fn link_counted(self: &Rc<Self>, id: u32, records: bool) {
        if !records {
            if self.state.borrow().links.contains(&id) {
                self.link_gone(id);
            }
            return;
        }
        let added = self.state.borrow_mut().links.insert(id);
        if !added {
            return;
        }
        self.cancel_stop();
        let capturing = self.state.borrow().capturing;
        if !capturing {
            self.start_capture();
        }
    }

    fn on_global_remove(self: &Rc<Self>, id: u32) {
        let known = {
            let mut graph = self.graph.borrow_mut();
            graph.passive.remove(&id);
            graph.nodes.remove(&id).is_some() || graph.links.remove(&id).is_some()
        };
        if known {
            self.recheck_passive();
        }
        let proxy = self.link_proxies.borrow_mut().remove(&id);
        if let Some(proxy) = proxy {
            // Not its own callback running: safe to drop, but from the GLib
            // loop all the same, like the connection
            glib::idle_add_local_once(move || drop(proxy));
        }
        self.link_gone(id);
    }

    fn link_gone(self: &Rc<Self>, id: u32) {
        let empty = {
            let mut st = self.state.borrow_mut();
            st.links.remove(&id) && st.links.is_empty()
        };
        if empty && self.stop_id.borrow().is_none() {
            let weak = Rc::downgrade(self);
            let source =
                glib::timeout_add_local(Duration::from_millis(HD_MIC_STOP_DELAY_MS), move || {
                    if let Some(mic) = weak.upgrade() {
                        mic.stop_id.borrow_mut().take();
                        let none = mic.state.borrow().links.is_empty();
                        if none {
                            mic.stop_capture();
                        }
                    }
                    glib::ControlFlow::Break
                });
            *self.stop_id.borrow_mut() = Some(source);
        }
    }

    fn on_core_error(self: &Rc<Self>, id: u32, res: i32, message: &str) {
        if id != pw::sys::PW_ID_CORE || res != -libc::EPIPE {
            return;
        }
        // PipeWire restarted or stopped: the source is gone with it. Closed
        // from the retry, not from within PipeWire's own callback.
        info!("HD microphone: lost PipeWire ({message}), retrying in {RETRY_S} s");
        if self.retry_id.borrow().is_none() {
            let weak = Rc::downgrade(self);
            let source = glib::timeout_add_seconds_local(RETRY_S, move || {
                if let Some(mic) = weak.upgrade() {
                    mic.retry_id.borrow_mut().take();
                    mic.pipewire_close();
                    mic.update();
                }
                glib::ControlFlow::Break
            });
            *self.retry_id.borrow_mut() = Some(source);
        }
    }

    fn pipewire_close(&self) {
        self.stop_capture();
        self.state.borrow_mut().links.clear();
        *self.graph.borrow_mut() = Graph::default();
        // Before the connection they belong to, and like it never from
        // within a PipeWire callback
        let proxies: Vec<_> = self
            .link_proxies
            .borrow_mut()
            .drain()
            .map(|(_, v)| v)
            .collect();
        if self.in_pw_callback.get() {
            glib::idle_add_local_once(move || drop(proxies));
        } else {
            drop(proxies);
        }
        let conn = self.pw.borrow_mut().take();
        if let Some(conn) = conn {
            self.state.borrow_mut().muted = false;
            if self.in_pw_callback.get() {
                // Destroying the stream or a listener from inside one of
                // PipeWire's callbacks would free the closure running it:
                // done right after, from the GLib loop
                glib::idle_add_local_once(move || drop(conn));
            } else {
                drop(conn);
            }
        }
    }

    fn pipewire_open(self: &Rc<Self>) -> bool {
        let core = match self.context.connect_rc(None) {
            Ok(core) => core,
            Err(_) => {
                info!("HD microphone: PipeWire not running");
                return false;
            }
        };
        let weak = Rc::downgrade(self);
        let core_listener = core
            .add_listener_local()
            .error(move |id, _seq, res, message| {
                if let Some(mic) = weak.upgrade() {
                    mic.on_core_error(id, res, message);
                }
            })
            .register();

        let description = self.state.borrow().description.clone();
        let props = pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CLASS => "Audio/Source",
            *pw::keys::NODE_NAME => "earport_hd_mic",
            *pw::keys::NODE_DESCRIPTION => description.as_str(),
            *pw::keys::MEDIA_ICON_NAME => "audio-headset",
            // Above the AirPods' own (HFP) input, 2010: when WirePlumber
            // picks the default input itself, it must not switch the AirPods
            // to call mode
            *pw::keys::PRIORITY_SESSION => "2020",
        };
        let stream = match pw::stream::StreamRc::new(core.clone(), "EarPort HD microphone", props) {
            Ok(stream) => stream,
            Err(_) => {
                warn!("HD microphone: could not create the PipeWire source");
                return false;
            }
        };
        let w_process = Rc::downgrade(self);
        let w_control = Rc::downgrade(self);
        let stream_listener = match stream
            .add_local_listener_with_user_data(())
            .control_info(move |_stream, _data, id, control| {
                if let Some(mic) = w_control.upgrade() {
                    mic.on_control_info(id, control);
                }
            })
            .process(move |stream, _data| {
                if let Some(mic) = w_process.upgrade() {
                    mic.on_process(stream);
                }
            })
            .register()
        {
            Ok(listener) => listener,
            Err(_) => {
                warn!("HD microphone: could not create the PipeWire source");
                return false;
            }
        };

        let mut info = spa::param::audio::AudioInfoRaw::new();
        info.set_format(spa::param::audio::AudioFormat::F32LE);
        info.set_rate(RATE);
        info.set_channels(1);
        let mut position = [0u32; spa::param::audio::MAX_CHANNELS];
        position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
        info.set_position(position);
        let pod_bytes = spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(spa::pod::Object {
                type_: spa::sys::SPA_TYPE_OBJECT_Format,
                id: spa::sys::SPA_PARAM_EnumFormat,
                properties: info.into(),
            }),
        )
        .map(|(cursor, _)| cursor.into_inner());
        let connected = match pod_bytes
            .as_deref()
            .ok()
            .and_then(spa::pod::Pod::from_bytes)
        {
            Some(pod) => {
                let mut params = [pod];
                stream
                    .connect(
                        spa::utils::Direction::Output,
                        None,
                        pw::stream::StreamFlags::MAP_BUFFERS,
                        &mut params,
                    )
                    .is_ok()
            }
            None => false,
        };

        *self.pw.borrow_mut() = Some(PwConn {
            stream_listener,
            stream,
            registry_listener: None,
            registry: None,
            core_listener,
            core,
        });
        if !connected {
            warn!("HD microphone: could not create the PipeWire source");
            self.pipewire_close();
            return false;
        }

        // After the stream: its node id is known when its links show up
        let registry = self
            .pw
            .borrow()
            .as_ref()
            .and_then(|c| c.core.get_registry_rc().ok());
        if let Some(registry) = registry {
            let w_global = Rc::downgrade(self);
            let w_remove = Rc::downgrade(self);
            let listener = registry
                .add_listener_local()
                .global(move |global| {
                    let Some(mic) = w_global.upgrade() else {
                        return;
                    };
                    let Some(props) = global.props else { return };
                    let id_of = |key: &str| props.get(key).and_then(|v| v.parse::<u32>().ok());
                    match global.type_ {
                        pw::types::ObjectType::Node => {
                            let client = id_of("client.id").unwrap_or(u32::MAX);
                            let source = props
                                .get("media.class")
                                .is_some_and(|c| c.starts_with("Audio/Source"));
                            mic.graph
                                .borrow_mut()
                                .nodes
                                .insert(global.id, (client, source));
                            mic.recheck_passive();
                        }
                        pw::types::ObjectType::Link => {
                            if let (Some(out), Some(input)) =
                                (id_of("link.output.node"), id_of("link.input.node"))
                            {
                                mic.graph.borrow_mut().links.insert(global.id, (out, input));
                            }
                            if mic.is_our_link(props.get(*pw::keys::LINK_OUTPUT_NODE)) {
                                mic.watch_link(global);
                            } else {
                                mic.recheck_passive();
                            }
                        }
                        _ => {}
                    }
                })
                .global_remove(move |id| {
                    if let Some(mic) = w_remove.upgrade() {
                        mic.on_global_remove(id);
                    }
                })
                .register();
            if let Some(conn) = self.pw.borrow_mut().as_mut() {
                conn.registry_listener = Some(listener);
                conn.registry = Some(registry);
            }
        }
        info!("HD microphone: source ready");
        true
    }

    /// The source exists while the option is on and the AirPods connected
    fn update(self: &Rc<Self>) {
        let wanted = {
            let st = self.state.borrow();
            st.enabled && st.connected
        };
        let open = self.pw.borrow().is_some();
        if wanted && !open {
            self.pipewire_open();
        } else if !wanted {
            self.pipewire_close();
        }
    }
}

// ============================================================================
// Public API
// ============================================================================

impl HdMic {
    /// hd_mic_new: None when the AAC decoder cannot be opened or PipeWire has
    /// no context
    pub fn new(callbacks: HdMicCallbacks) -> Option<HdMic> {
        let Some(decoder) = Decoder::open() else {
            info!("HD microphone unavailable: no AAC-ELD decoder in FFmpeg");
            return None;
        };

        pw::init();
        let loop_ = match pw::loop_::LoopRc::new(None) {
            Ok(l) => l,
            Err(_) => {
                warn!("HD microphone unavailable: no PipeWire context");
                return None;
            }
        };
        let context = match pw::context::ContextRc::new(&loop_, None) {
            Ok(c) => c,
            Err(_) => {
                warn!("HD microphone unavailable: no PipeWire context");
                return None;
            }
        };

        let inner = Rc::new(Inner {
            callbacks,
            state: RefCell::new(State {
                enabled: false,
                connected: false,
                ready: false,
                description: "AirPods (HD)".to_string(),
                links: HashSet::new(),
                capturing: false,
                muted: false,
                ring: vec![0.0; RING_SIZE].into_boxed_slice(),
                ring_read: 0,
                ring_fill: 0,
                primed: false,
                gain: 0.0,
            }),
            decoder,
            pw: RefCell::new(None),
            retry_id: RefCell::new(None),
            stop_id: RefCell::new(None),
            loop_source: RefCell::new(None),
            in_pw_callback: Cell::new(false),
            link_proxies: RefCell::new(HashMap::new()),
            graph: RefCell::new(Graph::default()),
            context,
            loop_,
        });

        // Everything runs in the GLib main loop, PipeWire's callbacks too
        // SAFETY: entered once here, left once in Drop (as in C); only this
        // thread iterates the loop.
        unsafe { inner.loop_.enter() };
        let fd = {
            use std::os::fd::AsRawFd;
            inner.loop_.fd().as_raw_fd()
        };
        let weak: Weak<Inner> = Rc::downgrade(&inner);
        let source = glib_unix::unix_fd_add_local(fd, glib::IOCondition::IN, move |_, _| {
            if let Some(mic) = weak.upgrade() {
                mic.in_pw_callback.set(true);
                // SAFETY: the loop was entered in new() on this thread
                unsafe { mic.loop_.iterate_unguarded(pw::loop_::Timeout::None) };
                mic.in_pw_callback.set(false);
            }
            glib::ControlFlow::Continue
        });
        *inner.loop_source.borrow_mut() = Some(source);
        Some(HdMic { inner })
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.inner.state.borrow_mut().enabled = enabled;
        self.inner.update();
    }

    /// The AirPods' name: the source is called "<name> (HD)"
    pub fn set_name(&self, name: Option<&str>) {
        let name = match name {
            Some(n) if !n.is_empty() => n,
            _ => "AirPods",
        };
        let description = format!("{name} (HD)");
        {
            let mut st = self.inner.state.borrow_mut();
            if st.description == description {
                return;
            }
            st.description = description.clone();
        }
        if let Some(conn) = self.inner.pw.borrow().as_ref() {
            let props = pw::properties::properties! {
                *pw::keys::NODE_DESCRIPTION => description.as_str(),
            };
            // SAFETY: the stream is alive (owned by conn); the dict is valid
            // for the call and copied by PipeWire.
            unsafe {
                pw::sys::pw_stream_update_properties(
                    conn.stream.as_raw_ptr(),
                    props.dict().as_raw_ptr(),
                );
            }
        }
    }

    /// The AAP link to the AirPods opened or closed
    pub fn set_connected(&self, connected: bool) {
        {
            let mut st = self.inner.state.borrow_mut();
            st.connected = connected;
            st.ready = false;
        }
        self.inner.update();
    }

    /// The AirPods answer the notification request (first battery packet): a
    /// MIC_START sent before is ignored, and stalls the AirPods for a while
    pub fn set_ready(&self) {
        let capturing = {
            let mut st = self.inner.state.borrow_mut();
            if st.ready {
                return;
            }
            st.ready = true;
            st.capturing
        };
        if capturing {
            info!("HD microphone: AirPods ready, starting their stream");
            (self.inner.callbacks.send)(&AAP_PKT_MIC_START);
        }
    }

    /// A microphone audio packet from the AirPods: its AAC-ELD frames, as
    /// given by aap_protocol's mic-audio frame iterator (C:
    /// aap_mic_audio_next_frame over an AapMicAudio)
    pub fn audio<'a>(&self, frames: impl IntoIterator<Item = &'a [u8]>) {
        if !self.inner.state.borrow().capturing {
            return;
        }
        let mut samples = Vec::with_capacity(512);
        for frame in frames {
            if !self.inner.decoder.decode(frame, &mut samples) {
                continue; // A lost frame: a 7.5 ms gap
            }
            // The native decoder gives planar float
            self.inner.state.borrow_mut().ring_push(&samples);
        }
    }

    /// Mute or unmute the source while an application records (None
    /// otherwise); returns the new mute state. A recording ends unmuted.
    pub fn toggle_mute(&self) -> Option<bool> {
        let (capturing, muted) = {
            let st = self.inner.state.borrow();
            (st.capturing, st.muted)
        };
        if !capturing {
            return None;
        }
        self.inner.set_muted(!muted);
        let muted = self.inner.state.borrow().muted;
        info!(
            "HD microphone: {} with the stem",
            if muted { "muted" } else { "unmuted" }
        );
        Some(muted)
    }
}

impl Drop for HdMic {
    fn drop(&mut self) {
        let inner = &self.inner;
        if let Some(id) = inner.retry_id.borrow_mut().take() {
            id.remove();
        }
        inner.cancel_stop();
        // Not from a PipeWire callback: destroyed at once, before the context
        inner.in_pw_callback.set(false);
        inner.pipewire_close();
        let had_source = if let Some(id) = inner.loop_source.borrow_mut().take() {
            id.remove();
            true
        } else {
            false
        };
        if had_source {
            // SAFETY: matches the enter() in new()
            unsafe { inner.loop_.leave() };
        }
        // context, loop, decoder are freed when the last Rc<Inner> goes (the
        // GLib closures only hold Weak references)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// mic_audio_fixture.h: an HD microphone packet of AirPods Pro 2 USB-C
    /// (22-byte header, then 4 AAC-ELD frames of near silence, -83 dBFS)
    #[rustfmt::skip]
    const MIC_FIXTURE_PACKET: [u8; 347] = [
        0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x01, 0x00, 0x49, 0x01, 0x58, 0x00,
        0x01, 0x00, 0x43, 0x01, 0x18, 0x4B, 0x00, 0xF8, 0xBE, 0x04, 0x00, 0x00,
        0x00, 0x00, 0x4B, 0x7C, 0x6A, 0x90, 0xD1, 0x30, 0xBD, 0x98, 0x26, 0xD1,
        0x24, 0xE6, 0x42, 0x95, 0x2B, 0x87, 0xBD, 0x0B, 0xA1, 0xF1, 0xDB, 0xDD,
        0x7F, 0x44, 0xF8, 0x12, 0x95, 0x44, 0xBA, 0x36, 0x6D, 0x9F, 0x7A, 0x3E,
        0x11, 0x3A, 0xCF, 0x5A, 0xA5, 0x24, 0x54, 0x1E, 0xCB, 0xF6, 0x0D, 0x92,
        0x45, 0xEE, 0x2F, 0x92, 0x57, 0x30, 0xA3, 0xA1, 0xCA, 0xD2, 0x20, 0xD7,
        0x42, 0x05, 0xA2, 0x2E, 0x51, 0x53, 0x14, 0xF3, 0x90, 0x39, 0x5D, 0x42,
        0x94, 0x42, 0x26, 0xB0, 0xF2, 0x00, 0xE0, 0x01, 0x00, 0x00, 0x4B, 0x80,
        0x6A, 0x94, 0xC5, 0x45, 0x08, 0x5F, 0x5A, 0xDD, 0x54, 0x9A, 0xEE, 0xE6,
        0x22, 0xAA, 0x52, 0x19, 0xC3, 0x5B, 0xAA, 0xEF, 0xD5, 0x5C, 0xC0, 0xEA,
        0xF8, 0xE6, 0xAA, 0xCA, 0x18, 0x56, 0xD2, 0x44, 0x6C, 0x9A, 0xD0, 0x86,
        0x08, 0x8A, 0x59, 0x68, 0x2B, 0x7B, 0x03, 0x08, 0x27, 0x3F, 0x9B, 0xC0,
        0x07, 0x40, 0xC6, 0xC9, 0x96, 0xB8, 0xEF, 0x91, 0x72, 0xDE, 0x3D, 0xC8,
        0x3B, 0x45, 0x15, 0xE5, 0x19, 0xF5, 0xFA, 0x9C, 0x5E, 0xFF, 0xCA, 0x0D,
        0xB3, 0x30, 0xC0, 0x03, 0x00, 0x00, 0x4D, 0x7B, 0x6A, 0x94, 0xCF, 0x30,
        0xB8, 0xB9, 0xCE, 0x69, 0x7C, 0xEA, 0xA5, 0x00, 0x94, 0xDF, 0x0F, 0xAD,
        0x8B, 0xCB, 0x64, 0x64, 0xAD, 0xCF, 0xFF, 0x6C, 0x9A, 0x55, 0x89, 0xC9,
        0x5E, 0xBD, 0xF6, 0xF6, 0x60, 0x45, 0xE9, 0x1B, 0x20, 0xC7, 0xBC, 0x36,
        0x4A, 0xF7, 0x14, 0x47, 0x2E, 0x01, 0x74, 0x89, 0x71, 0x4F, 0x0D, 0x70,
        0x31, 0xC8, 0x70, 0x2B, 0x28, 0x44, 0x34, 0x05, 0xA4, 0x18, 0x34, 0x9B,
        0x99, 0x68, 0x19, 0x51, 0xAD, 0x24, 0x54, 0xD8, 0xAE, 0xB1, 0xDD, 0x00,
        0xA0, 0x05, 0x00, 0x00, 0x4E, 0x79, 0x6A, 0x90, 0xD1, 0x10, 0xB5, 0x45,
        0x55, 0xEE, 0xE5, 0x4B, 0xDD, 0xD2, 0x51, 0x4C, 0xE1, 0xD1, 0xF6, 0xA0,
        0x7D, 0x4F, 0x48, 0xD2, 0xE7, 0x9A, 0x55, 0xE5, 0x64, 0xD3, 0x27, 0x9A,
        0x25, 0x1C, 0xE5, 0x3B, 0xCB, 0x2D, 0x3B, 0xB3, 0x90, 0x6F, 0xA2, 0xA3,
        0xC0, 0xE7, 0x40, 0xA2, 0x61, 0x5C, 0xF5, 0x20, 0x48, 0xB1, 0x5C, 0xF7,
        0xC8, 0x46, 0x74, 0xD8, 0x4B, 0x44, 0xAA, 0x2C, 0x53, 0x50, 0x4A, 0x59,
        0x5A, 0xCB, 0x11, 0x91, 0xDD, 0x13, 0xCC, 0x22, 0xE4, 0x79, 0x80,
    ];
    const MIC_FIXTURE_FRAME_LEN: [usize; 4] = [75, 75, 77, 78];

    /// The frames, split as aap_mic_audio_next_frame does: [ts:4][len:1][frame]
    fn fixture_frames() -> Vec<&'static [u8]> {
        let data = &MIC_FIXTURE_PACKET[22..];
        let mut frames = Vec::new();
        let mut offset = 0;
        while offset + 5 <= data.len() {
            let len = data[offset + 4] as usize;
            let start = offset + 5;
            if len == 0 || start + len > data.len() {
                break;
            }
            frames.push(&data[start..start + len]);
            offset = start + len;
        }
        frames
    }

    /// Not in the C tests: the real frames decode through the FFI to 480
    /// near-silent samples each
    #[test]
    fn decode_fixture_frames() {
        let frames = fixture_frames();
        assert_eq!(
            frames.iter().map(|f| f.len()).collect::<Vec<_>>(),
            MIC_FIXTURE_FRAME_LEN
        );
        let dec = Decoder::open().expect("AAC-ELD decoder");
        let mut samples = Vec::new();
        let mut decoded = 0;
        for frame in frames {
            if dec.decode(frame, &mut samples) {
                decoded += 1;
                assert_eq!(samples.len(), 480);
                assert!(
                    samples.iter().all(|s| s.abs() < 0.01),
                    "near silence expected"
                );
            }
        }
        assert!(decoded >= 3, "decoded {decoded} of 4 frames");
    }

    #[test]
    /// The virtual mic (a loopback, one client): its capture side (20) is
    /// fed passively by our source (10); it records only while its source
    /// (21) is linked to an app (30), whatever the passive link's state
    fn filter_records_only_while_its_source_is_recorded() {
        let mut g = Graph::default();
        g.nodes.insert(10, (1, true)); // our HD mic source, rustpods' client
        g.nodes.insert(20, (2, false)); // loopback capture stream
        g.nodes.insert(21, (2, true)); // loopback source "VIRTUAL MIC"
        g.nodes.insert(30, (3, false)); // Teams
        g.nodes.insert(40, (4, true)); // another source, another client
        g.links.insert(100, (10, 20));
        assert!(!g.filter_records(20));

        g.links.insert(101, (40, 30)); // Teams records from something else
        assert!(!g.filter_records(20));

        g.links.insert(102, (21, 30)); // Teams records from the virtual mic
        assert!(g.filter_records(20));

        g.links.remove(&102); // call over
        assert!(!g.filter_records(20));
        assert!(!g.filter_records(99)); // unknown node
    }

    #[test]
    fn ring_push_clamps_and_bounds_latency() {
        let mut st = State {
            enabled: false,
            connected: false,
            ready: false,
            description: String::new(),
            links: HashSet::new(),
            capturing: true,
            muted: false,
            ring: vec![0.0; RING_SIZE].into_boxed_slice(),
            ring_read: 0,
            ring_fill: 0,
            primed: false,
            gain: MAX_GAIN,
        };
        // A loud frame: gain drops to keep the peak at TARGET_PEAK, never clips
        st.ring_push(&[0.25, -0.25]);
        assert_eq!(st.ring_fill, 2);
        assert!((st.ring[0] - 0.5).abs() < 1e-6 && (st.ring[1] + 0.5).abs() < 1e-6);
        // Past MAX_LATENCY_SAMPLES the excess is dropped down to PRIME_SAMPLES
        st.ring_push(&vec![0.0; MAX_LATENCY_SAMPLES]);
        assert_eq!(st.ring_fill, PRIME_SAMPLES);
    }
}
