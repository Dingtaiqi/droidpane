use crate::{Header, Kind};
use anyhow::{Result, bail, ensure};
use std::io::Write;

pub const DOWN: u8 = 0;
pub const UP: u8 = 1;
pub const MOVE: u8 = 2;
pub const POINTER_DOWN: u8 = 5;
pub const POINTER_UP: u8 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub id: u8,
    pub x: u32,
    pub y: u32,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub action: u8,
    pub index: u8,
    pub ms: u32,
    pub points: Vec<Point>,
}
#[derive(Default)]
pub struct State {
    active: Vec<u8>,
    last: u32,
}
impl State {
    pub fn idle(&self) -> bool {
        self.active.is_empty()
    }
    pub fn apply(&mut self, e: &Event) -> Result<()> {
        let n = e.points.len();
        let i = e.index as usize;
        ensure!(
            (1..=10).contains(&n) && i < n && e.ms <= 60000 && self.last <= e.ms,
            "invalid touch bounds or time"
        );
        let mut ids = vec![];
        for p in &e.points {
            ensure!(
                p.id < 32 && !ids.contains(&p.id) && p.x < 65536 && p.y < 65536,
                "invalid pointer"
            );
            ids.push(p.id);
        }
        match e.action {
            DOWN => ensure!(n == 1 && self.idle() && e.ms == 0, "invalid DOWN"),
            POINTER_DOWN => {
                let mut old = ids.clone();
                old.remove(i);
                ensure!(n > 1 && old == self.active, "invalid POINTER_DOWN");
            }
            MOVE => ensure!(ids == self.active && i == 0, "invalid MOVE"),
            POINTER_UP | UP => {
                ensure!(
                    ids == self.active && (n == 1) == (e.action == UP),
                    "invalid release"
                );
                ids.remove(i);
            }
            _ => bail!("invalid action"),
        }
        self.active = ids;
        self.last = if self.idle() { 0 } else { e.ms };
        Ok(())
    }
}
impl Event {
    pub fn send(&self, w: &mut impl Write, display: u32, seq: u32) -> Result<()> {
        let mut data = vec![self.action, self.index, self.points.len() as u8, 0];
        for p in &self.points {
            data.push(p.id);
            data.extend(p.x.to_be_bytes());
            data.extend(p.y.to_be_bytes());
        }
        let mut h = Header::new(Kind::Touch, display, seq);
        h.pts_us = self.ms as u64 * 1000;
        h.send(w, &data)
    }
    pub fn decode(h: Header, b: &[u8]) -> Result<Self> {
        ensure!(
            h.kind == Kind::Touch && h.pts_us <= 60000000 && h.pts_us.is_multiple_of(1000),
            "invalid touch timestamp"
        );
        ensure!(
            b.len() >= 4
                && b[3] == 0
                && (1..=10).contains(&b[2])
                && b.len() == 4 + 9 * b[2] as usize,
            "invalid touch body"
        );
        let mut points = vec![];
        for c in b[4..].as_chunks::<9>().0 {
            points.push(Point {
                id: c[0],
                x: u32::from_be_bytes(c[1..5].try_into()?),
                y: u32::from_be_bytes(c[5..9].try_into()?),
            });
        }
        Ok(Self {
            action: b[0],
            index: b[1],
            ms: (h.pts_us / 1000) as u32,
            points,
        })
    }
}
/// Linear interpolation at ~120 Hz including both exact endpoints.
pub fn multi_touch(tracks: &[[u32; 4]], ms: u32) -> Result<Vec<Event>> {
    ensure!(
        (1..=10).contains(&tracks.len()) && (2..=60000).contains(&ms),
        "expected 1..10 paths, 2..60000 ms"
    );
    ensure!(
        tracks.iter().flatten().all(|&x| x < 65536),
        "coordinates must be 0..65535"
    );
    let mut active = Vec::new();
    let mut out = Vec::new();
    for (id, &[x, y, _, _]) in tracks.iter().enumerate() {
        active.push(Point { id: id as u8, x, y });
        out.push(Event {
            action: if id == 0 { DOWN } else { POINTER_DOWN },
            index: id as u8,
            ms: 0,
            points: active.clone(),
        });
    }
    let steps = ms.div_ceil(8).max(2);
    for k in 1..=steps {
        let lerp = |x: u32, y: u32| (x * (steps - k) + y * k + steps / 2) / steps;
        for (p, &[x, y, endx, endy]) in active.iter_mut().zip(tracks) {
            p.x = lerp(x, endx);
            p.y = lerp(y, endy);
        }
        out.push(Event {
            action: MOVE,
            index: 0,
            ms: ms * k / steps,
            points: active.clone(),
        });
    }
    while !active.is_empty() {
        out.push(Event {
            action: if active.len() == 1 { UP } else { POINTER_UP },
            index: (active.len() - 1) as u8,
            ms,
            points: active.clone(),
        });
        active.pop();
    }
    let mut check = State::default();
    for e in &out {
        check.apply(e)?;
    }
    Ok(out)
}
pub fn swipe(path: [u32; 4], ms: u32) -> Result<Vec<Event>> {
    multi_touch(&[path], ms)
}
pub fn pinch(cx: u32, cy: u32, r0: u32, r1: u32, ms: u32) -> Result<Vec<Event>> {
    ensure!(
        r0.min(r1) > 0 && cx < 65536 && cx >= r0.max(r1),
        "invalid pinch radius"
    );
    multi_touch(
        &[[cx - r0, cy, cx - r1, cy], [cx + r0, cy, cx + r1, cy]],
        ms,
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_snapshots_and_stable_ids() -> Result<()> {
        for count in 1..=10 {
            let v = multi_touch(&vec![[500, 0, 1, 65535]; count], 101)?;
            let mut st = State::default();
            let mut last = 0;
            for (i, e) in v.iter().enumerate() {
                let mut raw = vec![];
                e.send(&mut raw, 17, i as u32)?;
                let mut data = vec![];
                let h = Header::receive(&mut &raw[..], &mut data)?;
                h.expect(Kind::Touch, 17, i as u32)?;
                let d = Event::decode(h, &data)?;
                assert_eq!(&d, e);
                st.apply(&d)?;
                if d.action == MOVE {
                    assert!(d.ms > last && d.ms - last <= 8);
                    last = d.ms;
                    assert_eq!(d.points.len(), count);
                }
            }
            assert_eq!(last, 101);
            assert_eq!(
                v.last().unwrap().points[0],
                Point {
                    id: 0,
                    x: 1,
                    y: 65535
                }
            );
            assert!(st.idle());
        }
        Ok(())
    }
    #[test]
    fn invalid_transition_keeps_previous_state() -> Result<()> {
        let v = pinch(200, 400, 100, 50, 2)?;
        assert_eq!(
            v.iter().map(|e| e.action).collect::<Vec<_>>(),
            [0, 5, 2, 2, 6, 1]
        );
        let mut s = State::default();
        assert!(s.apply(&v[2]).is_err());
        s.apply(&v[0])?;
        let mut dup = v[1].clone();
        dup.points[1].id = 0;
        assert!(s.apply(&dup).is_err());
        s.apply(&v[1])?;
        s.apply(&v[3])?;
        assert!(s.apply(&v[2]).is_err());
        assert!(s.apply(&v[5]).is_err());
        s.apply(&v[4])?;
        s.apply(&v[5])?;
        assert!(pinch(0, 0, 1, 2, 5).is_err());
        assert!(multi_touch(&[[0; 4]; 11], 200).is_err());
        assert!(swipe([0; 4], u32::MAX).is_err());
        Ok(())
    }
}
