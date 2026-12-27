// SPDX-License-Identifier: MIT OR Apache-2.0
//! Convert Annex-B delimiters only. The codec parameter sets go in the sample
//! description and the remaining bytes are copied verbatim into each sample.
use anyhow::{Context, Result, ensure};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Description {
    pub width: u16,
    pub height: u16,
    pub config: Vec<u8>,
}

fn start(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut i = 2;
    while i < bytes.len() {
        if bytes[i] > 1 {
            i += 3;
            continue;
        }
        if bytes[i] == 1 && bytes[i - 1] == 0 && bytes[i - 2] == 0 {
            let pos = if i >= 3 && bytes[i - 3] == 0 {
                i - 3
            } else {
                i - 2
            };
            return Some((pos, i + 1));
        }
        i += 1;
    }
    None
}

fn put_set(out: &mut Vec<u8>, sets: &[&[u8]]) -> Result<()> {
    for n in sets {
        out.extend(
            u16::try_from(n.len())
                .context("oversized codec parameter")?
                .to_be_bytes(),
        );
        out.extend_from_slice(n);
    }
    Ok(())
}

struct Bits<'a> {
    data: &'a [u8],
    bit: usize,
}
impl Bits<'_> {
    fn read(&mut self, n: usize) -> Result<u32> {
        ensure!(
            n <= 32 && self.bit + n <= self.data.len() * 8,
            "truncated SPS"
        );
        let mut word = 0;
        for _ in 0..n {
            word = word << 1 | u32::from((self.data[self.bit / 8] >> (7 - self.bit % 8)) & 1);
            self.bit += 1;
        }
        Ok(word)
    }
    fn ue(&mut self) -> Result<u32> {
        let mut leading = 0;
        while self.read(1)? == 0 {
            leading += 1;
            ensure!(leading <= 31, "invalid Exp-Golomb prefix");
        }
        Ok(((1u32 << leading) - 1) + self.read(leading)?)
    }
}

