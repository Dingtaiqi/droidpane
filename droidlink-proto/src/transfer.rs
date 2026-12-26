//! Callers stage writes until the final digest verifies.
use crate::{BLOCK, Header, Kind};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

#[derive(Debug, PartialEq, Eq)]
pub struct Receipt {
    pub bytes: u64,
    pub sha256: [u8; 32],
}
pub fn send(src: &mut impl Read, dst: &mut impl Write, limit: u64) -> Result<Receipt> {
    let mut block = vec![0; BLOCK];
    let mut hash = Sha256::new();
    let (mut seq, mut bytes) = (0, 0u64);
    loop {
        let n = src.read(&mut block)?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        ensure!(bytes <= limit, "transfer exceeds limit");
        hash.update(&block[..n]);
        Header::new(Kind::Block, 0, seq).send(dst, &block[..n])?;
        seq = seq
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("sequence exhausted"))?;
    }
    let sha256: [u8; 32] = hash.finalize().into();
    Header::new(Kind::Digest, 0, seq).send(dst, &sha256)?;
    dst.flush()?;
    Ok(Receipt { bytes, sha256 })
}
pub fn receive(src: &mut impl Read, dst: &mut impl Write, limit: u64) -> Result<Receipt> {
    let mut data = Vec::new();
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    for seq in 0..=u32::MAX {
        let h = Header::receive(src, &mut data)?;
        if h.kind == Kind::Digest {
            h.expect(Kind::Digest, 0, seq)?;
            let sha256: [u8; 32] = hash.finalize().into();
            ensure!(sha256.as_slice() == data, "SHA-256 mismatch");
            dst.flush()?;
            return Ok(Receipt { bytes, sha256 });
        }
        h.expect(Kind::Block, 0, seq)?;
        bytes += data.len() as u64;
        ensure!(bytes <= limit, "transfer exceeds limit");
        hash.update(&data);
        dst.write_all(&data)?;
    }
    anyhow::bail!("sequence exhausted")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edge_sizes_and_faults() -> Result<()> {
        for n in [0, 1, BLOCK - 1, BLOCK, BLOCK + 17] {
            let src = vec![17; n];
            let mut raw = vec![];
            let a = send(&mut &src[..], &mut raw, n as u64)?;
            let mut dst = vec![];
            assert_eq!(receive(&mut &raw[..], &mut dst, n as u64)?, a);
            assert_eq!(src, dst);
            assert!(receive(&mut &raw[..raw.len() - 1], &mut vec![], u64::MAX).is_err());
            if n > 0 {
                assert!(receive(&mut &raw[..], &mut vec![], n as u64 - 1).is_err());
            }
            for idx in [11, 15, 28] {
                raw[idx] ^= 1;
                assert!(receive(&mut &raw[..], &mut vec![], u64::MAX).is_err());
                raw[idx] ^= 1;
            }
        }
        Ok(())
    }
}
