//! Identifiers a homeserver chooses, at the lengths that used to bring the daemon down.
//!
//! ruma kept the place of a `/` or `:` in one byte, so an id with it past byte 255 wrapped to a wrong place or to zero,
//! and the slice or the `unwrap` after that panicked (RUSTSEC-2026-0588, RUSTSEC-2026-0589). nobilis carried a patched
//! ruma-identifiers-validation until ruma 0.18; these are that patch's tests, asked of the ruma in the tree through the
//! types the Matrix backend uses, so a pin that goes back is noticed.

use ruma_common::{MxcUri, OwnedDeviceKeyId, OwnedOneTimeKeyId};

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
fn a_long_server_name_in_a_content_address_is_read_whole_or_refused() {
    // 250 made the index 256, which wrapped to 0 and panicked; 251 to 255 wrapped to a place inside the scheme.
    for len in [250, 251, 255] {
        let name = host(len);
        let address = format!("mxc://{name}/abc");
        let (server, media) = <&MxcUri>::from(address.as_str()).parts().unwrap_or_else(|e| panic!("{len}: {e}"));
        assert_eq!((server.as_str(), media), (name.as_str(), "abc"), "{len}");
    }
    // Longer than a server name may be at all.
    for len in [262, 300, 700] {
        let address = format!("mxc://{}/abc", host(len));
        assert!(<&MxcUri>::from(address.as_str()).parts().is_err(), "{len}");
    }
}

#[test]
fn an_ordinary_content_address_still_reads() {
    let (server, media) = <&MxcUri>::from("mxc://example.org/AbC-_9").parts().unwrap();
    assert_eq!((server.as_str(), media), ("example.org", "AbC-_9"));
    assert!(<&MxcUri>::from("mxc://example.org").parts().is_err());
}

#[test]
fn a_key_id_with_its_colon_far_along_does_not_split_a_character() {
    // Two bytes a letter: the wrapped index landed inside one, and slicing there panicked.
    for letters in [127, 128, 150, 400] {
        let id = format!("{}:NAME", "é".repeat(letters));
        for read in [OwnedDeviceKeyId::try_from(id.as_str()).map(|k| k.to_string()), OwnedOneTimeKeyId::try_from(id.as_str()).map(|k| k.to_string())].into_iter().flatten() {
            assert_eq!(read, id, "{letters}");
        }
    }
}

#[test]
fn an_ordinary_key_id_still_reads() {
    let id = OwnedDeviceKeyId::try_from("ed25519:PHONE").unwrap();
    assert_eq!((id.algorithm().as_str(), id.key_name().as_str()), ("ed25519", "PHONE"));
    assert!(OwnedDeviceKeyId::try_from(":PHONE").is_err());
    assert!(OwnedDeviceKeyId::try_from("ed25519").is_err());
}