// Only the profile/level and image layout prefix of the SPS is parsed. Never
// remove emulation prevention bytes from the actual decoder configuration.
fn rbsp(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut zeros = 0;
    for &byte in bytes {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}
fn layout(bits: &mut Bits<'_>, hevc: bool) -> Result<[u8; 3]> {
    bits.ue()?; // seq_parameter_set_id
    let chroma = bits.ue()?;
    ensure!(chroma <= 3, "invalid chroma_format_idc");
    if chroma == 3 {
        bits.read(1)?;
    }
    if hevc {
        bits.ue()?; // pic_width_in_luma_samples
        bits.ue()?; // pic_height_in_luma_samples
        if bits.read(1)? != 0 {
            for _ in 0..4 {
                bits.ue()?;
            }
        }
    }
    let luma = bits.ue()?;
    let color = bits.ue()?;
    ensure!(luma <= 7 && color <= 7, "invalid codec bit depth");
    Ok([0xfc | chroma as u8, 0xf8 | luma as u8, 0xf8 | color as u8])
}

fn avcc(sets: &[Vec<&[u8]>; 3]) -> Result<Vec<u8>> {
    let [sps, pps, _] = sets;
    ensure!(
        (1..=31).contains(&sps.len()) && (1..=255).contains(&pps.len()),
        "missing or excessive AVC parameter sets"
    );
    let first = rbsp(&sps[0][1..]);
    ensure!(first.len() >= 3, "truncated AVC profile");
    let mut config = vec![
        1,
        first[0],
        first[1],
        first[2],
        0xff,
        0xe0 | sps.len() as u8,
    ];
    put_set(&mut config, sps)?;
    config.push(pps.len() as u8);
    put_set(&mut config, pps)?;
    if matches!(
        first[0],
        100 | 110 | 122 | 144 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135 | 244
    ) {
        let mut bits = Bits {
            data: &first,
            bit: 24,
        };
        config.extend(layout(&mut bits, false)?);
        config.push(0); // numOfSequenceParameterSetExt
    }
    Ok(config)
}

fn hvcc(sets: &[Vec<&[u8]>; 3], in_band: bool) -> Result<Vec<u8>> {
    ensure!(
        sets.iter().all(|s| !s.is_empty()),
        "incomplete HEVC parameter sets"
    );
    let first = rbsp(&sets[1][0][2..]);
    ensure!(first.len() >= 13, "truncated HEVC profile");
    let sub = (first[0] >> 1) & 7;
    ensure!(sub < 7, "invalid HEVC layer count");
    let nesting = first[0] & 1;
    let mut config = vec![1];
    // SPS profile_tier_level: profile, compatibility, constraint flags, level.
    config.extend_from_slice(&first[1..13]);
    config.extend([0xf0, 0, 0xfc]); // no spatial segmentation or parallelism claim
    let mut bits = Bits {
        data: &first,
        bit: 13 * 8,
    };
    if sub > 0 {
        let presence = bits.read(16)?;
        for i in 0..sub {
            if presence & (0x8000 >> (2 * i)) != 0 {
                bits.bit += 88;
            }
            if presence & (0x4000 >> (2 * i)) != 0 {
                bits.bit += 8;
            }
        }
    }
    config.extend(layout(&mut bits, true)?);
    config.extend([0, 0, ((sub + 1) << 3) | (nesting << 2) | 3, 3]); // variable FPS, 4-byte lengths
    for (typ, units) in (32..=34).zip(sets) {
        config.push(if in_band { typ } else { 0x80 | typ });
        config.extend(u16::try_from(units.len())?.to_be_bytes());
        put_set(&mut config, units)?;
    }
    Ok(config)
}

/// Each IDR supplied by the host contains complete current parameter sets.
/// A delta AU inherits the most recent description. No B frames are requested.
pub(super) fn convert(
    hevc: bool,
    data: &[u8],
    sample: &mut Vec<u8>,
    in_band: bool,
) -> Result<Option<Vec<u8>>> {
    sample.clear();
    let mut sets: [Vec<&[u8]>; 3] = Default::default();
    let mut idr = false;
    let mut delta = false;
    let (prefix, first) = start(data).context("missing Annex B prefix")?;
    ensure!(data[..prefix].iter().all(|&b| b == 0), "bad Annex B prefix");
    let mut rest = &data[first..];
    let mut count = 0;
    loop {
        let next = start(rest);
        let nal = &rest[..next.map_or(rest.len(), |(end, _)| end)];
        count += 1;
        ensure!(
            count <= 4096 && nal.len() >= 2 + usize::from(hevc) && nal[0] & 0x80 == 0,
            "invalid NAL unit"
        );
        if hevc {
            ensure!(nal[1] & 7 != 0, "invalid HEVC temporal id");
        }
        let typ = if hevc { nal[0] >> 1 } else { nal[0] & 31 };
        let index = match (hevc, typ) {
            (true, 32..=34) => Some(typ - 32),
            (false, 7 | 8) => Some(typ - 7),
            (true, 19 | 20) | (false, 5) => {
                idr = true;
                None
            }
            (true, 0..=31) | (false, 1..=4) => {
                delta = true;
                None
            }
            _ => None,
        };
        if let Some(i) = index {
            ensure!(
                !idr && !delta && nal.len() <= usize::from(u16::MAX),
                "invalid codec parameter"
            );
            sets[usize::from(i)].push(nal);
        }
        // avc3 / hev1 carry parameter sets on every random access unit.
        if index.is_none() || in_band {
            sample.extend(u32::try_from(nal.len())?.to_be_bytes());
            sample.extend_from_slice(nal);
        }
        let Some((_, pos)) = next else { break };
        rest = &rest[pos..];
    }
    ensure!(idr != delta, "expected a single picture type");
    if idr {
        Ok(Some(if hevc {
            hvcc(&sets, in_band)?
        } else {
            avcc(&sets)?
        }))
    } else {
        ensure!(sets.iter().all(Vec::is_empty), "parameter change on delta");
        Ok(None)
    }
}
