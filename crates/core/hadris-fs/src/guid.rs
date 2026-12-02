use core::fmt;
use core::str::FromStr;
use uuid::Uuid;

/// A 128-bit GUID in the mixed-endian byte order GPT and exFAT store.
///
/// The first three groups of the text form are little-endian on disk, the
/// last two big-endian. [`Display`](fmt::Display) prints the lowercase text
/// form, and [`FromStr`] parses it in either case, with or without braces.
/// `hadris-part` re-exports it as `hadris_part::Guid` and `hadris-fat` as
/// `hadris_fat::exfat::Guid`.
///
/// ```rust
/// use hadris_fs::Guid;
///
/// let esp: Guid = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B".parse().unwrap();
/// let fields = Guid::from_fields(
///     0xC12A_7328,
///     0xF81F,
///     0x11D2,
///     [0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B],
/// );
/// assert_eq!(esp, fields);
/// assert_eq!(esp.to_bytes()[..4], [0x28, 0x73, 0x2A, 0xC1]);
/// assert_eq!(esp.to_string(), "c12a7328-f81f-11d2-ba4b-00a0c93ec93b");
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Guid([u8; 16]);

impl Guid {
    /// The all-zero GUID, the type of an unused GPT entry.
    pub const NIL: Self = Self([0; 16]);

    /// A GUID from its 16 on-disk bytes.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The 16 on-disk bytes.
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }

    /// A GUID from the five groups of its text form, as numbers.
    pub const fn from_fields(time_low: u32, time_mid: u16, time_hi: u16, rest: [u8; 8]) -> Self {
        Self(Uuid::from_fields(time_low, time_mid, time_hi, &rest).to_bytes_le())
    }

    /// Whether every byte is zero.
    pub const fn is_nil(self) -> bool {
        Uuid::from_bytes(self.0).is_nil()
    }

    /// Parses the 36-character text form `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`
    /// in a `const` context, returning `None` when it is malformed.
    ///
    /// ```rust
    /// use hadris_fs::Guid;
    ///
    /// const LINUX: Guid = match Guid::parse_const("0FC63DAF-8483-4772-8E79-3D69D8477DE4") {
    ///     Some(guid) => guid,
    ///     None => panic!("bad GUID"),
    /// };
    /// assert_eq!(LINUX.to_string(), "0fc63daf-8483-4772-8e79-3d69d8477de4");
    /// ```
    pub const fn parse_const(text: &str) -> Option<Self> {
        let s = text.as_bytes();
        if s.len() != 36 || s[8] != b'-' || s[13] != b'-' || s[18] != b'-' || s[23] != b'-' {
            return None;
        }
        match Uuid::try_parse(text) {
            Ok(uuid) => Some(Self(uuid.to_bytes_le())),
            Err(_) => None,
        }
    }

    /// A random version 4 GUID from the operating system's random generator.
    ///
    /// Constructors that require a GUID take one from the caller.
    ///
    /// # Panics
    ///
    /// Panics if the operating system cannot provide random bytes.
    #[cfg(feature = "std")]
    pub fn random() -> Self {
        Self(Uuid::new_v4().to_bytes_le())
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&Uuid::from_bytes_le(self.0).hyphenated(), f)
    }
}

impl fmt::Debug for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Guid({self})")
    }
}

/// The text given to [`Guid::from_str`] is not a GUID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuidParseError;

impl fmt::Display for GuidParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid GUID text")
    }
}

impl core::error::Error for GuidParseError {}

impl FromStr for Guid {
    type Err = GuidParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let inner = text
            .strip_prefix('{')
            .and_then(|rest| rest.strip_suffix('}'))
            .unwrap_or(text);
        Self::parse_const(inner).ok_or(GuidParseError)
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;

    use super::*;
    use alloc::string::ToString;

    #[test]
    fn text_form_round_trips() {
        let text = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
        let guid: Guid = text.parse().unwrap();
        assert_eq!(
            guid.to_bytes(),
            [
                0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E,
                0xC9, 0x3B
            ]
        );
        assert_eq!(guid.to_string(), text);
        assert_eq!(
            Guid::from_fields(
                0xC12A_7328,
                0xF81F,
                0x11D2,
                [0xBA, 0x4B, 0, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B]
            ),
            guid
        );
        assert_eq!("{C12A7328-F81F-11D2-BA4B-00A0C93EC93B}".parse(), Ok(guid));
    }

    #[test]
    fn malformed_text_is_rejected() {
        for bad in [
            "",
            "c12a7328f81f11d2ba4b00a0c93ec93b",
            "c12a7328-f81f-11d2-ba4b-00a0c93ec93",
            "c12a7328-f81f-11d2-ba4b-00a0c93ec93g",
            "c12a7328+f81f-11d2-ba4b-00a0c93ec93b",
            "{c12a7328-f81f-11d2-ba4b-00a0c93ec93b",
            "é12a7328-f81f-11d2-ba4b-00a0c93ec93",
        ] {
            assert_eq!(bad.parse::<Guid>(), Err(GuidParseError), "{bad}");
        }
    }

    #[cfg(feature = "std")]
    #[cfg_attr(miri, ignore = "Miri isolation has no clock or entropy")]
    #[test]
    fn random_guids_differ() {
        let a = Guid::random();
        assert_ne!(a, Guid::random());
        assert_eq!(a.to_bytes()[7] >> 4, 4);
    }
}
