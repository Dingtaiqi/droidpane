// SPDX-License-Identifier: MIT OR Apache-2.0
//! RTT probes and bitrate updates have their own sequence spaces. They are
//! written from the video reader between complete access units. Android replies
//! only between STAMP+VIDEO pairs, including when an encoder is reconfigured.
use crate::abr::{Arrival, Controller, Sample, recovery::Recovery};
use anyhow::{Result, ensure};
use droidlink_proto::{Header, Kind};
use std::{
    net::TcpStream,
    time::{Duration, Instant},
};

const PERIOD: Duration = Duration::from_millis(500);
const TIMEOUT: Duration = Duration::from_secs(3);

pub struct Adaptation {
    enabled: bool,
    display: u32,
    bitrate: u32,
    controller: Controller,
    arrival: Arrival,
    recovery: Recovery,
    retired_ping: Option<u32>,
    retired_rate: Option<(u32, u32)>,
    ping: u32,
    request: u32,
    applied: Option<(Instant, u32)>,
    sent: Option<Instant>,
    last: Instant,
    frames: u32,
    oldest: u64,
    late_us: u64,
    backlog: u64,
}

impl Adaptation {
    pub fn new(
        enabled: bool,
        request_idr: bool,
        display: u32,
        bps: u32,
        fps: u32,
        initial_drops: u64,
    ) -> Self {
        Self {
            enabled,
            display,
            bitrate: bps,
            controller: Controller::new(bps, fps),
            arrival: Arrival::default(),
            recovery: Recovery::new(enabled && request_idr),
            retired_ping: None,
            retired_rate: None,
            ping: 0,
            request: 0,
            applied: None,
            sent: None,
            last: Instant::now(),
            frames: 0,
            oldest: initial_drops,
            late_us: 0,
            backlog: 0,
        }
    }
    pub fn idle(&self) -> bool {
        self.sent.is_none() && self.applied.is_none() && self.recovery.idle()
    }
    pub fn reconfigure(&mut self, bps: u32, fps: u32, drops: u64) {
        // Preserve the independent feedback sequences across generations.
        self.reset_picture();
        self.controller = Controller::new(bps, fps);
        self.bitrate = bps;
        self.oldest = drops;
        self.frames = 0;
        self.late_us = 0;
        self.backlog = 0;
        self.last = Instant::now();
    }
    pub fn reset_picture(&mut self) {
        self.arrival = Arrival::default();
        self.recovery.reset_picture();
    }
    pub fn picture(&mut self, sent: u64, received: u64, ready: bool, key: bool) {
        if self.enabled {
            self.arrival.observe(sent, received);
        }
        if let Some((seq, wait)) = self.recovery.picture(received, ready, key) {
            eprintln!(
                "idr_picture display={} seq={seq} wait_us={wait} complete=true",
                self.display
            );
        }
    }
    pub fn tick(&mut self, io: &mut TcpStream, now_us: u64, may_request: bool) -> Result<()> {
        if let Some(seq) = self.recovery.expire(now_us) {
            eprintln!("idr_timeout display={} seq={seq}", self.display);
        }
        if self.sent.is_some_and(|t| t.elapsed() >= TIMEOUT)
            || self.applied.is_some_and(|(t, _)| t.elapsed() >= TIMEOUT)
        {
            if self.sent.take().is_some() {
                self.retired_ping = Some(self.ping);
            }
            self.retired_rate = self.applied.take().map(|(_, bps)| (self.request, bps));
            self.enabled = false;
            eprintln!(
                "abr display={} feedback timeout; retaining {} bps",
                self.display, self.bitrate
            );
        }
        if may_request && let Some(req) = self.recovery.due(now_us) {
            Header::new(Kind::RequestIdr, self.display, req.seq).send(io, &[])?;
            eprintln!(
                "idr_request display={} seq={} reason={}",
                self.display,
                req.seq,
                req.reason.label()
            );
        }
        Ok(())
    }
    pub fn idr_status(&mut self, h: Header, data: &[u8], now: u64) -> Result<()> {
        h.expect(Kind::IdrStatus, self.display, h.seq)?;
        ensure!(h.pts_us != 0, "missing sync response clock");
        let accepted = u32::from_be_bytes(data.try_into()?);
        if let Some(rtt) = self.recovery.status(h.seq, accepted, now)? {
            eprintln!(
                "idr_status display={} seq={} accepted={accepted} rtt_us={rtt}",
                self.display, h.seq
            );
        }
        Ok(())
    }

