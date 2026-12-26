//! High-performance native Windows user-space GUI for droidpane.
//!
//! Decodes H.264/HEVC access units via Windows Media Foundation MFT (or
//! low-latency FFmpeg pipe fallback) and presents NV12 frames directly through
//! a Direct3D 11 flip-model swapchain (`ID3D11VideoProcessor`).
pub mod layout;

#[cfg(windows)]
mod decoder;
#[cfg(windows)]
mod renderer;

#[cfg(not(windows))]
use anyhow::Result;

#[cfg(not(windows))]
pub fn run_gui(_args: &[String]) -> Result<()> {
    anyhow::bail!(
        "droidpane-gui targets Windows x64 (Direct3D 11 / Media Foundation). On Linux use the droidlink CLI."
    )
}

#[cfg(windows)]
pub use win::run_gui;

#[cfg(windows)]
mod win {
    use super::decoder::{
        Codec, ColorSpace, DecodedFrame, DecoderChoice, PixelFormat, create_decoder,
        generate_demo_nv12,
    };
    use super::layout::{FrameMailbox, PerfHud, Viewport, percentile};
    use super::renderer::D3D11Renderer;
    use crate::{adb::Adb, control, data, mapping::ShmReader, session::Session, video};
    use anyhow::{Context, Result, bail, ensure};
    use droidlink_proto::gop::Gop;
    use std::collections::VecDeque;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_ESCAPE, VK_F11,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AdjustWindowRectEx, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
        DestroyWindow, DispatchMessageW, GWL_STYLE, GetSystemMetrics, GetWindowLongW,
        GetWindowPlacement, HWND_TOP, IDC_ARROW, LoadCursorW, MSG, PM_REMOVE, PeekMessageW,
        PostQuitMessage, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOW, SWP_FRAMECHANGED,
        SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongW,
        SetWindowPlacement, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage,
        WINDOW_EX_STYLE, WINDOW_STYLE, WINDOWPLACEMENT, WM_CLOSE, WM_DESTROY, WM_KEYDOWN,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WM_SIZE, WNDCLASSW,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::{PCWSTR, w};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    enum Mode {
        Live,
        Shm(String),
        Demo { seconds: Option<f64> },
        Bench { frames: u32 },
    }

    struct GuiOpts {
        adb: Adb,
        display: u32,
        jar: Option<String>,
        width: u32,
        height: u32,
        fps: u32,
        bps: u32,
        codec: Codec,
        decoder: DecoderChoice,
        vsync: bool,
        mode: Mode,
    }

    impl Default for GuiOpts {
        fn default() -> Self {
            Self {
                adb: Adb::default(),
                display: 0,
                jar: None,
                width: 720,
                height: 1280,
                fps: 60,
                bps: 8_000_000,
                codec: Codec::H264,
                decoder: DecoderChoice::Auto,
                vsync: false,
                mode: Mode::Live,
            }
        }
    }

    const GUI_USAGE: &str = "droidpane-gui [options]
  --serial SERIAL        Target ADB device
  --display ID           Android display ID (default 0)
  --jar FILE             Use an external droidlink-agent.jar
  --width PX             Video width (default 720)
  --height PX            Video height (default 1280)
  --fps N                Target FPS (default 60)
  --bitrate BPS          Video bitrate (default 8000000)
  --codec h264|hevc      Codec (default h264)
  --decoder auto|mf|ffmpeg  Decoder backend (default auto)
  --vsync                Enable DXGI VSync
  --shm NAME             Attach read-only to Local\\DroidLink-* mapping
  --demo [--seconds N]   Animated GPU test window
  --bench-frames N       End-to-end decoder + D3D11 Flip-Model benchmark

Hotkeys: F11 fullscreen | Ctrl+Drag pinch | MouseWheel swipe | Esc exit";

