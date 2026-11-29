//! The `VICTORY_*` on/off switches (`VICTORY_D3D12_DEBUG=1` and its siblings).

use std::ffi::OsStr;

/// Whether a switch's value turns it on: it is set, and (after trimming ASCII
/// whitespace) is neither empty nor `0`.
///
/// A switch used to be on whenever its variable existed, so `VICTORY_D3D12_WARP=0` (typed to switch it off, or left
/// over from comparing two runs) still selected the software adapter. Trimming ASCII whitespace and treating empty
/// values as off prevents accidental trailing spaces or cleared variables from turning switches on.
fn value_is_on(value: Option<&OsStr>) -> bool {
    value.is_some_and(|v| match v.to_str() {
        Some(s) => {
            let trimmed = s.trim_ascii();
            !trimmed.is_empty() && trimmed != "0"
        }
        None => !v.is_empty(),
    })
}

/// Whether a default-on switch (`toggled!`) is on: unset is on; when set,
/// ASCII-trimmed empty string or `0` turns it off.
#[cfg(any(windows, test))]
pub(crate) fn toggled_is_on(value: Option<&OsStr>) -> bool {
    match value {
        None => true,
        Some(v) => value_is_on(Some(v)),
    }
}

/// Whether the environment variable `name` switches something on.
pub(crate) fn on(name: &str) -> bool {
    value_is_on(std::env::var_os(name).as_deref())
}

/// A switch that is on unless its variable is `0` or empty (after trimming ASCII
/// whitespace), read once; with `VICTORY_AB` naming it (diagnostics builds,
/// `crate::ab`), on and off while the title runs.
#[cfg(windows)]
#[macro_export]
#[doc(hidden)]
macro_rules! toggled {
    ($name:literal) => {{
        #[cfg(any(feature = "diagnostics", feature = "ab"))]
        {
            static BIT: std::sync::OnceLock<Result<bool, u32>> = std::sync::OnceLock::new();
            match BIT.get_or_init(|| match $crate::ab::bit($name) {
                Some(bit) => Err(bit),
                None => Ok($crate::switch::toggled_is_on(std::env::var_os($name).as_deref())),
            }) {
                Ok(on) => *on,
                Err(bit) => $crate::ab::on(*bit),
            }
        }
        #[cfg(not(any(feature = "diagnostics", feature = "ab")))]
        {
            static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ON.get_or_init(|| $crate::switch::toggled_is_on(std::env::var_os($name).as_deref()))
        }
    }};
}

/// A switch that is off unless its variable is `1`, read once; with
/// `VICTORY_AB` naming it (diagnostics builds), on and off while the title
/// runs.
#[cfg(windows)]
#[macro_export]
#[doc(hidden)]
macro_rules! asked_for {
    ($name:literal) => {{
        static ASKED: std::sync::OnceLock<Result<bool, u32>> = std::sync::OnceLock::new();
        let asked = ASKED.get_or_init(|| {
            #[cfg(any(feature = "diagnostics", feature = "ab"))]
            if let Some(bit) = $crate::ab::bit($name) {
                return Err(bit);
            }
            Ok(std::env::var_os($name).is_some_and(|v| v == "1"))
        });
        match *asked {
            Ok(on) => on,
            #[cfg(any(feature = "diagnostics", feature = "ab"))]
            Err(bit) => $crate::ab::on(bit),
            #[cfg(not(any(feature = "diagnostics", feature = "ab")))]
            Err(_) => false,
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::{toggled_is_on, value_is_on};
    use std::ffi::OsStr;

    #[test]
    fn unset_is_off() {
        assert!(!value_is_on(None));
        assert!(toggled_is_on(None));
    }

    #[test]
    fn zero_and_empty_are_off() {
        for value in ["0", " 0", "0 ", "\t0\r\n", "", "   ", "\t\n"] {
            assert!(!value_is_on(Some(OsStr::new(value))), "{value:?}");
            assert!(!toggled_is_on(Some(OsStr::new(value))), "{value:?}");
        }
    }

    #[test]
    fn one_is_on() {
        assert!(value_is_on(Some(OsStr::new("1"))));
        assert!(value_is_on(Some(OsStr::new(" 1 "))));
        assert!(toggled_is_on(Some(OsStr::new("1"))));
    }

    #[test]
    fn other_non_empty_values_are_on() {
        for value in ["true", "yes", "2", "00", " true "] {
            assert!(value_is_on(Some(OsStr::new(value))), "{value:?}");
            assert!(toggled_is_on(Some(OsStr::new(value))), "{value:?}");
        }
    }
}
