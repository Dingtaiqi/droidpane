//! A complete random-access snapshot for slow video consumers. Each call
//! accepts one Annex-B or 4-byte length-prefixed access unit. Never join an
//! arbitrary delta to a stale IDR. Container key bits are advisory only.
use crate::{Header, Kind, MAX};
use anyhow::{Result, bail, ensure};

pub const CAPACITY: usize = 32 << 20;
const CSD_LIMIT: usize = 1 << 20;
const START: [u8; 4] = [0, 0, 0, 1];

fn boundary(data: &[u8]) -> Option<(usize, usize)> {
    // Scan once, jumping past any nonzero byte too early to end a start code.
    let mut i = 2;
    while i < data.len() {
        if data[i] > 1 {
            i += 3;
            continue;
        }
        if data[i] == 1 && data[i - 1] == 0 && data[i - 2] == 0 {
            let n = if i >= 3 && data[i - 3] == 0 { 4 } else { 3 };
            return Some((i + 1 - n, i + 1));
        }
        i += 1;
    }
    None
}
fn valid_header(nal: &[u8], codec: u32) -> bool {
    nal.len() >= 2 + codec as usize
        && nal[0] & 0x80 == 0
        && if codec == 0 {
            nal[0] & 31 != 0
        } else {
            nal[1] & 7 != 0
        }
}
fn parameter(header: u8, codec: u32) -> bool {
    header & 0x80 == 0
        && if codec == 0 {
            matches!(header & 31, 7 | 8)
        } else {
            matches!(header >> 1, 32..=34)
        }
}
fn split<'a>(data: &'a [u8], codec: u32, annex: &mut Option<bool>) -> Result<Vec<&'a [u8]>> {
    let mut units = vec![];
    let mut tail = data;
    // Lengths in 256..511 start with 00 00 01 too. Select the length
    // representation only if the *entire* buffer is framed that way.
    if !data.starts_with(&START) {
        while tail.len() >= 4 {
            let n = u32::from_be_bytes(tail[..4].try_into()?) as usize;
            if n == 0 || n > tail.len() - 4 {
                break;
            }
            ensure!(units.len() < 4096, "excessive NAL units");
            units.push(&tail[4..4 + n]);
            tail = &tail[4 + n..];
        }
        // A valid 3-byte Annex-B prefix and its NAL header can resemble
        // an exact four-byte length. Require valid headers on the length
        // path too, and prefer an already established format on a tie.
        let ambiguous = data.starts_with(&[0, 0, 1]) && valid_header(&data[3..], codec);
        // With no prior framing, a three-byte start can introduce a
        // parameter set whose profile byte looks like a slice header.
        let first_parameter =
            annex.is_none() && ambiguous && parameter(data[3], codec) && !parameter(data[4], codec);
        if tail.is_empty()
            && !units.is_empty()
            && units.iter().all(|unit| valid_header(unit, codec))
            && !first_parameter
            && !(ambiguous && *annex == Some(true))
        {
            *annex = Some(false);
            return Ok(units);
        }
        units.clear();
    }
    let Some((start, pos)) = boundary(data) else {
        bail!("missing NAL start code")
    };
    ensure!(data[..start].iter().all(|x| *x == 0), "bad Annex-B prefix");
    tail = &data[pos..];
    loop {
        let next = boundary(tail);
        let n = next.map_or(tail.len(), |(i, _)| i);
        ensure!(n > 0 && units.len() < 4096, "empty or excessive NAL units");
        units.push(&tail[..n]);
        let Some((_, p)) = next else { break };
        tail = &tail[p..];
    }
    *annex = Some(true);
    Ok(units)
}

