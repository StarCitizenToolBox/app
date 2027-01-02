//! A file on disk that was checked once as a whole, and is checked again in
//! pieces whenever something of it is read: a package stays on disk, and what
//! comes out of it is what was signed.

use sha2::{Digest, Sha256, Sha512};
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Result, Seek, SeekFrom};
use std::sync::{Mutex, PoisonError};

const PIECE: usize = 256 << 10;

#[derive(Debug)]
pub(crate) struct Checked {
    /// Open all the time: an update that replaces the file changes nothing here.
    file: Mutex<File>,
    /// Where the content begins in the file.
    start: u64,
    length: u64,
    /// Of each piece, from the same bytes that the whole's hash was made of.
    hashes: Vec<[u8; 32]>,
}

impl Checked {
    /// Everything from `start` on, and its SHA-512 in hexadecimal. What the
    /// whole should be, the caller knows.
    pub fn read(mut file: File, start: u64) -> Result<(Self, String)> {
        file.seek(SeekFrom::Start(start))?;
        let (mut whole, mut hashes, mut length) = (Sha512::new(), Vec::new(), 0);
        let mut piece = vec![0; PIECE];
        loop {
            let read = fill(&mut file, &mut piece)?;
            if read > 0 {
                whole.update(&piece[..read]);
                hashes.push(Sha256::digest(&piece[..read]).into());
                length += read as u64;
            }
            if read < PIECE {
                break;
            }
        }
        let hash = whole.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
        Ok((Self { file: Mutex::new(file), start, length, hashes }, hash))
    }

    pub fn len(&self) -> u64 {
        self.length
    }

    /// A piece by its number, if it is as it was.
    fn piece(&self, number: usize) -> Result<Vec<u8>> {
        let hash = self.hashes.get(number).ok_or(ErrorKind::UnexpectedEof)?;
        let at = (number * PIECE) as u64;
        let mut piece = vec![0; PIECE.min((self.length - at) as usize)];
        {
            let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
            file.seek(SeekFrom::Start(self.start + at))?;
            file.read_exact(&mut piece)?;
        }
        if Sha256::digest(&piece)[..] != hash[..] {
            return Err(Error::new(ErrorKind::InvalidData, "the package was changed on disk"));
        }
        Ok(piece)
    }

    pub fn part(&self, at: u64, length: usize) -> Result<Vec<u8>> {
        let mut part = vec![0; length];
        self.reader(at).read_exact(&mut part)?;
        Ok(part)
    }

    pub fn reader(&self, at: u64) -> Reader<'_> {
        Reader { file: self, at, piece: None }
    }
}

fn fill(file: &mut File, mut into: &mut [u8]) -> Result<usize> {
    let whole = into.len();
    while !into.is_empty() {
        match file.read(into) {
            Ok(0) => break,
            Ok(read) => into = &mut into[read..],
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(whole - into.len())
}

/// Keeps the piece it is in.
pub(crate) struct Reader<'a> {
    file: &'a Checked,
    at: u64,
    piece: Option<(usize, Vec<u8>)>,
}

impl Read for Reader<'_> {
    fn read(&mut self, into: &mut [u8]) -> Result<usize> {
        if self.at >= self.file.length || into.is_empty() {
            return Ok(0);
        }
        let (number, within) = ((self.at / PIECE as u64) as usize, (self.at % PIECE as u64) as usize);
        let piece = match self.piece.take() {
            Some((known, piece)) if known == number => piece,
            _ => self.file.piece(number)?,
        };
        let read = into.len().min(piece.len() - within);
        into[..read].copy_from_slice(&piece[within..within + read]);
        self.piece = Some((number, piece));
        self.at += read as u64;
        Ok(read)
    }
}

impl Seek for Reader<'_> {
    fn seek(&mut self, to: SeekFrom) -> Result<u64> {
        self.at = target(to, self.at, self.file.length)?;
        Ok(self.at)
    }
}

/// Where a seek leads.
pub(crate) fn target(to: SeekFrom, at: u64, length: u64) -> Result<u64> {
    let found = match to {
        SeekFrom::Start(at) => Some(at),
        SeekFrom::Current(by) => at.checked_add_signed(by),
        SeekFrom::End(by) => length.checked_add_signed(by),
    };
    found.ok_or_else(|| Error::new(ErrorKind::InvalidInput, "before the start"))
}
