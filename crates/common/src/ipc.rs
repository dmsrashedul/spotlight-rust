//! Named-pipe IPC between spotlight-svc.exe and spotlight.exe
//! (Gemini architecture verdict + G: crates/common owns IPC;
//! Gemini fix §2: fail-safe end-of-enum contract).
//!
//! Frame format (explicit little-endian, Gemini F):
//!   u32 payload_len | payload
//!   record payload: volume u8, frn u64, parent_frn u64, usn i64,
//!                   reason u32, is_dir u8, name_len u16, name utf8
//!   end-of-enum payload (volume == 0): 0 u8, ok u8, total u64,
//!                   error_code u32   (Gemini fix §2 explicit status)
//! After end-of-enum the svc keeps the pipe open and streams journal
//! delta record frames in the same format. A legacy zero-length frame
//! decodes as EndOfEnum{ok:false,total:0,error:ERROR_NO_MORE_FILES} so an
//! old service can never again make the UI publish an empty index.

use crate::UsnRecord;

pub const PIPE_NAME: &str = r"\\.\pipe\SpotlightRS";
pub const SERVICE_NAME: &str = "SpotlightRS";

/// Win32 ERROR_NO_MORE_FILES — Gemini §2 default error when the service
/// has no more specific per-volume error to report.
pub const ERROR_NO_MORE_FILES: u32 = 18;

#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    Record { volume: u8, rec: UsnRecord },
    EndOfEnum { ok: bool, total: u64, error_code: u32 },
}

/// Gemini fix §2 fail-safe decision, shared + unit-tested: the service
/// index is acceptable ONLY if the service said ok, reported records,
/// AND the index the UI actually built is non-empty. Anything else
/// (ok:false, total 0, live_count 0 for any reason, pipe failure handled
/// by the caller) must trigger the Tier-2 walk fallback.
pub fn service_index_acceptable(ok: bool, total: u64, live_count: usize) -> bool {
    ok && total > 0 && live_count > 0
}

/// Service-side mirror (Gemini §2): ok:true only when at least one volume
/// succeeded AND records were produced.
pub fn end_of_enum_status(
    volumes_succeeded: usize,
    total_records: u64,
    last_error: u32,
) -> (bool, u32) {
    if volumes_succeeded > 0 && total_records > 0 {
        (true, 0)
    } else if last_error != 0 {
        (false, last_error)
    } else {
        (false, ERROR_NO_MORE_FILES)
    }
}

pub fn encode_frame(volume: u8, rec: &UsnRecord) -> Vec<u8> {
    let name = rec.name.as_bytes();
    let payload_len = 1 + 8 + 8 + 8 + 4 + 1 + 2 + name.len();
    let mut buf = Vec::with_capacity(4 + payload_len);
    buf.extend_from_slice(&(payload_len as u32).to_le_bytes());
    buf.push(volume);
    buf.extend_from_slice(&rec.frn.to_le_bytes());
    buf.extend_from_slice(&rec.parent_frn.to_le_bytes());
    buf.extend_from_slice(&rec.usn.to_le_bytes());
    buf.extend_from_slice(&rec.reason.to_le_bytes());
    buf.push(rec.is_dir as u8);
    buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
    buf.extend_from_slice(name);
    buf
}

/// Gemini fix §2: end-of-enum carries explicit status.
pub fn encode_end_of_enum(ok: bool, total: u64, error_code: u32) -> Vec<u8> {
    let payload_len: u32 = 1 + 1 + 8 + 4;
    let mut buf = Vec::with_capacity(4 + payload_len as usize);
    buf.extend_from_slice(&payload_len.to_le_bytes());
    buf.push(0); // volume 0 = end-of-enum marker
    buf.push(ok as u8);
    buf.extend_from_slice(&total.to_le_bytes());
    buf.extend_from_slice(&error_code.to_le_bytes());
    buf
}

