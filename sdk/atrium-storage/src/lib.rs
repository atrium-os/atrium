//! Whether this app's data is encrypted on the device (mail.md §6.4a A2).
//!
//! portcullisd asks the kernel about the app's data folder before the app
//! starts, refuses the launch when it is plain and plain is not allowed,
//! and passes the answer as `ATRIUM_APP_DATA`. This is for what the app
//! shows and what it agrees to keep: the enforcement is portcullisd's, so an
//! app reading a wrong value only misleads itself.

/// What the kernel said about this app's data folder at launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppData {
    /// In the person's (or persona's) key group, with the group open.
    Sealed,
    /// Plain, which portcullisd allowed: a machine without Tessera key
    /// groups that opts out, or Personal's one login while its folders move
    /// into their group.
    Plain,
    /// No answer: not launched by portcullisd (a host build, a test), or a
    /// jail with no persistent app data. Treat as plain for anything that
    /// must be sealed.
    Unknown,
}

/// The variable portcullisd sets.
pub const VAR: &str = "ATRIUM_APP_DATA";

impl AppData {
    /// Zero-allocation byte parser for `ATRIUM_APP_DATA`; anything unknown fails closed to `Unknown`.
    pub(crate) fn parse_bytes(value: Option<&[u8]>) -> Self {
        match value {
            Some(b"sealed") => AppData::Sealed,
            Some(b"plain") => AppData::Plain,
            _ => AppData::Unknown,
        }
    }

    /// Parse the variable's value; anything else is `Unknown`.
    pub fn parse(value: Option<&str>) -> Self {
        Self::parse_bytes(value.map(str::as_bytes))
    }

    pub(crate) fn is_sealed(self) -> bool {
        matches!(self, AppData::Sealed)
    }

    /// Strict fail-closed check for data requiring hardware-sealed storage.
    pub(crate) fn require_sealed(self) -> Result<(), AppData> {
        if self.is_sealed() {
            Ok(())
        } else {
            Err(self)
        }
    }

    pub fn sealed(self) -> bool {
        self.is_sealed()
    }
}

/// This process's answer, from its environment.
pub fn app_data() -> AppData {
    AppData::parse(std::env::var(VAR).ok().as_deref())
}

#[cfg(test)]
mod tests {
    use super::AppData;

    #[test]
    fn only_the_two_known_values_count() {
        assert_eq!(AppData::parse(Some("sealed")), AppData::Sealed);
        assert_eq!(AppData::parse(Some("plain")), AppData::Plain);
        for other in [None, Some(""), Some("Sealed"), Some("sealed ")] {
            assert_eq!(AppData::parse(other), AppData::Unknown);
        }
        assert!(AppData::Sealed.sealed() && !AppData::Unknown.sealed());
    }
}

#[cfg(test)]
mod w17_tests {
    use super::AppData;

    #[test]
    fn bytes_and_fail_closed_sealed_policy() {
        assert_eq!(AppData::parse_bytes(Some(b"sealed")), AppData::Sealed);
        assert_eq!(AppData::parse_bytes(Some(b"plain")), AppData::Plain);
        assert_eq!(AppData::parse_bytes(Some(b"sealed\0")), AppData::Unknown);
        assert_eq!(AppData::parse_bytes(Some(&[0xff; 8])), AppData::Unknown);
        assert!(AppData::Sealed.require_sealed().is_ok());
        assert_eq!(AppData::Plain.require_sealed(), Err(AppData::Plain));
        assert_eq!(AppData::Unknown.require_sealed(), Err(AppData::Unknown));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::AppData;

    #[kani::proof]
    fn prove_parse_bytes_only_exact_tokens_seal() {
        let len: usize = kani::any();
        let buf: [u8; 8] = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];
        let parsed = AppData::parse_bytes(Some(slice));
        if parsed.is_sealed() {
            assert_eq!(slice, b"sealed");
        }
        if parsed == AppData::Plain {
            assert_eq!(slice, b"plain");
        }
    }

    #[kani::proof]
    fn prove_none_always_fails_closed() {
        let parsed = AppData::parse_bytes(None);
        assert_eq!(parsed, AppData::Unknown);
        assert!(!parsed.sealed());
        assert_eq!(parsed.require_sealed(), Err(AppData::Unknown));
    }

    #[kani::proof]
    fn prove_require_sealed_iff_sealed() {
        let idx: u8 = kani::any();
        let st = match idx % 3 {
            0 => AppData::Sealed,
            1 => AppData::Plain,
            _ => AppData::Unknown,
        };
        assert_eq!(st.require_sealed().is_ok(), st == AppData::Sealed);
    }
}
