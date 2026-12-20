//! The High Performance media pipeline: capture, encode, packetize, SRTP, and RTCP handling.

mod history;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use tracing::{debug, info, warn};

use self::history::History;
use super::RENDER_NODE;
use crate::capture::{Capturer, monotonic_now};
use crate::encode::{EncoderBackend, EncoderConfig, TILE_COUNT, VideoEncoder};
use crate::hp::packetizer::{Packetizer, PacketizerConfig, rtp_timestamp};
use crate::hp::ratecontrol::{RateConfig, RateController, RateFeedback};
use crate::hp::rtcp::{self, Nack, RtcpEvent};
use crate::hp::srtp::{self, SrtpContext};
use crate::rfb::media::KEY_LEN;

type Encoder = Box<dyn VideoEncoder<Frame = crate::capture::Frame> + Send>;

const FIRST_RTCP_TIMEOUT: Duration = Duration::from_secs(15);
const RTCP_SILENCE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RTCP_BATCH: usize = 32;
/// The viewer repeats FIR (one per tile, every ~250 ms) until a refresh decodes; one refresh
/// per window answers them all.
const FIR_DEDUPE: Duration = Duration::from_millis(500);
/// A 4K refresh is several MB sent back to back. Linux caps this at `net.core.wmem_max`.
const SEND_BUFFER: usize = 8 << 20;

pub(super) struct MediaParams {
    pub(super) output: Option<String>,
    pub(super) peer: IpAddr,
    pub(super) port: u16,
    pub(super) encoder: EncoderConfig,
    /// hp.bitrate was configured: use it as the rate controller's starting point.
    pub(super) fixed_bitrate: bool,
    pub(super) ssrc: u32,
    pub(super) remote_ssrc: u32,
    pub(super) payload_type: u8,
    pub(super) stream_size: (u32, u32),
    pub(super) tiles: u8,
    pub(super) send_key: [u8; KEY_LEN],
    pub(super) recv_key: [u8; KEY_LEN],
}

/// Main-thread counters (capture, RTCP).
#[derive(Default)]
struct Stats {
    frames: u64,
    firs: u64,
    acks: u64,
    other_rtcp: u64,
    /// Latest receiver feedback (RCTL): bandwidth estimate and one-way relative delay.
    feedback: Option<RateFeedback>,
    last_refresh: Option<Instant>,
    /// Time from the capture being ready to `submit` returning (waiting for the encoder,
    /// diff and conversion).
    submit_ms: Vec<f64>,
    /// Compositor presentation to the captured frame reaching us.
    present_to_ready_ms: Vec<f64>,
    /// Captured frames replaced by a newer one while the encoder was busy.
    dropped: u64,
}

struct RtcpFeedback {
    media_ssrc: u32,
    nack_tx: SyncSender<Nack>,
    rx: SrtpContext,
    last_received: Option<Instant>,
    received: u64,
    valid: u64,
    non_rtcp: u64,
    unprotect_failed: u64,
    malformed: u64,
    recv_errors: u64,
    last_recv_error: Option<std::io::ErrorKind>,
}

impl RtcpFeedback {
    fn new(key: &[u8; KEY_LEN], media_ssrc: u32) -> (Self, Receiver<Nack>) {
        let (nack_tx, nacks) = std::sync::mpsc::sync_channel(MAX_RTCP_BATCH);
        let feedback = Self {
            media_ssrc,
            nack_tx,
            rx: SrtpContext::new(key),
            last_received: None,
            received: 0,
            valid: 0,
            non_rtcp: 0,
            unprotect_failed: 0,
            malformed: 0,
            recv_errors: 0,
            last_recv_error: None,
        };
        (feedback, nacks)
    }