    impl GuiOpts {
        fn parse(args: &[String]) -> Result<Option<Self>> {
            let mut o = Self::default();
            let mut i = 0usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--help" | "-h" | "help" => {
                        println!("{GUI_USAGE}");
                        return Ok(None);
                    }
                    "--serial" => {
                        i += 1;
                        o.adb.serial = Some(args.get(i).context("missing --serial value")?.clone());
                    }
                    "--display" => {
                        i += 1;
                        o.display = args.get(i).context("missing --display value")?.parse()?;
                        ensure!(o.display <= i32::MAX as u32, "invalid display");
                    }
                    "--jar" => {
                        i += 1;
                        o.jar = Some(args.get(i).context("missing --jar value")?.clone());
                    }
                    "--width" => {
                        i += 1;
                        o.width = args.get(i).context("missing --width value")?.parse()?;
                    }
                    "--height" => {
                        i += 1;
                        o.height = args.get(i).context("missing --height value")?.parse()?;
                    }
                    "--fps" => {
                        i += 1;
                        o.fps = args.get(i).context("missing --fps value")?.parse()?;
                    }
                    "--bitrate" => {
                        i += 1;
                        o.bps = args.get(i).context("missing --bitrate value")?.parse()?;
                    }
                    "--codec" => {
                        i += 1;
                        o.codec = match args.get(i).context("missing --codec value")?.as_str() {
                            "h264" => Codec::H264,
                            "hevc" => Codec::Hevc,
                            v => bail!("invalid codec {v}"),
                        };
                    }
                    "--decoder" => {
                        i += 1;
                        o.decoder =
                            DecoderChoice::parse(args.get(i).context("missing --decoder value")?)?;
                    }
                    "--vsync" => o.vsync = true,
                    "--shm" => {
                        i += 1;
                        o.mode = Mode::Shm(args.get(i).context("missing --shm value")?.clone());
                    }
                    "--demo" => {
                        o.mode = Mode::Demo { seconds: None };
                    }
                    "--seconds" => {
                        i += 1;
                        let s: f64 = args.get(i).context("missing --seconds value")?.parse()?;
                        ensure!(s > 0.0 && s <= 600.0, "invalid --seconds");
                        o.mode = Mode::Demo { seconds: Some(s) };
                    }
                    "--bench-frames" => {
                        i += 1;
                        let n: u32 = args
                            .get(i)
                            .context("missing --bench-frames value")?
                            .parse()?;
                        ensure!((1..=10_000).contains(&n), "invalid --bench-frames");
                        o.mode = Mode::Bench { frames: n };
                    }
                    other => bail!("unknown GUI option {other}\n\n{GUI_USAGE}"),
                }
                i += 1;
            }
            Ok(Some(o))
        }
    }

    struct WindowState {
        quit: bool,
        resize: Option<(u32, u32)>,
        fullscreen: bool,
        saved_placement: WINDOWPLACEMENT,
        saved_style: i32,
        touch_tx: Option<mpsc::SyncSender<data::LiveTouchCmd>>,
        viewport: Viewport,
        dev_w: Arc<AtomicU32>,
        dev_h: Arc<AtomicU32>,
        dragging: bool,
        pinch_anchor: Option<(u32, u32)>,
    }

    impl WindowState {
        fn new(
            touch_tx: Option<mpsc::SyncSender<data::LiveTouchCmd>>,
            dev_w: Arc<AtomicU32>,
            dev_h: Arc<AtomicU32>,
        ) -> Self {
            Self {
                quit: false,
                resize: None,
                fullscreen: false,
                saved_placement: WINDOWPLACEMENT {
                    length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                },
                saved_style: 0,
                touch_tx,
                viewport: Viewport::fit(1, 1, 1, 1),
                dev_w,
                dev_h,
                dragging: false,
                pinch_anchor: None,
            }
        }

        fn send_touch(&self, cmd: data::LiveTouchCmd) {
            if let Some(tx) = &self.touch_tx {
                let _ = tx.try_send(cmd);
            }
        }

        fn map_cursor(&self, lparam: LPARAM) -> Option<(u32, u32)> {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            self.viewport.map_to_device(
                x,
                y,
                self.dev_w.load(Ordering::Relaxed),
                self.dev_h.load(Ordering::Relaxed),
            )
        }

        fn toggle_fullscreen(&mut self, hwnd: HWND) {
            unsafe {
                if !self.fullscreen {
                    self.saved_style = GetWindowLongW(hwnd, GWL_STYLE);
                    let _ = GetWindowPlacement(hwnd, &mut self.saved_placement);
                    let screen_w = GetSystemMetrics(SM_CXSCREEN);
                    let screen_h = GetSystemMetrics(SM_CYSCREEN);
                    SetWindowLongW(
                        hwnd,
                        GWL_STYLE,
                        self.saved_style & !(WS_OVERLAPPEDWINDOW.0 as i32),
                    );
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOP),
                        0,
                        0,
                        screen_w,
                        screen_h,
                        SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                    );
                    self.fullscreen = true;
                } else {
                    SetWindowLongW(hwnd, GWL_STYLE, self.saved_style);
                    let _ = SetWindowPlacement(hwnd, &self.saved_placement);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE
                            | SWP_NOSIZE
                            | SWP_NOZORDER
                            | SWP_NOOWNERZORDER
                            | SWP_FRAMECHANGED,
                    );
                    self.fullscreen = false;
                }
            }
        }
    }

    thread_local! {
        static WINDOW_STATE: std::cell::RefCell<Option<WindowState>> = const { std::cell::RefCell::new(None) };
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_CLOSE => {
                WINDOW_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        st.quit = true;
                    }
                });
                let _ = unsafe { DestroyWindow(hwnd) };
                LRESULT(0)
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            WM_SIZE => {
                let w = (lparam.0 & 0xFFFF) as u32;
                let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                WINDOW_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        st.resize = Some((w, h));
                    }
                });
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                WINDOW_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        if vk == VK_F11.0 {
                            st.toggle_fullscreen(hwnd);
                        } else if vk == VK_ESCAPE.0 {
                            if st.fullscreen {
                                st.toggle_fullscreen(hwnd);
                            } else {
                                st.quit = true;
                            }
                        }
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                WINDOW_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut()
                        && let Some((x, y)) = st.map_cursor(lparam)
                    {
                        unsafe {
                            SetCapture(hwnd);
                        }
                        st.dragging = true;
                        if ctrl {
                            st.pinch_anchor = Some((x, y));
                            let [p0, p1] = Viewport::pinch_pair(
                                x,
                                y,
                                x,
                                y,
                                st.dev_w.load(Ordering::Relaxed),
                                st.dev_h.load(Ordering::Relaxed),
                            );
                            st.send_touch(data::LiveTouchCmd::PinchDown { p0, p1 });
                        } else {
                            st.pinch_anchor = None;
                            st.send_touch(data::LiveTouchCmd::Down { x, y });
                        }
                    }
                });
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                WINDOW_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut()
                        && st.dragging
                        && let Some((x, y)) = st.map_cursor(lparam)
                    {
                        if let Some((ax, ay)) = st.pinch_anchor {
                            let [p0, p1] = Viewport::pinch_pair(
                                ax,
                                ay,
                                x,
                                y,
                                st.dev_w.load(Ordering::Relaxed),
                                st.dev_h.load(Ordering::Relaxed),
                            );
                            st.send_touch(data::LiveTouchCmd::PinchMove { p0, p1 });
                        } else {
                            st.send_touch(data::LiveTouchCmd::Move { x, y });
                        }
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                WINDOW_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut()
                        && st.dragging
                    {
                        let _ = unsafe { ReleaseCapture() };
                        st.dragging = false;
                        let pos = st.map_cursor(lparam).unwrap_or((0, 0));
                        if let Some((ax, ay)) = st.pinch_anchor.take() {
                            let [p0, p1] = Viewport::pinch_pair(
                                ax,
                                ay,
                                pos.0,
                                pos.1,
                                st.dev_w.load(Ordering::Relaxed),
                                st.dev_h.load(Ordering::Relaxed),
                            );
                            st.send_touch(data::LiveTouchCmd::PinchUp { p0, p1 });
                        } else {
                            st.send_touch(data::LiveTouchCmd::Up { x: pos.0, y: pos.1 });
                        }
                    }
                });
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
                WINDOW_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        let w = st.dev_w.load(Ordering::Relaxed).max(1);
                        let h = st.dev_h.load(Ordering::Relaxed).max(1);
                        let cx = w / 2;
                        let span = (h / 5).max(80);
                        let cy = h / 2;
                        let (y0, y1) = if delta > 0 {
                            (cy.saturating_sub(span / 2), (cy + span / 2).min(h - 1))
                        } else {
                            ((cy + span / 2).min(h - 1), cy.saturating_sub(span / 2))
                        };
                        st.send_touch(data::LiveTouchCmd::Swipe {
                            x0: cx,
                            y0,
                            x1: cx,
                            y1,
                            ms: 140,
                        });
                    }
                });
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn create_window(title: &str, client_w: u32, client_h: u32) -> Result<HWND> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let hinst = unsafe { GetModuleHandleW(None)? };
        let class_name = w!("DroidPaneWindowClass");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
            hbrBackground: HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0),
            lpszClassName: class_name,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: client_w.clamp(320, 1920) as i32,
            bottom: client_h.clamp(240, 1080) as i32,
        };
        let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
        unsafe {
            let _ = AdjustWindowRectEx(&mut rect, style, false, WINDOW_EX_STYLE(0));
        }
        let w_title = wide(title);
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                PCWSTR(w_title.as_ptr()),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                rect.right - rect.left,
                rect.bottom - rect.top,
                None,
                None,
                Some(hinst.into()),
                None,
            )?
        };
        let dark = 1i32;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&dark as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        Ok(hwnd)
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn set_title(hwnd: HWND, s: &str) {
        let w = wide(s);
        unsafe {
            let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
        }
    }

    fn pump_messages() -> (bool, Option<(u32, u32)>) {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                return (true, None);
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        WINDOW_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                (st.quit, st.resize.take())
            } else {
                (true, None)
            }
        })
    }

    fn initial_window_size(frame_w: u32, frame_h: u32) -> (u32, u32) {
        let vp = Viewport::fit(1280, 900, frame_w.max(1), frame_h.max(1));
        (vp.width.max(320), vp.height.max(240))
    }

    pub fn run_gui(args: &[String]) -> Result<()> {
        let Some(opts) = GuiOpts::parse(args)? else {
            return Ok(());
        };
        match opts.mode {
            Mode::Demo { seconds } => run_demo(&opts, seconds),
            Mode::Bench { frames } => run_bench(&opts, frames),
            Mode::Shm(ref name) => run_shm_viewer(&opts, name),
            Mode::Live => run_live(&opts),
        }
    }

    fn fit_window_to_frame(hwnd: HWND, frame_w: u32, frame_h: u32) {
        let (cw, ch) = initial_window_size(frame_w, frame_h);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: cw as i32,
            bottom: ch as i32,
        };
        let style = WINDOW_STYLE(unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32);
        unsafe {
            let _ = AdjustWindowRectEx(&mut rect, style, false, WINDOW_EX_STYLE(0));
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOOWNERZORDER,
            );
        }
    }

    fn run_demo(opts: &GuiOpts, seconds: Option<f64>) -> Result<()> {
        let (win_w, win_h) = initial_window_size(opts.width, opts.height);
        let dev_w = Arc::new(AtomicU32::new(opts.width));
        let dev_h = Arc::new(AtomicU32::new(opts.height));
        WINDOW_STATE.with(|c| *c.borrow_mut() = Some(WindowState::new(None, dev_w, dev_h)));
        let hwnd = create_window("droidpane — D3D11 Demo", win_w, win_h)?;
        let mut renderer = D3D11Renderer::new(hwnd, win_w, win_h, opts.vsync)?;
        let mut hud = PerfHud::new(240);
        let start = Instant::now();
        let mut last_title = start;
        let mut idx = 0u64;
        let mut buf = Vec::new();
        let mut total_gpu = VecDeque::with_capacity(240);

        loop {
            let (quit, resize) = pump_messages();
            if quit {
                break;
            }
            if let Some((w, h)) = resize {
                let _ = renderer.resize(w, h);
            }
            let t_gen = Instant::now();
            generate_demo_nv12(opts.width, opts.height, idx, &mut buf);
            let gen_us = t_gen.elapsed().as_micros() as u64;
            let frame = DecodedFrame {
                width: opts.width,
                height: opts.height,
                stride: opts.width,
                format: PixelFormat::Nv12,
                data: std::mem::take(&mut buf),
                pts_us: idx * 16_667,
                decode_us: gen_us,
                color_space: ColorSpace::for_size(opts.width, opts.height),
            };
            let gpu_us = renderer.present_frame(&frame)?;
            buf = frame.data;
            WINDOW_STATE.with(|c| {
                if let Some(st) = c.borrow_mut().as_mut() {
                    st.viewport = renderer.last_viewport();
                }
            });
            hud.record(gen_us, gpu_us);
            if total_gpu.len() == 240 {
                total_gpu.pop_front();
            }
            total_gpu.push_back(gpu_us);
            idx += 1;
            if last_title.elapsed() >= Duration::from_millis(250) {
                set_title(
                    hwnd,
                    &format!(
                        "droidpane — {} ({}x{})",
                        hud.title_suffix("synth-nv12", renderer.label(), 0),
                        opts.width,
                        opts.height
                    ),
                );
                last_title = Instant::now();
            }
            if let Some(limit) = seconds
                && start.elapsed().as_secs_f64() >= limit
            {
                break;
            }
        }
        let elapsed = start.elapsed().as_secs_f64().max(1e-6);
        println!(
            "demo renderer={} frames={idx} size={}x{} gpu_p50_us={} gpu_p99_us={} fps={:.2}",
            renderer.label(),
            opts.width,
            opts.height,
            percentile(&total_gpu, 0.50),
            percentile(&total_gpu, 0.99),
            idx as f64 / elapsed
        );
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        Ok(())
    }

    fn encode_bench_stream(
        codec: Codec,
        width: u32,
        height: u32,
        frames: u32,
    ) -> Result<Vec<Vec<u8>>> {
        let (candidates, fmt): (&[&str], &str) = match codec {
            Codec::H264 => (
                &[
                    "libx264",
                    "h264_mf",
                    "libopenh264",
                    "h264_nvenc",
                    "h264_amf",
                    "h264_qsv",
                ],
                "h264",
            ),
            Codec::Hevc => (
                &[
                    "libx265",
                    "hevc_mf",
                    "libkvazaar",
                    "hevc_nvenc",
                    "hevc_amf",
                    "hevc_qsv",
                ],
                "hevc",
            ),
        };
        let mut last_err = String::new();
        for enc in candidates {
            let mut args = vec![
                "-hide_banner".to_string(),
                "-loglevel".to_string(),
                "error".to_string(),
                "-f".to_string(),
                "lavfi".to_string(),
                "-i".to_string(),
                format!("testsrc2=size={width}x{height}:rate=60"),
                "-frames:v".to_string(),
                frames.to_string(),
                "-pix_fmt".to_string(),
                "yuv420p".to_string(),
                "-c:v".to_string(),
                (*enc).to_string(),
                "-g".to_string(),
                "30".to_string(),
            ];
            match *enc {
                "libx264" => args.extend([
                    "-preset".to_string(),
                    "ultrafast".to_string(),
                    "-tune".to_string(),
                    "zerolatency".to_string(),
                    "-bf".to_string(),
                    "0".to_string(),
                ]),
                "libx265" => args.extend([
                    "-preset".to_string(),
                    "ultrafast".to_string(),
                    "-tune".to_string(),
                    "zerolatency".to_string(),
                    "-x265-params".to_string(),
                    "log-level=error:bframes=0:repeat-headers=1".to_string(),
                ]),
                _ => args.extend(["-b:v".to_string(), "8M".to_string()]),
            }
            args.extend(["-f".to_string(), fmt.to_string(), "pipe:1".to_string()]);
            let out = Command::new("ffmpeg")
                .args(&args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .context("ffmpeg required to synthesize benchmark bitstream")?;
            if out.status.success() {
                let aus = split_annex_b_access_units(&out.stdout, codec);
                if !aus.is_empty() {
                    eprintln!("bench_encoder={enc} access_units={}", aus.len());
                    return Ok(aus);
                }
            }
            last_err = format!("{enc}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        bail!("no working ffmpeg {fmt} encoder found (last error: {last_err})")
    }

    fn split_annex_b_access_units(data: &[u8], codec: Codec) -> Vec<Vec<u8>> {
        let mut starts = Vec::new();
        let mut i = 0;
        while i + 3 < data.len() {
            if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
            } else if i + 4 < data.len()
                && data[i] == 0
                && data[i + 1] == 0
                && data[i + 2] == 0
                && data[i + 3] == 1
            {
                starts.push((i, i + 4));
                i += 4;
            } else {
                i += 1;
            }
        }
        let mut aus: Vec<Vec<u8>> = Vec::new();
        let mut pending = Vec::new();
        for idx in 0..starts.len() {
            let (s, hdr_end) = starts[idx];
            let end = starts.get(idx + 1).map_or(data.len(), |x| x.0);
            if hdr_end >= end {
                continue;
            }
            let nal = &data[s..end];
            let nal_type = match codec {
                Codec::H264 => data[hdr_end] & 0x1F,
                Codec::Hevc => (data[hdr_end] >> 1) & 0x3F,
            };
            let is_vcl = match codec {
                Codec::H264 => matches!(nal_type, 1 | 5),
                Codec::Hevc => nal_type <= 31,
            };
            pending.extend_from_slice(nal);
            if is_vcl {
                aus.push(std::mem::take(&mut pending));
            }
        }
        if !pending.is_empty() && !aus.is_empty() {
            aus.last_mut().unwrap().extend_from_slice(&pending);
        }
        aus
    }

    fn run_bench(opts: &GuiOpts, target_frames: u32) -> Result<()> {
        let aus = encode_bench_stream(opts.codec, opts.width, opts.height, target_frames)?;
        let (win_w, win_h) = initial_window_size(opts.width, opts.height);
        let dev_w = Arc::new(AtomicU32::new(opts.width));
        let dev_h = Arc::new(AtomicU32::new(opts.height));
        WINDOW_STATE.with(|c| *c.borrow_mut() = Some(WindowState::new(None, dev_w, dev_h)));
        let hwnd = create_window("droidpane — Benchmark", win_w, win_h)?;
        let mut renderer = D3D11Renderer::new(hwnd, win_w, win_h, opts.vsync)?;
        let mut decoder = create_decoder(opts.decoder, opts.codec, opts.width, opts.height)?;
        let dec_name = decoder.name();

        let mut dec_times = VecDeque::with_capacity(target_frames as usize + 16);
        let mut gpu_times = VecDeque::with_capacity(target_frames as usize + 16);
        let mut rendered = 0u32;
        let t_start = Instant::now();

        for (i, au) in aus.iter().enumerate() {
            let (quit, resize) = pump_messages();
            if quit {
                break;
            }
            if let Some((w, h)) = resize {
                let _ = renderer.resize(w, h);
            }
            let frames = decoder.push_access_unit(au, (i as u64) * 16_667)?;
            for f in frames {
                let gpu_us = renderer.present_frame(&f)?;
                dec_times.push_back(f.decode_us);
                gpu_times.push_back(gpu_us);
                rendered += 1;
            }
        }
        for f in decoder.flush()? {
            let gpu_us = renderer.present_frame(&f)?;
            dec_times.push_back(f.decode_us);
            gpu_times.push_back(gpu_us);
            rendered += 1;
        }
        let elapsed = t_start.elapsed().as_secs_f64().max(1e-6);
        let ren_label = renderer.label();
        println!(
            "bench decoder={dec_name} renderer={ren_label} codec={} size={}x{} encoded={} rendered={rendered} decode_p50_us={} decode_p99_us={} gpu_p50_us={} gpu_p99_us={} elapsed_s={elapsed:.4} total_fps={:.2}",
            opts.codec.as_str(),
            opts.width,
            opts.height,
            aus.len(),
            percentile(&dec_times, 0.50),
            percentile(&dec_times, 0.99),
            percentile(&gpu_times, 0.50),
            percentile(&gpu_times, 0.99),
            rendered as f64 / elapsed
        );
        ensure!(rendered > 0, "benchmark decoded zero frames");
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        Ok(())
    }

    fn run_shm_viewer(opts: &GuiOpts, name: &str) -> Result<()> {
        let reader = ShmReader::open(name)?;
        let (win_w, win_h) = initial_window_size(opts.width, opts.height);
        let dev_w = Arc::new(AtomicU32::new(opts.width));
        let dev_h = Arc::new(AtomicU32::new(opts.height));
        WINDOW_STATE.with(|c| {
            *c.borrow_mut() = Some(WindowState::new(
                None,
                Arc::clone(&dev_w),
                Arc::clone(&dev_h),
            ))
        });
        let hwnd = create_window(&format!("droidpane — SHM {name}"), win_w, win_h)?;
        let mut renderer = D3D11Renderer::new(hwnd, win_w, win_h, opts.vsync)?;

        let mailbox: FrameMailbox<DecodedFrame> = FrameMailbox::new();
        let mb_tx = mailbox.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_rx = Arc::clone(&stop);
        let dec_choice = opts.decoder;
        let def_w = opts.width;
        let def_h = opts.height;
        let dec_label_slot = Arc::new(std::sync::Mutex::new("starting".to_string()));
        let dec_label_tx = Arc::clone(&dec_label_slot);

        let worker = thread::spawn(move || -> Result<()> {
            let mut decoder: Option<Box<dyn super::decoder::VideoDecoder>> = None;
            let mut cur_codec = None;
            let mut last_seq = None;
            let mut last_first = u32::MAX;
            let mut last_sent = 0usize;
            while !stop_rx.load(Ordering::Relaxed) && !control::cancelled() {
                let Some(snap) = reader.poll_latest(last_seq)? else {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                };
                last_seq = Some(snap.seq);
                let w = if snap.width > 0 { snap.width } else { def_w };
                let h = if snap.height > 0 { snap.height } else { def_h };
                dev_w.store(w, Ordering::Relaxed);
                dev_h.store(h, Ordering::Relaxed);
                let codec = Codec::from_u32(snap.codec);
                if cur_codec != Some(codec)
                    || snap.first_seq != last_first
                    || snap.data.len() < last_sent
                {
                    if cur_codec != Some(codec) {
                        decoder = Some(create_decoder(dec_choice, codec, w, h)?);
                        cur_codec = Some(codec);
                        if let Ok(mut g) = dec_label_tx.lock() {
                            *g = decoder.as_ref().unwrap().name().to_string();
                        }
                    }
                    last_first = snap.first_seq;
                    last_sent = 0;
                }
                let slice = &snap.data[last_sent..];
                last_sent = snap.data.len();
                if let Some(d) = decoder.as_mut() {
                    for f in d.push_access_unit(slice, snap.pts_us)? {
                        mb_tx.publish(f);
                    }
                }
            }
            Ok(())
        });

        let mut hud = PerfHud::new(240);
        let mut last_title = Instant::now();
        let mut fitted = false;
        loop {
            let (quit, resize) = pump_messages();
            if quit || control::cancelled() {
                break;
            }
            if let Some((w, h)) = resize {
                let _ = renderer.resize(w, h);
            }
            if let Some(frame) = mailbox.try_take() {
                if !fitted {
                    let (cw, ch) = initial_window_size(frame.width, frame.height);
                    fit_window_to_frame(hwnd, frame.width, frame.height);
                    let _ = renderer.resize(cw, ch);
                    fitted = true;
                }
                let gpu_us = renderer.present_frame(&frame)?;
                hud.record(frame.decode_us, gpu_us);
                WINDOW_STATE.with(|c| {
                    if let Some(st) = c.borrow_mut().as_mut() {
                        st.viewport = renderer.last_viewport();
                    }
                });
            } else {
                thread::sleep(Duration::from_millis(1));
            }
            if last_title.elapsed() >= Duration::from_millis(250) {
                let dec_lbl = dec_label_slot.lock().map(|g| g.clone()).unwrap_or_default();
                set_title(
                    hwnd,
                    &format!(
                        "droidpane — {}",
                        hud.title_suffix(&dec_lbl, renderer.label(), mailbox.dropped())
                    ),
                );
                last_title = Instant::now();
            }
        }
        stop.store(true, Ordering::Relaxed);
        mailbox.close();
        let _ = worker.join();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        Ok(())
    }

    fn run_live(opts: &GuiOpts) -> Result<()> {
        let pinned = opts.adb.pinned()?;
        let (win_w, win_h) = initial_window_size(opts.width, opts.height);
        let dev_w = Arc::new(AtomicU32::new(opts.width));
        let dev_h = Arc::new(AtomicU32::new(opts.height));
        let (touch_tx, touch_rx) = mpsc::sync_channel::<data::LiveTouchCmd>(128);
        WINDOW_STATE.with(|c| {
            *c.borrow_mut() = Some(WindowState::new(
                Some(touch_tx),
                Arc::clone(&dev_w),
                Arc::clone(&dev_h),
            ));
        });
        let hwnd = create_window(
            &format!("droidpane — display {}", opts.display),
            win_w,
            win_h,
        )?;
        let mut renderer = D3D11Renderer::new(hwnd, win_w, win_h, opts.vsync)?;

        let stop = Arc::new(AtomicBool::new(false));
        let mailbox: FrameMailbox<DecodedFrame> = FrameMailbox::new();

        let touch_adb = pinned.clone();
        let touch_jar = opts.jar.clone();
        let touch_display = opts.display;
        let touch_stop = Arc::clone(&stop);
        let touch_worker = thread::spawn(move || {
            let mut attempt = 0u8;
            while !touch_stop.load(Ordering::Relaxed) && !control::cancelled() {
                match Session::open(&touch_adb, touch_jar.as_deref()) {
                    Ok(mut s) => {
                        attempt = 0;
                        if let Err(e) =
                            data::run_live_touch(&mut s.io, touch_display, &touch_rx, &touch_stop)
                            && !touch_stop.load(Ordering::Relaxed)
                        {
                            eprintln!("live-touch disconnected: {e:#}");
                        }
                    }
                    Err(e) => {
                        if !touch_stop.load(Ordering::Relaxed) {
                            eprintln!("live-touch open failed: {e:#}");
                        }
                        let delay = control::backoff(attempt);
                        attempt = attempt.saturating_add(1);
                        let _ = control::wait(delay);
                    }
                }
            }
        });

        let vid_adb = pinned.clone();
        let vid_jar = opts.jar.clone();
        let vid_cfg = video::Config {
            display: opts.display,
            width: opts.width,
            height: opts.height,
            fps: opts.fps,
            bps: opts.bps,
            seconds: 0,
            codec: u32::from(opts.codec == Codec::Hevc),
        };
        let dec_choice = opts.decoder;
        let codec = opts.codec;
        let vid_stop = Arc::clone(&stop);
        let mb_tx = mailbox.clone();
        let dec_label_slot = Arc::new(std::sync::Mutex::new("connecting".to_string()));
        let dec_label_tx = Arc::clone(&dec_label_slot);
        let video_worker = thread::spawn(move || {
            let mut attempt = 0u8;
            while !vid_stop.load(Ordering::Relaxed) && !control::cancelled() {
                let res = Session::open(&vid_adb, vid_jar.as_deref()).and_then(|mut s| {
                    let mut decoder =
                        create_decoder(dec_choice, codec, vid_cfg.width, vid_cfg.height)?;
                    if let Ok(mut g) = dec_label_tx.lock() {
                        *g = decoder.name().to_string();
                    }
                    let mut last_sent = 0usize;
                    let mut last_first = u32::MAX;
                    video::stream(
                        &mut s.io,
                        vid_cfg,
                        s.rtt_us,
                        attempt,
                        |h, mode, gop: Option<&Gop>| {
                            if vid_stop.load(Ordering::Relaxed) {
                                return Ok(true);
                            }
                            let Some(g) = gop else {
                                last_sent = 0;
                                last_first = u32::MAX;
                                return Ok(true);
                            };
                            if mode.width > 0 && mode.height > 0 {
                                dev_w.store(mode.width, Ordering::Relaxed);
                                dev_h.store(mode.height, Ordering::Relaxed);
                            }
                            let bytes = g.bytes();
                            if g.first_seq() != last_first || bytes.len() < last_sent {
                                last_sent = 0;
                                last_first = g.first_seq();
                            }
                            let chunk = &bytes[last_sent..];
                            last_sent = bytes.len();
                            for f in decoder.push_access_unit(chunk, h.pts_us)? {
                                mb_tx.publish(f);
                            }
                            Ok(true)
                        },
                    )
                });
                if let Err(e) = res
                    && !vid_stop.load(Ordering::Relaxed)
                    && !control::cancelled()
                {
                    eprintln!("video disconnected: {e:#}");
                    let delay = control::backoff(attempt);
                    attempt = attempt.saturating_add(1);
                    let _ = control::wait(delay);
                }
            }
        });

        let mut hud = PerfHud::new(240);
        let mut last_title = Instant::now();
        let mut fitted = false;
        loop {
            let (quit, resize) = pump_messages();
            if quit || control::cancelled() {
                break;
            }
            if let Some((w, h)) = resize {
                let _ = renderer.resize(w, h);
            }
            if let Some(frame) = mailbox.try_take() {
                if !fitted {
                    let (cw, ch) = initial_window_size(frame.width, frame.height);
                    fit_window_to_frame(hwnd, frame.width, frame.height);
                    let _ = renderer.resize(cw, ch);
                    fitted = true;
                }
                let gpu_us = renderer.present_frame(&frame)?;
                hud.record(frame.decode_us, gpu_us);
                WINDOW_STATE.with(|c| {
                    if let Some(st) = c.borrow_mut().as_mut() {
                        st.viewport = renderer.last_viewport();
                    }
                });
            } else {
                thread::sleep(Duration::from_millis(1));
            }
            if last_title.elapsed() >= Duration::from_millis(250) {
                let dec_lbl = dec_label_slot.lock().map(|g| g.clone()).unwrap_or_default();
                set_title(
                    hwnd,
                    &format!(
                        "droidpane — display {} | {}",
                        opts.display,
                        hud.title_suffix(&dec_lbl, renderer.label(), mailbox.dropped())
                    ),
                );
                last_title = Instant::now();
            }
        }
        stop.store(true, Ordering::Relaxed);
        mailbox.close();
        let _ = video_worker.join();
        let _ = touch_worker.join();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        Ok(())
    }
}
