//! Small HTTP helpers the engine's own guards share.
//!
//! These are the two shapes that must not be reimplemented per call site: a
//! constant-time byte comparison for anything that decides access, and the
//! cookie/bearer extraction rules every caller already agrees on.

/// Compares two byte strings without leaking where they differ through timing.
///
/// Returns false for different lengths without inspecting either string, which
/// is the one place length is allowed to matter: two credentials of different
/// lengths cannot be the same credential.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_bytes_match_and_different_ones_do_not() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secre"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }
}
