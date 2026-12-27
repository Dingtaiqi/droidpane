#![cfg_attr(not(windows), allow(dead_code))]
//! Cross-platform viewport geometry, pointer mapping, latest-frame mailbox,
//! and rolling latency statistics for the native GUI.
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Viewport {
    /// Letterbox or pillarbox `frame_w x frame_h` inside `client_w x client_h`.
    pub fn fit(client_w: u32, client_h: u32, frame_w: u32, frame_h: u32) -> Self {
        if client_w == 0 || client_h == 0 || frame_w == 0 || frame_h == 0 {
            return Self {
                x: 0,
                y: 0,
                width: client_w,
                height: client_h,
            };
        }
        let cw = u64::from(client_w);
        let ch = u64::from(client_h);
        let fw = u64::from(frame_w);
        let fh = u64::from(frame_h);

        let (width, height) = if cw * fh >= ch * fw {
            let w = ((ch * fw) / fh).clamp(1, cw) as u32;
            (w, client_h)
        } else {
            let h = ((cw * fh) / fw).clamp(1, ch) as u32;
            (client_w, h)
        };
        let x = ((client_w - width) / 2) as i32;
        let y = ((client_h - height) / 2) as i32;
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// A single opaque NV12 stream replaces the whole flip buffer only
    /// on this direct, unscaled path. None denotes the upload path.
    pub(super) fn direct_frame_fills_target(
        self,
        target: (u32, u32),
        visible: (u32, u32),
        surface_offset: Option<(u32, u32)>,
    ) -> bool {
        surface_offset == Some((0, 0))
            && target == visible
            && target.0 != 0
            && target.1 != 0
            && target.0.is_multiple_of(2)
            && target.1.is_multiple_of(2)
            && (self.x, self.y) == (0, 0)
            && (self.width, self.height) == target
    }

    /// Map window client coordinates into Android display coordinates.
    /// Returns `None` if the pointer lies in the letterbox/pillarbox margins.
    pub fn map_to_device(self, cx: i32, cy: i32, dev_w: u32, dev_h: u32) -> Option<(u32, u32)> {
        if self.width == 0 || self.height == 0 || dev_w == 0 || dev_h == 0 {
            return None;
        }
        let rx = cx - self.x;
        let ry = cy - self.y;
        if rx < 0 || ry < 0 || rx >= self.width as i32 || ry >= self.height as i32 {
            return None;
        }
        let dx = ((u64::from(rx as u32) * u64::from(dev_w.saturating_sub(1)))
            / u64::from(self.width.saturating_sub(1).max(1)))
        .min(u64::from(dev_w - 1)) as u32;
        let dy = ((u64::from(ry as u32) * u64::from(dev_h.saturating_sub(1)))
            / u64::from(self.height.saturating_sub(1).max(1)))
        .min(u64::from(dev_h - 1)) as u32;
        Some((dx, dy))
    }

    /// Generate two symmetric pinch points around `(anchor_x, anchor_y)` for
    /// `Ctrl+Drag` pinch simulation.
    pub fn pinch_pair(
        anchor_x: u32,
        anchor_y: u32,
        cursor_x: u32,
        cursor_y: u32,
        dev_w: u32,
        dev_h: u32,
    ) -> [(u32, u32); 2] {
        let max_x = dev_w.saturating_sub(1) as i64;
        let max_y = dev_h.saturating_sub(1) as i64;
        let ax = anchor_x as i64;
        let ay = anchor_y as i64;
        let dx = cursor_x as i64 - ax;
        let dy = cursor_y as i64 - ay;
        let (ox, oy) = if dx == 0 && dy == 0 {
            (40.min(max_x / 4), 0)
        } else {
            (dx, dy)
        };
        // Both fingers must hit the same edge at the same time. Clamping
        // them independently would drag the zoom centre toward the screen.
        let sym = |v: i64, anchor: i64, max: i64| {
            let limit = anchor.min(max - anchor).max(0);
            v.clamp(-limit, limit)
        };
        let mut ox = sym(ox, ax, max_x);
        let mut oy = sym(oy, ay, max_y);
        if ox == 0 && oy == 0 {
            if ax > 0 && ax < max_x {
                ox = 1;
            } else {
                oy = sym(40, ay, max_y);
            }
        }
        let p0 = ((ax + ox) as u32, (ay + oy) as u32);
        let p1 = ((ax - ox) as u32, (ay - oy) as u32);
        [p0, p1]
    }
}

/// Keep the failure text at the start of the visible title, even when a
/// narrow window elides its statistics.
pub fn viewer_title(base: &str, recording_failed: Option<bool>) -> String {
    match recording_failed {
        Some(true) => format!("Recording failed · {base}"),
        Some(false) => format!("REC · {base}"),
        None => base.to_owned(),
    }
}

/// Signed coordinates support monitors to the left of the primary screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}
impl Bounds {
    pub fn place(self, work: Self, size: (i32, i32), edge: i32, initial: bool) -> Self {
        fn axis(
            start: i32,
            len: i32,
            low: i32,
            room: i32,
            size: i32,
            edge: i32,
            initial: bool,
        ) -> (i32, i32) {
            let n = size.clamp(1, room.max(1));
            let end = low + room;
            let x = if initial {
                low + (room - n) / 2
            } else if (start - low).abs() <= edge {
                low
            } else if (end - start - len).abs() <= edge {
                end - n
            } else {
                start + (len - n) / 2
            };
            (x.clamp(low, (end - n).max(low)), n)
        }
        let (x, w) = axis(self.x, self.w, work.x, work.w, size.0, edge, initial);
        let (y, h) = axis(self.y, self.h, work.y, work.h, size.1, edge, initial);
        Self { x, y, w, h }
    }
}
/// Use the same tile while connecting and when the first video dimensions
/// arrive. Once the user moves the window, fit around the user's position,
/// exactly as subsequent rotations do. A hidden fixture keeps its full size.
#[derive(Clone, Copy)]
pub struct Startup {
    index: usize,
    count: usize,
    shown: Option<Bounds>,
}
impl Startup {
    pub fn new((index, count): (usize, usize), hidden: bool) -> Option<Self> {
        (!hidden && count > 1 && index < count).then_some(Self {
            index,
            count,
            shown: None,
        })
    }

    #[cfg(test)]
    pub fn shown_at(&mut self, bounds: Bounds) {
        self.shown = Some(bounds);
    }

    pub fn area(&self, work: Bounds, old: Bounds, initial: bool) -> (Bounds, bool) {
        if !initial || self.shown.is_some_and(|shown| shown != old) {
            return (work, false);
        }
        // Subdivide the longer monitor axis first. Compute both endpoints
        // so odd dimensions leave no one-pixel overlap or unassigned strip.
        let long = (self.count - 1).isqrt() + 1;
        let short = self.count.div_ceil(long);
        let (cols, rows) = if work.w >= work.h {
            (long, short)
        } else {
            (short, long)
        };
        let span = |room: i32, index: usize, n: usize| {
            let boundary = |i: usize| (i64::from(room) * i as i64 / n as i64) as i32;
            let start = boundary(index);
            (start, (boundary(index + 1) - start).max(1))
        };
        let (dx, w) = span(work.w, self.index % cols, cols);
        let (dy, h) = span(work.h, self.index / cols, rows);
        (
            Bounds {
                x: work.x + dx,
                y: work.y + dy,
                w,
                h,
            },
            true,
        )
    }
}

struct MailboxState<T> {
    slot: Option<T>,
    dropped: u64,
    closed: bool,
}

/// Single-slot latest-frame mailbox. A producer always overwrites any
/// unconsumed frame so presentation latency never builds up.
pub struct FrameMailbox<T> {
    inner: Arc<(Mutex<MailboxState<T>>, Condvar)>,
}

impl<T> Clone for FrameMailbox<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> Default for FrameMailbox<T> {
    fn default() -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(MailboxState {
                    slot: None,
                    dropped: 0,
                    closed: false,
                }),
                Condvar::new(),
            )),
        }
    }
}

