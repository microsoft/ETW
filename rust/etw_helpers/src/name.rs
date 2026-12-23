use crate::error::{E_INVALID_PARAMETER, Error};

/// Size of the session and file name buffers passed to ETW, in UTF-16 code units, including the
/// nul terminator.
pub(crate) const NAME_LEN: usize = 1024;

/// Encodes a session or file name as nul-terminated UTF-16.
///
/// Fails with `ERROR_INVALID_PARAMETER` if `name` doesn't fit, or contains a nul character, which
/// would otherwise silently truncate it to a different name.
pub(crate) fn encode_name(name: &str) -> Result<[u16; NAME_LEN], Error> {
    let mut encoded = [0; NAME_LEN];
    for (i, c) in name.encode_utf16().enumerate() {
        // The last element is reserved for the nul terminator.
        if c == 0 || i >= NAME_LEN - 1 {
            return Err(Error::from_hresult(E_INVALID_PARAMETER));
        }
        encoded[i] = c;
    }
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_names_that_are_too_long_or_contain_nul() {
        let longest = "a".repeat(NAME_LEN - 1);
        let encoded = encode_name(&longest).unwrap();
        assert_eq!(encoded[NAME_LEN - 2..], [u16::from(b'a'), 0]);

        for name in ["a".repeat(NAME_LEN), "a.etl\0.bogus".into(), "a\0".into()] {
            assert_eq!(encode_name(&name).unwrap_err().code(), E_INVALID_PARAMETER);
        }
    }
}
