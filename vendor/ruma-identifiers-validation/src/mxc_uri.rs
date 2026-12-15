use std::num::NonZeroU8;

use crate::{error::MxcUriError, server_name};

const PROTOCOL: &str = "mxc://";

pub fn validate(uri: &str) -> Result<NonZeroU8, MxcUriError> {
    let Some(uri) = uri.strip_prefix(PROTOCOL) else {
        return Err(MxcUriError::WrongSchema);
    };

    let Some(index) = uri.find('/') else {
        return Err(MxcUriError::MissingSlash);
    };

    let server_name = &uri[..index];
    let media_id = &uri[index + 1..];
    // See: https://spec.matrix.org/v1.18/client-server-api/#security-considerations-5
    let media_id_is_valid = media_id
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'-' | b'_' ));

    if !media_id_is_valid {
        Err(MxcUriError::MediaIdMalformed)
    } else if server_name::validate(server_name).is_err() {
        Err(MxcUriError::ServerNameMalformed)
    } else {
        // The index is kept as a `NonZeroU8`, so a server name that pushes it past 255 cannot be
        // represented: refuse it rather than wrap to a wrong (or zero) index (RUSTSEC-2026-0588).
        u8::try_from(index + PROTOCOL.len())
            .ok()
            .and_then(NonZeroU8::new)
            .ok_or(MxcUriError::ServerNameMalformed)
    }
}

#[cfg(test)]
mod nobilis_tests {
    use super::validate;
    use crate::error::MxcUriError;

    /// A domain name of exactly `len` bytes, in labels of at most 63.
    fn host(len: usize) -> String {
        let mut out = String::new();
        while out.len() < len {
            if !out.is_empty() {
                out.push('.');
            }
            let take = (len - out.len()).min(63);
            out.push_str(&"a".repeat(take));
        }
        out
    }

    #[test]
    fn a_server_name_that_wraps_the_index_is_refused_not_a_panic() {
        // index + 6 == 256 wrapped to 0 and `NonZeroU8::new(0).unwrap()` panicked; 300 wrapped to 44.
        for len in [250, 251, 255, 300] {
            let h = host(len);
            assert_eq!(h.len(), len);
            assert_eq!(validate(&format!("mxc://{h}/abc")), Err(MxcUriError::ServerNameMalformed), "{len}");
        }
    }

    #[test]
    fn an_ordinary_mxc_uri_still_validates() {
        assert_eq!(validate("mxc://matrix.org/AbC-_9").unwrap().get(), 16);
        assert_eq!(validate("mxc://matrix.org"), Err(MxcUriError::MissingSlash));
        assert_eq!(validate(&format!("mxc://{}/abc", host(100))).unwrap().get(), 106);
    }
}
