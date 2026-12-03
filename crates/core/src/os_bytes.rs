//! The exact bytes of an OS string, and back (doc "Tree names").
//!
//! On Unix a name is a byte string already: it is kept untouched. On Windows
//! a name is a sequence of UTF-16 units that need not be valid UTF-16 — an
//! unpaired surrogate is a legal NTFS name. It is held as its WTF-8 encoding:
//! UTF-8 for every valid name (so the bytes, and the text shown, are the
//! ordinary ones), and the three-byte form of the surrogate for an unpaired
//! one, which is not UTF-8 and so shows escaped (`%ED%A0%80`). The encoding is
//! a bijection on the units, so two names Windows tells apart stay two names
//! and each opens its own file — the lossy text would merge them into U+FFFD.

use std::ffi::{OsStr, OsString};

/// The exact bytes of `s`: its own on Unix, its WTF-8 encoding on Windows.
pub fn to_bytes(s: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        wtf8_from_wide(&s.encode_wide().collect::<Vec<_>>())
    }
    #[cfg(not(any(unix, windows)))]
    {
        s.to_string_lossy().into_owned().into_bytes()
    }
}

/// The OS string `bytes` are — the inverse of [`to_bytes`].
///
/// On Windows, bytes that are no WTF-8 (a latin-1 name from a Linux side) name
/// nothing Windows can hold: they are taken at their displayed text, which
/// may name another file. Refusing them is left to the callers (doc
/// "Tree names"; `roadmap.org`, names Windows refuses).
pub fn from_bytes(bytes: &[u8]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(bytes.to_vec())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        match wide_from_wtf8(bytes) {
            Some(wide) => OsString::from_wide(&wide),
            None => OsString::from(
                crate::metarecord::TreePath::from_bytes(bytes.to_vec()).display().into_owned(),
            ),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        OsString::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// The WTF-8 encoding of UTF-16 units: a valid pair is one four-byte
/// sequence, an unpaired surrogate its own three-byte one.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn wtf8_from_wide(units: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(units.len());
    let mut buf = [0u8; 4];
    for decoded in char::decode_utf16(units.iter().copied()) {
        match decoded {
            Ok(c) => out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes()),
            Err(e) => {
                let u = e.unpaired_surrogate();
                out.extend_from_slice(&[
                    0xE0 | (u >> 12) as u8,
                    0x80 | ((u >> 6) & 0x3F) as u8,
                    0x80 | (u & 0x3F) as u8,
                ]);
            }
        }
    }
    out
}

/// The UTF-16 units WTF-8 `bytes` encode, or `None` when they are not WTF-8:
/// malformed UTF-8, or a surrogate pair written as two three-byte sequences
/// (that is CESU-8; WTF-8 writes the pair's character), which would give a
/// second spelling of one name.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn wide_from_wtf8(bytes: &[u8]) -> Option<Vec<u16>> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                out.extend(text.encode_utf16());
                break;
            }
            Err(e) => {
                let (valid, tail) = rest.split_at(e.valid_up_to());
                out.extend(std::str::from_utf8(valid).ok()?.encode_utf16());
                // The only thing WTF-8 adds to UTF-8: ED A0..BF xx, a surrogate.
                let [0xED, b1 @ 0xA0..=0xBF, b2 @ 0x80..=0xBF, ..] = *tail else {
                    return None;
                };
                let unit = 0xD000 | (u16::from(b1 & 0x3F) << 6) | u16::from(b2 & 0x3F);
                // Valid UTF-8 never ends on a high surrogate: one before
                // this low one came from its own sequence, and the two are
                // a pair spelled as CESU-8.
                let after_high = out.last().is_some_and(|u| (0xD800..0xDC00).contains(u));
                if after_high && (0xDC00..0xE000).contains(&unit) {
                    return None;
                }
                out.push(unit);
                rest = &tail[3..];
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    /// A valid name is its UTF-8, so a name shows as it always did.
    #[test]
    fn a_valid_name_is_its_utf8() {
        for name in ["", "song.mp3", "vidéo.mp4", "100%.txt", "🎵 track"] {
            assert_eq!(wtf8_from_wide(&wide(name)), name.as_bytes());
            assert_eq!(wide_from_wtf8(name.as_bytes()), Some(wide(name)));
        }
    }

    /// An unpaired surrogate keeps its own bytes, so two such names differ
    /// and each comes back — the lossy text would make both "\u{FFFD}".
    #[test]
    fn an_unpaired_surrogate_round_trips_and_stays_distinct() {
        let high = [0x61, 0xD800, 0x62];
        let low = [0x61, 0xDC00, 0x62];
        let lone_end = [0x61, 0xDBFF];
        assert_eq!(wtf8_from_wide(&high), b"a\xED\xA0\x80b");
        assert_eq!(wtf8_from_wide(&low), b"a\xED\xB0\x80b");
        assert_ne!(wtf8_from_wide(&high), wtf8_from_wide(&low));
        for units in [&high[..], &low[..], &lone_end[..], &[0xDC00, 0xD800][..]] {
            let bytes = wtf8_from_wide(units);
            assert!(std::str::from_utf8(&bytes).is_err(), "shown escaped, never as text");
            assert_eq!(wide_from_wtf8(&bytes).as_deref(), Some(units));
        }
    }

    /// Bytes no Windows name has: malformed UTF-8 (a latin-1 name from Linux),
    /// and a valid pair spelled as two surrogates — a second spelling of 🎵.
    #[test]
    fn bytes_that_are_not_wtf8_name_nothing() {
        assert_eq!(wide_from_wtf8(b"caf\xE9.mp4"), None);
        assert_eq!(wide_from_wtf8(b"\xED\xA0"), None, "a truncated surrogate");
        assert_eq!(wide_from_wtf8(b"\xED\xA0\xBC\xED\xBE\xB5"), None, "CESU-8 of U+1F3B5");
        // A low surrogate after a valid pair is unpaired, and fine.
        let units = [0xD83C, 0xDFB5, 0xDC00];
        assert_eq!(wide_from_wtf8(&wtf8_from_wide(&units)).as_deref(), Some(&units[..]));
    }

    /// The platform's own strings round-trip through their bytes.
    #[test]
    fn an_os_string_round_trips_through_its_bytes() {
        for name in ["song.mp3", "vidéo.mp4"] {
            let os = OsStr::new(name);
            assert_eq!(to_bytes(os), name.as_bytes());
            assert_eq!(from_bytes(&to_bytes(os)), os);
        }
    }

    /// On Windows a name with an unpaired surrogate is its WTF-8 bytes, and
    /// opens its own file.
    #[cfg(windows)]
    #[test]
    fn a_windows_name_that_is_not_utf16_opens_its_own_file() {
        use std::os::windows::ffi::OsStringExt;
        let dir = std::env::temp_dir()
            .join("metafolder-tests")
            .join(format!("mf-os-bytes-{}", uuid::Uuid::new_v4().as_simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let odd = OsString::from_wide(&[0x61, 0xD800]);
        let other = OsString::from_wide(&[0x61, 0xDC00]);
        std::fs::write(dir.join(&odd), b"high").unwrap();
        std::fs::write(dir.join(&other), b"low").unwrap();
        let bytes = to_bytes(&odd);
        assert_eq!(bytes, b"a\xED\xA0\x80");
        let back = dir.join(from_bytes(&bytes));
        assert_eq!(std::fs::read(back).unwrap(), b"high");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
