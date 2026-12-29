// SPDX-License-Identifier: MIT OR Apache-2.0
//! Deterministic local queue and reference-loss exercise. Keep ordered wire
//! framing intact. A complete AU is omitted just before the offline GOP sink.
use crate::abr::{
    Arrival, Controller, Sample,
    recovery::{Reason, Recovery},
};
use anyhow::{Result, ensure};
use droidlink_proto::{Header, Kind, gop::Gop};
use std::fmt::Write;

const FRAME_US: u64 = 16_667;
const CEILING: u32 = 8_000_000;
const FRAMES: u32 = 30;
const WINDOWS: u32 = 72;
const I: &[u8] = &[0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3];
const P: &[u8] = &[0, 0, 1, 0x61, 4];

#[derive(Default)]
struct Outcome {
    blocked: u32,
    repairs: u32,
    drops: u32,
    congestion: u32,
    sync: u32,
    recovered: u32,
    min_rate: u32,
    delays: Vec<u64>,
}
fn distribution(delays: &mut [u64]) -> (u64, u64, u64, u64) {
    delays.sort_unstable();
    let q = |p: usize| delays[(delays.len() * p).div_ceil(1000) - 1];
    (q(500usize), q(990), q(999), q(1000))
}

fn scenario(output: &mut String, adaptive: bool, cycles: u32) -> Result<Outcome> {
    let mut limit = Controller::new(CEILING, 60);
    let mut recovery = Recovery::new(adaptive);
    let mut channel = Arrival::default();
    let mut rate = CEILING;
    let mut link = 0u64;
    let mut arrival = 0u64;
    let mut force = None;
    let mut gop = Gop::new(0)?;
    let mut answer = Outcome {
        min_rate: rate,
        ..Outcome::default()
    };
    let mut prior_feedback = 0;
    let mut seq = 0u32;
    for window in 0..cycles * WINDOWS {
        let sample = window % WINDOWS;
        let (name, capacity, variation) = match sample {
            6..=13 => ("bottleneck", 4_000_000, 0),
            32..=39 => ("jitter", 12_000_000, 16_000),
            48 | 60 => ("reference_loss", 12_000_000, 0),
            _ => ("clean", 12_000_000, 0),
        };
        let mut queue = 0;
        let mut lost = 0u32;
        let mut paused = 0;
        let mut asked = 0;
        let mut confirmed = 0;
        let mut times = [0; FRAMES as usize];
        let mut delivered = 0;
        for k in 0..FRAMES {
            let stamp = FRAME_US * (u64::from(seq) + 1);
            let service = (FRAME_US * u64::from(rate)).div_ceil(capacity);
            let wait = link.saturating_sub(stamp);
            link = link.max(stamp) + service;
            arrival = (arrival + 1).max(link + 1_500 + variation * u64::from(k % 2));
            queue += wait;
            times[k as usize] = arrival - stamp;
            answer.delays.push(arrival - stamp);
            let dropped = matches!(sample, 48 | 60) && k == 5;
            let key = seq.is_multiple_of(60) || force == Some(seq);
            if dropped {
                answer.drops += 1;
                lost += 1;
            } else {
                channel.observe(stamp, arrival);
                let h = Header::new(Kind::Video, 0, seq);
                let ready = gop.push(h, if key { I } else { P })?;
                if !ready {
                    paused += 1;
                    answer.blocked += 1;
                }
                if ready {
                    delivered += 1;
                }
                if recovery
                    .picture(arrival, ready, ready && gop.first_seq() == seq)
                    .is_some()
                {
                    confirmed += 1;
                    answer.recovered += 1;
                }
            }
            if let Some(req) = recovery.due(arrival) {
                asked += 1;
                answer.sync += 1;
                if req.reason == Reason::References {
                    answer.repairs += 1;
                }
                // A submission ACK is followed by two more encoder intervals.
                recovery.status(req.seq, 1, arrival + 500)?;
                force = Some(seq + 2);
            }
            seq += 1;
        }
        let (jitter, transit) = channel.estimates();
        let backlog = queue / u64::from(FRAMES);
        let rtt = 2_000 + backlog.min(150_000);
        let prev = rate;
        if adaptive && arrival - prior_feedback >= 500_000 {
            prior_feedback = arrival;
            if let Some(updated) = limit.observe(Sample {
                frames: FRAMES,
                overwritten: u64::from(lost),
                queue_us: transit.max(backlog) + 450,
                jitter_us: jitter,
                rtt_us: rtt,
            }) {
                if updated < rate {
                    answer.congestion += 1;
                }
                recovery.rate(rate, updated);
                rate = updated;
                answer.min_rate = answer.min_rate.min(rate);
            }
        }
        let (p50, p99, _, _) = distribution(&mut times);
        let mode = if adaptive { "adaptive" } else { "fixed" };
        writeln!(
            output,
            "{mode},{window},{name},{capacity},{prev},{rate},{jitter},{transit},{backlog},{rtt},{lost},{paused},{asked},{confirmed},{delivered},{p50},{p99}"
        )?;
    }
    ensure!(rate == CEILING, "did not return to bitrate cap");
    Ok(answer)
}

pub fn run(cycles: u32) -> Result<String> {
    ensure!((1..=64).contains(&cycles), "abr-check expects 1..64 cycles");
    let mut out = String::from(
        "mode,window,scenario,capacity_bps,applied_bps,next_bps,jitter_us,transit_us,backlog_us,rtt_us,omitted_aus,waiting_frames,sync_requested,sync_confirmed,decodable,delay_p50_us,delay_p99_us\n",
    );
    let mut fixed = scenario(&mut out, false, cycles)?;
    let mut active = scenario(&mut out, true, cycles)?;
    let baseline = distribution(&mut fixed.delays);
    let controlled = distribution(&mut active.delays);
    ensure!(
        fixed.drops == cycles * 2
            && active.drops == fixed.drops
            && fixed.sync == 0
            && active.repairs == active.drops
            && active.sync == active.recovered
            && active.blocked < fixed.blocked
            && active.min_rate >= CEILING / 5
            && active.congestion >= cycles * 2
            && controlled.1 < baseline.1,
        "simulation invariants"
    );
    eprintln!(
        "PASS abr-check cycles={cycles} frames_per_mode={} loss_per_mode={} fixed_wait={} adaptive_wait={} refresh={} confirmed={} min_bps={} fixed_p50_p99_p999_max_us={}/{}/{}/{} adaptive_p50_p99_p999_max_us={}/{}/{}/{}",
        fixed.delays.len(),
        fixed.drops,
        fixed.blocked,
        active.blocked,
        active.sync,
        active.recovered,
        active.min_rate,
        baseline.0,
        baseline.1,
        baseline.2,
        baseline.3,
        controlled.0,
        controlled.1,
        controlled.2,
        controlled.3
    );
    out.pop();
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reproducible_jitter_loss_and_recovery() -> Result<()> {
        let s = run(3)?;
        assert_eq!(s, run(3)?);
        assert_eq!(s.lines().count(), 433);
        assert!(run(0).is_err() && run(65).is_err());
        for event in ["jitter", "bottleneck"] {
            assert!(s.lines().any(|l| {
                let row: Vec<_> = l.split(',').collect();
                row[0] == "adaptive"
                    && row[2] == event
                    && row[5].parse::<u32>().unwrap() < row[4].parse().unwrap()
            }));
        }
        Ok(())
    }
}
