// SPDX-License-Identifier: MIT OR Apache-2.0
//! Per-process window arrangement. Only the owning thread changes its HWND.
//! Manual positions are obstacles for automatic tiles. Geometry is physical
//! pixels; reserved gutters and minimum tile sizes scale with each monitor.
use super::layout::{Bounds, Startup};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Screen {
    pub work: Bounds,
    pub dpi: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub area: Bounds,
    pub dpi: u32,
    pub manual: bool,
}

fn intersection(a: Bounds, b: Bounds) -> Option<Bounds> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let w = (a.x + a.w).min(b.x + b.w) - x;
    let h = (a.y + a.h).min(b.y + b.h) - y;
    (w > 0 && h > 0).then_some(Bounds { x, y, w, h })
}

fn subtract(piece: Bounds, obstacle: Bounds, free: &mut Vec<Bounds>) {
    let Some(cut) = intersection(piece, obstacle) else {
        free.push(piece);
        return;
    };
    let right = cut.x + cut.w;
    let bottom = cut.y + cut.h;
    free.extend(
        [
            Bounds {
                h: cut.y - piece.y,
                ..piece
            },
            Bounds {
                y: bottom,
                h: piece.y + piece.h - bottom,
                ..piece
            },
            Bounds {
                x: piece.x,
                y: cut.y,
                w: cut.x - piece.x,
                h: cut.h,
            },
            Bounds {
                x: right,
                y: cut.y,
                w: piece.x + piece.w - right,
                h: cut.h,
            },
        ]
        .into_iter()
        .filter(|p| p.w > 0 && p.h > 0),
    );
}
fn pixels(dip: i32, dpi: u32) -> i32 {
    (dip * dpi.clamp(48, 768) as i32 + 48) / 96
}

fn arrange(screen: Screen, obstacles: &[Bounds], n: usize) -> Vec<Cell> {
    if n == 0 {
        return vec![];
    }
    let Screen { work, dpi } = screen;
    let mut free = vec![work];
    for &fixed in obstacles {
        let mut next = vec![];
        for piece in free {
            subtract(piece, fixed, &mut next);
        }
        free = next;
    }
    let (min_w, min_h) = (pixels(128, dpi), pixels(90, dpi));
    let area = |b: &Bounds| i64::from(b.w) * i64::from(b.h);
    free.retain(|p| p.w >= min_w && p.h >= min_h);
    if free == [work] && n > 1 {
        let grid = (0..n)
            .map(|i| {
                Startup::new((i, n), false)
                    .unwrap()
                    .area(work, work, true)
                    .0
            })
            .collect::<Vec<_>>();
        if grid.iter().all(|p| p.w >= min_w && p.h >= min_h) {
            free = grid;
        }
    }
    while free.len() < n {
        let Some((i, _)) = free
            .iter()
            .enumerate()
            .filter(|(_, p)| p.w >= 2 * min_w || p.h >= 2 * min_h)
            .max_by_key(|(_, p)| area(p))
        else {
            break;
        };
        let p = free.swap_remove(i);
        if p.h < 2 * min_h || (p.w >= 2 * min_w && p.w >= p.h) {
            free.push(Bounds { w: p.w / 2, ..p });
            free.push(Bounds {
                x: p.x + p.w / 2,
                w: p.w - p.w / 2,
                ..p
            });
        } else {
            free.push(Bounds { h: p.h / 2, ..p });
            free.push(Bounds {
                y: p.y + p.h / 2,
                h: p.h - p.h / 2,
                ..p
            });
        }
    }
    free.sort_by_key(|p| std::cmp::Reverse(area(p)));
    free.truncate(n);
    free.sort_by_key(|p| (p.y, p.x));
    free.into_iter()
        .map(|p| {
            let gap = pixels(4, dpi).min((p.w - min_w) / 2).min((p.h - min_h) / 2);
            Cell {
                area: Bounds {
                    x: p.x + gap,
                    y: p.y + gap,
                    w: p.w - 2 * gap,
                    h: p.h - 2 * gap,
                },
                dpi,
                manual: false,
            }
        })
        .collect()
}