/// Decode one frame from the front of `buf`.
/// Returns (frame, bytes_consumed); None = incomplete/corrupt, wait for more.
pub fn decode_frame2(buf: &[u8]) -> Option<(Frame, usize)> {
    if buf.len() < 4 {
        return None;
    }
    let len = u32::from_le_bytes(buf[0..4].try_into().ok()?) as usize;
    if len == 0 {
        // Legacy marker from the broken 0.1.0 service: never success.
        return Some((
            Frame::EndOfEnum { ok: false, total: 0, error_code: ERROR_NO_MORE_FILES },
            4,
        ));
    }
    if len > 1_000_000 || buf.len() < 4 + len {
        return None;
    }
    let p = &buf[4..4 + len];
    if p[0] == 0 {
        // end-of-enum with explicit status
        if p.len() < 14 {
            return None;
        }
        let ok = p[1] != 0;
        let total = u64::from_le_bytes(p[2..10].try_into().ok()?);
        let error_code = u32::from_le_bytes(p[10..14].try_into().ok()?);
        return Some((Frame::EndOfEnum { ok, total, error_code }, 4 + len));
    }
    if p.len() < 32 {
        return None;
    }
    let volume = p[0];
    let frn = u64::from_le_bytes(p[1..9].try_into().ok()?);
    let parent_frn = u64::from_le_bytes(p[9..17].try_into().ok()?);
    let usn = i64::from_le_bytes(p[17..25].try_into().ok()?);
    let reason = u32::from_le_bytes(p[25..29].try_into().ok()?);
    let is_dir = p[29] != 0;
    let name_len = u16::from_le_bytes(p[30..32].try_into().ok()?) as usize;
    if p.len() < 32 + name_len {
        return None;
    }
    let name = String::from_utf8_lossy(&p[32..32 + name_len]).into_owned();
    Some((
        Frame::Record {
            volume,
            rec: UsnRecord { frn, parent_frn, usn, reason, is_dir, name },
        },
        4 + len,
    ))
}

/// Back-compat wrapper: (volume, record, consumed); volume == 0 for any
/// end-of-enum frame. New code uses `decode_frame2` for the status.
pub fn decode_frame(buf: &[u8]) -> Option<(u8, UsnRecord, usize)> {
    match decode_frame2(buf)? {
        (Frame::Record { volume, rec }, used) => Some((volume, rec, used)),
        (Frame::EndOfEnum { .. }, used) => Some((
            0,
            UsnRecord { frn: 0, parent_frn: 0, usn: 0, reason: 0, is_dir: false, name: String::new() },
            used,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_of_enum_ok_false_roundtrip() {
        let buf = encode_end_of_enum(false, 0, 5);
        let (frame, used) = decode_frame2(&buf).unwrap();
        assert_eq!(used, buf.len());
        assert_eq!(frame, Frame::EndOfEnum { ok: false, total: 0, error_code: 5 });
    }

    #[test]
    fn end_of_enum_ok_true_roundtrip() {
        let buf = encode_end_of_enum(true, 123_456, 0);
        let (frame, _) = decode_frame2(&buf).unwrap();
        assert_eq!(frame, Frame::EndOfEnum { ok: true, total: 123_456, error_code: 0 });
    }

    #[test]
    fn legacy_zero_frame_is_failure_not_success() {
        let (frame, used) = decode_frame2(&[0, 0, 0, 0]).unwrap();
        assert_eq!(used, 4);
        assert_eq!(
            frame,
            Frame::EndOfEnum { ok: false, total: 0, error_code: ERROR_NO_MORE_FILES }
        );
    }

    #[test]
    fn fail_safe_contract_zero_means_fallback() {
        // The exact 0.1.0 bug: ok with 0 records / 0 live must fall back.
        assert!(!service_index_acceptable(true, 0, 0));
        assert!(!service_index_acceptable(true, 100, 0)); // built empty
        assert!(!service_index_acceptable(false, 100, 100));
        assert!(!service_index_acceptable(false, 0, 0));
        assert!(service_index_acceptable(true, 100, 98));
    }

    #[test]
    fn service_status_only_ok_with_records() {
        assert_eq!(end_of_enum_status(1, 10, 0), (true, 0));
        assert_eq!(end_of_enum_status(0, 0, 5), (false, 5));
        assert_eq!(end_of_enum_status(1, 0, 0), (false, ERROR_NO_MORE_FILES));
        assert_eq!(end_of_enum_status(0, 10, 32), (false, 32));
    }
}
