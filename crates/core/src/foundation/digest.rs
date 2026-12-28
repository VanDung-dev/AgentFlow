use sha2::{Digest, Sha256};
use std::fmt::Write as _;

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut digest = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(digest, "{byte:02x}").expect("writing to a String is infallible");
    }
    digest
}

pub(crate) fn sha256(content: &[u8]) -> String {
    hex(&Sha256::digest(content))
}

pub(crate) fn valid_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

pub(crate) fn valid_revision(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && valid_hex(value)
}