impl<T> FrameMailbox<T> {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn publish(&self, item: T) -> bool {
        self.replace(item, |_| true)
    }
    pub fn replace(&self, item: T, count: impl FnOnce(T) -> bool) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return false;
        }
        let replaced = guard.slot.replace(item).is_some_and(count);
        if replaced {
            guard.dropped += 1;
        }
        cvar.notify_one();
        replaced
    }

    #[cfg(test)]
    pub fn try_take(&self) -> Option<T> {
        let (lock, _) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.slot.take()
    }

    #[allow(dead_code)]
    pub fn wait_take(&self, timeout: Duration) -> Option<T> {
        let (lock, cvar) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.slot.is_none() && !guard.closed {
            let (g, _) = cvar
                .wait_timeout(guard, timeout)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
        guard.slot.take()
    }

    pub fn dropped(&self) -> u64 {
        let (lock, _) = &*self.inner;
        lock.lock().unwrap_or_else(|e| e.into_inner()).dropped
    }

    pub fn close(&self) {
        let (lock, cvar) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        cvar.notify_all();
    }
}

/// Rolling percentile tracker for decode and GPU presentation timings.
pub struct PerfHud {
    decode_us: VecDeque<u64>,
    present_us: VecDeque<u64>,
    cap: usize,
    frames_in_window: u64,
    total_frames: u64,
    window_start: Instant,
    last_fps: f64,
}

