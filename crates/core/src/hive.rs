//! Reads the Flutter app's Hive boxes. Read only: nothing here writes,
//! repairs, compacts or locks, so the old app keeps working beside this one.
//!
//! A box is a run of frames, later ones replacing earlier ones by key:
//! length (u32, of the whole frame), key, value (absent: deleted), CRC-32.

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// Nesting deeper than this is a broken file, not data.
const MAX_DEPTH: u32 = 32;

#[derive(Debug, Default, PartialEq)]
pub struct HiveBox {
    /// Integer keys are written in decimal.
    pub entries: BTreeMap<String, Value>,
    /// Bytes at the end that are no whole frame. Hive drops them as well.
    pub ignored: usize,
    /// Keys whose values use types this reader doesn't know.
    pub unreadable: Vec<String>,
}

impl HiveBox {
    /// `None` when there is no such box.
    pub fn read(path: &Path) -> Result<Option<Self>> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(Self::parse(&bytes))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn parse(bytes: &[u8]) -> Self {
        let mut found = Self::default();
        let mut rest = bytes;
        while let Some((frame, next)) = split_frame(rest) {
            rest = next;
            let mut reader = Reader(frame);
            let Ok(key) = reader.key() else { continue };
            found.unreadable.retain(|other| *other != key);
            if reader.0.is_empty() {
                found.entries.remove(&key);
                continue;
            }
            match reader.value(0) {
                Ok(value) => {
                    found.entries.insert(key, value);
                }
                Err(_) => {
                    found.entries.remove(&key);
                    found.unreadable.push(key);
                }
            }
        }
        found.ignored = rest.len();
        found
    }

    pub fn string(&self, key: &str) -> Option<&str> {
        self.entries.get(key)?.as_str()
    }

    pub fn bool(&self, key: &str) -> Option<bool> {
        self.entries.get(key)?.as_bool()
    }