struct Slot {
    display: u32,
    fixed: Option<Cell>,
    assigned: Option<Cell>,
    closed: bool,
}
struct Plan {
    screens: Vec<Screen>,
    slots: Vec<Slot>,
    offset: usize,
}
impl Plan {
    fn compute(&mut self) {
        let mut blocked = vec![];
        let mut pending = vec![];
        for (i, s) in self.slots.iter_mut().enumerate() {
            s.assigned = None;
            if s.closed {
                continue;
            }
            if let Some(cell) = s.fixed {
                blocked.push(cell.area);
                s.assigned = Some(cell);
            } else {
                pending.push(i);
            }
        }
        // Spread across available monitors first. If one is fully occupied,
        // retry the unassigned panes on the other monitors' free work areas.
        let count = self.screens.len();
        if count == 0 {
            return;
        }
        let mut demands = vec![vec![]; count];
        for (i, &slot) in pending.iter().enumerate() {
            demands[(i + self.offset) % count].push(slot);
        }
        let mut retry = vec![];
        for (i, items) in demands.iter_mut().enumerate() {
            let cells = arrange(self.screens[i], &blocked, items.len());
            retry.extend(items.drain(cells.len()..));
        }
        for slot in retry {
            for (i, items) in demands.iter_mut().enumerate() {
                let n = items.len() + 1;
                if arrange(self.screens[i], &blocked, n).len() == n {
                    items.push(slot);
                    break;
                }
            }
        }
        for (i, items) in demands.into_iter().enumerate() {
            let cells = arrange(self.screens[i], &blocked, items.len());
            for (index, cell) in items.into_iter().zip(cells) {
                self.slots[index].assigned = Some(cell);
            }
        }
    }

    fn restore(&mut self, path: &Path) -> Result<Option<Arc<str>>> {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut data = String::new();
        file.take(8193).read_to_string(&mut data)?;
        ensure!(data.len() <= 8192, "layout file too large");
        let mut lines = data.lines();
        ensure!(
            lines.next() == Some("DroidPaneLayout 1"),
            "unrecognized layout file"
        );
        let mut seen = vec![];
        for line in lines {
            let row = line
                .split_whitespace()
                .map(str::parse::<i32>)
                .collect::<Result<Vec<_>, _>>()?;
            let [id, x, y, w, h, dpi]: [i32; 6] =
                row.try_into().ok().context("invalid layout row")?;
            ensure!(
                id >= 0
                    && !seen.contains(&id)
                    && seen.len() < 16
                    && x.unsigned_abs() <= 1_000_000
                    && y.unsigned_abs() <= 1_000_000
                    && (1..=65536).contains(&w)
                    && (1..=65536).contains(&h)
                    && (48..=768).contains(&dpi),
                "invalid saved placement"
            );
            seen.push(id);
            let Some(slot) = self.slots.iter_mut().find(|s| s.display == id as u32) else {
                continue;
            };
            let old = Bounds { x, y, w, h };
            let Some((_, screen)) = self
                .screens
                .iter()
                .filter_map(|s| {
                    intersection(s.work, old).map(|b| (i64::from(b.w) * i64::from(b.h), s))
                })
                .max_by_key(|(a, _)| *a)
            else {
                continue;
            };
            let scaled = |v: i32| (v * screen.dpi as i32 / dpi).max(1);
            let area = old.place(screen.work, (scaled(w), scaled(h)), 0, false);
            slot.fixed = Some(Cell {
                area,
                dpi: screen.dpi,
                manual: true,
            });
        }
        Ok(Some(data.into()))
    }
}

#[derive(Clone)]
pub struct Group {
    original: Option<Arc<str>>,
    inner: Arc<Mutex<Plan>>,
    revision: Arc<AtomicU64>,
    path: Option<PathBuf>,
}
#[derive(Clone)]
pub struct Pane {
    group: Group,
    index: usize,
}

