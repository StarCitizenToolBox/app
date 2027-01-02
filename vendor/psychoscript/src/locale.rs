//! Locale-sensitive formatting and collation, the host's `Intl` in the reference: a [`LocaleProvider`] formats dates
//! (`Date.prototype.toLocaleString`, `toLocaleDateString`, `toLocaleTimeString`) and numbers (`Number` and
//! `BigInt.prototype.toLocaleString`) and compares strings (`String.prototype.localeCompare`).
//!
//! A runtime uses [`IcuLocale`] with the `locale` feature and [`FallbackLocale`] without it, unless the host sets its
//! own with [`Runtime::locale`](crate::Runtime::locale).

use std::cmp::Ordering;
use std::sync::Arc;

use crate::HostString;

/// What the locale-sensitive built-ins format and compare with: the reference's host `Intl.DateTimeFormat`,
/// `Intl.NumberFormat` and `Intl.Collator`.
///
/// PsychoScript reads the locale list and the options, validates them and throws their errors itself, in the
/// reference's order, whatever the provider: a provider is only called with well-formed locale tags and resolved,
/// valid options. It fails only for what it alone can know, such as an unknown time zone or an option it can't
/// honour: an `Err` is thrown as a `RangeError` with its message. It is the host's configuration, as its globals are:
/// a run resumed from a saved state uses the resuming runtime's provider.
///
/// Without the `locale` feature and without a provider of the host's, the built-ins ignore the locales and options and
/// don't read them (see [`FallbackLocale`]); with one, they read and validate them as with the feature.
pub trait LocaleProvider: Send + Sync {
    /// Formats a valid Date, `time` milliseconds since the epoch (an integer), for `toLocaleString`,
    /// `toLocaleDateString` or `toLocaleTimeString` (`options.kind`). `locales` are the requested tags, in order; empty
    /// for the default locale. An invalid Date reads `"Invalid Date"` without a call.
    fn format_date(
        &self,
        time: f64,
        locales: &[String],
        options: &DateOptions,
    ) -> Result<String, String>;

    /// Formats a Number or a BigInt for `toLocaleString`, in the decimal style.
    fn format_number(
        &self,
        number: &Numeric,
        locales: &[String],
        options: &NumberOptions,
    ) -> Result<String, String>;

    /// Compares two strings for `localeCompare`. `options` is `None` when the call passed neither locales nor
    /// options (then `locales` is empty).
    fn compare(
        &self,
        a: &HostString,
        b: &HostString,
        locales: &[String],
        options: Option<&CollatorOptions>,
    ) -> Result<Ordering, String>;
}

/// Which `toLocale*String` method formats a Date.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DateKind {
    /// `toLocaleString`.
    #[default]
    DateTime,
    /// `toLocaleDateString`.
    Date,
    /// `toLocaleTimeString`.
    Time,
}

/// The `Intl.DateTimeFormat` options of a `toLocale*String` call, resolved: either `date_style` and `time_style`, or
/// the fields, with the method's defaults filled in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DateOptions {
    pub kind: DateKind,
    /// As given; an unknown calendar is ignored.
    pub calendar: Option<String>,
    pub hour12: Option<bool>,
    /// `None` when `hour12` is given, which wins.
    pub hour_cycle: Option<HourCycle>,
    /// A time zone's name, as given; `None` for the host's own zone. The default providers check it against their zone
    /// data before the call; a host's provider checks it itself.
    pub time_zone: Option<String>,
    pub date_style: Option<Style>,
    pub time_style: Option<Style>,
    pub weekday: Option<Width>,
    pub era: Option<Width>,
    pub year: Option<Digits>,
    pub month: Option<Month>,
    pub day: Option<Digits>,
    pub day_period: Option<Width>,
    pub hour: Option<Digits>,
    pub minute: Option<Digits>,
    pub second: Option<Digits>,
    /// 1 to 3.
    pub fractional_second_digits: Option<u8>,
    pub time_zone_name: Option<TimeZoneName>,
}

/// `hourCycle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HourCycle {
    H11,
    H12,
    H23,
    H24,
}

/// `dateStyle` and `timeStyle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Full,
    Long,
    Medium,
    Short,
}

/// `weekday`, `era` and `dayPeriod`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Width {
    Narrow,
    Short,
    Long,
}

/// `year`, `day`, `hour`, `minute` and `second`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Digits {
    Numeric,
    TwoDigit,
}

/// `month`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Month {
    Numeric,
    TwoDigit,
    Narrow,
    Short,
    Long,
}

/// `timeZoneName`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeZoneName {
    Short,
    Long,
    ShortOffset,
    LongOffset,
    ShortGeneric,
    LongGeneric,
}

/// The number a `toLocaleString` call formats.
#[derive(Clone, Debug, PartialEq)]
pub enum Numeric {
    Number(f64),
    /// A BigInt's decimal digits, with `-` when negative.
    BigInt(String),
}

