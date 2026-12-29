// SPDX-License-Identifier: MIT OR Apache-2.0
//! Numeric samples and fixed labels only. Captured text, file names and
//! connection diagnostics never become part of the on-screen display.
#![cfg_attr(not(windows), allow(dead_code))]
use super::layout::PerfHud;
use crate::recording::State;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clip {
    Off,
    Idle,
    Waiting,
    Auto,
    Unavailable,
}
impl Clip {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Idle => "idle",
            Self::Waiting => "waiting",
            Self::Auto => "auto",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Reading {
    pub fps: f64,
    pub mbps: Option<f64>,
    pub decode: [u64; 2],
    pub present: [u64; 2],
    pub av_us: Option<u64>,
    pub recording: State,
    pub clipboard: Clip,
}
impl Reading {
    pub fn sample(
        meter: &PerfHud,
        mbps: Option<f64>,
        av_us: Option<u64>,
        recording: State,
        clipboard: Clip,
    ) -> Self {
        Self {
            fps: meter.fps(),
            mbps,
            decode: [0.50, 0.99].map(|p| meter.decode_percentile(p)),
            present: [0.50, 0.99].map(|p| meter.present_percentile(p)),
            av_us,
            recording,
            clipboard,
        }
    }
    pub fn labels(self) -> [String; 9] {
        let ms = |v: u64| format!("{:.2}", v as f64 / 1000.);
        let rec = match self.recording {
            State::Idle => "off",
            State::Waiting => "waiting",
            State::Active => "on",
            State::Stopping => "saving",
            State::Failed => "failed",
        };
        [
            format!("{:.1} FPS", self.fps),
            self.mbps
                .map_or_else(|| "– Mbit/s".to_owned(), |v| format!("{v:.2} Mbit/s")),
            ms(self.decode[0]),
            ms(self.decode[1]),
            ms(self.present[0]),
            ms(self.present[1]),
            self.av_us
                .map_or_else(|| "A/V  –".to_owned(), |v| format!("A/V  {} ms", ms(v))),
            format!("REC  {rec}"),
            format!("Clip  {}", self.clipboard.label()),
        ]
    }
}

// Units below are logical pixels at 96 DPI.
pub const WIDTH: i32 = 304;
pub const HEIGHT: i32 = 132;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub width: i32,
    pub height: i32,
    pub margin: i32,
}
impl Placement {
    pub fn fit(client_w: i32, client_h: i32, dpi: u32) -> Option<Self> {
        let dpi = dpi.clamp(72, 384) as i32;
        let scale = |n: i32| (n * dpi + 48) / 96;
        let margin = scale(10);
        let available_width = client_w.saturating_sub(margin * 2);
        let available_height = client_h.saturating_sub(margin * 2);
        let width = scale(WIDTH)
            .min(available_width)
            .min(available_height.saturating_mul(WIDTH) / HEIGHT);
        // Hide instead of drawing outside a tiny or minimized client area.
        if width < 176 {
            return None;
        }
        Some(Self {
            width,
            height: (width * HEIGHT + WIDTH / 2) / WIDTH,
            margin,
        })
    }
    pub fn px(&self, n: i32) -> i32 {
        (n * self.width + WIDTH / 2) / WIDTH
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hud_reads_both_rolling_distributions_and_fixed_labels() {
        let mut meter = PerfHud::new(100);
        for v in 0..100 {
            meter.record(10 * v, 2000 - 10 * v);
        }
        let s = Reading::sample(&meter, Some(7.75), Some(3200), State::Active, Clip::Auto);
        assert_eq!(s.decode, [500, 980]);
        assert_eq!(s.present, [1510, 1990]);
        let text = s.labels();
        assert_eq!(
            &text[1..],
            [
                "7.75 Mbit/s",
                "0.50",
                "0.98",
                "1.51",
                "1.99",
                "A/V  3.20 ms",
                "REC  on",
                "Clip  auto"
            ]
        );
        let idle = Reading::sample(&meter, None, None, State::Idle, Clip::Off).labels();
        assert_eq!(&idle[6..], ["A/V  –", "REC  off", "Clip  off"]);
    }
    #[test]
    fn minimized_and_tiny_panes_never_receive_a_visible_hud() {
        for dpi in [72, 96, 120, 144, 192, 384] {
            assert!(Placement::fit(0, 0, dpi).is_none());
            assert!(Placement::fit(120, 260, dpi).is_none());
            assert!(Placement::fit(720, 40, dpi).is_none());
            for (w, h) in [(720, 1280), (1920, 1080), (320, 450), (800, 240)] {
                let p = Placement::fit(w, h, dpi).unwrap();
                assert!(p.width + 2 * p.margin <= w && p.height + 2 * p.margin <= h);
                assert_eq!(p.px(WIDTH), p.width);
                assert_eq!(p.px(HEIGHT), p.height);
            }
        }
        assert_eq!(Placement::fit(1280, 720, 144).unwrap().width, 456);
        assert_eq!(Placement::fit(1280, 720, 96).unwrap().height, 132);
    }
}
