//! An MP4 file's boxes, walked for local tags and for the decoder's edit list.

use std::io::{Read, Seek, SeekFrom};

/// Most boxes looked through at one level, so a crafted file can't spin.
pub const MAX_BOXES: usize = 256;

/// The box at `offset` ending by `limit`: its type, body and end, with the reader at its body.
pub fn next_box<R: Read + Seek>(
    file: &mut R,
    offset: u64,
    limit: u64,
) -> Option<([u8; 4], u64, u64)> {
    if offset.checked_add(8)? > limit {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut head = [0u8; 8];
    file.read_exact(&mut head).ok()?;
    let size32 = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let kind = [head[4], head[5], head[6], head[7]];
    let (body, end) = match size32 {
        0 => (offset + 8, limit),
        1 => {
            if offset.checked_add(16)? > limit {
                return None;
            }
            let mut ext = [0u8; 8];
            file.read_exact(&mut ext).ok()?;
            let size64 = u64::from_be_bytes(ext);
            if size64 < 16 {
                return None;
            }
            (offset + 16, offset.checked_add(size64)?)
        }
        n if n >= 8 => (offset + 8, offset.checked_add(u64::from(n))?),
        _ => return None,
    };
    (end <= limit && body <= end).then_some((kind, body, end))
}

/// The first `target` box from `start` to `end`: its body and end, with the reader at its body.
pub fn find_child<R: Read + Seek>(
    file: &mut R,
    start: u64,
    end: u64,
    target: [u8; 4],
) -> Option<(u64, u64)> {
    let mut offset = start;
    for _ in 0..MAX_BOXES {
        let (kind, body, next) = next_box(file, offset, end)?;
        if kind == target {
            return Some((body, next));
        }
        if next <= offset {
            return None;
        }
        offset = next;
    }
    None
}

#[cfg(test)]
pub fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}
