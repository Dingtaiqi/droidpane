//! Local decode -> D3D11 flip-model benchmarks and an offline muxer probe.
//! FFmpeg only synthesizes the compressed fixture. The reported path comes
//! from the surfaces that the renderer actually consumed.
use super::color::PATCHES;
use super::decoder::{Codec, ColorSpace, DecodedFrame, DecoderChoice, create_decoder};
use super::{
    panes::Group,
    renderer::{D3D11Renderer, SharedDevice},
};
use anyhow::{Context, Result, bail, ensure};
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::time::Instant;
use std::{
    sync::{Condvar, Mutex},
    time::Duration,
};
use windows::Win32::Foundation::{FILETIME, HWND, RECT};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

const WARMUP: u32 = 8;
fn fixture(width: u32, height: u32) -> String {
    use std::fmt::Write;
    let mut graph = String::new();
    for (i, ([y, u, v], _)) in PATCHES.iter().enumerate() {
        let _ = write!(graph, "nullsrc=s=2x2:r=60,lutyuv=y={y}:u={u}:v={v}[p{i}];");
    }
    graph.push_str("[p0][p1][p2][p3][p4][p5]hstack=inputs=6,");
    // Nearest-neighbour expands each discrete YUV code without RGB conversions.
    let _ = write!(
        graph,
        "scale={width}:{height}:flags=neighbor[patch];testsrc2=s={width}x{height}:r=60[base];[base][patch]overlay=enable='lte(n,2)':format=yuv420,setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709"
    );
    graph
}

fn encode(
    codec: Codec,
    width: u32,
    height: u32,
    count: u32,
) -> Result<(Vec<Vec<u8>>, &'static str)> {
    let candidates: &[&str] = match codec {
        Codec::H264 => &[
            "libopenh264",
            "libx264",
            "h264_qsv",
            "h264_nvenc",
            "h264_mf",
        ],
        Codec::Hevc => &["libkvazaar", "libx265", "hevc_qsv", "hevc_nvenc", "hevc_mf"],
    };
    let graph = fixture(width, height);
    let fmt = codec.as_str();
    let filter = format!(
        "{fmt}_metadata=aud=insert:colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1:video_full_range_flag=0"
    );
    let mut failures = Vec::new();
    for &encoder in candidates {
        let mut cmd = Command::new("ffmpeg");
        cmd.creation_flags(0x0800_0000).args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &graph,
            "-frames:v",
            &count.to_string(),
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            encoder,
            "-g",
            "30",
            "-bf",
            "0",
            "-threads",
            "2",
            "-b:v",
            "8M",
        ]);
        match encoder {
            "libkvazaar" => {
                cmd.args([
                    "-kvazaar-params",
                    "preset=ultrafast,period=30,gop=0,open-gop=0,threads=2,owf=0,vps-period=1",
                ]);
            }
            "libx264" | "libx265" => {
                cmd.args(["-preset", "ultrafast", "-tune", "zerolatency"]);
                if encoder == "libx265" {
                    cmd.args(["-x265-params", "open-gop=0:repeat-headers=1:pools=2"]);
                }
            }
            _ => {}
        }
        let out = cmd
            .args(["-bsf:v", &filter, "-f", fmt, "pipe:1"])
            .output()
            .context("ffmpeg required to synthesize an in-memory benchmark stream")?;
        if !out.status.success() {
            failures.push(format!(
                "{encoder}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
            continue;
        }
        let aus = split_access_units(&out.stdout, codec);
        if aus.len() == count as usize {
            return Ok((aus, encoder));
        }
        failures.push(format!("{encoder}: {} AUs, expected {count}", aus.len()));
    }
    bail!("no working {fmt} fixture encoder: {}", failures.join(" | "))
}

/// Group by the AUD inserted by FFmpeg. A single picture can have many VCL slices.
fn split_access_units(bytes: &[u8], codec: Codec) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    for (i, nal) in bytes.windows(4).enumerate() {
        if nal[..3] != [0, 0, 1] {
            continue;
        }
        let aud = match codec {
            Codec::H264 => nal[3] & 31 == 9,
            Codec::Hevc => (nal[3] >> 1) & 63 == 35,
        };
        if aud {
            let start = if i > 0 && bytes[i - 1] == 0 { i - 1 } else { i };
            starts.push(if starts.is_empty() { 0 } else { start });
        }
    }
    starts.push(bytes.len());
    starts
        .windows(2)
        .map(|pair| bytes[pair[0]..pair[1]].to_vec())
        .collect()
}