    fn accept(&mut self, mut pkt: Vec<u8>, now: Instant) -> Vec<RtcpEvent> {
        self.received += 1;
        if !srtp::is_rtcp(&pkt) {
            self.non_rtcp += 1;
            return Vec::new();
        }
        if let Err(e) = self.rx.unprotect_rtcp(&mut pkt) {
            self.unprotect_failed += 1;
            if self.unprotect_failed == 1 {
                warn!(
                    "SRTCP unprotect failed: {e:#}; first occurrence, cumulative count in HP stats"
                );
            }
            return Vec::new();
        }
        let events = match rtcp::parse(&pkt) {
            Ok(events) => events,
            Err(e) => {
                self.malformed += 1;
                if self.malformed == 1 {
                    warn!(
                        "RTCP parse failed: {e:#}; first occurrence, cumulative count in HP stats"
                    );
                }
                return Vec::new();
            }
        };
        if self.last_received.is_none() {
            info!("first RTCP from viewer");
        }
        self.last_received = Some(now);
        self.valid += 1;
        events
    }

    fn drain(&mut self, sock: &UdpSocket) -> Vec<RtcpEvent> {
        let mut events = Vec::new();
        let mut buf = [0u8; 2048];
        // A continuously readable socket must leave time for capture, timeout and stop checks.
        for _ in 0..MAX_RTCP_BATCH {
            let n = match sock.recv(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.recv_errors += 1;
                    self.last_recv_error = Some(e.kind());
                    break;
                }
            };
            for ev in self.accept(buf[..n].to_vec(), Instant::now()) {
                if let RtcpEvent::Nack(nack) = ev {
                    // Discard unknown sources before expanding masks. A full
                    // repair queue must never block capture or other feedback.
                    if nack.media_ssrc.wrapping_sub(self.media_ssrc) < TILE_COUNT as u32 {
                        let _ = self.nack_tx.try_send(nack);
                    }
                } else {
                    events.push(ev);
                }
            }
        }
        events
    }

    fn check_timeout(&self, start: Instant, now: Instant) -> Result<()> {
        let (since, timeout, phase) = match self.last_received {
            Some(t) => (t, RTCP_SILENCE_TIMEOUT, "after feedback"),
            None => (start, FIRST_RTCP_TIMEOUT, "initial feedback"),
        };
        ensure!(
            now.duration_since(since) <= timeout,
            "no valid video RTCP for {timeout:?} ({phase}); HP stream totals: received={} valid={} non_rtcp={} unprotect_failed={} malformed={} recv_errors={} last_recv_error={:?}",
            self.received,
            self.valid,
            self.non_rtcp,
            self.unprotect_failed,
            self.malformed,
            self.recv_errors,
            self.last_recv_error,
        );
        Ok(())
    }
}

/// Counters kept by the send thread.
#[derive(Default)]
struct SendStats {
    frames_window: u64,
    bytes_window: u64,
    resent_bytes: u64,
    send_errors: u64,
    present_to_sent_ms: Vec<f64>,
    diff_ms: Vec<f64>,
    convert_ms: Vec<f64>,
    encode_ms: Vec<f64>,
    send_ms: Vec<f64>,
    failed: Option<String>,
}

fn pct(v: &mut [f64], q: f64) -> Option<f64> {
    v.sort_by(f64::total_cmp);
    v.get(((v.len() as f64 - 1.0) * q) as usize)
        .map(|x| (x * 10.0).round() / 10.0)
}

struct Sender {
    history: History,
    nacks: Receiver<Nack>,
    sock: UdpSocket,
    pk: Packetizer,
    tx: SrtpContext,
    ssrc: u32,
    remote_ssrc: u32,
    tiles: usize,
    start: Instant,
    ts_offset: u32,
    packets: u32,
    octets: u32,
    rtp_ts: u32,
    last_sr: Instant,
    stats: Arc<Mutex<SendStats>>,
    send_errors_logged: u32,
}

