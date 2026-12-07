//! Sizes in the configuration file.

use core::str::FromStr;

use serde::Deserialize;

/// A size written as a whole number and a unit, such as `500GiB` or `2TB`.
///
/// The units are `B`, the binary units `KiB` to `TiB` and the decimal units
/// `KB` to `TB`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct ConfigSize(u64);

impl From<ConfigSize> for u64 {
    fn from(size: ConfigSize) -> Self {
        size.0
    }
}

impl FromStr for ConfigSize {
    type Err = InvalidSize;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidSize {
            text: text.to_owned(),
        };
        let unit_start = text
            .find(|c: char| !c.is_ascii_digit())
            .ok_or_else(invalid)?;
        let (number, unit) = text.split_at(unit_start);
        let number: u64 = number.parse().map_err(|_invalid| invalid())?;
        let bytes_per_unit: u64 = match unit {
            "B" => 1,
            "KiB" => 1 << 10,
            "MiB" => 1 << 20,
            "GiB" => 1 << 30,
            "TiB" => 1 << 40,
            "KB" => 1_000,
            "MB" => 1_000_000,
            "GB" => 1_000_000_000,
            "TB" => 1_000_000_000_000,
            _ => return Err(invalid()),
        };
        let bytes = number.checked_mul(bytes_per_unit).ok_or_else(invalid)?;
        Ok(Self(bytes))
    }
}

impl TryFrom<String> for ConfigSize {
    type Error = InvalidSize;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

/// Text that isn't a size.
#[derive(Debug, thiserror::Error)]
#[error("invalid size {text:?}, expected a number and a unit such as B, MiB, GiB or GB")]
pub(crate) struct InvalidSize {
    /// The rejected text.
    text: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_units() {
        let cases = [
            ("100B", 100),
            ("4KiB", 4096),
            ("3MiB", 3 << 20),
            ("500GiB", 500 << 30),
            ("2TiB", 2 << 40),
            ("1KB", 1_000),
            ("750GB", 750_000_000_000),
            ("2TB", 2_000_000_000_000),
        ];
        for (text, bytes) in cases {
            let size: u64 = text.parse::<ConfigSize>().unwrap().into();
            assert_eq!(size, bytes, "{text}");
        }
    }

    #[test]
    fn rejects_invalid_text() {
        for text in [
            "",
            "100",
            "GiB",
            "1gib",
            "-1GiB",
            "1.5GiB",
            "1 GiB",
            "99999999999TiB",
        ] {
            assert!(text.parse::<ConfigSize>().is_err(), "{text:?} is invalid");
        }
    }
}