    pub fn frame(&mut self, io: &mut TcpStream, sink_us: u64) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        self.frames = self.frames.saturating_add(1);
        self.late_us = self.late_us.saturating_add(sink_us);
        if self.sent.is_none() && self.applied.is_none() && self.last.elapsed() >= PERIOD {
            self.backlog = queued_bytes(io);
            self.ping = self.ping.wrapping_add(1).max(1);
            self.sent = Some(Instant::now());
            Header::new(Kind::Ping, self.display, self.ping).send(io, &[])?;
        }
        Ok(())
    }
    pub fn pong(&mut self, io: &mut TcpStream, h: Header, drops: u64) -> Result<()> {
        h.expect(Kind::Pong, self.display, self.ping)?;
        if self.retired_ping == Some(h.seq) {
            self.retired_ping = None;
            return Ok(());
        }
        let sent = self
            .sent
            .take()
            .ok_or_else(|| anyhow::anyhow!("unsolicited stream pong"))?;
        let rtt_us = sent.elapsed().as_micros() as u64;
        let overwritten = drops.saturating_sub(self.oldest);
        self.oldest = drops;
        let frames = std::mem::take(&mut self.frames);
        let sink_us = std::mem::take(&mut self.late_us) / u64::from(frames.max(1));
        let pending_us = self.backlog * 8_000_000 / u64::from(self.bitrate);
        let (jitter_us, transit_us) = self.arrival.estimates();
        // The two gauges can describe the same backlog.
        let queue_us = sink_us.saturating_add(pending_us.max(transit_us));
        self.last = Instant::now();
        if !self.enabled || self.applied.is_some() {
            return Ok(());
        }
        let change = self.controller.observe(Sample {
            frames,
            overwritten,
            queue_us,
            rtt_us,
            jitter_us,
        });
        eprintln!(
            "abr display={} frames={frames} overwrites={overwritten} backlog_bytes={} sink_us={sink_us} queue_us={queue_us} rtt_us={rtt_us} jitter_us={jitter_us} transit_us={transit_us} bitrate={} requested={}",
            self.display,
            self.backlog,
            self.bitrate,
            change.unwrap_or(self.bitrate)
        );
        if let Some(bps) = change {
            self.request = self.request.wrapping_add(1).max(1);
            self.applied = Some((Instant::now(), bps));
            Header::new(Kind::Bitrate, self.display, self.request).send(io, &bps.to_be_bytes())?;
        }
        Ok(())
    }
    pub fn status(&mut self, h: Header, data: &[u8]) -> Result<()> {
        h.expect(Kind::BitrateStatus, self.display, self.request)?;
        let actual = u32::from_be_bytes(data.try_into()?);
        if let Some((seq, expected)) = self.retired_rate {
            ensure!(
                seq == h.seq && (actual == 0 || actual == expected),
                "invalid late bitrate response"
            );
            self.retired_rate = None;
            return Ok(());
        }
        let (sent, expected) = self
            .applied
            .take()
            .ok_or_else(|| anyhow::anyhow!("unsolicited bitrate status"))?;
        ensure!(
            actual == 0 || actual == expected,
            "mismatched encoder bitrate"
        );
        if actual == 0 {
            self.enabled = false;
            eprintln!(
                "abr display={} encoder rejected bitrate; retaining {} bps",
                self.display, self.bitrate
            );
        } else {
            eprintln!(
                "bitrate_ack display={} seq={} prev={} bps={actual} apply_rtt_us={}",
                self.display,
                self.request,
                self.bitrate,
                sent.elapsed().as_micros()
            );
            self.recovery.rate(self.bitrate, actual);
            self.bitrate = actual;
        }
        Ok(())
    }
}