/// One Gop per display and codec generation. Reset on every display change.
pub struct Gop {
    codec: u32,
    display: Option<u32>,
    annex: Option<bool>,
    picture: bool,
    configuration: bool,
    next: Option<u32>,
    sets: [Vec<u8>; 3],
    first: u32,
    last: u32,
    bytes: Vec<u8>,
    prefix: usize,
    limit: usize,
    waiting: bool,
}
impl Gop {
    pub fn new(codec: u32) -> Result<Self> {
        ensure!(codec <= 1, "unsupported codec");
        Ok(Self {
            codec,
            display: None,
            annex: None,
            picture: false,
            configuration: false,
            next: None,
            sets: Default::default(),
            first: 0,
            last: 0,
            bytes: vec![],
            prefix: 0,
            limit: CAPACITY,
            waiting: true,
        })
    }
    pub fn first_seq(&self) -> u32 {
        self.first
    }
    pub fn last_seq(&self) -> u32 {
        self.last
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn config_len(&self) -> usize {
        self.prefix
    }
    /// True only for a VCL picture, independent of advisory buffer flags.
    pub fn has_picture(&self) -> bool {
        self.picture
    }
    /// A new parameter set invalidates an earlier decoder generation.
    pub fn configuration_changed(&self) -> bool {
        self.configuration
    }
    fn lose_references(&mut self) {
        self.waiting = true;
        self.bytes.clear();
        self.prefix = 0;
        self.first = 0;
        self.last = 0;
    }
    /// Invalidate the entire display/codec generation, including parameter
    /// sets. A missing delta alone only invalidates dependent pictures.
    pub fn reset(&mut self) {
        self.lose_references();
        self.sets = Default::default();
        self.next = None;
        self.display = None;
        self.annex = None;
        self.picture = false;
        self.configuration = false;
    }
    fn complete(&self) -> bool {
        self.sets[..2 + self.codec as usize]
            .iter()
            .all(|s| !s.is_empty())
    }

    // MediaCodec can describe the same configuration in its output format
    // and again in one or more codec-config buffers. Compare complete NALs
    // after normalizing their framing. Never merge a changed partial set
    // with an earlier complete generation, even if the changed NAL is a PPS.
    fn update_sets(&mut self, incoming: [Vec<u8>; 3]) {
        let conflicts = self
            .sets
            .iter()
            .zip(&incoming)
            .any(|(old, new)| !new.is_empty() && !old.is_empty() && new != old);
        if self.waiting && self.complete() && !conflicts {
            // A duplicate startup header before the first IDR of this
            // generation must not erase a complete set supplied earlier.
            return;
        }
        if !incoming[0].is_empty() || self.complete() || conflicts {
            self.sets = Default::default();
        }
        for (slot, data) in self.sets.iter_mut().zip(incoming) {
            if !data.is_empty() {
                *slot = data;
            }
        }
        self.lose_references();
    }

    pub fn push(&mut self, h: Header, data: &[u8]) -> Result<bool> {
        let result = self.append(h, data);
        if result.is_err() {
            self.reset();
        }
        result
    }
    fn append(&mut self, h: Header, data: &[u8]) -> Result<bool> {
        ensure!(
            h.kind == Kind::Video && (1..=MAX).contains(&data.len()),
            "invalid video AU"
        );
        ensure!(
            self.display.is_none_or(|d| d == h.display),
            "display changed"
        );
        if self.next.is_some_and(|n| n != h.seq) {
            // Some encoders send complete codec configuration only at
            // startup. Keep it for a subsequent real IDR on this generation.
            self.lose_references();
            if !self.complete() {
                self.sets = Default::default();
            }
        }
        self.display = Some(h.display);
        self.next = Some(h.seq.wrapping_add(1));
        let mut body = Vec::new();
        let mut idr = false;
        let mut delta = false;
        let mut incoming: [Vec<u8>; 3] = Default::default();
        for unit in split(data, self.codec, &mut self.annex)? {
            ensure!(valid_header(unit, self.codec), "invalid NAL header");
            let typ = if self.codec == 0 {
                unit[0] & 31
            } else {
                (unit[0] >> 1) & 63
            };
            let set = match (self.codec, typ) {
                (0, 7..=8) => Some((typ - 7) as usize),
                (1, 32..=34) => Some((typ - 32) as usize),
                (0, 5) | (1, 19 | 20) => {
                    idr = true;
                    None
                }
                (0, 1..=4) | (1, 0..=31) => {
                    delta = true;
                    None
                }
                _ => None,
            };
            if let Some(i) = set {
                ensure!(!idr && !delta, "parameter set after slices");
                ensure!(unit.len() <= CSD_LIMIT, "excessive codec configuration");
                ensure!(
                    incoming[i].len() + unit.len() + 4 <= CSD_LIMIT,
                    "oversize parameter set"
                );
                incoming[i].extend(START);
                incoming[i].extend(unit);
            } else {
                body.push(unit);
            }
        }
        ensure!(!(idr && delta), "mixed IDR and non-IDR AU");
        self.picture = idr || delta;
        self.configuration = incoming.iter().any(|v| !v.is_empty());
        if self.configuration {
            self.update_sets(incoming);
        }
        if idr {
            if !self.complete() {
                return Ok(false);
            }
            self.bytes.clear();
            for s in &self.sets {
                self.bytes.extend(s);
            }
            self.prefix = self.bytes.len();
            self.first = h.seq;
            self.waiting = false;
        }
        if self.waiting || body.is_empty() {
            return Ok(false);
        }
        let size: usize = body.iter().map(|u| 4 + u.len()).sum();
        if self.bytes.len() + size > self.limit {
            // Never evict an interior reference. Freeze the last good prefix
            // until a subsequent IDR can replace it in one publication.
            self.waiting = true;
            if idr {
                self.bytes.clear();
                self.prefix = 0;
            }
            return Ok(false);
        }
        for u in body {
            self.bytes.extend(START);
            self.bytes.extend(u);
        }
        if self.picture {
            self.last = h.seq;
        }
        Ok(self.picture)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KEY;
    fn h(seq: u32) -> Header {
        Header::new(Kind::Video, 17, seq)
    }
    const C: &[u8] = &[0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2];
    const I: &[u8] = &[0, 0, 0, 1, 0x65, 3];
    const P: &[u8] = &[0, 0, 0, 1, 0x61, 4];
    #[test]
    fn skipped_publications_keep_all_dependencies() -> Result<()> {
        let mut g = Gop::new(0)?;
        assert!(!g.push(h(0), C)?);
        assert!(g.push(h(1), I)?);
        let head = g.bytes().to_vec();
        for i in 2..=20 {
            assert!(g.push(h(i), P)?);
        }
        assert_eq!(
            g.bytes(),
            [head.as_slice(), P.repeat(19).as_slice()].concat()
        );
        assert!(g.push(h(21), I)?);
        assert_eq!(g.bytes(), head);
        assert_eq!(g.first_seq(), 21);
        assert!(!g.push(h(23), P)?);
        assert!(g.bytes().is_empty());
        assert!(g.push(h(24), I)?);
        assert_eq!(g.bytes(), head);
        assert!(g.push(h(25), &[C, I].concat())?);
        assert_eq!(g.bytes(), head);
        Ok(())
    }
    #[test]
    fn generation_reset_and_partial_configuration_cannot_reuse_stale_headers() -> Result<()> {
        let mut g = Gop::new(0)?;
        assert!(g.push(h(0), &[C, I].concat())?);
        g.reset();
        assert!(!g.push(h(1), I)?);
        assert!(!g.push(h(2), &C[..5])?);
        assert!(!g.push(h(4), &C[5..])?);
        assert!(!g.push(h(5), I)?);
        assert!(g.push(h(6), &[C, I].concat())?);
        let other = Header::new(Kind::Video, 4, 7);
        assert!(g.push(other, I).is_err());
        assert!(g.bytes().is_empty());
        g.reset();
        assert!(!g.push(other, I)?);
        assert!(g.push(Header::new(Kind::Video, 4, 8), &[C, I].concat())?);
        Ok(())
    }
    #[test]
    fn overflow_and_false_key_wait_for_idr() -> Result<()> {
        let mut g = Gop::new(0)?;
        g.limit = 24;
        g.push(h(0), C)?;
        g.push(h(1), I)?;
        g.push(h(2), P)?;
        assert!(!g.push(h(3), P)?);
        let mut bad = h(4);
        bad.flags = KEY;
        assert!(!g.push(bad, P)?);
        assert_eq!(g.last_seq(), 2);
        assert!(g.push(h(5), I)?);
        assert_eq!(g.first_seq(), 5);
        assert!(!g.push(h(6), &C[..5])?);
        assert!(!g.push(h(7), I)?);
        assert!(!g.push(h(8), &C[5..])?);
        assert!(g.push(h(9), I)?);
        Ok(())
    }
    #[test]
    fn first_parameter_set_can_look_like_an_exact_length() -> Result<()> {
        for (codec, header, profile) in [(0, 0x67, 0x64), (0, 0x67, 0x42), (1, 0x40, 1)] {
            let mut g = Gop::new(codec)?;
            let mut entry = vec![0, 0, 1, header];
            entry.resize(4 + 256 + header as usize, profile);
            assert!(!g.push(h(0), &entry)?);
            assert!(g.configuration_changed() && !g.has_picture());
            assert_eq!(g.sets[0], [START.as_slice(), &entry[3..]].concat());
            if codec == 0 {
                assert!(!g.push(h(1), &C[5..])?);
                assert!(g.push(h(2), I)?);
                assert!(g.bytes().starts_with(&g.sets[0]));
            }
            g.reset();
            // This time the NAL header really follows a four-byte length.
            entry[4] = header;
            assert!(!g.push(h(0), &entry)?);
            assert_eq!(g.sets[0], [START.as_slice(), &entry[4..]].concat());
        }
        Ok(())
    }

    #[test]
    fn framing_ties_follow_the_current_generation() -> Result<()> {
        let mut g = Gop::new(0)?;
        g.push(h(0), C)?;
        let mut idr = vec![0, 0, 1, 0x65];
        idr.resize(361, 0x61);
        // This could also frame a 357-byte delta if the previous packet had
        // established lengths. Both first bytes are legal NAL headers.
        assert!(g.push(h(1), &idr)?);
        assert!(g.has_picture());
        assert!(!g.push(h(2), &[0, 0, 1, 6, 0xaa])?);
        assert!(!g.has_picture() && !g.configuration_changed());
        assert_eq!(g.last_seq(), 1);
        g.reset();
        assert!(!g.push(h(0), &[0, 0, 0, 2, 0x67, 1, 0, 0, 0, 2, 0x68, 2])?);
        assert!(g.configuration_changed());
        assert!(!g.push(h(1), &idr)?);
        Ok(())
    }
    #[test]
    fn hevc_requires_vps_and_actual_idr() -> Result<()> {
        let mut g = Gop::new(1)?;
        let nal = |t: u8| [0, 0, 0, 3, t << 1, 1, 0xaa];
        for (seq, typ) in [32, 33, 34, 21].into_iter().enumerate() {
            assert!(!g.push(h(seq as u32), &nal(typ))?);
        }
        assert!(g.push(h(4), &nal(19))?);
        assert_eq!(g.config_len(), 21);
        assert!(g.push(h(5), &nal(1))?);
        assert_eq!(g.bytes().len(), 35);
        assert!(g.push(h(6), &nal(20))?);
        assert_eq!(g.bytes().len(), 28);
        assert!(g.push(h(7), b"broken").is_err());
        assert!(g.bytes().is_empty());
        Ok(())
    }

    #[test]
    fn format_plus_duplicate_config_preserves_the_pending_idr() -> Result<()> {
        let mut g = Gop::new(0)?;
        assert!(!g.push(h(0), C)?);
        // A second encoder path repeats only the initial SPS, in another framing.
        let mut repeat = h(1);
        repeat.flags = crate::CONFIG;
        assert!(!g.push(repeat, &[0, 0, 0, 2, 0x67, 1])?);
        assert!(g.push(h(2), I)?);
        assert_eq!(g.config_len(), 12);
        assert_eq!(
            g.bytes(),
            [
                0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3
            ]
        );
        assert!(g.push(h(3), P)?);
        let mut combined = h(4);
        combined.flags = crate::KEY | crate::CONFIG;
        let updated = [0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 7];
        assert!(g.push(combined, &[updated.as_slice(), I].concat())?);
        assert_eq!(g.first_seq(), 4);
        assert_eq!(g.bytes()[11], 7);
        assert_eq!(&g.bytes()[12..], I);
        Ok(())
    }

    #[test]
    fn changed_pps_cannot_borrow_old_sps_even_if_bundled_with_idr() -> Result<()> {
        let mut g = Gop::new(0)?;
        assert!(g.push(h(0), &[C, I].concat())?);
        let new_pps: &[u8] = &[0, 0, 1, 0x68, 7];
        assert!(!g.push(h(1), &[new_pps, I].concat())?);
        assert!(g.bytes().is_empty() && g.configuration_changed());
        assert!(!g.push(h(2), I)?);
        assert!(!g.push(h(3), &C[..5])?);
        assert!(!g.push(h(4), new_pps)?);
        assert!(g.push(h(5), I)?);
        assert_eq!(g.bytes()[11], 7);
        Ok(())
    }

    #[test]
    fn hevc_changed_sps_requires_a_complete_vps_sps_pps_chain() -> Result<()> {
        let mut g = Gop::new(1)?;
        let nal = |t: u8, v: u8| [0, 0, 0, 1, t << 1, 1, v];
        let full = [nal(32, 1), nal(33, 2), nal(34, 3)].concat();
        let idr = nal(19, 4);
        assert!(g.push(h(0), &[full.as_slice(), &idr].concat())?);
        assert!(!g.push(h(1), &nal(33, 5))?);
        assert!(!g.push(h(2), &nal(34, 6))?);
        assert!(!g.push(h(3), &idr)?);
        assert!(!g.push(h(4), &nal(32, 1))?);
        assert!(!g.push(h(5), &nal(33, 5))?);
        assert!(!g.push(h(6), &nal(34, 6))?);
        assert!(g.push(h(7), &idr)?);
        assert_eq!(
            g.bytes(),
            [nal(32, 1), nal(33, 5), nal(34, 6), idr].concat()
        );
        Ok(())
    }
}
