//! DataCore, the game's database (`Data\Game2.dcb`): a few hundred thousand
//! records, each shown as XML.

use crate::files;
use anyhow::{Context, Result, anyhow};
use memchr::{memchr_iter, memmem, memrchr};
use rayon::prelude::*;
use starbreaker_datacore::error::ExportError;
use starbreaker_datacore::{Database, OwnedDatabase, export::write_unp4k_xml};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

/// An open database.
pub struct DataCore {
    data: OwnedDatabase,
    records: Vec<Record>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// `000012_libs/.../gladius.xml::EntityClassDefinition.AEGS_Gladius`: the
    /// number keeps records of one file apart.
    pub path: String,
    /// Its position in the database.
    pub index: usize,
}

/// What a record looks like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Xml {
    pub text: String,
    /// There is more of it.
    pub cut: bool,
}

/// A record that a search found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub record: Record,
    /// The first few lines of its XML that match; empty when only the path does.
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// From 1.
    pub number: usize,
    pub text: String,
}

/// Of a file that is written, and of a text that is searched. Records go through
/// it piece by piece: the XML of some takes gigabytes.
const BUFFER: usize = 64 * 1024;
/// In bytes, on any system.
const LONGEST_NAME: usize = 255;
const MAX_LINES: usize = 5;
const MAX_LINE: usize = 200;

impl DataCore {
    pub fn open(data: Vec<u8>) -> Result<Self> {
        let data = OwnedDatabase::from_vec(data).map_err(|e| anyhow!("not a DataCore file: {e}"))?;
        let mut records: Vec<Record> = {
            let db = database(&data)?;
            (0..db.records().len()).map(|index| Record { path: record_path(&db, index), index }).collect()
        };
        records.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Self { data, records })
    }

    /// All records, by path.
    pub fn records(&self) -> &[Record] {
        &self.records
    }

    /// See [`Record::path`].
    pub fn path(&self, index: usize) -> Result<String> {
        let db = database(&self.data)?;
        anyhow::ensure!(index < db.records().len(), "no record {index}");
        Ok(record_path(&db, index))
    }

    /// A record as XML, as the community's unp4k writes it, or its first lines
    /// that are no more than `most` bytes: some records take gigabytes.
    pub fn xml(&self, index: usize, most: usize) -> Result<Xml> {
        let mut start = Start { text: Vec::new(), most, cut: false };
        let written = write_record(&database(&self.data)?, index, &mut start);
        if !start.cut {
            written?;
        }
        let Start { mut text, cut, .. } = start;
        if cut && let Some(end) = text.iter().rposition(|&byte| byte == b'\n') {
            text.truncate(end + 1);
        }
        let text = match String::from_utf8(text) {
            // A single line, cut inside a character.
            Err(error) if cut && error.utf8_error().error_len().is_none() => {
                let end = error.utf8_error().valid_up_to();
                let mut text = error.into_bytes();
                text.truncate(end);
                String::from_utf8(text)?
            }
            text => text?,
        };
        Ok(Xml { text, cut })
    }

    /// Records whose path or XML holds the text, whatever its case, by path.
    /// `None` when `cancel` was set meanwhile. Takes all cores for a while, and
    /// little memory: the XML is looked through as it is made.
    pub fn search(&self, query: &str, cancel: &AtomicBool) -> Result<Option<Vec<Hit>>> {
        let db = database(&self.data)?;
        let query = query.to_lowercase();
        let hits = self.records.par_iter().filter_map(|record| {
            if cancel.load(Relaxed) {
                return None;
            }
            let mut finder = Finder::new(&query, cancel);
            let written = write_record(&db, record.index, &mut finder);
            let lines = finder.finish(written.is_ok());
            let found = !lines.is_empty() || record.path.to_lowercase().contains(&query);
            found.then(|| Hit { record: record.clone(), lines })
        });
        let hits = hits.collect();
        Ok((!cancel.load(Relaxed)).then_some(hits))
    }

    /// Writes all records into one XML file, in the database's order.
    /// `false` when cancelled, which leaves no file.
    pub fn export_merged(&self, file: &Path, cancel: &AtomicBool, progress: impl Fn(usize, usize)) -> Result<bool> {
        let db = database(&self.data)?;
        let dir = file.parent().context("a file without a folder")?;
        std::fs::create_dir_all(dir)?;
        let mut temporary = files::temporary(dir)?;
        let total = self.records.len();
        let write = |out: &mut dyn Write| -> Result<()> {
            writeln!(out, "<DataForge>")?;
            for index in 0..total {
                progress(index, total);
                write_record(&db, index, &mut *out)?;
                writeln!(out)?;
            }
            Ok(writeln!(out, "</DataForge>")?)
        };
        if !buffered(temporary.as_file_mut(), cancel, write)? {
            return Ok(false);
        }
        temporary.persist(file)?;
        Ok(true)
    }

    /// Writes one record into an XML file. `false` when cancelled, which leaves
    /// no file.
    pub fn export_record(&self, index: usize, file: &Path, cancel: &AtomicBool) -> Result<bool> {
        let db = database(&self.data)?;
        let mut temporary = files::temporary(file.parent().context("a file without a folder")?)?;
        if !buffered(temporary.as_file_mut(), cancel, |out| write_record(&db, index, out))? {
            return Ok(false);
        }
        temporary.persist(file)?;
        Ok(true)
    }

    /// Writes each record into its own XML file. `false` when cancelled, which
    /// leaves the records that are written so far.
    pub fn export_split(
        &self,
        dir: &Path,
        cancel: &AtomicBool,
        progress: impl Fn(usize, usize) + Sync,
    ) -> Result<bool> {
        let db = database(&self.data)?;
        std::fs::create_dir_all(dir)?;
        let done = AtomicUsize::new(0);
        self.records.par_iter().try_for_each(|record| {
            if cancel.load(Relaxed) {
                return Ok(());
            }
            progress(done.fetch_add(1, Relaxed), self.records.len());
            let path = dir.join(file_name(&record.path));
            let write = || {
                let mut file = std::fs::File::create(&path)?;
                buffered(&mut file, cancel, |out| write_record(&db, record.index, out))
            };
            let written = write().with_context(|| format!("writing {}", path.display()));
            if !matches!(written, Ok(true)) {
                // Half a record is worse than none.
                _ = std::fs::remove_file(&path);
            }
            written.map(drop)
        })?;
        Ok(!cancel.load(Relaxed))
    }

    /// The size of the database, for display.
    pub fn size(&self) -> String {
        files::size(self.data.as_bytes().len() as u64)
    }
}