/// The `Intl.NumberFormat` options of a `toLocaleString` call, resolved for the decimal style in standard notation
/// (the others are refused before a call).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumberOptions {
    /// Well formed; one with no data is the locale's own.
    pub numbering_system: Option<String>,
    pub minimum_integer_digits: u8,
    pub minimum_fraction_digits: u8,
    pub maximum_fraction_digits: u8,
    pub minimum_significant_digits: u8,
    pub maximum_significant_digits: u8,
    /// How the digit options round: `roundingPriority`, and whether significant digits were given.
    pub rounding_type: RoundingType,
    pub rounding_increment: u16,
    pub rounding_mode: RoundingMode,
    /// `trailingZeroDisplay: "stripIfInteger"`.
    pub strip_if_integer: bool,
    pub use_grouping: Grouping,
    pub sign_display: SignDisplay,
}

/// ECMA-402's `[[RoundingType]]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundingType {
    FractionDigits,
    SignificantDigits,
    MorePrecision,
    LessPrecision,
}

/// `roundingMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundingMode {
    Ceil,
    Floor,
    Expand,
    Trunc,
    HalfCeil,
    HalfFloor,
    HalfExpand,
    HalfTrunc,
    HalfEven,
}

/// `useGrouping`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grouping {
    Auto,
    Always,
    Min2,
    Never,
}

/// `signDisplay`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignDisplay {
    Auto,
    Never,
    Always,
    ExceptZero,
    Negative,
}

/// The `Intl.Collator` options of a `localeCompare` call, resolved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CollatorOptions {
    pub usage: Usage,
    /// Well formed.
    pub collation: Option<String>,
    pub numeric: Option<bool>,
    pub case_first: Option<CaseFirst>,
    pub sensitivity: Option<Sensitivity>,
    pub ignore_punctuation: bool,
}

/// `usage`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Usage {
    #[default]
    Sort,
    Search,
}

/// `caseFirst`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseFirst {
    Upper,
    Lower,
    False,
}

/// `sensitivity`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sensitivity {
    Base,
    Accent,
    Case,
    Variant,
}

/// The provider without locale data, the default without the `locale` feature: a Date in UTC ISO-8601
/// (`toLocaleString` as `toISOString`, `toLocaleDateString` its date, `toLocaleTimeString` its time), a number as
/// `toString`, and strings by their NFC forms' UTF-16 code units. It ignores the locales and options.
#[derive(Clone, Copy, Debug, Default)]
pub struct FallbackLocale;

impl LocaleProvider for FallbackLocale {
    fn format_date(
        &self,
        time: f64,
        _: &[String],
        options: &DateOptions,
    ) -> Result<String, String> {
        Ok(crate::builtins::date::locale_fallback(time, options.kind))
    }

    fn format_number(
        &self,
        number: &Numeric,
        _: &[String],
        _: &NumberOptions,
    ) -> Result<String, String> {
        Ok(crate::builtins::number_locale::fallback(number))
    }

    fn compare(
        &self,
        a: &HostString,
        b: &HostString,
        _: &[String],
        _: Option<&CollatorOptions>,
    ) -> Result<Ordering, String> {
        Ok(crate::builtins::string::nfc_order(
            &a.to_run_text(),
            &b.to_run_text(),
        ))
    }
}

/// The provider with ICU4X's compiled CLDR data, the default with the `locale` feature: the reference host's ICU4C
/// output, apart from the differences `rust/README.md` lists.
#[cfg(feature = "locale")]
#[derive(Clone, Copy, Debug, Default)]
pub struct IcuLocale;

#[cfg(feature = "locale")]
impl LocaleProvider for IcuLocale {
    fn format_date(
        &self,
        time: f64,
        locales: &[String],
        options: &DateOptions,
    ) -> Result<String, String> {
        crate::builtins::date_locale::format(time, locales, options)
    }

    fn format_number(
        &self,
        number: &Numeric,
        locales: &[String],
        options: &NumberOptions,
    ) -> Result<String, String> {
        crate::builtins::number_locale::format(number, locales, options)
    }

    fn compare(
        &self,
        a: &HostString,
        b: &HostString,
        locales: &[String],
        options: Option<&CollatorOptions>,
    ) -> Result<Ordering, String> {
        use crate::strings::{StrRef, has_mark, units_of};
        let (ta, tb) = (a.to_run_text(), b.to_run_text());
        let (ua, ub) = (units_of(&ta), units_of(&tb));
        fn view<'a>(text: &'a str, units: &'a [u16]) -> StrRef<'a> {
            StrRef {
                s: text,
                ascii: text.is_ascii(),
                units: has_mark(text).then_some(units),
            }
        }
        Ok(crate::builtins::string::collate(
            view(&ta, &ua),
            view(&tb, &ub),
            locales,
            options,
        ))
    }
}

/// The provider a run uses: the host's, else the built-in default. `None` without the `locale` feature when the host
/// set none: the built-ins then ignore the locales and options without reading them.
pub(crate) fn provider(host: &Option<Arc<dyn LocaleProvider>>) -> Option<Arc<dyn LocaleProvider>> {
    #[cfg(feature = "locale")]
    {
        static ICU: std::sync::LazyLock<Arc<dyn LocaleProvider>> =
            std::sync::LazyLock::new(|| Arc::new(IcuLocale));
        Some(host.clone().unwrap_or_else(|| ICU.clone()))
    }
    #[cfg(not(feature = "locale"))]
    host.clone()
}
