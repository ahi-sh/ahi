//! Small, dependency-free helpers that replaced single-purpose crates:
//! base64 encoding, RFC 3339 timestamps, the `O_NOFOLLOW` flag, and the
//! local UTC offset from TZif zone files. Each is short, with tests against
//! published vectors, which is cheaper to review than the crate it replaced
//! was to audit.

pub(crate) mod argv_split;
pub(crate) mod base64;
pub(crate) mod localtime;
pub(crate) mod nofollow;
pub(crate) mod rfc3339;
pub(crate) mod rule_id;
pub(crate) mod secret;

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Encode `bytes` as lowercase hexadecimal in a single allocation.
pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX_DIGITS[(byte >> 4) as usize] as char);
        out.push(HEX_DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Format 16 random bytes as a lowercase RFC 4122 version-4 UUID in a single allocation.
pub(crate) fn format_uuid_v4(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (i, &byte) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push(HEX_DIGITS[(byte >> 4) as usize] as char);
        out.push(HEX_DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}