fn database(data: &OwnedDatabase) -> Result<Database<'_>> {
    data.as_database().map_err(|e| anyhow!("{e}"))
}

fn record_path(db: &Database, index: usize) -> String {
    let record = &db.records()[index];
    let file = db.resolve_string(record.file_name_offset);
    let name = db.resolve_string2(record.name_offset);
    match (file, name) {
        ("" | "<invalid utf8>", name) => format!("{index:06}_{name}"),
        (file, "") => format!("{index:06}_{file}"),
        (file, name) => format!("{index:06}_{file}::{name}"),
    }
}

fn write_record(db: &Database, index: usize, out: impl Write) -> Result<()> {
    let record = db.records().get(index).with_context(|| format!("no record {index}"))?;
    write_unp4k_xml(db, record, out).map_err(|error| match error {
        // As it is, so that one can tell a full disk.
        ExportError::Io(error) => error.into(),
        error => anyhow!("record {index}: {error}"),
    })
}

/// Lets `write` write into `out` until `cancel` is set, also in the middle of a
/// record. `false` when it was.
fn buffered(out: impl Write, cancel: &AtomicBool, write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<bool> {
    let mut out = BufWriter::with_capacity(BUFFER, Until { out, cancel });
    let written = write(&mut out).and_then(|()| Ok(out.flush()?));
    // What is still in the buffer would be written otherwise.
    drop(out.into_parts());
    if cancel.load(Relaxed) {
        return Ok(false);
    }
    written.map(|()| true)
}

/// Ends the writing of a record that isn't wanted any further.
fn enough() -> io::Error {
    io::Error::other("no more is wanted")
}

/// Takes nothing once `cancel` is set.
struct Until<'a, W> {
    out: W,
    cancel: &'a AtomicBool,
}

impl<W: Write> Write for Until<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.cancel.load(Relaxed) {
            return Err(enough());
        }
        self.out.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Keeps the first bytes.
struct Start {
    text: Vec<u8>,
    most: usize,
    cut: bool,
}

