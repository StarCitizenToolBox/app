//! Our own lines in the hosts file. Each ends with [`TAG`], as the Flutter app
//! wrote them, so those are found and replaced too. Other lines stay, byte for
//! byte.

use crate::operation::{Invalid, invalid};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

const TAG: &str = "#StarCitizenToolBox";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostEntry {
    pub ip: IpAddr,
    pub host: Host,
}

/// The names the tool may point elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Host {
    #[serde(rename = "robertsspaceindustries.com")]
    Rsi,
    #[serde(rename = "support.robertsspaceindustries.com")]
    RsiSupport,
    #[serde(rename = "recaptcha.net")]
    Recaptcha,
    #[serde(rename = "www.recaptcha.net")]
    RecaptchaWww,
}

impl Host {
    pub const ALL: [Self; 4] = [Self::Rsi, Self::RsiSupport, Self::Recaptcha, Self::RecaptchaWww];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Rsi => "robertsspaceindustries.com",
            Self::RsiSupport => "support.robertsspaceindustries.com",
            Self::Recaptcha => "recaptcha.net",
            Self::RecaptchaWww => "www.recaptcha.net",
        }
    }
}

pub(crate) fn check(entries: &[HostEntry]) -> Result<(), Invalid> {
    for (index, entry) in entries.iter().enumerate() {
        if entries[..index].iter().any(|other| other.host == entry.host) {
            return invalid(format!("{} twice", entry.host.name()));
        }
        if !public(entry.ip) {
            return invalid(format!("{} is not an address on the internet", entry.ip));
        }
    }
    Ok(())
}

fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let reserved = ip.octets()[0] == 0 || ip.octets()[0] >= 240;
            !(reserved || ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_multicast())
        }
        // 2000::/3 is all of the internet there is.
        IpAddr::V6(ip) => ip.segments()[0] & 0xE000 == 0x2000,
    }
}

fn ours(line: &[u8]) -> bool {
    line.trim_ascii_end().ends_with(TAG.as_bytes())
}

/// Our entries in the file. Lines the user changed into something else are
/// left out.
pub fn read(file: &[u8]) -> Vec<HostEntry> {
    let entry = |line: &[u8]| {
        let mut words = std::str::from_utf8(line).ok()?.split_whitespace();
        let ip = words.next()?.parse().ok()?;
        let name = words.next()?;
        let host = Host::ALL.into_iter().find(|host| host.name() == name)?;
        Some(HostEntry { ip, host })
    };
    file.split(|&b| b == b'\n').filter(|line| ours(line)).filter_map(entry).collect()
}

/// The file with our lines replaced by `entries`, at its end.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn replace(file: &[u8], entries: &[HostEntry]) -> Vec<u8> {
    let newline: &[u8] = if file.is_empty() || file.windows(2).any(|pair| pair == b"\r\n") { b"\r\n" } else { b"\n" };
    let mut text = Vec::with_capacity(file.len() + entries.len() * 80);
    for line in file.split_inclusive(|&b| b == b'\n').filter(|line| !ours(line)) {
        text.extend_from_slice(line);
    }
    if !entries.is_empty() && !text.is_empty() && !text.ends_with(b"\n") {
        text.extend_from_slice(newline);
    }
    for entry in entries {
        text.extend_from_slice(format!("{}     {}     {TAG}", entry.ip, entry.host.name()).as_bytes());
        text.extend_from_slice(newline);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(ip: &str, host: Host) -> HostEntry {
        HostEntry { ip: ip.parse().unwrap(), host }
    }

    #[test]
    fn only_our_lines_change() {
        // The user's lines after ours, and bytes that aren't UTF-8.
        let old = b"# \xB2\xE2\xCA\xD4\r\n127.0.0.1 localhost\r\n\
            1.1.1.1     robertsspaceindustries.com     #StarCitizenToolBox\r\n10.0.0.1 nas\r\n";
        let entries = [entry("8.8.8.8", Host::Rsi), entry("2606:4700::1", Host::Recaptcha)];
        let new = replace(old, &entries);
        assert_eq!(read(&new), entries);
        let rest = b"# \xB2\xE2\xCA\xD4\r\n127.0.0.1 localhost\r\n10.0.0.1 nas\r\n";
        assert!(new.starts_with(rest));
        assert!(new.ends_with(b"#StarCitizenToolBox\r\n"));
        assert_eq!(replace(&new, &entries), new);
        assert_eq!(replace(&new, &[]), rest);
    }

    #[test]
    fn the_last_line_may_lack_its_end() {
        let new = replace(b"127.0.0.1 localhost", &[entry("8.8.8.8", Host::RsiSupport)]);
        let expected = "127.0.0.1 localhost\n8.8.8.8     support.robertsspaceindustries.com     #StarCitizenToolBox\n";
        assert_eq!(String::from_utf8(new).unwrap(), expected);
        assert_eq!(replace(b"127.0.0.1 localhost", &[]), b"127.0.0.1 localhost");
        assert_eq!(replace(b"", &[]), b"");
    }

    #[test]
    fn a_mention_of_the_tag_is_not_ours() {
        let text = b"# lines with #StarCitizenToolBox are from the tool\n";
        assert_eq!(replace(text, &[]), text);
    }

    #[test]
    fn names_are_the_same_on_the_wire() {
        for host in Host::ALL {
            assert_eq!(serde_json::to_value(host).unwrap(), host.name());
        }
    }

    #[test]
    fn addresses_are_public_and_names_unique() {
        for ip in [
            "127.0.0.1",
            "0.0.0.0",
            "10.1.1.1",
            "192.168.1.1",
            "169.254.1.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(check(&[entry(ip, Host::Rsi)]).is_err(), "{ip}");
        }
        assert!(check(&[entry("8.8.8.8", Host::Rsi), entry("8.8.8.8", Host::RsiSupport)]).is_ok());
        assert!(check(&[entry("8.8.8.8", Host::Rsi), entry("1.1.1.1", Host::Rsi)]).is_err());
    }
}
