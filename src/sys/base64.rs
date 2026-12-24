//! Standard base64 with padding (RFC 4648 section 4): the one encoder and the one strict decoder,
//! used for OMP's chunks, Discord profile images, worker file transfers, SSH key fingerprints and,
//! compiled into `cataly-voice` too, realtime audio.

use base64::prelude::{BASE64_STANDARD, Engine as _};

pub(crate) fn encode(bytes: &[u8]) -> String {
    BASE64_STANDARD.encode(bytes)
}

pub(crate) fn decode(text: &str) -> Option<Vec<u8>> {
    BASE64_STANDARD.decode(text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_matches_the_standard() {
        assert_eq!(encode(b""), "");
        assert_eq!(encode(b"f"), "Zg==");
        assert_eq!(encode(b"fo"), "Zm8=");
        assert_eq!(encode(b"foo"), "Zm9v");
        assert_eq!(encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn decode_is_strict() {
        for sample in [&b""[..], b"f", b"fo", b"foo", b"foob", "한글".as_bytes()] {
            assert_eq!(decode(&encode(sample)).unwrap(), sample);
        }
        assert_eq!(decode("Zm9v").unwrap(), b"foo");
        for bad in ["Zm9", "Zm=v", "Zm9v=", "Zh==", "Zm9-", "Zg==Zg=="] {
            assert!(decode(bad).is_none(), "{bad}");
        }
    }
}