impl PerfHud {
    pub fn new(cap: usize) -> Self {
        Self {
            decode_us: VecDeque::with_capacity(cap),
            present_us: VecDeque::with_capacity(cap),
            cap: cap.max(16),
            frames_in_window: 0,
            total_frames: 0,
            window_start: Instant::now(),
            last_fps: 0.0,
        }
    }

    pub fn record(&mut self, decode_us: u64, present_us: u64) {
        if self.decode_us.len() == self.cap {
            self.decode_us.pop_front();
        }
        if self.present_us.len() == self.cap {
            self.present_us.pop_front();
        }
        self.decode_us.push_back(decode_us);
        self.present_us.push_back(present_us);
        self.frames_in_window += 1;
        self.total_frames += 1;
        let elapsed = self.window_start.elapsed().as_secs_f64();
        if elapsed >= 0.5 {
            self.last_fps = self.frames_in_window as f64 / elapsed;
            self.frames_in_window = 0;
            self.window_start = Instant::now();
        }
    }

    #[allow(dead_code)]
    pub fn fps(&self) -> f64 {
        if self.window_start.elapsed() > Duration::from_secs(1) {
            0.0
        } else {
            self.last_fps
        }
    }

    #[allow(dead_code)]
    pub fn total_frames(&self) -> u64 {
        self.total_frames
    }

    pub fn decode_percentile(&self, p: f64) -> u64 {
        percentile(&self.decode_us, p)
    }

    pub fn present_percentile(&self, p: f64) -> u64 {
        percentile(&self.present_us, p)
    }

    pub fn title_suffix(&self, decoder: &str, renderer: &str, dropped: u64) -> String {
        format!(
            "{:.1} FPS | dec {:.2}ms | gpu {:.2}ms | drop {} | {}/{}",
            self.last_fps,
            self.decode_percentile(0.50) as f64 / 1000.0,
            self.present_percentile(0.50) as f64 / 1000.0,
            dropped,
            decoder,
            renderer
        )
    }
}

