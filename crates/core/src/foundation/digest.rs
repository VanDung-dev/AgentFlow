use sha2::{Digest, Sha256};
use std::fmt::Write as _;
pub(crate) fn sha256(content: &[u8]) -> String {
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(content) {
        write!(digest, "{byte:02x}").expect("writing to a String is infallible");
    }
    digest
}
