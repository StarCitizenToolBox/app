//! Languages: what plugins bring in theirs, and the fallbacks between them.
//! Locales are written as BCP 47 tags (`zh-CN`, `en`).

use intl_pluralrules::{PluralCategory, PluralRuleType, PluralRules};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use unic_langid::LanguageIdentifier;

/// `zh_CN` as `zh-CN`.
pub fn tag(locale: &str) -> String {
    let locale = locale.split(['.', '@']).next().unwrap_or_default();
    locale.parse::<LanguageIdentifier>().map_or_else(|_| "en".into(), |parsed| parsed.to_string())
}

/// Where to look for a text, the best first; English is always the last.
pub fn chain(locale: &str) -> Vec<String> {
    let locale = tag(locale);
    let language = locale.split('-').next().unwrap_or_default().to_string();
    let mut chain = vec![locale.clone()];
    if language == "zh" {
        if ["Hant", "TW", "HK", "MO"].iter().any(|part| locale.split('-').any(|own| own == *part)) {
            chain.push("zh-TW".into());
        }
        chain.push("zh-CN".into());
    }
    chain.extend([language, "en".into()]);
    let mut seen = Vec::new();
    chain.retain(|locale| {
        !seen.contains(locale) && {
            seen.push(locale.clone());
            true
        }
    });
    chain
}

/// A short text in several languages, English among them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Localized(BTreeMap<String, String>);

impl Localized {
    pub fn get(&self, locale: &str) -> &str {
        let found = chain(locale).iter().find_map(|locale| self.0.get(locale));
        found.map(String::as_str).unwrap_or_default()
    }

    /// The same for one line that has to be there in each of the app's languages.
    pub(crate) fn check_all(&self, longest: usize) -> Result<(), String> {
        let empty = |locale: &&&str| self.0.get(**locale).is_none_or(|text| text.trim().is_empty());
        if let Some(locale) = ["zh-CN", "zh-TW", "en", "ja", "ru"].iter().find(empty) {
            return Err(format!("a text is missing for {locale:?}"));
        }
        if self.0.values().any(|text| text.contains(char::is_control)) {
            return Err("a text has more than one line".into());
        }
        self.check(longest)
    }

    pub(crate) fn check(&self, longest: usize) -> Result<(), String> {
        if self.0.get("en").is_none_or(String::is_empty) {
            return Err("a text has no English".into());
        }
        let bad = |(locale, text): (&String, &String)| tag(locale) != *locale || text.chars().count() > longest;
        match self.0.iter().find(|entry| bad(*entry)) {
            Some((locale, _)) => Err(format!("the text for {locale:?} is too long, or that is no locale")),
            None => Ok(()),
        }
    }
}

/// A plugin's `locales/<locale>.json`.
pub type Messages = BTreeMap<String, Message>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Message {
    One(String),
    /// By CLDR plural category.
    Plural(BTreeMap<String, String>),
}

/// The CLDR category of a number in a language.
pub fn plural(locale: &str, number: f64) -> &'static str {
    let rules = |locale: &str| {
        let locale: LanguageIdentifier = locale.parse().ok()?;
        let language = LanguageIdentifier::from_parts(locale.language, None, None, &[]);
        // Portuguese has rules for its regions; most languages have one set.
        (PluralRules::create(locale, PluralRuleType::CARDINAL).ok())
            .or_else(|| PluralRules::create(language, PluralRuleType::CARDINAL).ok())
    };
    match rules(locale).and_then(|rules| rules.select(number).ok()) {
        Some(PluralCategory::ZERO) => "zero",
        Some(PluralCategory::ONE) => "one",
        Some(PluralCategory::TWO) => "two",
        Some(PluralCategory::FEW) => "few",
        Some(PluralCategory::MANY) => "many",
        Some(PluralCategory::OTHER) | None => "other",
    }
}

pub fn direction(locale: &str) -> &'static str {
    let locale = tag(locale);
    match locale.split('-').next() {
        Some("ar" | "dv" | "fa" | "he" | "ps" | "sd" | "ug" | "ur" | "yi") => "rtl",
        _ => "ltr",
    }
}

/// Numbers, sizes and dates as a language writes them: `kind` is `number`,
/// `percent`, `size` (bytes), `date`, `time`, `datetime`, `weekday`, `month` (with
/// its year) or `day` (with its month; milliseconds since 1970, in the
/// computer's time zone). Covers what the app's languages and
/// their neighbours use; others get a form nobody misreads.
pub fn format(locale: &str, kind: &str, value: f64, options: &serde_json::Value) -> String {
    let digits = options["digits"].as_u64().map(|digits| digits.min(10) as usize);
    match kind {
        _ if !value.is_finite() => "–".into(),
        "percent" => {
            let number = number(locale, value * 100.0, digits.unwrap_or(0));
            let space = matches!(
                language(locale).as_str(),
                "cs" | "da" | "de" | "es" | "fi" | "fr" | "nb" | "ru" | "sk" | "sv" | "uk"
            );
            format!("{number}{}%", if space { "\u{a0}" } else { "" })
        }
        "size" => {
            let units = ["B", "KB", "MB", "GB", "TB"];
            let step = (1..units.len()).take_while(|step| value.abs() >= 1024_f64.powi(*step as i32)).count();
            let digits = digits.unwrap_or(if step < 2 { 0 } else { 1 });
            format!("{} {}", number(locale, value / 1024_f64.powi(step as i32), digits), units[step])
        }
        "date" | "time" | "datetime" | "weekday" | "month" | "day" => time(locale, kind, value),
        _ => {
            let digits = digits.unwrap_or_else(|| {
                let text = format!("{:.3}", value.abs());
                text.trim_end_matches('0').split_once('.').map_or(0, |(_, part)| part.len())
            });
            number(locale, value, digits)
        }
    }
}