impl Group {
    pub fn new(displays: &[u32], screens: Vec<Screen>, path: Option<PathBuf>) -> Result<Self> {
        ensure!(!screens.is_empty(), "no active monitor work area");
        let mut plan = Plan {
            screens,
            offset: 0,
            slots: displays
                .iter()
                .map(|&display| Slot {
                    display,
                    fixed: None,
                    assigned: None,
                    closed: false,
                })
                .collect(),
        };
        let original = match &path {
            Some(path) => plan.restore(path)?,
            None => None,
        };
        plan.compute();
        Ok(Self {
            original,
            inner: Arc::new(Mutex::new(plan)),
            revision: Arc::new(AtomicU64::new(1)),
            path,
        })
    }
    pub fn pane(&self, index: usize) -> Pane {
        Pane {
            group: self.clone(),
            index,
        }
    }
    pub fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let plan = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = String::from("DroidPaneLayout 1\n");
        for slot in &plan.slots {
            if let Some(cell) = slot.fixed {
                let Bounds { x, y, w, h } = cell.area;
                data.push_str(&format!("{} {x} {y} {w} {h} {}\n", slot.display, cell.dpi));
            }
        }
        drop(plan);
        let temp = path.with_extension(format!("{}.tmp", crate::session::unique()?));
        let mut file = File::create_new(&temp)?;
        (|| -> Result<()> {
            file.write_all(data.as_bytes())?;
            file.sync_data()?;
            drop(file);
            if let Some(original) = &self.original {
                let mut current = String::new();
                File::open(path)?.take(8193).read_to_string(&mut current)?;
                ensure!(
                    current == original.as_ref(),
                    "layout changed during session"
                );
                fs::rename(&temp, path)?;
            } else {
                // Another output (including telemetry) may have created
                // the path while the viewer was open. Never replace it.
                fs::hard_link(&temp, path)?;
                fs::remove_file(&temp)?;
            }
            Ok(())
        })()
        .inspect_err(|_| {
            let _ = fs::remove_file(&temp);
        })
    }
}
impl Pane {
    fn change(&self, f: impl FnOnce(&mut Plan)) {
        let mut plan = self.group.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut plan);
        plan.compute();
        self.group.revision.fetch_add(1, Ordering::Release);
    }
    pub fn revision(&self) -> u64 {
        self.group.revision.load(Ordering::Acquire)
    }
    pub fn cell(&self) -> Option<Cell> {
        self.group
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots[self.index]
            .assigned
    }
    pub fn pin(&self, area: Bounds, dpi: u32) {
        self.change(|p| {
            p.slots[self.index].fixed = Some(Cell {
                area,
                dpi,
                manual: true,
            })
        });
    }
    pub fn retile(&self, screens: Vec<Screen>, next: bool, release: bool) {
        if screens.is_empty() {
            return;
        }
        self.change(|p| {
            if release {
                p.slots[self.index].fixed = None;
            }
            for s in &mut p.slots {
                if s.fixed.is_some_and(|c| {
                    !screens
                        .iter()
                        .any(|m| intersection(c.area, m.work).is_some())
                }) {
                    s.fixed = None;
                }
            }
            p.screens = screens;
            p.offset = (p.offset + usize::from(next)) % p.screens.len();
        });
    }
    pub fn close(&self) {
        self.change(|p| p.slots[self.index].closed = true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn screens() -> Vec<Screen> {
        vec![
            Screen {
                work: Bounds {
                    x: 0,
                    y: 0,
                    w: 1901,
                    h: 1001,
                },
                dpi: 96,
            },
            Screen {
                work: Bounds {
                    x: -1451,
                    y: -270,
                    w: 1451,
                    h: 2417,
                },
                dpi: 168,
            },
        ]
    }
    fn disjoint(group: &Group, n: usize) {
        let mut cells = vec![];
        for i in 0..n {
            let c = group.pane(i).cell().expect("assigned");
            assert!(
                cells.iter().all(|p| intersection(*p, c.area).is_none()),
                "overlapping {cells:?} {c:?}"
            );
            assert!(
                screens()
                    .iter()
                    .any(|m| m.dpi == c.dpi && intersection(m.work, c.area) == Some(c.area))
            );
            cells.push(c.area);
        }
    }

    #[test]
    fn negative_coordinates_mixed_dpi_and_manual_obstacles_are_respected() -> Result<()> {
        for n in 1..=16 {
            let g = Group::new(&(0..n as u32).collect::<Vec<_>>(), screens(), None)?;
            disjoint(&g, n);
            assert_eq!(g.pane(0).cell().unwrap().area.x, 4);
            let revision = g.pane(0).revision();
            g.pane(0).retile(screens(), true, false);
            assert!(g.pane(0).revision() > revision);
            assert_eq!(g.pane(0).cell().unwrap().area.x, -1444);
            disjoint(&g, n);
            let fixed = Bounds {
                x: 32,
                y: 45,
                w: 401,
                h: 583,
            };
            g.pane(0).pin(fixed, 96);
            g.pane(0).retile(screens(), false, false);
            assert_eq!(g.pane(0).cell().unwrap().area, fixed);
            disjoint(&g, n);
            g.pane(0).retile(screens(), false, true);
            assert!(!g.pane(0).cell().unwrap().manual);
            g.pane(0).close();
            assert!(g.pane(0).cell().is_none());
        }
        Ok(())
    }

    #[test]
    fn saved_placement_scales_with_dpi_and_ignores_removed_monitors() -> Result<()> {
        let path = std::env::temp_dir().join(crate::session::unique()?);
        let g = Group::new(&[3, 4], screens(), Some(path.clone()))?;
        let fixed = Bounds {
            x: 100,
            y: 120,
            w: 300,
            h: 420,
        };
        g.pane(1).pin(fixed, 96);
        g.save()?;
        let mut changed = screens();
        changed[0].dpi = 144;
        let next = Group::new(&[4, 3], changed, Some(path.clone()))?;
        let restored = next.pane(0).cell().unwrap();
        assert!(restored.manual);
        assert_eq!((restored.area.w, restored.area.h), (450, 630));
        assert!(!next.pane(1).cell().unwrap().manual);
        next.pane(0).retile(vec![screens()[1]], false, false);
        assert!(!next.pane(0).cell().unwrap().manual);
        fs::write(&path, b"unrelated file")?;
        assert!(next.save().is_err());
        assert!(g.save().is_err());
        assert!(Group::new(&[4], screens(), Some(path.clone())).is_err());
        assert_eq!(fs::read(&path)?, b"unrelated file");
        fs::remove_file(path)?;
        Ok(())
    }
}
