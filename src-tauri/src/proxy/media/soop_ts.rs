//! Independent SOOP TS segments can restart their continuity counters. When
//! FFmpeg reads HLS it keeps the previous PES open until the next payload start.
//! Flag the counter reset on that first packet, never on a packet inside a PES.
//! No changes to the counter, timestamps, media payload, packet or byte offsets.
const PACKET: usize = 188;
pub(super) const PREFIX: usize = PACKET * 1024;

pub(super) fn mark_boundary(bytes: &mut [u8]) {
    let n = bytes.len().min(PREFIX);
    let packets = bytes[..n].as_chunks::<PACKET>().0.iter();
    if packets.len() < 3
        || !packets.clone().all(|p| p[0] == 0x47 && p[3] & 0x30 != 0)
        || !packets.take(8).any(|p| p[1] & 0x5f == 0x40 && p[2] == 0)
    {
        return;
    }
    let mut seen = [0u64; 128];
    for packet in bytes[..n].as_chunks_mut::<PACKET>().0 {
        let pid = ((packet[1] as usize & 31) << 8) | packet[2] as usize;
        let bit = 1u64 << (pid % 64);
        if seen[pid / 64] & bit != 0 {
            continue;
        }
        seen[pid / 64] |= bit;
        // Only unscrambled, error-free PES starts with an existing flags byte.
        if packet[1] & 0xc0 != 0x40 || packet[3] & 0xf0 != 0x30 || !(1..=179).contains(&packet[4]) {
            continue;
        }
        let offset = 5 + packet[4] as usize;
        if packet[offset..].starts_with(&[0, 0, 1]) {
            packet[5] |= 0x80;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn soop_signals_only_first_pes_and_is_idempotent() {
        let mut b = vec![0xff; PACKET * 4];
        b[..4].copy_from_slice(&[0x47, 0x40, 0, 0x10]);
        for packet in b[PACKET..].as_chunks_mut::<PACKET>().0 {
            packet[..10].copy_from_slice(&[0x47, 0x41, 0, 0x30, 1, 0x40, 0, 0, 1, 0xe0]);
        }
        let mut expected = b.clone();
        expected[PACKET + 5] |= 0x80;
        mark_boundary(&mut b);
        mark_boundary(&mut b);
        assert_eq!(b, expected);
        b[0] = 0;
        b[PACKET + 5] = 0;
        let old = b.clone();
        mark_boundary(&mut b);
        assert_eq!(old, b);
    }

    #[test]
    #[ignore = "Requires synthetic independent MPEG-TS segments in SOOP_TS_FIXTURE"]
    fn soop_synthetic_segments() {
        use std::{fs, io::Write};
        let root = std::path::PathBuf::from(std::env::var_os("SOOP_TS_FIXTURE").unwrap());
        let mut output = fs::File::create_new(root.join("normalized.ts")).unwrap();
        for n in 0..12 {
            let mut segment = fs::read(root.join(format!("input-{n:02}.ts"))).unwrap();
            mark_boundary(&mut segment);
            output.write_all(&segment).unwrap();
        }
    }
}
