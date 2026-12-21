//! Control messages (`cmsg`) of `sendmsg` and `recvmsg`, laid out as Linux
//! lays them out, so that code which parses them with the `CMSG_*` macros
//! reads what it would read from the kernel.

use std::mem::size_of;

/// Reads the control messages of a `sendmsg` as `(level, type, data)`.
/// Stops at the first malformed header.
pub(crate) fn parse(control: &[u8]) -> Vec<(i32, i32, &[u8])> {
    let hdr = header_space();
    let mut out = Vec::new();
    let mut offset = 0;
    while offset + hdr <= control.len() {
        let field = &control[offset..offset + hdr];
        let len = read_len(field);
        if len < hdr || offset + len > control.len() {
            break;
        }
        let level = i32::from_ne_bytes(field[LEVEL..LEVEL + 4].try_into().expect("a 4-byte slice"));
        let ty = i32::from_ne_bytes(
            field[LEVEL + 4..LEVEL + 8]
                .try_into()
                .expect("a 4-byte slice"),
        );
        out.push((level, ty, &control[offset + hdr..offset + len]));
        offset += align(len);
    }
    out
}

/// Writes control messages for a `recvmsg` into `control`.
///
/// Returns the bytes used and whether a message did not fit, which the
/// kernel reports as `MSG_CTRUNC`.
///
/// As on Linux, a message needs room for its header and data
/// (`CMSG_LEN`), not for the padding after it (`CMSG_SPACE`). A message
/// whose data does not fit is cut: its header records the length that was
/// written, and every later message is dropped.
pub(crate) fn write(control: &mut [u8], messages: &[(i32, i32, &[u8])]) -> (usize, bool) {
    let hdr = header_space();
    let mut used = 0;
    let mut truncated = false;
    for &(level, ty, data) in messages {
        let room = control.len() - used;
        if room < hdr {
            return (used, true);
        }
        let mut len = hdr + data.len();
        if room < len {
            truncated = true;
            len = room;
        }
        let space = align(hdr + data.len()).min(room);
        let buf = &mut control[used..used + space];
        buf.fill(0);
        write_len(&mut buf[..hdr], len);
        buf[LEVEL..LEVEL + 4].copy_from_slice(&level.to_ne_bytes());
        buf[LEVEL + 4..LEVEL + 8].copy_from_slice(&ty.to_ne_bytes());
        buf[hdr..len].copy_from_slice(&data[..len - hdr]);
        used += space;
    }
    (used, truncated)
}

// `struct cmsghdr` on Linux: a `size_t` length (glibc) or a `socklen_t`
// length next to padding (musl), then `int cmsg_level` and `int cmsg_type`.
// Headers and data are aligned to `size_t`.
const LEVEL: usize = size_of::<usize>();

fn header_space() -> usize {
    align(size_of::<libc::cmsghdr>())
}

fn align(n: usize) -> usize {
    n.next_multiple_of(size_of::<usize>())
}

fn read_len(field: &[u8]) -> usize {
    if cfg!(target_env = "musl") {
        // Only the `socklen_t` half carries the length.
        let half = &field[len_offset()..len_offset() + 4];
        u32::from_ne_bytes(half.try_into().expect("a 4-byte slice")) as usize
    } else {
        usize::from_ne_bytes(field[..LEVEL].try_into().expect("a usize-sized slice"))
    }
}

fn write_len(field: &mut [u8], len: usize) {
    if cfg!(target_env = "musl") {
        let at = len_offset();
        field[at..at + 4].copy_from_slice(&(len as u32).to_ne_bytes());
    } else {
        field[..LEVEL].copy_from_slice(&len.to_ne_bytes());
    }
}

/// Where musl's 32-bit length sits inside the 64-bit length field.
fn len_offset() -> usize {
    if cfg!(target_endian = "little") { 0 } else { 4 }
}

#[cfg(test)]
mod tests;