impl Sender {
    /// Packetizes, encrypts and sends coded frames as the encoder finishes them, so the next
    /// frame's capture and submission never wait on the network path.
    fn run(mut self, frames: Receiver<Result<crate::encode::EncodedFrame>>) {
        let mut last_frame = None;
        loop {
            // Poll for repairs only while a recent frame could still be requested.
            let wait = if last_frame.is_some_and(|t: Instant| t.elapsed() <= history::MAX_AGE) {
                10
            } else {
                100
            };
            match frames.recv_timeout(Duration::from_millis(wait)) {
                Ok(Ok(out)) => {
                    let now = Instant::now();
                    last_frame = Some(now);
                    self.send_frame(out, now);
                }
                Ok(Err(e)) => {
                    self.stats.lock().unwrap().failed = Some(format!("{e:#}"));
                    return;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
            self.resend();
            if self.last_sr.elapsed() >= Duration::from_secs(1) {
                let mut sr = rtcp::sender_report(
                    self.ssrc,
                    self.remote_ssrc,
                    rtcp::ntp_now(),
                    self.rtp_ts,
                    self.packets,
                    self.octets,
                );
                if self.tx.protect_rtcp(&mut sr).is_ok() {
                    let _ = self.sock.send(&sr);
                }
                self.last_sr = Instant::now();
            }
        }
    }

    fn resend(&mut self) {
        let mut bytes = 0;
        let mut errors = 0;
        for nack in self.nacks.try_iter().take(MAX_RTCP_BATCH) {
            let now = Instant::now();
            for seq in nack.sequences() {
                let Some(pkt) = self.history.take(nack.media_ssrc, seq, now) else {
                    continue;
                };
                if self.sock.send(&pkt).is_err() {
                    errors += 1;
                    continue;
                }
                self.packets = self.packets.wrapping_add(1);
                self.octets = self.octets.wrapping_add(pkt.len() as u32);
                bytes += pkt.len() as u64;
            }
        }
        if bytes > 0 || errors > 0 {
            let mut st = self.stats.lock().unwrap();
            st.bytes_window += bytes;
            st.resent_bytes += bytes;
            st.send_errors += errors;
        }
    }

    fn send_frame(&mut self, out: crate::encode::EncodedFrame, t0: Instant) {
        let mut tiles: Vec<Option<&[u8]>> = vec![None; self.tiles];
        for t in &out.tiles {
            if let Some(slot) = tiles.get_mut(t.index as usize) {
                *slot = Some(&t.data);
            }
        }
        self.rtp_ts = rtp_timestamp(self.start.elapsed(), self.ts_offset);
        let (mut bytes, mut errors) = (0u64, 0u64);
        self.pk.packetize_each(&tiles, self.rtp_ts, |mut pkt| {
            if self.tx.protect_rtp(&mut pkt).is_err() {
                errors += 1;
                return;
            }
            self.packets = self.packets.wrapping_add(1);
            self.octets = self.octets.wrapping_add(pkt.len() as u32);
            bytes += pkt.len() as u64;
            if let Err(e) = self.sock.send(&pkt) {
                errors += 1;
                if errors == 1 && self.send_errors_logged < 10 {
                    self.send_errors_logged += 1;
                    warn!(
                        len = pkt.len(),
                        frame_bytes = out.tiles.iter().map(|t| t.data.len()).sum::<usize>(),
                        "HP video send failed: {e}"
                    );
                }
            } else {
                self.history.remember(pkt, t0);
            }
        });
        let now = monotonic_now();
        let mut st = self.stats.lock().unwrap();
        st.frames_window += 1;
        st.bytes_window += bytes;
        st.send_errors += errors;
        if let Some(p) = out.presented.filter(|&p| now > p) {
            st.present_to_sent_ms.push((now - p).as_secs_f64() * 1e3);
        }
        st.diff_ms.push(out.timings.diff.as_secs_f64() * 1e3);
        st.convert_ms.push(out.timings.convert.as_secs_f64() * 1e3);
        st.encode_ms.push(out.timings.encode.as_secs_f64() * 1e3);
        st.send_ms.push(t0.elapsed().as_secs_f64() * 1e3);
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum MediaEnd {
    Stopped,
    /// No frame at the new size has been sent to the viewer.
    OutputResized {
        width: u32,
        height: u32,
        first_frame_mismatch: bool,
    },
}

pub(super) fn run_media(p: MediaParams, stop: &AtomicBool) -> Result<MediaEnd> {
    let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), p.port))
        .with_context(|| format!("binding UDP {}", p.port))?;
    sock.connect(SocketAddr::new(p.peer, p.port))?;
    sock.set_nonblocking(true)?;
    let local = sock.local_addr()?;
    let peer = sock.peer_addr()?;
    let sref = socket2::SockRef::from(&sock);
    if let Err(e) = sref.set_send_buffer_size(SEND_BUFFER) {
        warn!("SO_SNDBUF {SEND_BUFFER}: {e}");
    }
    info!(
        local_bind = %local,
        peer = %peer,
        port = p.port,
        sndbuf = sref.send_buffer_size().ok(),
        "HP media socket ready"
    );

    let mut backend = EncoderBackend::auto(std::path::Path::new(RENDER_NODE), &p.encoder);
    let mut cap = open_capturer(p.output.as_deref(), backend)?;
    let Some(mut first) = first_frame(&mut cap, stop)? else {
        return Ok(MediaEnd::Stopped);
    };
    // The capture node is final after the first frame and may be a different GPU.
    let usable = backend.check(cap.render_node()).is_ok();
    if repick_backend(p.encoder.backend.is_some(), usable) {
        let picked = EncoderBackend::auto(cap.render_node(), &p.encoder);
        warn!(
            from = ?backend,
            to = ?picked,
            node = %cap.render_node().display(),
            "HP encoder backend unusable on the capture GPU; picking again"
        );
        if picked.capture_memory() != backend.capture_memory() {
            drop(first);
            cap = open_capturer(p.output.as_deref(), picked)?;
            first = match first_frame(&mut cap, stop)? {
                Some(f) => f,
                None => return Ok(MediaEnd::Stopped),
            };
        }
        backend = picked;
    }
    let (w, h) = (first.buffer.width, first.buffer.height);
    if (w, h) != p.stream_size {
        return Ok(MediaEnd::OutputResized {
            width: w,
            height: h,
            first_frame_mismatch: true,
        });
    }
    let mut enc: Encoder = backend.open(cap.render_node(), w, h, &p.encoder)?;
    info!(
        ?backend,
        node = %cap.render_node().display(),
        skip_unchanged = p.encoder.skip_unchanged,
        "HP encoder backend"
    );
    let mut rate_cfg = RateConfig::default();
    if let Some(bps) = p.encoder.bitrate_bps.filter(|_| p.fixed_bitrate) {
        rate_cfg.start_bps = bps.min(u32::MAX as u64) as u32;
    }
    let mut rc = RateController::new(rate_cfg);
    enc.set_bitrate(rc.target_bps() as u64);
    ensure!(
        u32::from(p.tiles) == TILE_COUNT as u32,
        "answer has {} tiles, encoder produces {}",
        p.tiles,
        TILE_COUNT
    );
    let (mut rx, nacks) = RtcpFeedback::new(&p.recv_key, p.ssrc);
    info!(width = w, height = h, layout = ?enc.layout(), "HP encoder ready");

    let start = Instant::now();
    let send_stats = Arc::new(Mutex::new(SendStats::default()));
    let (frame_tx, frame_rx) = std::sync::mpsc::channel();
    enc.set_output(frame_tx.clone());
    let sender = Sender {
        history: History::new(p.ssrc),
        nacks,
        sock: sock.try_clone()?,
        pk: Packetizer::new(PacketizerConfig::new(
            p.ssrc,
            p.payload_type,
            p.tiles,
            (w as u16, h as u16),
        )),
        tx: SrtpContext::new(&p.send_key),
        ssrc: p.ssrc,
        remote_ssrc: p.remote_ssrc,
        tiles: p.tiles as usize,
        start,
        ts_offset: rand::random(),
        packets: 0,
        octets: 0,
        rtp_ts: 0,
        last_sr: Instant::now(),
        stats: send_stats.clone(),
        send_errors_logged: 0,
    };
    let send_thread = std::thread::Builder::new()
        .name("hp-send".into())
        .spawn(move || sender.run(frame_rx))?;

    let r = media_loop(
        stop,
        &sock,
        &mut cap,
        &mut enc,
        &mut rc,
        &mut rx,
        first,
        start,
        &send_stats,
    );
    // Dropping the encoder and the last sender closes the frame channel and ends the send thread.
    drop(frame_tx);
    drop(enc);
    let _ = send_thread.join();
    r
}

fn open_capturer(output: Option<&str>, backend: EncoderBackend) -> Result<Capturer> {
    Capturer::with_options(
        output,
        crate::capture::CaptureOptions {
            memory: backend.capture_memory(),
            ..Default::default()
        },
    )
}

/// `None` if `stop` was set first.
fn first_frame(cap: &mut Capturer, stop: &AtomicBool) -> Result<Option<crate::capture::Frame>> {
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if let Some(f) = cap.next_frame(Some(Duration::from_millis(500)))? {
            return Ok(Some(f));
        }
    }
}

