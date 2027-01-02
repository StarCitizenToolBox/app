//! What goes through the pipe: a length and that much JSON, once each way.

use crate::{Done, Failure, Operation};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind, Read, Write};

/// Both sides are the same executable; this is for an update in between.
pub(crate) const VERSION: u32 = 1;
/// JSON needs more room than the texts in it.
pub(crate) const MAX_REQUEST: usize = 2 * crate::MAX_TEXT + (1 << 20);
pub(crate) const MAX_ANSWER: usize = 1 << 20;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub version: u32,
    pub operations: Vec<Operation>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Answer {
    pub done: Vec<Done>,
    /// Of the operation after those.
    pub failed: Option<Failure>,
}

pub(crate) fn send(pipe: &mut impl Write, message: &impl Serialize, max: usize) -> io::Result<()> {
    let json = serde_json::to_vec(message)?;
    let length = u32::try_from(json.len()).ok().filter(|_| json.len() <= max);
    let length = length.ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "the message is too big"))?;
    pipe.write_all(&length.to_le_bytes())?;
    pipe.write_all(&json)
}

pub(crate) fn receive<T: DeserializeOwned>(pipe: &mut impl Read, max: usize) -> io::Result<T> {
    let mut length = [0; 4];
    pipe.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > max {
        return Err(io::Error::new(ErrorKind::InvalidData, "the message is too big"));
    }
    // Grows with what arrives, not with what is announced.
    let mut json = Vec::new();
    if pipe.take(length as u64).read_to_end(&mut json)? < length {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(serde_json::from_slice(&json)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_comes_back() {
        let operations = vec![Operation::SetNvmeSectorSize { enabled: true }, Operation::SetHosts { entries: vec![] }];
        let request = Request { version: VERSION, operations };
        let mut bytes = Vec::new();
        send(&mut bytes, &request, MAX_REQUEST).unwrap();
        assert_eq!(receive::<Request>(&mut bytes.as_slice(), MAX_REQUEST).unwrap(), request);
        let cut = &bytes[..bytes.len() - 1];
        let error = receive::<Request>(&mut &cut[..], MAX_REQUEST).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn too_much_is_refused_before_it_is_read() {
        let mut bytes = u32::MAX.to_le_bytes().to_vec();
        bytes.extend([b' '; 8]);
        let mut rest = bytes.as_slice();
        assert_eq!(receive::<Answer>(&mut rest, MAX_ANSWER).unwrap_err().kind(), ErrorKind::InvalidData);
        assert_eq!(rest.len(), 8);
        let answer = Answer { done: vec![Done::Finished], failed: Some(Failure::TimedOut) };
        assert!(send(&mut Vec::new(), &answer, 4).is_err());
    }
}