impl Write for Start {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let room = self.most - self.text.len();
        self.text.extend_from_slice(&bytes[..bytes.len().min(room)]);
        if bytes.len() > room {
            self.cut = true;
            return Err(enough());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Looks for lines with a text in what is written to it, and ends the writing
/// when it has [`MAX_LINES`].
struct Finder<'a> {
    /// In lower case.
    query: &'a str,
    cancel: &'a AtomicBool,
    /// What was not looked at yet; begins with a line.
    text: Vec<u8>,
    /// Looks when it has so much, and then again with a block more.
    enough: usize,
    block: usize,
    /// Kept for its memory.
    lower: Vec<u8>,
    /// Lines that were looked at.
    number: usize,
    lines: Vec<Line>,
}

impl Write for Finder<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.text.extend_from_slice(bytes);
        if self.text.len() >= self.enough {
            let end = memrchr(b'\n', &self.text).map_or(0, |at| at + 1);
            self.look(end);
            self.enough = self.text.len() + self.block;
            if self.lines.len() == MAX_LINES || self.cancel.load(Relaxed) {
                return Err(enough());
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> Finder<'a> {
    fn new(query: &'a str, cancel: &'a AtomicBool) -> Self {
        Self {
            query,
            cancel,
            text: Vec::new(),
            enough: BUFFER,
            block: BUFFER,
            lower: Vec::new(),
            number: 0,
            lines: Vec::new(),
        }
    }

    /// At the lines up to `end`, and forgets them.
    fn look(&mut self, end: usize) {
        let text = &self.text[..end];
        // Most blocks are without it, and then their lines need not be told apart.
        if text.is_ascii() && !self.query.contains(['\r', '\n']) {
            self.lower.clear();
            self.lower.extend_from_slice(text);
            self.lower.make_ascii_lowercase();
            if memmem::find(&self.lower, self.query.as_bytes()).is_none() {
                self.number += memchr_iter(b'\n', text).count();
                self.text.drain(..end);
                return;
            }
        }
        for line in str::from_utf8(text).unwrap_or_default().lines() {
            self.number += 1;
            if self.lines.len() < MAX_LINES && line.to_lowercase().contains(self.query) {
                self.lines.push(Line { number: self.number, text: shorten(line.trim()) });
            }
        }
        self.text.drain(..end);
    }

    /// `complete`: the record was written to its end. One that fails has nothing.
    fn finish(mut self, complete: bool) -> Vec<Line> {
        if complete {
            self.look(self.text.len());
        }
        if complete || self.lines.len() == MAX_LINES { self.lines } else { Vec::new() }
    }
}

fn shorten(line: &str) -> String {
    if line.len() <= MAX_LINE {
        return line.to_owned();
    }
    format!("{}...", &line[..line.floor_char_boundary(MAX_LINE)])
}

/// Cut where it is longer than a file system takes: the number that it starts
/// with keeps it apart from others.
fn file_name(path: &str) -> String {
    let name = path.replace(|c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c), "_");
    format!("{}.xml", &name[..name.floor_char_boundary(LONGEST_NAME - ".xml".len())])
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use starbreaker_datacore::dcb_builder::DcbBuilder;
    use starbreaker_datacore::types::{
        CigGuid, DataMapping, PropertyDefinition, Record as RawRecord, StringId2, StructDefinition,
    };

    /// `count` ships with a `health` each.
    fn ships(names: &[&str]) -> DataCore {
        let mut b = DcbBuilder::new();
        let name_offset = b.add_string2("Ship");
        let health = b.add_string2("health");
        b.struct_defs.push(StructDefinition {
            name_offset,
            parent_type_index: -1,
            attribute_count: 1,
            first_attribute_index: 0,
            struct_size: 4,
        });
        b.property_defs.push(PropertyDefinition {
            name_offset: health,
            struct_index: 0,
            data_type: 4,
            conversion_type: 0,
            _padding: 0,
        });
        b.data_mappings.push(DataMapping { struct_count: names.len() as u32, struct_index: 0 });
        for (index, name) in names.iter().enumerate() {
            let file_name_offset = b.add_string1(&format!("libs/ships/{name}.xml"));
            let name_offset = b.add_string2(&format!("Ship.{name}"));
            b.records.push(RawRecord {
                name_offset,
                file_name_offset,
                tag_offset: StringId2(-1),
                struct_index: 0,
                id: CigGuid::from_bytes([index as u8 + 1; 16]),
                instance_index: index as u16,
                struct_size: 4,
            });
            b.instance_data.extend_from_slice(&(4200 + index as i32).to_le_bytes());
        }
        DataCore::open(b.build()).unwrap()
    }

    static RUN: AtomicBool = AtomicBool::new(false);

    #[test]
    fn lists_and_shows_records() {
        let core = ships(&["Gladius", "Arrow"]);
        let paths: Vec<&str> = core.records().iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, ["000000_libs/ships/Gladius.xml::Ship.Gladius", "000001_libs/ships/Arrow.xml::Ship.Arrow"]);
        let Xml { text, cut } = core.xml(1, 1000).unwrap();
        assert!(text.starts_with("<Ship.Arrow ") && text.contains(r#"health="4201""#) && !cut, "{text}");
        assert!(core.xml(2, 1000).is_err() && core.path(2).is_err());
        assert_eq!(core.path(1).unwrap(), core.records()[1].path);
        // All of it, and a byte less: there is only one line to cut.
        assert_eq!(core.xml(1, text.len()).unwrap(), Xml { text: text.clone(), cut: false });
        let most = text.len() - 1;
        assert_eq!(core.xml(1, most).unwrap(), Xml { text: text[..most].into(), cut: true });
        assert!(DataCore::open(b"not a database".to_vec()).is_err());
    }

    #[test]
    fn searches_paths_and_content() {
        let core = ships(&["Gladius", "Arrow"]);
        let found = |query| core.search(query, &RUN).unwrap().unwrap();
        let hits = found("HEALTH=\"4201");
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].record.index, hits[0].lines[0].number), (1, 1));
        assert_eq!(found("gladius.XML")[0].record.index, 0);
        assert_eq!(found("nothing"), []);
        assert_eq!(core.search("ship", &AtomicBool::new(true)).unwrap(), None);
    }

    #[test]
    fn finds_lines_however_they_are_written() {
        let text = "<a>\r\n  <b n=\"Größe K\"/>\n\n  <c n=\"GRÖSSE\"/>\n  <d n=\"größe\"/>\n</a> größe";
        for query in ["GRÖ", "größe k", "<", "</A>", "nothing", "\u{212a}", "\n", "\r", ""] {
            let query = query.to_lowercase();
            let lines = text.lines().zip(1..).filter(|(line, _)| line.to_lowercase().contains(&query));
            let lines: Vec<Line> =
                lines.take(MAX_LINES).map(|(line, number)| Line { number, text: line.trim().into() }).collect();
            for size in [1, 2, 3, 7, text.len()] {
                for block in [1, 9, 1000] {
                    let mut finder = Finder { enough: block, block, ..Finder::new(&query, &RUN) };
                    let complete = text.as_bytes().chunks(size).all(|chunk| finder.write_all(chunk).is_ok());
                    assert_eq!(finder.finish(complete), lines, "{query:?} {size} {block}");
                }
            }
        }
    }

    #[test]
    fn the_start_of_a_text_ends_with_a_line_or_a_character() {
        let mut start = Start { text: Vec::new(), most: 5, cut: false };
        assert!(start.write_all(b"abc").is_ok() && start.write_all(b"de").is_ok() && !start.cut);
        assert!(start.write_all(b"f").is_err() && start.cut);
        assert_eq!(start.text, b"abcde");
    }

    #[test]
    fn cuts_long_lines_between_characters() {
        let line = shorten(&"飞船".repeat(100));
        assert!(line.len() <= MAX_LINE + 3 && line.ends_with("..."));
    }

    #[test]
    fn a_long_name_is_cut_and_keeps_its_number() {
        assert_eq!(file_name("000012_libs/a.xml::Ship.A"), "000012_libs_a.xml__Ship.A.xml");
        let name = file_name(&format!("000012_{}", "飞船".repeat(100)));
        assert!((LONGEST_NAME - 2..=LONGEST_NAME).contains(&name.len()), "{name}");
        assert!(name.starts_with("000012_飞船") && name.ends_with(".xml"), "{name}");
    }

    #[test]
    fn a_full_disk_is_told_as_such() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::StorageFull.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let core = ships(&["Gladius"]);
        let db = database(&core.data).unwrap();
        let error = write_record(&db, 0, Full).unwrap_err();
        assert_eq!(error.downcast::<io::Error>().unwrap().kind(), io::ErrorKind::StorageFull);
    }

    #[test]
    fn exports_both_ways() {
        let core = ships(&["Gladius", "Arrow"]);
        let dir = tempfile::tempdir().unwrap();
        let merged = dir.path().join("all.xml");
        assert!(core.export_merged(&merged, &RUN, |_, _| ()).unwrap());
        let text = std::fs::read_to_string(&merged).unwrap();
        assert_eq!(xmltree::Element::parse(text.as_bytes()).unwrap().children.len(), 2);
        assert!(!core.export_merged(&dir.path().join("b.xml"), &AtomicBool::new(true), |_, _| ()).unwrap());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        let one = dir.path().join("one.xml");
        assert!(!core.export_record(1, &one, &AtomicBool::new(true)).unwrap() && !one.exists());
        assert!(core.export_record(2, &one, &RUN).is_err() && !one.exists());
        assert!(core.export_record(1, &one, &RUN).unwrap());
        assert_eq!(std::fs::read_to_string(&one).unwrap(), core.xml(1, 1000).unwrap().text);

        let split = dir.path().join("split");
        assert!(core.export_split(&split, &RUN, |_, _| ()).unwrap());
        assert!(split.join("000001_libs_ships_Arrow.xml__Ship.Arrow.xml").exists());
    }
}