pub fn percentile(samples: &VecDeque<u64>, p: f64) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted: Vec<u64> = samples.iter().copied().collect();
    sorted.sort_unstable();
    let idx = ((sorted.len() - 1) as f64 * p.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_nv12_identity_draw_replaces_the_target() {
        for size in [(1280, 720), (1920, 1080), (720, 1280), (2, 2)] {
            let vp = Viewport::fit(size.0, size.1, size.0, size.1);
            assert!(vp.direct_frame_fills_target(size, size, Some((0, 0))));
            assert!(!vp.direct_frame_fills_target(size, size, None));
            for offset in [(2, 0), (0, 2), (2, 2)] {
                assert!(!vp.direct_frame_fills_target(size, size, Some(offset)));
            }
        }
    }

    #[test]
    fn vp_clear_tracks_scaling_borders_and_resize() {
        let size = (1280, 720);
        let origin = Some((0, 0));
        let full = Viewport::fit(1280, 720, 1280, 720);
        for target in [
            (1920, 1080),
            (640, 360),
            (1282, 720),
            (1280, 722),
            (720, 1280),
        ] {
            let vp = Viewport::fit(target.0, target.1, size.0, size.1);
            assert!(!vp.direct_frame_fills_target(target, size, origin));
            assert!(!full.direct_frame_fills_target(target, target, origin));
        }
        for partial in [
            Viewport { x: 1, ..full },
            Viewport { y: 1, ..full },
            Viewport {
                width: 1279,
                ..full
            },
            Viewport {
                height: 719,
                ..full
            },
        ] {
            assert!(!partial.direct_frame_fills_target(size, size, origin));
        }
        for invalid in [(0, 0), (0, 720), (1280, 0), (1281, 720), (1280, 721)] {
            let vp = Viewport::fit(invalid.0, invalid.1, invalid.0, invalid.1);
            assert!(!vp.direct_frame_fills_target(invalid, invalid, origin));
        }
    }

    #[test]
    fn viewport_letterbox_and_pillarbox() {
        let vp = Viewport::fit(1920, 1080, 1080, 1920);
        assert_eq!(vp.height, 1080);
        assert_eq!(vp.width, 607);
        assert_eq!(vp.x, (1920 - 607) / 2);
        assert_eq!(vp.y, 0);

        let vp2 = Viewport::fit(1080, 1920, 1920, 1080);
        assert_eq!(vp2.width, 1080);
        assert_eq!(vp2.height, 607);
        assert_eq!(vp2.x, 0);
        assert_eq!(vp2.y, (1920 - 607) / 2);
    }

    #[test]
    fn map_to_device_rejects_margins_and_hits_corners() {
        let vp = Viewport {
            x: 100,
            y: 50,
            width: 500,
            height: 1000,
        };
        assert_eq!(vp.map_to_device(99, 50, 720, 1440), None);
        assert_eq!(vp.map_to_device(100, 49, 720, 1440), None);
        assert_eq!(vp.map_to_device(600, 50, 720, 1440), None);
        assert_eq!(vp.map_to_device(100, 50, 720, 1440), Some((0, 0)));
        assert_eq!(vp.map_to_device(599, 1049, 720, 1440), Some((719, 1439)));
        let mid = vp.map_to_device(350, 550, 720, 1440).unwrap();
        assert!((358..=362).contains(&mid.0));
        assert!((718..=722).contains(&mid.1));
    }

    #[test]
    fn pinch_pair_is_symmetric_and_clamped() {
        let [p0, p1] = Viewport::pinch_pair(500, 500, 600, 450, 1080, 1920);
        assert_eq!(p0, (600, 450));
        assert_eq!(p1, (400, 550));
        let [q0, q1] = Viewport::pinch_pair(10, 10, 50, 50, 100, 100);
        assert_eq!(q0, (20, 20));
        assert_eq!(q1, (0, 0));
    }

    #[test]
    fn failed_capture_replaces_the_recording_indicator() {
        let base = "DroidPane · Display 3";
        assert_eq!(viewer_title(base, None), base);
        assert_eq!(viewer_title(base, Some(false)), format!("REC · {base}"));
        assert_eq!(
            viewer_title(base, Some(true)),
            format!("Recording failed · {base}")
        );
    }

    #[test]
    fn visible_groups_have_distinct_tiles_on_signed_and_portrait_monitors() {
        for work in [
            Bounds {
                x: -1921,
                y: -123,
                w: 1921,
                h: 1043,
            },
            Bounds {
                x: 1920,
                y: 0,
                w: 1079,
                h: 1919,
            },
        ] {
            for count in 2..=16 {
                let mut slots = Vec::<Bounds>::new();
                for i in 0..count {
                    let mut startup = Startup::new((i, count), false).unwrap();
                    let (tile, center) = startup.area(work, work, true);
                    assert!(center);
                    assert!(tile.x >= work.x && tile.y >= work.y);
                    assert!(
                        tile.x + tile.w <= work.x + work.w && tile.y + tile.h <= work.y + work.h
                    );
                    for previous in &slots {
                        assert!(
                            previous.x + previous.w <= tile.x
                                || previous.y + previous.h <= tile.y
                                || tile.x + tile.w <= previous.x
                                || tile.y + tile.h <= previous.y
                        );
                    }
                    slots.push(tile);
                    let shown = work.place(tile, (640, 960), 12, true);
                    startup.shown_at(shown);
                    assert_eq!(startup.area(work, shown, true), (tile, true));
                    let moved = Bounds {
                        x: shown.x + 13,
                        ..shown
                    };
                    assert_eq!(startup.area(work, moved, true), (work, false));
                    assert_eq!(startup.area(work, shown, false), (work, false));
                }
                if count == 2 {
                    if work.w >= work.h {
                        assert_eq!(slots[0].x + slots[0].w, slots[1].x);
                    } else {
                        assert_eq!(slots[0].y + slots[0].h, slots[1].y);
                    }
                }
            }
        }
        assert!(Startup::new((0, 1), false).is_none());
        assert!(Startup::new((1, 2), true).is_none());
    }

    #[test]
    fn centred_and_docked_turns_stay_inside_the_active_work_area() {
        let work = Bounds {
            x: -1920,
            y: -100,
            w: 1920,
            h: 1040,
        };
        let mut old = work.place(work, (400, 900), 12, true);
        assert_eq!((old.x, old.y), (-1160, -30));
        let turned = old.place(work, (900, 400), 12, false);
        assert_eq!((turned.x, turned.y), (-1410, 220));
        old.x = -404;
        let docked = old.place(work, (900, 400), 12, false);
        assert_eq!(docked.x, -900);
        assert_eq!(docked.place(work, (2000, 2000), 12, false), work);
    }
    #[test]
    fn both_pinch_points_are_symmetric_near_every_edge() {
        for x in [1, 10, 500, 719] {
            for y in [0, 2, 720, 1279] {
                let [a, b] = Viewport::pinch_pair(x, y, 680, 1085, 720, 1280);
                assert_eq!((a.0 + b.0, a.1 + b.1), (2 * x, 2 * y));
                assert!(a.0 < 720 && b.0 < 720 && a.1 < 1280 && b.1 < 1280);
            }
        }
    }
    #[test]
    fn frame_mailbox_overwrites_stale_frames() {
        let mb = FrameMailbox::new();
        assert!(!mb.publish(1));
        assert!(mb.publish(2));
        assert!(mb.publish(3));
        assert_eq!(mb.dropped(), 2);
        assert_eq!(mb.try_take(), Some(3));
        assert_eq!(mb.try_take(), None);
        mb.close();
        assert!(!mb.publish(4));
    }

    #[test]
    fn configuration_events_are_not_dropped_pictures() {
        let mb = FrameMailbox::new();
        assert!(!mb.replace(false, |was_frame| was_frame));
        assert!(!mb.replace(false, |was_frame| was_frame));
        assert!(!mb.replace(true, |was_frame| was_frame));
        assert!(mb.replace(false, |was_frame| was_frame));
        assert_eq!(mb.dropped(), 1);
    }
    #[test]
    fn perf_hud_percentiles_track_distribution() {
        let mut hud = PerfHud::new(100);
        for i in 1..=100 {
            hud.record(i * 10, i * 2);
        }
        assert_eq!(hud.total_frames(), 100);
        assert!((490..=520).contains(&hud.decode_percentile(0.50)));
        assert!((980..=1000).contains(&hud.decode_percentile(0.99)));
        assert!((98..=104).contains(&hud.present_percentile(0.50)));
    }
}
