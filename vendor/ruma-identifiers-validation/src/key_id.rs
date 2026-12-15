use std::num::NonZeroU8;

use crate::{Error, KeyName};

pub fn validate<K: KeyName + ?Sized>(s: &str) -> Result<NonZeroU8, Error> {
    // The colon's index is kept as a `NonZeroU8`; one beyond 255 used to wrap to a wrong index, and the
    // slice below then split a multi-byte character and panicked (RUSTSEC-2026-0589).
    let colon_idx = u8::try_from(s.find(':').ok_or(Error::MissingColon)?)
        .map_err(|_| Error::MaximumLengthExceeded)
        .and_then(|idx| NonZeroU8::new(idx).ok_or(Error::MissingColon))?;

    K::validate(&s[colon_idx.get() as usize + 1..])?;

    Ok(colon_idx)
}

#[cfg(test)]
mod nobilis_tests {
    use crate::{Error, KeyName};

    struct AnyName(String);
    impl AsRef<str> for AnyName {
        fn as_ref(&self) -> &str {
            &self.0
        }
    }
    impl KeyName for AnyName {
        fn validate(_: &str) -> Result<(), Error> {
            Ok(())
        }
    }

    #[test]
    fn a_colon_past_255_is_refused_not_wrapped() {
        // 'é' is two bytes: the wrapped index used to land inside one, and slicing there panicked.
        let long = format!("{}:name", "é".repeat(150));
        assert_eq!(super::validate::<AnyName>(&long), Err(Error::MaximumLengthExceeded));
    }

    #[test]
    fn a_short_key_id_still_validates() {
        assert_eq!(super::validate::<AnyName>("ed25519:abc").unwrap().get(), 7);
        assert_eq!(super::validate::<AnyName>(":abc"), Err(Error::MissingColon));
        assert_eq!(super::validate::<AnyName>("abc"), Err(Error::MissingColon));
    }
}
