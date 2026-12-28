//! Writing PEM. Reading it is rustls's.

use zeroize::Zeroizing;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// What it returns and what it uses on the way have their whole size at once,
/// so that of a key no copy is left behind.
pub fn encode(label: &str, der: &[u8]) -> String {
    let mut base64 = Zeroizing::new(String::with_capacity(der.len().div_ceil(3) * 4));
    for chunk in der.chunks(3) {
        let byte = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let group = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..4 {
            base64.push(if i <= chunk.len() {
                char::from(ALPHABET[(group >> (18 - 6 * i) & 63) as usize])
            } else {
                '='
            });
        }
    }
    let begin = format!("-----BEGIN {label}-----\n");
    let end = format!("-----END {label}-----\n");
    let lines = base64.len().div_ceil(64);
    let mut out = String::with_capacity(begin.len() + base64.len() + lines + end.len());
    out.push_str(&begin);
    for line in base64.as_bytes().chunks(64) {
        out.extend(line.iter().map(|&b| char::from(b)));
        out.push('\n');
    }
    out.push_str(&end);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pads_and_wraps() {
        let body = |der: &[u8]| {
            let text = encode("X", der);
            let lines: Vec<&str> = text.lines().collect();
            lines[1..lines.len() - 1].join("|")
        };
        assert_eq!(body(b"f"), "Zg==");
        assert_eq!(body(b"fo"), "Zm8=");
        assert_eq!(body(b"foobar"), "Zm9vYmFy");
        assert_eq!(body(&[0; 49]), format!("{}|AA==", "A".repeat(64)));
    }
}