/// Whether to run `EncoderBackend::auto` again on the capture node. A forced backend is kept
/// and fails later if it can't run there.
fn repick_backend(forced: bool, usable_on_capture_node: bool) -> bool {
    !forced && !usable_on_capture_node
}

#[allow(clippy::too_many_arguments)]
fn media_loop(
    stop: &AtomicBool,
    sock: &UdpSocket,
    cap: &mut Capturer,
    enc: &mut Encoder,
    rc: &mut RateController,
    rx: &mut RtcpFeedback,
    first: crate::capture::Frame,
    start: Instant,
    send_stats: &Mutex<SendStats>,
) -> Result<MediaEnd> {
    let mut stats = Stats::default();
    let mut last_log = Instant::now();
    let mut last_forced_idr: Option<Instant> = None;
    // Latest-frame policy: while the encoder is busy only the newest capture is kept, so a
    // frame is never encoded after a newer one exists. Nothing is lost by dropping frames:
    // change detection compares against the last submitted frame.
    let mut held = Some(first);
    // A static screen produces no captures, but keyframe requests and heartbeats still need a
    // source, so the last submitted frame is kept for resubmission.
    let mut last: Option<crate::capture::Frame> = None;

    while !stop.load(Ordering::Relaxed) {
        if held.is_none() && enc.can_submit() && enc.wants_frame() {
            held = last.as_ref().map(repeat_frame);
        }
        if held.is_some() && enc.can_submit() {
            let frame = held.take().unwrap();
            let l = enc.layout();
            let size = (frame.buffer.width, frame.buffer.height);
            if size != (l.width, l.height) {
                // The viewer decodes a new size in-band but keeps its old window, so it would
                // stretch the picture. End here and let the session renegotiate at the new size.
                info!(from = ?(l.width, l.height), to = ?size, "shared output changed size");
                return Ok(MediaEnd::OutputResized {
                    width: size.0,
                    height: size.1,
                    first_frame_mismatch: false,
                });
            }
            if rx.last_received.is_none()
                && last_forced_idr.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
            {
                enc.request_keyframe(None);
                last_forced_idr = Some(Instant::now());
            }
            enc.submit(&frame)?;
            stats
                .submit_ms
                .push(frame.ready_at.elapsed().as_secs_f64() * 1e3);
            stats.frames += 1;
            last = Some(frame);
        }
        if let Some(e) = send_stats.lock().unwrap().failed.take() {
            anyhow::bail!("encode failed: {e}");
        }

        drain_rtcp(sock, rx, enc, rc, start, &mut stats);
        rx.check_timeout(start, Instant::now())?;

        if last_log.elapsed() >= Duration::from_secs(5) {
            let secs = last_log.elapsed().as_secs_f64();
            let mut st = std::mem::take(&mut *send_stats.lock().unwrap());
            info!(
                fps = format_args!("{:.1}", st.frames_window as f64 / secs),
                mbps = format_args!("{:.1}", st.bytes_window as f64 * 8.0 / secs / 1e6),
                frames = stats.frames,
                rtcp = rx.valid,
                udp_received = rx.received,
                non_rtcp = rx.non_rtcp,
                srtcp_unprotect_failed = rx.unprotect_failed,
                rtcp_malformed = rx.malformed,
                recv_errors = rx.recv_errors,
                last_recv_error = ?rx.last_recv_error,
                don_acks = stats.acks,
                firs = stats.firs,
                target_mbps = format_args!("{:.1}", rc.target_bps() as f64 / 1e6),
                bwe_mbps = ?stats.feedback.as_ref().map(|f| f.bwe_bps as f64 / 1e6),
                owrd_ms = ?stats.feedback.as_ref().map(|f| (f.owrd * 1000.0).round()),
                other_rtcp = stats.other_rtcp,
                resent_bytes = st.resent_bytes,
                send_errors = st.send_errors,
                present_to_sent_p50_ms = ?pct(&mut st.present_to_sent_ms, 0.5),
                present_to_sent_p95_ms = ?pct(&mut st.present_to_sent_ms, 0.95),
                ready_to_submitted_p50_ms = ?pct(&mut stats.submit_ms, 0.5),
                ready_to_submitted_p95_ms = ?pct(&mut stats.submit_ms, 0.95),
                present_to_ready_p50_ms = ?pct(&mut stats.present_to_ready_ms, 0.5),
                present_to_ready_p95_ms = ?pct(&mut stats.present_to_ready_ms, 0.95),
                dropped = stats.dropped,
                diff_p50_ms = ?pct(&mut st.diff_ms, 0.5),
                convert_p50_ms = ?pct(&mut st.convert_ms, 0.5),
                encode_p50_ms = ?pct(&mut st.encode_ms, 0.5),
                encode_p95_ms = ?pct(&mut st.encode_ms, 0.95),
                send_p50_ms = ?pct(&mut st.send_ms, 0.5),
                "HP stats"
            );
            stats.submit_ms.clear();
            stats.present_to_ready_ms.clear();
            last_log = Instant::now();
        }

        // Poll quickly while a frame waits for the encoder.
        let wait = if held.is_some() { 2 } else { 20 };
        if let Some(f) = cap.next_frame(Some(Duration::from_millis(wait)))? {
            if let Some(p) = f.presented {
                let ready = monotonic_now().saturating_sub(f.ready_at.elapsed());
                stats
                    .present_to_ready_ms
                    .push(ready.saturating_sub(p).as_secs_f64() * 1e3);
            }
            if held.replace(f).is_some() {
                stats.dropped += 1;
            }
        }
    }
    info!(frames = stats.frames, "HP media stopping");
    Ok(MediaEnd::Stopped)
}

