//! Numbering vehicle names, so that the game's alphabetical lists follow the
//! player's order.

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vehicle {
    /// `vehicle_NameAEGS_Gladius`.
    pub key: String,
    pub name: String,
}

/// The vehicles a global.ini names, in its order.
pub fn vehicles(text: &str) -> Vec<Vehicle> {
    let vehicle = |line: &str| {
        let (key, name) = line.split_once('=')?;
        let (key, lower) = (key.trim(), key.trim().to_lowercase());
        let short = lower.ends_with("_short") || lower.ends_with("_short,p");
        (lower.starts_with("vehicle_name") && !short)
            .then(|| Vehicle { key: key.to_owned(), name: name.trim().to_owned() })
    };
    text.trim_start_matches('\u{feff}').lines().filter_map(vehicle).collect()
}

/// The text with the vehicles of `order` (keys) called `001 - Name`, …
/// Vehicles the text doesn't have take no number.
pub fn number_vehicles(text: &str, order: &[String]) -> String {
    let known = vehicles(text);
    let known: HashMap<&str, &str> = known.iter().map(|v| (v.key.as_str(), v.name.as_str())).collect();
    let present = order.iter().filter_map(|key| Some((key.as_str(), *known.get(key.as_str())?)));
    let numbered: HashMap<&str, String> =
        present.enumerate().map(|(i, (key, name))| (key, format!("{key}={:03} - {name}", i + 1))).collect();
    let line = |line: &str| {
        let key = line.split_once('=').map(|(key, _)| key.trim());
        let replaced = key.and_then(|key| numbered.get(key)).map_or(line, String::as_str);
        format!("{replaced}\n")
    };
    text.lines().map(line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "a=vehicle_Name\nvehicle_NameA=甲=1\nvehicle_NameA_short=甲\nvehicle_NameB_Short,P=乙\n\
                        vehicle_NameB,P=乙\nvehicle_NameC=丙\n";

    #[test]
    fn finds_full_names_only() {
        let names: Vec<_> = vehicles(TEXT).into_iter().map(|v| v.name).collect();
        assert_eq!(names, ["甲=1", "乙", "丙"]);
    }

    #[test]
    fn numbers_follow_the_order() {
        let order = ["vehicle_NameC", "vehicle_NameGone", "vehicle_NameA"].map(String::from);
        let text = number_vehicles(TEXT, &order);
        assert!(text.contains("vehicle_NameC=001 - 丙\n"));
        assert!(text.contains("vehicle_NameA=002 - 甲=1\n"));
        assert!(text.contains("vehicle_NameB,P=乙\n") && text.contains("vehicle_NameA_short=甲\n"));
        assert_eq!(number_vehicles(TEXT, &[]), TEXT);
    }
}