fn language(locale: &str) -> String {
    tag(locale).split('-').next().unwrap_or_default().into()
}

fn number(locale: &str, value: f64, digits: usize) -> String {
    let language = language(locale);
    let (group, decimal) = match language.as_str() {
        "da" | "de" | "el" | "es" | "hr" | "id" | "it" | "nl" | "pt" | "ro" | "sl" | "sr" | "tr" | "vi" => (".", ","),
        "fr" => ("\u{202f}", ","),
        "be" | "bg" | "cs" | "et" | "fi" | "hu" | "kk" | "lt" | "lv" | "nb" | "pl" | "ru" | "sk" | "sv" | "uk" => {
            ("\u{a0}", ",")
        }
        _ => (",", "."),
    };
    let text = format!("{:.digits$}", value.abs());
    let (whole, part) = text.split_once('.').unwrap_or((&text, ""));
    // Some leave four digits together.
    let together = matches!(language.as_str(), "es" | "pl" | "bg") && whole.len() == 4;
    let mut out =
        if value < 0.0 && text.contains(|c: char| matches!(c, '1'..='9')) { "-".to_string() } else { String::new() };
    for (at, digit) in whole.chars().enumerate() {
        if at > 0 && !together && (whole.len() - at) % 3 == 0 {
            out.push_str(group);
        }
        out.push(digit);
    }
    if !part.is_empty() {
        out.push_str(decimal);
        out.push_str(part);
    }
    out
}

/// A time such as `2026-12-27T16:01:52.000Z` as people here write it; anything
/// else stays as it is.
pub fn stamp(locale: &str, text: &str) -> String {
    let Ok(stamp) = text.trim().parse::<jiff::Timestamp>() else { return text.trim().to_owned() };
    written(locale, "dateTime", &stamp.to_zoned_datetime(jiff::tz::TimeZone::system()))
}

fn time(locale: &str, kind: &str, milliseconds: f64) -> String {
    let Ok(stamp) = jiff::Timestamp::from_millisecond(milliseconds as i64) else { return "–".into() };
    written(locale, kind, &stamp.to_zoned_datetime(jiff::tz::TimeZone::system()))
}

/// A weekday, a month or a day with its name, in the app's languages.
fn named(locale: &str, kind: &str, zoned: &jiff::ZonedDateTime) -> String {
    const MONTHS: [&str; 12] = [
        "январь",
        "февраль",
        "март",
        "апрель",
        "май",
        "июнь",
        "июль",
        "август",
        "сентябрь",
        "октябрь",
        "ноябрь",
        "декабрь",
    ];
    const OF_MONTHS: [&str; 12] = [
        "января",
        "февраля",
        "марта",
        "апреля",
        "мая",
        "июня",
        "июля",
        "августа",
        "сентября",
        "октября",
        "ноября",
        "декабря",
    ];
    let weekday = zoned.weekday().to_monday_zero_offset() as usize;
    let (year, month, day) = (zoned.year(), zoned.month() as usize, zoned.day());
    let language = language(locale);
    match (language.as_str(), kind) {
        ("zh", "weekday") => format!("星期{}", ["一", "二", "三", "四", "五", "六", "日"][weekday]),
        ("ja", "weekday") => format!("{}曜日", ["月", "火", "水", "木", "金", "土", "日"][weekday]),
        ("ru", "weekday") => {
            ["понедельник", "вторник", "среда", "четверг", "пятница", "суббота", "воскресенье"][weekday].into()
        }
        ("zh" | "ja", "month") => format!("{year}年{month}月"),
        ("zh" | "ja", _) => format!("{month}月{day}日"),
        ("ru", "month") => format!("{} {year}", MONTHS[month - 1]),
        ("ru", _) => format!("{day} {}", OF_MONTHS[month - 1]),
        (_, "weekday") => zoned.strftime("%A").to_string(),
        ("en", "month") => zoned.strftime("%B %Y").to_string(),
        ("en", _) => zoned.strftime(if is_british(locale) { "%-d %B" } else { "%B %-d" }).to_string(),
        (_, "month") => zoned.strftime("%Y-%m").to_string(),
        _ => zoned.strftime("%m-%d").to_string(),
    }
}