fn repeat_frame(f: &crate::capture::Frame) -> crate::capture::Frame {
    let now = Instant::now();
    crate::capture::Frame {
        seq: f.seq,
        buffer: f.buffer.clone(),
        damage: Vec::new(),
        presented: None,
        requested_at: now,
        ready_at: now,
    }
}

fn drain_rtcp(
    sock: &UdpSocket,
    rx: &mut RtcpFeedback,
    enc: &mut Encoder,
    rc: &mut RateController,
    start: Instant,
    stats: &mut Stats,
) {
    for ev in rx.drain(sock) {
        if let Some(bps) = rc.on_event(&ev, start.elapsed()) {
            debug!(bps, "rate control: new target");
            enc.set_bitrate(bps as u64);
        }
        match ev {
            RtcpEvent::KeyframeRequest { .. } => {
                stats.firs += 1;
                if stats.last_refresh.is_none_or(|t| t.elapsed() >= FIR_DEDUPE) {
                    info!("viewer requested a keyframe");
                    enc.request_keyframe(None);
                    stats.last_refresh = Some(Instant::now());
                }
            }
            RtcpEvent::DonAck { .. } => stats.acks += 1,
            RtcpEvent::RateControl { ref data, .. } => {
                if let Some(fb) = RateFeedback::parse(data) {
                    stats.feedback = Some(fb);
                }
            }
            RtcpEvent::ReceiverReport { .. } | RtcpEvent::Sdes => {}
            other => {
                stats.other_rtcp += 1;
                if stats.other_rtcp <= 20 {
                    info!(?other, "unhandled RTCP");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn protected_report(tx: &mut SrtpContext, malformed: bool) -> Vec<u8> {
        let mut pkt = vec![0x80, rtcp::PT_RR, 0, 1, 0, 0, 0, 7];
        if malformed {
            pkt[3] = 10;
        }
        tx.protect_rtcp(&mut pkt).unwrap();
        pkt
    }

    #[test]
    fn rtcp_feedback_deadlines_and_recovery() {
        let key = [7; KEY_LEN];
        let mut tx = SrtpContext::new(&key);
        let (mut rx, _) = RtcpFeedback::new(&key, 7);
        let start = Instant::now();
        let tick = Duration::from_millis(1);
        assert!(rx.check_timeout(start, start + FIRST_RTCP_TIMEOUT).is_ok());
        assert!(
            rx.check_timeout(start, start + FIRST_RTCP_TIMEOUT + tick)
                .is_err()
        );

        let first = start + Duration::from_secs(2);
        assert_eq!(
            rx.accept(protected_report(&mut tx, false), first),
            [RtcpEvent::ReceiverReport {
                ssrc: 7,
                blocks: Vec::new()
            }]
        );
        assert!(
            rx.check_timeout(start, first + RTCP_SILENCE_TIMEOUT)
                .is_ok()
        );
        assert!(
            rx.check_timeout(start, first + RTCP_SILENCE_TIMEOUT + tick)
                .is_err()
        );

        let resumed = first + RTCP_SILENCE_TIMEOUT - tick;
        rx.accept(protected_report(&mut tx, false), resumed);
        assert!(
            rx.check_timeout(start, first + RTCP_SILENCE_TIMEOUT + tick)
                .is_ok()
        );
        assert_eq!(rx.valid, 2);
    }

    #[test]
    fn rtcp_feedback_rejected_packets_do_not_postpone_fallback() {
        let key = [7; KEY_LEN];
        let start = Instant::now();
        for established in [false, true] {
            let mut tx = SrtpContext::new(&key);
            let (mut rx, _) = RtcpFeedback::new(&key, 7);
            let first = start + Duration::from_secs(1);
            if established {
                rx.accept(protected_report(&mut tx, false), first);
            }
            let late = start + FIRST_RTCP_TIMEOUT + Duration::from_secs(1);
            assert!(rx.accept(vec![0; 24], late).is_empty());
            let mut corrupt = protected_report(&mut tx, false);
            *corrupt.last_mut().unwrap() ^= 1;
            assert!(rx.accept(corrupt, late).is_empty());
            assert!(rx.accept(protected_report(&mut tx, true), late).is_empty());
            assert_eq!(rx.last_received, established.then_some(first));
            assert_eq!((rx.non_rtcp, rx.unprotect_failed, rx.malformed), (1, 1, 1));
            assert_eq!(rx.valid, u64::from(established));
            assert_eq!(rx.received, 3 + u64::from(established));
            assert!(rx.check_timeout(start, late).is_err());
        }
    }

    #[test]
    fn rtcp_feedback_unknown_packet_type_still_counts_as_liveness() {
        let key = [7; KEY_LEN];
        let mut tx = SrtpContext::new(&key);
        let (mut rx, _) = RtcpFeedback::new(&key, 7);
        let start = Instant::now();
        let now = start + FIRST_RTCP_TIMEOUT;
        let mut pkt = vec![0x80, 210, 0, 1, 0, 0, 0, 7];
        tx.protect_rtcp(&mut pkt).unwrap();
        assert!(matches!(
            rx.accept(pkt, now).as_slice(),
            [RtcpEvent::Other { pt: 210, .. }]
        ));
        assert_eq!(rx.last_received, Some(now));
        assert!(rx.check_timeout(start, now + RTCP_SILENCE_TIMEOUT).is_ok());
    }

    #[test]
    fn rtcp_feedback_compound_packet_must_parse_in_full() {
        let key = [7; KEY_LEN];
        let mut tx = SrtpContext::new(&key);
        let (mut rx, _) = RtcpFeedback::new(&key, 7);
        let start = Instant::now();
        let mut compound = vec![0x80, rtcp::PT_RR, 0, 1, 0, 0, 0, 7];
        compound.extend_from_slice(&[0x81, rtcp::PT_SDES, 0, 2, 0, 0, 0, 7, 1, 1, b'x', 0]);
        let mut valid = compound.clone();
        tx.protect_rtcp(&mut valid).unwrap();
        assert_eq!(
            rx.accept(valid, start),
            [
                RtcpEvent::ReceiverReport {
                    ssrc: 7,
                    blocks: Vec::new()
                },
                RtcpEvent::Sdes
            ]
        );

        compound[11] = 10;
        tx.protect_rtcp(&mut compound).unwrap();
        let late = start + RTCP_SILENCE_TIMEOUT + Duration::from_millis(1);
        assert!(rx.accept(compound, late).is_empty());
        assert_eq!(rx.last_received, Some(start));
        assert_eq!((rx.received, rx.valid, rx.malformed), (2, 1, 1));
        assert!(rx.check_timeout(start, late).is_err());
    }

    #[test]
    fn authenticated_nack_resends_only_the_requested_tile_once() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let viewer = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(viewer.local_addr().unwrap()).unwrap();
        viewer.connect(sock.local_addr().unwrap()).unwrap();
        sock.set_nonblocking(true).unwrap();
        viewer.set_nonblocking(true).unwrap();
        let key = [7; KEY_LEN];
        let (mut rx, nacks) = RtcpFeedback::new(&key, 7);
        let now = Instant::now();
        let mut sender = Sender {
            history: History::new(7),
            nacks,
            sock: sock.try_clone().unwrap(),
            pk: Packetizer::new(PacketizerConfig::new(7, 100, 4, (640, 480))),
            tx: SrtpContext::new(&[3; KEY_LEN]),
            ssrc: 7,
            remote_ssrc: 1,
            tiles: 4,
            start: now,
            ts_offset: 0,
            packets: 0,
            octets: 0,
            rtp_ts: 0,
            last_sr: now,
            stats: Arc::default(),
            send_errors_logged: 0,
        };
        let mut data = vec![1; 32000];
        data[..5].copy_from_slice(&[0, 0, 1, 2, 1]);
        sender.send_frame(
            crate::encode::EncodedFrame {
                seq: 0,
                tiles: vec![crate::encode::EncodedTile {
                    index: 1,
                    keyframe: false,
                    data,
                }],
                changed_tiles: [false, true, false, false],
                timings: Default::default(),
                presented: None,
                frame_size: (640, 480),
            },
            now,
        );
        let mut buf = [0; 1500];
        let len = viewer.recv(&mut buf).unwrap();
        let original = buf[..len].to_vec();
        while viewer.recv(&mut buf).is_ok() {}
        let (packets, octets) = (sender.packets, sender.octets);
        let mut tx = SrtpContext::new(&key);
        for media in [12, 7, 8, 8] {
            let mut pkt = vec![0x81, rtcp::PT_RTPFB, 0, 3, 0, 0, 0, 1, 0, 0, 0, media];
            pkt.extend_from_slice(&original[2..4]);
            pkt.extend_from_slice(&[0, 0]);
            tx.protect_rtcp(&mut pkt).unwrap();
            viewer.send(&pkt).unwrap();
        }
        assert!(rx.drain(&sock).is_empty());
        sender.resend();
        let n = viewer.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], original);
        assert_eq!(
            viewer.recv(&mut buf).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(sender.packets, packets + 1);
        assert_eq!(sender.octets, octets + n as u32);
        let stats = sender.stats.lock().unwrap();
        assert_eq!(stats.resent_bytes, n as u64);
        assert_eq!(stats.bytes_window, u64::from(sender.octets));
        assert_eq!(stats.frames_window, 1);
    }

    #[test]
    fn rtcp_feedback_drains_only_one_batch() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let viewer = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(viewer.local_addr().unwrap()).unwrap();
        viewer.connect(sock.local_addr().unwrap()).unwrap();
        sock.set_nonblocking(true).unwrap();
        let key = [7; KEY_LEN];
        let mut tx = SrtpContext::new(&key);
        let (mut rx, _) = RtcpFeedback::new(&key, 7);
        for _ in 0..=MAX_RTCP_BATCH {
            viewer.send(&protected_report(&mut tx, false)).unwrap();
        }
        assert_eq!(rx.drain(&sock).len(), MAX_RTCP_BATCH);
        assert_eq!(rx.received, MAX_RTCP_BATCH as u64);
        assert_eq!(rx.drain(&sock).len(), 1);
        assert!(rx.drain(&sock).is_empty());
        assert_eq!(rx.valid, (MAX_RTCP_BATCH + 1) as u64);
        assert_eq!(rx.recv_errors, 0);
    }

    #[test]
    fn repick_only_auto_backend_unusable_on_capture_node() {
        assert!(repick_backend(false, false));
        assert!(!repick_backend(false, true));
        assert!(!repick_backend(true, false));
        assert!(!repick_backend(true, true));
    }
}
