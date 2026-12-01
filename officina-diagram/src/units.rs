//! Visio internal units (inches for lengths, radians for angles) ↔ display units,
//! with strict `NaN`/`Inf` rejection (docs/spec/officina-diagram.md §4.3, §5.3).

use std::f64::consts::PI;

/// Points per inch (typographic / PDF).
pub const PT_PER_IN: f64 = 72.0;
/// Millimeters per inch (exact international inch).
pub const MM_PER_IN: f64 = 25.4;

/// Visio / ShapeSheet display unit tag (`U` attribute).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Unit {
    #[default]
    In = 0,
    Ft = 1,
    Yd = 2,
    Mi = 3,
    Mm = 4,
    Cm = 5,
    M = 6,
    Km = 7,
    Pt = 8,
    Pica = 9,
    Deg = 10,
    Rad = 11,
    Pct = 12,
    /// Drawing unit (`DL` — page length unit, stored in inches internally).
    Dl = 13,
    Num = 14,
    Str = 15,
    Bool = 16,
    Date = 17,
    Duration = 18,
    Currency = 19,
}

impl Unit {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::In,
            1 => Self::Ft,
            2 => Self::Yd,
            3 => Self::Mi,
            4 => Self::Mm,
            5 => Self::Cm,
            6 => Self::M,
            7 => Self::Km,
            8 => Self::Pt,
            9 => Self::Pica,
            10 => Self::Deg,
            11 => Self::Rad,
            12 => Self::Pct,
            13 => Self::Dl,
            14 => Self::Num,
            15 => Self::Str,
            16 => Self::Bool,
            17 => Self::Date,
            18 => Self::Duration,
            19 => Self::Currency,
            _ => return None,
        })
    }

    /// Parses a `[MS-VSDX]` `U` attribute or formula unit suffix (case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "IN" | "IN." | "INCH" | "INCHES" | "\"" => Some(Self::In),
            "FT" | "FT." | "FEET" | "FOOT" | "'" => Some(Self::Ft),
            "YD" | "YDS" | "YARD" | "YARDS" => Some(Self::Yd),
            "MI" | "MILE" | "MILES" => Some(Self::Mi),
            "MM" => Some(Self::Mm),
            "CM" => Some(Self::Cm),
            "M" | "METER" | "METERS" => Some(Self::M),
            "KM" => Some(Self::Km),
            "PT" | "PTS" | "POINT" | "POINTS" => Some(Self::Pt),
            "P" | "PICA" | "PICAS" => Some(Self::Pica),
            "DEG" | "DEGREES" | "°" => Some(Self::Deg),
            "RAD" | "RADIANS" => Some(Self::Rad),
            "%" | "PCT" | "PERCENT" => Some(Self::Pct),
            "DL" => Some(Self::Dl),
            "NUM" | "" => Some(Self::Num),
            "STR" => Some(Self::Str),
            "BOOL" => Some(Self::Bool),
            "DATE" => Some(Self::Date),
            "ED" | "EH" | "EM" | "ES" | "EW" | "DUR" => Some(Self::Duration),
            "CY" | "CURRENCY" => Some(Self::Currency),
            _ => None,
        }
    }

    /// Canonical `[MS-VSDX]` `U` attribute string.
    pub const fn as_vsdx(self) -> &'static str {
        match self {
            Self::In => "IN",
            Self::Ft => "FT",
            Self::Yd => "YD",
            Self::Mi => "MI",
            Self::Mm => "MM",
            Self::Cm => "CM",
            Self::M => "M",
            Self::Km => "KM",
            Self::Pt => "PT",
            Self::Pica => "P",
            Self::Deg => "DEG",
            Self::Rad => "RAD",
            Self::Pct => "PCT",
            Self::Dl => "DL",
            Self::Num => "NUM",
            Self::Str => "STR",
            Self::Bool => "BOOL",
            Self::Date => "DATE",
            Self::Duration => "ES",
            Self::Currency => "CY",
        }
    }

    /// Factor multiplying a value in `self` to Visio's internal unit (inches for
    /// lengths, radians for angles, fraction for percent, 1.0 for unitless).
    pub const fn to_internal_factor(self) -> f64 {
        match self {
            Self::In | Self::Dl => 1.0,
            Self::Ft => 12.0,
            Self::Yd => 36.0,
            Self::Mi => 63_360.0,
            Self::Mm => 1.0 / MM_PER_IN,
            Self::Cm => 10.0 / MM_PER_IN,
            Self::M => 1000.0 / MM_PER_IN,
            Self::Km => 1_000_000.0 / MM_PER_IN,
            Self::Pt => 1.0 / PT_PER_IN,
            Self::Pica => 12.0 / PT_PER_IN,
            Self::Deg => PI / 180.0,
            Self::Rad => 1.0,
            Self::Pct => 0.01,
            Self::Num | Self::Str | Self::Bool | Self::Date | Self::Duration | Self::Currency => 1.0,
        }
    }
}

/// Rejects `NaN` and `±Inf`.
#[inline]
pub fn finite(v: f64) -> Option<f64> {
    v.is_finite().then_some(v)
}

/// Converts a display value in `unit` to Visio internal units (inches/radians).
pub fn to_internal(val: f64, unit: Unit) -> Option<f64> {
    finite(val * unit.to_internal_factor())
}

/// Converts a value from Visio internal units into display `unit`.
pub fn from_internal(internal: f64, unit: Unit) -> Option<f64> {
    let f = unit.to_internal_factor();
    if f == 0.0 {
        return None;
    }
    finite(internal / f)
}

/// Parses a numeric literal with an optional unit suffix (e.g. `"25.4 mm"`, `"90 deg"`, `"50%"`).
pub fn parse_quantity(s: &str) -> Option<(f64, Unit)> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    if matches!(bytes.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    let mut saw_digit = false;
    while matches!(bytes.get(i), Some(b'0'..=b'9')) {
        saw_digit = true;
        i += 1;
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        while matches!(bytes.get(i), Some(b'0'..=b'9')) {
            saw_digit = true;
            i += 1;
        }
    }
    if !saw_digit {
        return None;
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let save = i;
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exp_start = i;
        while matches!(bytes.get(i), Some(b'0'..=b'9')) {
            i += 1;
        }
        if i == exp_start {
            i = save;
        }
    }
    let num: f64 = s[..i].parse().ok()?;
    let num = finite(num)?;
    let rest = s[i..].trim();
    let unit = if rest.is_empty() { Unit::Num } else { Unit::parse(rest)? };
    Some((num, unit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_conversions_and_finiteness() {
        assert!((to_internal(25.4, Unit::Mm).unwrap() - 1.0).abs() < 1e-12);
        assert!((to_internal(72.0, Unit::Pt).unwrap() - 1.0).abs() < 1e-12);
        assert!((to_internal(180.0, Unit::Deg).unwrap() - PI).abs() < 1e-12);
        assert!((from_internal(1.0, Unit::Cm).unwrap() - 2.54).abs() < 1e-12);
        assert_eq!(to_internal(f64::NAN, Unit::In), None);
        assert_eq!(to_internal(f64::INFINITY, Unit::Mm), None);
        assert_eq!(parse_quantity("12.5 pt"), Some((12.5, Unit::Pt)));
        assert_eq!(parse_quantity("-45 deg"), Some((-45.0, Unit::Deg)));
        assert_eq!(parse_quantity("50%"), Some((50.0, Unit::Pct)));
        assert_eq!(parse_quantity("1e-2 m"), Some((0.01, Unit::M)));
        assert_eq!(parse_quantity("NaN"), None);
    }
}