    pub fn strings(&self, key: &str) -> Option<Vec<String>> {
        let list = self.entries.get(key)?.as_array()?;
        Some(list.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
    }
}

/// The first frame's key and value, and what follows it. `None` at the end
/// and where the file is cut off or damaged.
fn split_frame(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let length = u32::from_le_bytes(*bytes.first_chunk()?) as usize;
    if length < 8 || length > bytes.len() {
        return None;
    }
    let (frame, rest) = bytes.split_at(length);
    let (body, crc) = frame.split_last_chunk::<4>()?;
    (crc32fast::hash(body) == u32::from_le_bytes(*crc)).then(|| (&body[4..], rest))
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count).context("value cut off")?;
        self.0 = rest;
        Ok(taken)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }

    fn double(&mut self) -> Result<f64> {
        Ok(f64::from_le_bytes(self.take(8)?.try_into()?))
    }

    fn string(&mut self) -> Result<String> {
        let length = self.u32()? as usize;
        Ok(String::from_utf8(self.take(length)?.to_vec())?)
    }

    fn key(&mut self) -> Result<String> {
        Ok(match self.byte()? {
            0 => self.u32()?.to_string(),
            1 => {
                let length = self.byte()? as usize;
                String::from_utf8(self.take(length)?.to_vec())?
            }
            other => bail!("unknown key type {other}"),
        })
    }

    fn list(&mut self, mut item: impl FnMut(&mut Self) -> Result<Value>) -> Result<Value> {
        let count = self.u32()?;
        // Not reserved up front: a damaged count could ask for gigabytes.
        (0..count).map(|_| item(self)).collect::<Result<Vec<_>>>().map(Value::Array)
    }

    fn value(&mut self, depth: u32) -> Result<Value> {
        if depth > MAX_DEPTH {
            bail!("nested too deeply");
        }
        Ok(match self.byte()? {
            0 => Value::Null,
            // Hive stores integers as doubles.
            1 => (self.double()? as i64).into(),
            2 => self.double()?.into(),
            3 => (self.byte()? > 0).into(),
            4 => self.string()?.into(),
            5 => self.list(|r| Ok(r.byte()?.into()))?,
            6 | 13 => self.list(|r| Ok((r.double()? as i64).into()))?,
            7 | 14 => self.list(|r| Ok(r.double()?.into()))?,
            8 => self.list(|r| Ok((r.byte()? > 0).into()))?,
            9 | 15 => self.list(|r| Ok(r.string()?.into()))?,
            10 | 19 => self.list(|r| r.value(depth + 1))?,
            11 => {
                let mut map = Map::new();
                for _ in 0..self.u32()? {
                    let key = match self.value(depth + 1)? {
                        Value::String(key) => key,
                        other => other.to_string(),
                    };
                    let value = self.value(depth + 1)?;
                    map.insert(key, value);
                }
                Value::Object(map)
            }
            other => bail!("unknown value type {other}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(key: &str, value: &[u8]) -> Vec<u8> {
        let mut body = vec![1, key.len() as u8];
        body.extend(key.as_bytes());
        body.extend(value);
        let mut frame = (body.len() as u32 + 8).to_le_bytes().to_vec();
        frame.extend(body);
        let crc = crc32fast::hash(&frame);
        frame.extend(crc.to_le_bytes());
        frame
    }

    #[test]
    fn later_frames_replace_and_delete() {
        let file = [frame("a", &[3, 1]), frame("b", &[3, 1]), frame("a", &[3, 0]), frame("b", &[])].concat();
        let found = HiveBox::parse(&file);
        assert_eq!(found.entries, BTreeMap::from([("a".into(), json!(false))]));
        assert_eq!(found.ignored, 0);
    }

    #[test]
    fn stops_at_a_cut_off_or_damaged_frame() {
        let mut file = [frame("a", &[3, 1]), frame("b", &[3, 1])].concat();
        file.pop();
        let found = HiveBox::parse(&file);
        assert_eq!(found.bool("a"), Some(true));
        assert_eq!(found.bool("b"), None);
        assert!(found.ignored > 0);

        let mut file = frame("a", &[3, 1]);
        file[8] ^= 1;
        assert!(HiveBox::parse(&file).entries.is_empty());
        // A length far beyond the file.
        assert!(HiveBox::parse(&[0xff; 64]).entries.is_empty());
    }

    #[test]
    fn unknown_types_are_named_and_the_rest_is_read() {
        let file = [frame("odd", &[200, 1, 2]), frame("ok", &[3, 1])].concat();
        let found = HiveBox::parse(&file);
        assert_eq!(found.unreadable, ["odd"]);
        assert_eq!(found.bool("ok"), Some(true));
        // A list that claims four billion items.
        let found = HiveBox::parse(&frame("huge", &[10, 0xff, 0xff, 0xff, 0xff]));
        assert_eq!(found.unreadable, ["huge"]);
    }

    /// `tests/fixtures/app_conf.hive` was written by hive_ce 2.22 itself
    /// (`test/baseline/make_hive_fixture.dart`, in the history of this branch).
    #[test]
    fn reads_a_box_the_old_app_wrote() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app_conf.hive");
        let before = std::fs::read(&path).unwrap();
        let found = HiveBox::read(&path).unwrap().unwrap();
        assert_eq!(found.ignored, 0);
        assert_eq!(found.unreadable, Vec::<String>::new());
        assert_eq!(
            Value::Object(found.entries.into_iter().collect()),
            json!({
                "app_locale": "zh_CN",
                "custom_game_path": "D:\\Games\\StarCitizen\\LIVE",
                "isUseInternalDNS": true,
                "guide_version": 3,
                "ratio": 0.5,
                "nothing": null,
                "localization_extensions": ["mission_hint.ini", "ore_info.ini"],
                "mixed": [1, "二", false, [2.5]],
                "map": {"k": "v", "7": [1, 2]},
                "42": "integer key",
            })
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}
