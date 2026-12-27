// SPDX-License-Identifier: MIT OR Apache-2.0
//! COM objects never leave the render MTA. Owned events outlive the audio
//! client and waiting on the stop event makes drop independent of callbacks.
use super::{Anchor, BUFFERED_PACKETS, Encoding, Format, Mixer, PACKET_BYTES, Packet, Timing};
use anyhow::{Context, Result, bail, ensure};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            AUDCLNT_STREAMFLAGS_NOPERSIST, IAudioClient, IAudioClient3, IAudioRenderClient,
            IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
            eConsole, eMultimedia, eRender,
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize,
            },
            Threading::{
                AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, SetEvent,
                WaitForMultipleObjects,
            },
        },
    },
    core::{GUID, Interface, w},
};
use windows_sys::Win32::System::Threading::CreateEventW;

fn event(manual: bool) -> Result<OwnedHandle> {
    // SAFETY: anonymous event, default security, no inherited handles.
    let raw = unsafe { CreateEventW(std::ptr::null(), manual.into(), 0, std::ptr::null()) };
    if raw.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: ownership of the successful CreateEventW result transfers once.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

struct Shared {
    stop: OwnedHandle,
    video: Mutex<Option<(u64, Instant)>>,
    adaptive: bool,
    anchor: Mutex<Option<Anchor>>,
    lead_us: AtomicU64,
    jitter_us: AtomicU64,
    target_us: AtomicU64,
    av_abs_mean_us: AtomicU64,
    missing: AtomicU64,
    volume: AtomicU32,
    muted: AtomicBool,
    alive: AtomicBool,
    underruns: AtomicU64,
    dropped: AtomicU64,
    rejected: AtomicU64,
    delay_us: AtomicU64,
}

/// A single output can follow whichever window still presents video.
pub struct Output {
    state: Arc<Shared>,
    tx: SyncSender<Packet>,
    worker: Option<JoinHandle<()>>,
}

impl Output {
    pub fn new(volume: u32, muted: bool, adaptive: bool) -> Result<Self> {
        let state = Arc::new(Shared {
            stop: event(true)?,
            video: Mutex::default(),
            adaptive,
            anchor: Mutex::default(),
            lead_us: AtomicU64::new(0),
            jitter_us: AtomicU64::new(0),
            target_us: AtomicU64::new(0),
            av_abs_mean_us: AtomicU64::new(0),
            missing: AtomicU64::new(0),
            volume: AtomicU32::new(volume.min(200)),
            muted: AtomicBool::new(muted),
            alive: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            delay_us: AtomicU64::new(0),
        });
        let (tx, rx) = mpsc::sync_channel(BUFFERED_PACKETS);
        let (ready, init) = mpsc::sync_channel(1);
        let worker_state = state.clone();
        let worker = thread::Builder::new()
            .name("WASAPI event render".into())
            .spawn(move || {
                let result = run(&worker_state, rx, &ready);
                worker_state.alive.store(false, Ordering::Release);
                if let Err(e) = result {
                    eprintln!("WASAPI output unavailable; video continues: {e:#}");
                    let _ = ready.try_send(Err(format!("{e:#}")));
                }
            })?;
        match init.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                state,
                tx,
                worker: Some(worker),
            }),
            Ok(Err(e)) => {
                let _ = worker.join();
                bail!("{e}")
            }
            Err(e) => {
                // A broken endpoint driver must not keep a window from opening.
                // The worker still owns the event and exits if activation returns.
                unsafe {
                    let _ = SetEvent(HANDLE(state.stop.as_raw_handle()));
                }
                bail!("WASAPI initialization: {e}")
            }
        }
    }

    pub fn push(&self, pts_us: u64, origin: Option<Instant>, pcm: &[u8]) {
        if !self.state.alive.load(Ordering::Acquire) {
            return;
        }
        let Ok(data) = <&[u8; PACKET_BYTES]>::try_from(pcm) else {
            self.state.rejected.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let packet = Packet {
            arrived: Instant::now(),
            pts_us,
            origin,
            data: *data,
        };
        if self.tx.try_send(packet).is_err() {
            self.state.rejected.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn deadline(&self, pts: u64, now: Instant) -> Instant {
        if !self.state.adaptive || !self.state.alive.load(Ordering::Acquire) {
            return now;
        }
        self.state
            .anchor
            .try_lock()
            .ok()
            .and_then(|a| *a)
            .map_or(now, |a| {
                a.deadline(pts, now, self.state.lead_us.load(Ordering::Relaxed))
            })
    }
    pub fn metrics(&self) -> [u64; 5] {
        let s = &self.state;
        [
            &s.underruns,
            &s.missing,
            &s.jitter_us,
            &s.target_us,
            &s.av_abs_mean_us,
        ]
        .map(|x| x.load(Ordering::Relaxed))
    }
    pub fn present(&self, pts_us: u64) {
        let now = Instant::now();
        if let Ok(mut stamp) = self.state.video.try_lock() {
            *stamp = Some((pts_us, now));
        }
        if self.state.adaptive
            && let Ok(anchor) = self.state.anchor.try_lock()
            && let Some(a) = *anchor
        {
            let lead = self.state.lead_us.load(Ordering::Relaxed);
            self.state
                .lead_us
                .store(a.adjust_lead(pts_us, now, lead), Ordering::Relaxed);
        }
    }

    pub fn toggle_mute(&self) -> bool {
        !self.state.muted.fetch_xor(true, Ordering::Relaxed)
    }
    pub fn adjust_volume(&self, delta: i32) -> u32 {
        let update = |n: u32| n.saturating_add_signed(delta).min(200);
        let before = self
            .state
            .volume
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(update(n)))
            .unwrap();
        update(before)
    }
    pub fn summary(&self) -> String {
        let s = &self.state;
        if !s.alive.load(Ordering::Acquire) {
            return "WASAPI unavailable".into();
        }
        let gain = if s.muted.load(Ordering::Relaxed) {
            "muted".to_string()
        } else {
            format!("{}%", s.volume.load(Ordering::Relaxed))
        };
        let delay = s.delay_us.load(Ordering::Relaxed);
        let latency = if delay == 0 {
            "n/a".into()
        } else {
            format!("{:.1} ms", delay as f64 / 1000.0)
        };
        let dropped = s.dropped.load(Ordering::Relaxed) + s.rejected.load(Ordering::Relaxed);
        format!(
            "WASAPI {gain} · {latency} · {} underruns · {dropped} dropped",
            s.underruns.load(Ordering::Relaxed)
        )
    }
    pub fn stop(&self) {
        // SAFETY: worker and owner share the event until the worker exits.
        unsafe {
            let _ = SetEvent(HANDLE(self.state.stop.as_raw_handle()));
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.stop();
        if self
            .worker
            .take()
            .is_some_and(|worker| worker.join().is_err())
        {
            eprintln!("WASAPI render worker terminated unexpectedly");
        }
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

struct Priority(HANDLE);
impl Drop for Priority {
    fn drop(&mut self) {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

struct Mix(*mut WAVEFORMATEX);
impl Drop for Mix {
    fn drop(&mut self) {
        unsafe {
            CoTaskMemFree(Some(self.0.cast()));
        }
    }
}
impl Mix {
    fn format(&self) -> Result<Format> {
        ensure!(!self.0.is_null(), "empty endpoint format");
        // SAFETY: GetMixFormat allocated the base descriptor and cbSize bytes.
        // Copy packed values by value, not through unaligned field references.
        let desc = unsafe { *self.0 };
        let channels = desc.nChannels as usize;
        let rate = desc.nSamplesPerSec;
        ensure!(
            (1..=32).contains(&channels) && (8000..=384000).contains(&rate),
            "unexpected endpoint format"
        );
        let mut tag = desc.wFormatTag;
        if tag == 0xfffe {
            ensure!(
                usize::from(desc.cbSize)
                    >= size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>(),
                "short extensible descriptor"
            );
            let ext = unsafe { *self.0.cast::<WAVEFORMATEXTENSIBLE>() };
            let sub = ext.SubFormat;
            ensure!(
                channels == 1 || ext.dwChannelMask == 0 || ext.dwChannelMask & 3 == 3,
                "non-front stereo endpoint"
            );
            tag = if sub == GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71) {
                1
            } else if sub == GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71) {
                3
            } else {
                bail!("unexpected endpoint subtype")
            };
        }
        let encoding = match (tag, desc.wBitsPerSample) {
            (3, 32) => Encoding::Float,
            (1, 16) => Encoding::Pcm16,
            (1, 24) => Encoding::Pcm24,
            (1, 32) => Encoding::Pcm32,
            _ => bail!("unsupported PCM packing"),
        };
        let fmt = Format {
            rate,
            channels,
            encoding,
        };
        ensure!(
            usize::from(desc.nBlockAlign) == fmt.stride(),
            "unexpected frame stride"
        );
        Ok(fmt)
    }
}

struct Endpoint {
    // Release the render service first, then the client. The owner keeps its
    // event handle alive until this entire endpoint has been dropped.
    sink: IAudioRenderClient,
    client: IAudioClient,
    fmt: Format,
    target: u32,
    maximum: u32,
}

const EVENT_FLAGS: u32 = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_NOPERSIST;

fn low_period(client: &IAudioClient, format: &Mix, rate: u32) -> Result<u32> {
    let modern: IAudioClient3 = client.cast()?;
    let (mut default, mut step, mut min, mut max) = (0, 0, 0, 0);
    unsafe {
        modern.GetSharedModeEnginePeriod(format.0, &mut default, &mut step, &mut min, &mut max)?;
    }
    ensure!(
        step > 0 && min > 0 && min <= default && default <= max && max <= rate,
        "invalid shared period"
    );
    // Round ~3 ms to the driver's lattice. Some default endpoints expose a
    // single legal period, and a shared engine may already be locked.
    let desired = (rate * 3).div_ceil(1000).max(min);
    let target = desired.div_ceil(step).saturating_mul(step).min(default);
    unsafe {
        // IAudioClient3 rejects NOPERSIST on some engines. Only request
        // event callbacks here. Gain remains a local PCM transformation.
        modern.InitializeSharedAudioStream(
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            target,
            format.0,
            None,
        )?;
    }
    Ok(target)
}

impl Endpoint {
    fn open(event: HANDLE) -> Result<Self> {
        // SAFETY: all these objects are created, used and released on this MTA.
        let devices: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)? };
        let device = unsafe {
            devices
                .GetDefaultAudioEndpoint(eRender, eMultimedia)
                .or_else(|_| devices.GetDefaultAudioEndpoint(eRender, eConsole))?
        };
        let activate = |d: &IMMDevice| -> windows::core::Result<IAudioClient> {
            unsafe { d.Activate(CLSCTX_INPROC_SERVER, None) }
        };
        let mut client = activate(&device)?;
        let mix = Mix(unsafe { client.GetMixFormat()? });
        let mut period = 0;
        let (fmt, api) = match mix.format() {
            Ok(fmt) => {
                let api = match low_period(&client, &mix, fmt.rate) {
                    Ok(frames) => {
                        period = frames;
                        "IAudioClient3"
                    }
                    Err(e) => {
                        eprintln!(
                            "WASAPI low period unavailable: {e:#}; using default shared period"
                        );
                        // A failed Initialize cannot always be retried on the
                        // same client, so re-activate the same endpoint.
                        client = activate(&device)?;
                        unsafe {
                            client.Initialize(
                                AUDCLNT_SHAREMODE_SHARED,
                                EVENT_FLAGS,
                                0,
                                0,
                                mix.0,
                                None,
                            )?;
                        }
                        "IAudioClient"
                    }
                };
                (fmt, api)
            }
            Err(e) => {
                eprintln!("WASAPI mix format: {e:#}; requesting engine PCM conversion");
                let pcm = WAVEFORMATEX {
                    wFormatTag: 1,
                    nChannels: 2,
                    nSamplesPerSec: 48000,
                    nAvgBytesPerSec: 192000,
                    nBlockAlign: 4,
                    wBitsPerSample: 16,
                    cbSize: 0,
                };
                unsafe {
                    client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        EVENT_FLAGS | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                        0,
                        0,
                        &pcm,
                        None,
                    )?;
                }
                (
                    Format {
                        rate: 48000,
                        channels: 2,
                        encoding: Encoding::Pcm16,
                    },
                    "IAudioClient-auto",
                )
            }
        };
        unsafe {
            client.SetEventHandle(event)?;
        }
        let size = unsafe { client.GetBufferSize()? };
        ensure!(
            size > 0 && size <= fmt.rate,
            "invalid audio endpoint buffer"
        );
        if period == 0 {
            let mut hns = 0;
            unsafe {
                client.GetDevicePeriod(Some(&mut hns), None)?;
            }
            period = ((hns.clamp(1, 10_000_000) as u64 * u64::from(fmt.rate)).div_ceil(10_000_000))
                as u32;
        }
        // One event plus a short scheduling guard avoids adding another
        // whole 10 ms of latency on endpoints with a fixed default period.
        // An observed empty device queue expands this to two events.
        let maximum = size.min(period.saturating_mul(2));
        let target = maximum.min(period + (fmt.rate * 3).div_ceil(1000));
        let sink: IAudioRenderClient = unsafe { client.GetService()? };
        let latency_100ns = unsafe { client.GetStreamLatency().unwrap_or(0) };
        crate::report!(
            "audio_output backend=wasapi-event mode=shared api={api} rate={} channels={} packing={:?} period_frames={period} capacity_frames={size} target_frames={target} stream_latency_us={}",
            fmt.rate,
            fmt.channels,
            fmt.encoding,
            latency_100ns / 10
        );
        Ok(Self {
            sink,
            client,
            fmt,
            target,
            maximum,
        })
    }
    fn write(&self, frames: u32, data: Option<&[u8]>) -> Result<()> {
        let len = frames as usize * self.fmt.stride();
        ensure!(
            frames > 0 && frames <= self.maximum && data.is_none_or(|d| d.len() == len),
            "invalid WASAPI write"
        );
        // SAFETY: GetBuffer guarantees the writable range for this request.
        // Pair each successful call with ReleaseBuffer on the very same thread.
        unsafe {
            let dst = self.sink.GetBuffer(frames)?;
            if dst.is_null() {
                let _ = self.sink.ReleaseBuffer(0, 0);
                bail!("null WASAPI output buffer");
            }
            let flags = if let Some(bytes) = data {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, len);
                0
            } else {
                AUDCLNT_BUFFERFLAGS_SILENT.0 as u32
            };
            self.sink.ReleaseBuffer(frames, flags)?;
        }
        Ok(())
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

fn run(state: &Shared, rx: Receiver<Packet>, ready: &SyncSender<Result<(), String>>) -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .context("audio COM apartment")?;
    }
    let _apartment = Apartment;
    let signal = event(false)?;
    let handles = [
        HANDLE(state.stop.as_raw_handle()),
        HANDLE(signal.as_raw_handle()),
    ];
    let endpoint = Endpoint::open(handles[1]).context("open Windows playback endpoint")?;
    let mut mixer = Mixer::new(state.adaptive);
    let mut scratch = vec![0; endpoint.maximum as usize * endpoint.fmt.stride()];
    let mut target = endpoint.target;
    let mut empty = 0u64;
    endpoint.write(endpoint.target, None)?;
    unsafe {
        endpoint.client.Start().context("start WASAPI playback")?;
    }
    state.alive.store(true, Ordering::Release);
    if ready.send(Ok(())).is_err() {
        return Ok(());
    }
    let mut task = 0;
    let priority = unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task) }
        .ok()
        .map(Priority);
    let result = (|| -> Result<()> {
        loop {
            // The finite timeout detects a lost endpoint, never drives audio.
            // Only a signal from IAudioClient triggers a new render request.
            match unsafe { WaitForMultipleObjects(&handles, false, 2000) } {
                WAIT_OBJECT_0 => return Ok(()),
                n if n.0 == WAIT_OBJECT_0.0 + 1 => {}
                WAIT_TIMEOUT => bail!("WASAPI endpoint stopped signaling"),
                _ => return Err(std::io::Error::last_os_error().into()),
            }
            let padding = unsafe { endpoint.client.GetCurrentPadding()? };
            if padding == 0 && mixer.running {
                target = endpoint.maximum;
                empty += 1;
            }
            let frames = target.saturating_sub(padding);
            if frames == 0 {
                continue;
            }
            let mut batch = 0;
            for packet in rx.try_iter().take(BUFFERED_PACKETS) {
                mixer.push(packet);
                batch += 1;
            }
            mixer.batch(batch);
            let gain = if state.muted.load(Ordering::Relaxed) {
                0.0
            } else {
                state.volume.load(Ordering::Relaxed) as f32 / 100.0
            };
            let timing = Timing {
                now: Instant::now(),
                padding_us: u64::from(padding) * 1_000_000 / u64::from(endpoint.fmt.rate),
                video: state.video.try_lock().ok().and_then(|v| *v),
            };
            let out = &mut scratch[..frames as usize * endpoint.fmt.stride()];
            let played = mixer.render(out, endpoint.fmt, timing, gain);
            endpoint.write(frames, (played > 0 && gain > 0.0).then_some(out))?;
            state
                .underruns
                .store(mixer.stats.underruns, Ordering::Relaxed);
            state.dropped.store(mixer.stats.dropped, Ordering::Relaxed);
            state.missing.store(mixer.stats.missing, Ordering::Relaxed);
            state.av_abs_mean_us.store(
                (mixer.stats.abs_av_us / u128::from(mixer.stats.av_samples.max(1))) as u64,
                Ordering::Relaxed,
            );
            if let Some(s) = &mixer.servo {
                state.target_us.store(s.target_us as u64, Ordering::Relaxed);
                state.jitter_us.store(s.jitter_us as u64, Ordering::Relaxed);
                if let Ok(mut a) = state.anchor.try_lock() {
                    *a = mixer.anchor;
                }
            }
            state
                .delay_us
                .store(mixer.stats.last_delay.unwrap_or(0), Ordering::Relaxed);
        }
    })();
    drop(priority);
    let s = &mixer.stats;
    let rejected = state.rejected.load(Ordering::Relaxed);
    let pending = rx.try_iter().take(BUFFERED_PACKETS).count() + mixer.queue.len();
    crate::report!(
        concat!(
            "audio_render backend=wasapi-event events={} packets={} played_frames={} underruns={} engine_empty={} final_target_frames={} ",
            "missing_frames={} rebuffer_frames={} dropped_packets={} writer_overflow={} late_drop={} pending_packets={} ",
            "e2e_basis=capture_to_endpoint_padding e2e_samples={} e2e_mean_us={} e2e_p50_ms={} e2e_p95_ms={} e2e_p99_ms={} ",
            "av_samples={} av_abs_mean_us={} av_last_us={} drift_ppm={} peak_abs_ppm={} volume={} muted={} audio_mode={} jitter_p95_us={} source_target_us={} present_lead_us={}"
        ),
        s.events,
        s.received,
        s.played,
        s.underruns,
        empty,
        target,
        s.missing,
        s.rebuffer,
        rejected + s.dropped,
        rejected,
        s.dropped,
        pending,
        s.measured,
        s.delay_us / u128::from(s.measured.max(1)),
        s.percentile(50),
        s.percentile(95),
        s.percentile(99),
        s.av_samples,
        s.abs_av_us / u128::from(s.av_samples.max(1)),
        s.last_av.unwrap_or_default(),
        mixer.ppm,
        s.max_ppm,
        state.volume.load(Ordering::Relaxed),
        state.muted.load(Ordering::Relaxed),
        if state.adaptive { "adaptive" } else { "legacy" },
        state.jitter_us.load(Ordering::Relaxed),
        state.target_us.load(Ordering::Relaxed),
        state.lead_us.load(Ordering::Relaxed)
    );
    result
}