fn cpu_ticks() -> Result<u64> {
    let ft = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    let (mut creation, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )?;
    }
    Ok(ft(kernel) + ft(user))
}

pub(super) fn probe(renderer: &mut D3D11Renderer, frame: &DecodedFrame) -> Result<u8> {
    let (pixels, nv12) = renderer.probe_frame(frame)?;
    let (src_w, src_h) = (frame.width as usize, frame.height as usize);
    let mut decoded = Vec::new();
    let mut source_error = 0;
    let vp = renderer.last_viewport();
    let (w, h) = (vp.width as usize, vp.height as usize);
    ensure!(
        w >= 12 && h >= 2,
        "benchmark window too small for color probe"
    );
    let mut max_error = 0;
    let mut observed = Vec::new();
    for (index, (codes, expected)) in PATCHES.iter().enumerate() {
        let x = src_w * (index * 2 + 1) / (PATCHES.len() * 2);
        let row = src_h / 2;
        let uv = src_h * src_w + (row / 2) * src_w + (x & !1);
        let yuv = [nv12[row * src_w + x], nv12[uv], nv12[uv + 1]];
        for (x, y) in yuv.iter().zip(codes) {
            source_error = source_error.max(x.abs_diff(*y));
        }
        decoded.push(format!("{}-{}-{}", yuv[0], yuv[1], yuv[2]));
        let offset = ((h / 2) * w + w * (index * 2 + 1) / (PATCHES.len() * 2)) * 4;
        let bgr = &pixels[offset..offset + 3];
        let rgb = [bgr[2], bgr[1], bgr[0]];
        for (x, y) in rgb.iter().zip(expected) {
            max_error = max_error.max(x.abs_diff(*y));
        }
        observed.push(format!("{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]));
    }
    crate::report!(
        "color_source yuv={} max_code_error={source_error}",
        decoded.join(",")
    );
    crate::report!(
        "color_probe path={} matrix={} range={} output=rgb-full reference=bt709-limited rgb={} max_error={} tolerance=12",
        renderer.path(),
        if frame.color_space.bt709 {
            "bt709"
        } else {
            "bt601"
        },
        if frame.color_space.full_range {
            "full"
        } else {
            "limited"
        },
        observed.join(","),
        max_error
    );
    Ok(max_error.max(source_error))
}

#[derive(Default)]
struct Stats {
    start: Option<(Instant, u64)>,
    decode: Vec<u64>,
    render: Vec<u64>,
    total: Vec<u64>,
    end_to_end: Vec<u64>,
    direct: u32,
    uploaded: u32,
    bgra: u32,
    outputs: u32,
    color_ok: bool,
}

impl Stats {
    fn record(
        &mut self,
        renderer: &mut D3D11Renderer,
        frame: DecodedFrame,
        sent: &[Instant],
        size: (u32, u32),
    ) -> Result<()> {
        ensure!(
            (frame.width, frame.height) == size,
            "decoded {}x{} expected {}x{}",
            frame.width,
            frame.height,
            size.0,
            size.1
        );
        self.outputs += 1;
        if self.outputs == 1 {
            self.color_ok =
                probe(renderer, &frame)? <= 12 && frame.color_space == ColorSpace::default();
            return Ok(());
        }
        let render = renderer.present_frame(&frame)?;
        if self.outputs <= WARMUP {
            if self.outputs == WARMUP {
                self.start = Some((Instant::now(), cpu_ticks()?));
            }
            return Ok(());
        }
        let index = (frame.pts_us / 16_667) as usize;
        if let Some(t) = sent.get(index) {
            self.end_to_end.push(t.elapsed().as_micros() as u64);
        }
        self.render.push(render);
        self.decode.push(frame.decode_us);
        self.total.push(render + frame.decode_us);
        match renderer.path() {
            "dxgi-zero-copy" => self.direct += 1,
            "cpu-upload" => self.uploaded += 1,
            "cpu-bgra" => self.bgra += 1,
            other => bail!("unknown renderer path {other}"),
        }
        Ok(())
    }
}

fn percentiles(label: &str, times: &mut [u64]) -> String {
    times.sort_unstable();
    let p = |x: f64| {
        times
            .get((times.len().saturating_sub(1) as f64 * x).round() as usize)
            .copied()
            .unwrap_or_default()
    };
    format!(
        "{label}_p50_us={} {label}_p95_us={} {label}_p99_us={}",
        p(0.50),
        p(0.95),
        p(0.99)
    )
}

/// Generate one fixture before starting the render threads. Wait only at the
/// starting line, with a deadline if one of the windows failed to initialize.
pub struct Fixture {
    aus: Vec<Vec<u8>>,
    encoder: &'static str,
    pending: Mutex<usize>,
    start: Condvar,
}
impl Fixture {
    pub fn new(codec: Codec, width: u32, height: u32, frames: u32, windows: usize) -> Result<Self> {
        let (aus, encoder) = encode(codec, width, height, frames + WARMUP)?;
        Ok(Self {
            aus,
            encoder,
            pending: Mutex::new(windows),
            start: Condvar::new(),
        })
    }

    fn ready(&self) -> Result<()> {
        let mut n = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *n -= 1;
        if *n == 0 {
            self.start.notify_all();
        } else {
            let (count, _) = self
                .start
                .wait_timeout_while(n, Duration::from_secs(10), |n| *n > 0)
                .unwrap_or_else(|e| e.into_inner());
            ensure!(*count == 0, "another benchmark window did not initialize");
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    gpu: &SharedDevice,
    fixture: &Fixture,
    panes: &Group,
    index: usize,
    display: u32,
    hwnd: HWND,
    choice: DecoderChoice,
    codec: Codec,
    width: u32,
    height: u32,
    frames: u32,
    vsync: bool,
    enabled: bool,
    screenshot: Option<&std::path::Path>,
    mut pump: impl FnMut() -> (bool, Option<(u32, u32)>),
) -> Result<()> {
    ensure!(
        width >= 64 && height >= 32 && width.is_multiple_of(2) && height.is_multiple_of(2),
        "benchmark requires even dimensions >= 64x32"
    );
    ensure!(
        (1..=10_000).contains(&frames),
        "invalid benchmark frame count"
    );
    let (aus, encoder) = (&fixture.aus, fixture.encoder);
    let mut client = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut client)?;
    }
    let mut renderer = D3D11Renderer::new(
        gpu,
        hwnd,
        client.right.max(1) as u32,
        client.bottom.max(1) as u32,
        vsync,
    )?;
    let mut decoder = create_decoder(
        choice,
        codec,
        width,
        height,
        renderer.decoder_device(enabled),
    )?;
    let mut stats = Stats::default();
    let mut sent = Vec::with_capacity(aus.len());
    fixture.ready()?;
    for (i, au) in aus.iter().enumerate() {
        let (quit, resize) = pump();
        ensure!(!quit, "benchmark cancelled");
        if let Some((w, h)) = resize {
            renderer.resize(w, h)?;
        }
        sent.push(Instant::now());
        for frame in decoder
            .push_access_unit(au, i as u64 * 16_667)
            .with_context(|| format!("benchmark decoding input {i}"))?
        {
            stats.record(&mut renderer, frame, &sent, (width, height))?;
            panes.presented(index);
        }
    }
    for frame in decoder.flush()? {
        stats.record(&mut renderer, frame, &sent, (width, height))?;
        panes.presented(index);
    }
    let (start, cpu0) = stats
        .start
        .context("not enough decoded frames for warm-up")?;
    let elapsed = start.elapsed().as_secs_f64().max(1e-6);
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let cpu_core = cpu_ticks()?.saturating_sub(cpu0) as f64 / 1e5 / elapsed;
    let count = stats.total.len();
    let mode = if stats.direct as usize == count {
        "dxgi-zero-copy"
    } else if stats.uploaded as usize == count {
        "cpu-upload"
    } else if stats.bgra as usize == count {
        "cpu-bgra"
    } else {
        "mixed"
    };
    let vp = renderer.last_viewport();
    crate::report!(
        concat!(
            "bench decoder={} renderer={} codec={} size={}x{} viewport={}x{} encoder={} requested={} path={} ",
            "encoded={frames} rendered={} warmup={WARMUP} direct={} upload={} bgra={} vsync={vsync} ",
            "elapsed_s={elapsed:.6} total_fps={:.2} cpu_pct={:.3} cpu_core_pct={cpu_core:.3} cpu_scope=host logical_cpus={cores} ",
            "{} {} {} {} pts_samples={} color_ok={} display={display}"
        ),
        decoder.name(),
        renderer.label(),
        codec.as_str(),
        width,
        height,
        vp.width,
        vp.height,
        encoder,
        if enabled {
            "dxgi-zero-copy"
        } else {
            "cpu-upload"
        },
        mode,
        count,
        stats.direct,
        stats.uploaded,
        stats.bgra,
        count as f64 / elapsed,
        cpu_core / cores as f64,
        percentiles("decode", &mut stats.decode),
        percentiles("render", &mut stats.render),
        percentiles("total", &mut stats.total),
        percentiles("e2e", &mut stats.end_to_end),
        stats.end_to_end.len(),
        stats.color_ok,
        display = display,
        frames = frames,
        WARMUP = WARMUP,
        vsync = vsync,
        elapsed = elapsed,
        cpu_core = cpu_core,
        cores = cores
    );
    ensure!(
        count == frames as usize,
        "benchmark rendered {count}/{frames} measured frames"
    );
    ensure!(
        stats.color_ok,
        "decoded color probe failed, see color_probe"
    );
    // Both distributions have already been sorted for the text report.
    // Exercise the optional overlay entirely outside the timed loop.
    if super::overlay::enabled() {
        let pair =
            |times: &[u64]| [0.50, 0.99].map(|p| times[((count - 1) as f64 * p).round() as usize]);
        let payload: usize = aus.iter().skip(WARMUP as usize).map(Vec::len).sum();
        super::overlay::bench_result(super::hud::Reading {
            fps: count as f64 / elapsed,
            mbps: Some(payload as f64 * 8e-6 * 60.0 / count as f64),
            decode: pair(&stats.decode),
            present: pair(&stats.render),
            av_us: None,
            recording: crate::recording::State::Idle,
            clipboard: super::hud::Clip::Off,
        })?;
    }
    // Isolate capture from every timed video frame.
    if let Some(path) = screenshot {
        super::renderer::Screenshots::verify(&renderer, path)?;
    }
    Ok(())
}

/// A real-time writer for crash tests. This branch never opens a window,
/// endpoint, agent, ADB forward or input channel. Only generated frames and
/// PCM silence reach the same asynchronous writer used for live sessions.
pub fn record_probe(
    path: &std::path::Path,
    codec: Codec,
    format: crate::mp4::Format,
) -> Result<()> {
    use droidlink_proto::{Header, Kind, audio::PACKET_BYTES, gop::Gop};
    let (width, height) = (640, 360);
    let (aus, encoder) = encode(codec, width, height, 240)?;
    let codec = u32::from(codec == Codec::Hevc);
    let mut gop = Gop::new(codec)?;
    let mode = crate::video::Geometry {
        width,
        height,
        native_width: width,
        native_height: height,
        rotation: 0,
    };
    let rec = crate::recording::Recording::open(path, codec, 60, format, true)?;
    let mut previous = None;
    let start = Instant::now();
    let mut next_pcm = 0;
    crate::report!("record_probe encoder={encoder} codec={codec} frames=240 silent=true");
    for (i, au) in aus.iter().enumerate() {
        let pts = i as u64 * 1_000_000 / 60;
        std::thread::sleep(Duration::from_micros(pts).saturating_sub(start.elapsed()));
        while next_pcm < (i as u64 + 1) * 1_000_000 / 60 {
            rec.feed.audio(1_000_000 + next_pcm, &[0; PACKET_BYTES]);
            next_pcm += 10_000;
        }
        ensure!(
            gop.push(Header::new(Kind::Video, 1, i as u32), au)?,
            "probe lost a complete access unit"
        );
        rec.feed.video(mode, 1_000_000 + pts, &gop, &mut previous);
    }
    rec.finish()
}