fn is_british(locale: &str) -> bool {
    let tag = tag(locale);
    ["GB", "AU", "NZ", "IE", "IN"].iter().any(|region| tag.ends_with(region))
}

fn written(locale: &str, kind: &str, zoned: &jiff::ZonedDateTime) -> String {
    if matches!(kind, "weekday" | "month" | "day") {
        return named(locale, kind, zoned);
    }
    let (date, clock) = match language(locale).as_str() {
        "en" if is_british(locale) => ("%-d %b %Y", "%H:%M"),
        "en" => ("%b %-d, %Y", "%-I:%M %p"),
        "zh" => ("%Y/%-m/%-d", "%H:%M"),
        "ja" => ("%Y/%m/%d", "%H:%M"),
        "ko" => ("%Y. %-m. %-d.", "%H:%M"),
        "be" | "bg" | "cs" | "da" | "de" | "et" | "fi" | "kk" | "lv" | "nb" | "pl" | "ro" | "ru" | "sk" | "tr"
        | "uk" => ("%d.%m.%Y", "%H:%M"),
        "ar" | "el" | "es" | "fr" | "he" | "id" | "it" | "pt" | "th" | "vi" => ("%d/%m/%Y", "%H:%M"),
        "nl" => ("%d-%m-%Y", "%H:%M"),
        _ => ("%Y-%m-%d", "%H:%M"),
    };
    let format = match kind {
        "date" => date.to_string(),
        "time" => clock.to_string(),
        _ => format!("{date} {clock}"),
    };
    zoned.strftime(&format).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_are_read_or_left() {
        assert!(stamp("zh-CN", "2026-12-15T12:01:52.000Z").starts_with("2026/12/1"));
        assert_eq!(stamp("en", " yesterday "), "yesterday");
    }

    #[test]
    fn fallbacks() {
        assert_eq!(chain("zh_TW"), ["zh-TW", "zh-CN", "zh", "en"]);
        assert_eq!(chain("zh_CN.UTF-8"), ["zh-CN", "zh", "en"]);
        assert_eq!(chain("pt-BR"), ["pt-BR", "pt", "en"]);
        assert_eq!(chain("en"), ["en"]);
        assert_eq!(chain(""), ["en"]);
    }

    #[test]
    fn plurals() {
        assert_eq!([1.0, 2.0, 5.0, 21.0].map(|n| plural("ru", n)), ["one", "few", "many", "one"]);
        assert_eq!([1.0, 2.0].map(|n| plural("en", n)), ["one", "other"]);
        assert_eq!([1.0, 2.0].map(|n| plural("zh-CN", n)), ["other", "other"]);
    }

    #[test]
    fn numbers_and_sizes() {
        let none = serde_json::Value::Null;
        for (locale, expected) in [
            ("en", "1,234,567.5"),
            ("de", "1.234.567,5"),
            ("fr", "1\u{202f}234\u{202f}567,5"),
            ("ru", "1\u{a0}234\u{a0}567,5"),
            ("xx", "1,234,567.5"),
        ] {
            assert_eq!(format(locale, "number", 1_234_567.5, &none), expected, "{locale}");
        }
        assert_eq!(format("es", "number", 1234.0, &none), "1234");
        assert_eq!(format("en", "number", -0.0001, &none), "0");
        assert_eq!(format("en", "number", f64::NAN, &none), "–");
        assert_eq!(format("en", "size", 0.0, &none), "0 B");
        assert_eq!(format("en", "size", 1_610_612_736.0, &none), "1.5 GB");
        assert_eq!(format("de", "percent", 0.256, &serde_json::json!({ "digits": 1 })), "25,6\u{a0}%");
    }

    #[test]
    fn dates() {
        let zoned = jiff::civil::date(2027, 1, 2).at(15, 4, 0, 0).to_zoned_datetime(jiff::tz::TimeZone::UTC).unwrap();
        for (locale, expected) in [
            ("en", "Jan 2, 2027 3:04 PM"),
            ("en-GB", "2 Jan 2027 15:04"),
            ("zh-CN", "2027/1/2 15:04"),
            ("ru", "02.01.2027 15:04"),
            ("sv", "2027-01-02 15:04"),
        ] {
            assert_eq!(written(locale, "datetime", &zoned), expected, "{locale}");
        }
        for (locale, weekday, month, day) in [
            ("en", "Saturday", "January 2027", "January 2"),
            ("en-GB", "Saturday", "January 2027", "2 January"),
            ("zh-TW", "星期六", "2027年1月", "1月2日"),
            ("ja", "土曜日", "2027年1月", "1月2日"),
            ("ru", "суббота", "январь 2027", "2 января"),
            ("sv", "Saturday", "2027-01", "01-02"),
        ] {
            let all = ["weekday", "month", "day"].map(|kind| written(locale, kind, &zoned));
            assert_eq!(all, [weekday, month, day], "{locale}");
        }
        assert_eq!(direction("ar-EG"), "rtl");
        assert_eq!(direction("ja"), "ltr");
    }
}