// Read the socket queue only once per observation interval. The signal is
// advisory. A platform without this ioctl still has mailbox, sink and RTT data.
#[cfg(windows)]
fn queued_bytes(io: &TcpStream) -> u64 {
    use std::os::windows::io::AsRawSocket;
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn ioctlsocket(s: usize, cmd: i32, argp: *mut u32) -> i32;
    }
    const FIONREAD: i32 = 0x4004667f;
    let mut value = 0;
    // SAFETY: io owns the connected socket, value is a writable u_long.
    if unsafe { ioctlsocket(io.as_raw_socket() as usize, FIONREAD, &mut value) } == 0 {
        u64::from(value)
    } else {
        0
    }
}
#[cfg(unix)]
fn queued_bytes(io: &TcpStream) -> u64 {
    use std::os::fd::AsRawFd;
    let mut value: libc::c_int = 0;
    // SAFETY: FIONREAD takes a pointer to a live int, without retaining it.
    if unsafe { libc::ioctl(io.as_raw_fd(), libc::FIONREAD, &mut value) } == 0 {
        value.max(0) as u64
    } else {
        0
    }
}
#[cfg(not(any(unix, windows)))]
fn queued_bytes(_: &TcpStream) -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn late_responses_retire_once_and_release_profile_gate() -> Result<()> {
        let socket = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut io = TcpStream::connect(socket.local_addr()?)?;
        let _peer = socket.accept()?.0;
        for waiting_ping in [true, false] {
            let mut a = Adaptation::new(true, true, 8, 4_000_000, 60, 0);
            let old = Instant::now() - TIMEOUT;
            if waiting_ping {
                a.sent = Some(old);
                a.ping = 7;
            } else {
                a.applied = Some((old, 2_000_000));
                a.request = 4;
            }
            assert!(!a.idle());
            a.tick(&mut io, 4_000_000, true)?;
            assert!(a.idle() && !a.enabled);
            a.reconfigure(1_000_000, 30, 0);
            if waiting_ping {
                let mut h = Header::new(Kind::Pong, 8, 7);
                h.pts_us = 123;
                a.pong(&mut io, h, 1)?;
                assert!(a.pong(&mut io, h, 1).is_err());
            } else {
                let h = Header::new(Kind::BitrateStatus, 8, 4);
                assert!(a.status(h, &1u32.to_be_bytes()).is_err());
                a.status(h, &2_000_000u32.to_be_bytes())?;
                assert!(a.status(h, &2_000_000u32.to_be_bytes()).is_err());
                assert_eq!(a.bitrate, 1_000_000);
            }
        }
        Ok(())
    }
    #[test]
    fn probes_do_not_share_frame_sequences_and_rejection_is_nonfatal() -> Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut io = TcpStream::connect(listener.local_addr()?)?;
        let mut peer = listener.accept()?.0;
        peer.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut a = Adaptation::new(true, false, 8, 4_000_000, 60, 0);
        let mut buf = vec![];
        for n in 1..=8 {
            for _ in 0..29 {
                a.frame(&mut io, 500)?;
            }
            a.last = Instant::now() - PERIOD;
            a.frame(&mut io, 500)?;
            Header::receive(&mut peer, &mut buf)?.expect(Kind::Ping, 8, n)?;
            let mut pong = Header::new(Kind::Pong, 8, n);
            pong.pts_us = 10;
            a.pong(&mut io, pong, u64::from(n) * 22)?;
            if a.applied.is_some() {
                Header::receive(&mut peer, &mut buf)?.expect(Kind::Bitrate, 8, 1)?;
                assert!(u32::from_be_bytes(buf[..].try_into()?) < 4_000_000);
                a.status(Header::new(Kind::BitrateStatus, 8, 1), &0u32.to_be_bytes())?;
                assert!(!a.enabled);
                assert_eq!(a.bitrate, 4_000_000);
                return Ok(());
            }
        }
        anyhow::bail!("sustained mailbox pressure did not trigger a command")
    }
}
