//! Who made a file, and that it is what they made.
//!
//! ```text
//! magic (8 bytes) | statement length (u32, little endian) | statement
//!                 | ML-DSA-87 signature | SLH-DSA-SHA2-256s signature | content
//! ```
//!
//! The statement is a small JSON document: what the content is, which keys
//! sign it, and its SHA-512. Both signatures cover the statement's bytes, each
//! kind of file under a context string of its own. *Both* must hold. They rest
//! on different problems (lattices, and nothing but a hash function) and on
//! separate code, so that neither a break of one nor a mistake in one is
//! enough. Nothing of the content is read before.

use crate::checked::Checked;
use crate::manifest::Channel;
use crate::package::{PackageError, Refusal};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ml_dsa::{MlDsa87, VerifyingKey as MlDsaKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};
use slh_dsa::{Sha2_256s, VerifyingKey as SlhDsaKey};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek};

const MAGIC: &[u8; 8] = b"SCTSIGN1";
const MAX_STATEMENT: usize = 2048;
/// A whole package with its signatures. The plugins' repository has the same
/// number.
pub const MAX_PACKAGE: u64 = 100 << 20;
pub const MAX_INDEX: usize = 10 << 20;

/// What a signature is made with. The list of them is fixed: a file can't
/// choose, leave one out, or bring another.
trait Algorithm: Sync {
    fn name(&self) -> &'static str;
    fn key_length(&self) -> usize;
    fn signature_length(&self) -> usize;
    fn verify(&self, key: &[u8], message: &[u8], context: &[u8], signature: &[u8]) -> bool;
}

/// FIPS 204.
struct Lattice;

impl Algorithm for Lattice {
    fn name(&self) -> &'static str {
        "ML-DSA-87"
    }

    fn key_length(&self) -> usize {
        2592
    }

    fn signature_length(&self) -> usize {
        4627
    }

    fn verify(&self, key: &[u8], message: &[u8], context: &[u8], signature: &[u8]) -> bool {
        let (Ok(key), Ok(signature)) = (key.try_into(), signature.try_into()) else { return false };
        MlDsaKey::<MlDsa87>::decode(key).verify_with_context(message, context, &signature)
    }
}

/// FIPS 205.
struct Hash;

impl Algorithm for Hash {
    fn name(&self) -> &'static str {
        "SLH-DSA-SHA2-256s"
    }

    fn key_length(&self) -> usize {
        64
    }

    fn signature_length(&self) -> usize {
        29_792
    }

    fn verify(&self, key: &[u8], message: &[u8], context: &[u8], signature: &[u8]) -> bool {
        let (Ok(key), Ok(signature)) = (SlhDsaKey::<Sha2_256s>::try_from(key), signature.try_into()) else {
            return false;
        };
        key.try_verify_with_context(message, context, &signature).is_ok()
    }
}

/// In the order of their signatures in a file.
static ALGORITHMS: [&dyn Algorithm; 2] = [&Lattice, &Hash];

/// Checks one signature by the algorithm's name, for tests against the
/// standards' vectors. Files go through [`Keys::open`].
#[cfg(any(test, feature = "testing"))]
pub fn verify(algorithm: &str, key: &[u8], message: &[u8], context: &[u8], signature: &[u8]) -> bool {
    let algorithm = ALGORITHMS.iter().find(|known| known.name() == algorithm);
    algorithm.is_some_and(|algorithm| algorithm.verify(key, message, context, signature))
}

/// What is signed. Its bytes are exactly this, written by `serde_json`, so
/// that there is one way to put it and nothing can hide in it.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Statement {
    #[serde(flatten)]
    pub subject: Subject,
    /// Of the content, in lowercase hexadecimal.
    pub sha512: String,
    pub size: u64,
    /// The algorithms with the key of each.
    pub signatures: Vec<Signer>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Subject {
    Plugin {
        id: String,
        version: Version,
        channel: Channel,
    },
    Index {
        channel: Channel,
        /// Goes up with every release, so that an old index can't be passed
        /// off as the latest.
        serial: u64,
        /// In seconds since 1970.
        expires: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Signer {
    pub algorithm: String,
    pub key: String,
}

impl Subject {
    pub fn channel(&self) -> Channel {
        let (Self::Plugin { channel, .. } | Self::Index { channel, .. }) = self;
        *channel
    }

    pub(crate) fn context(&self) -> &'static [u8] {
        match self {
            Self::Plugin { .. } => b"sctoolbox-plugin-v1",
            Self::Index { .. } => b"sctoolbox-index-v1",
        }
    }
}

/// The public keys files may be signed with: by channel, algorithm and id.
/// The channels have keys of their own, as the beta's sign whatever is merged.
/// Several per algorithm let a new one take over: ship both, sign with the
/// new one, drop the old one a release later. A leaked key is dropped at once,
/// and what it signed with it.
#[derive(Clone, Debug, Default)]
pub struct Keys(BTreeMap<(String, String, String), Vec<u8>>);

impl Keys {
    /// Built into the app, from `keys.json`.
    pub fn built_in() -> Self {
        Self::from_json(include_str!("../keys.json")).expect("keys.json holds public keys")
    }

    /// `{"<channel>": {"<algorithm>": {"<id>": "<base64>"}}}`.
    pub fn from_json(json: &str) -> Result<Self, String> {
        type Json = BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>;
        let channels: Json = serde_json::from_str(json).map_err(|error| error.to_string())?;
        let mut keys = BTreeMap::new();
        for (channel, algorithms) in channels {
            if ![Channel::Stable, Channel::Beta].iter().any(|known| known.name() == channel) {
                return Err(format!("no channel {channel:?}"));
            }
            for (name, ids) in algorithms {
                let algorithm = ALGORITHMS.iter().find(|algorithm| algorithm.name() == name);
                let algorithm = algorithm.ok_or_else(|| format!("no algorithm {name:?}"))?;
                for (id, key) in ids {
                    let key = STANDARD.decode(key).map_err(|error| error.to_string())?;
                    if key.len() != algorithm.key_length() {
                        return Err(format!("{id} is not {} bytes", algorithm.key_length()));
                    }
                    keys.insert((channel.clone(), name.clone(), id), key);
                }
            }
        }
        Ok(Self(keys))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// What an index says it is, and its content, once both signatures hold.
    pub fn open<'a>(&self, file: &'a [u8]) -> Result<(Subject, &'a [u8]), PackageError> {
        if file.len() > MAX_INDEX {
            return Err(PackageError::new(Refusal::TooLarge, format!("{} bytes", file.len())));
        }
        let mut rest = file;
        let statement = self.statement(&mut rest)?;
        statement.is_of(rest.len() as u64, &sha512(rest))?;
        Ok((statement.subject, rest))
    }

    /// The same for a package, which stays on disk.
    pub(crate) fn open_file(&self, mut file: File) -> Result<(Subject, Checked), PackageError> {
        let malformed = |error: std::io::Error| PackageError::new(Refusal::Malformed, error.to_string());
        let length = file.metadata().map_err(malformed)?.len();
        if length > MAX_PACKAGE {
            let detail = format!("{length} bytes, more than {} MB", MAX_PACKAGE >> 20);
            return Err(PackageError::new(Refusal::TooLarge, detail));
        }
        let statement = self.statement(&mut file)?;
        let start = file.stream_position().map_err(malformed)?;
        let (content, hash) = Checked::read(file, start).map_err(malformed)?;
        statement.is_of(content.len(), &hash)?;
        Ok((statement.subject, content))
    }

    /// Reads what comes before the content.
    fn statement(&self, file: &mut impl Read) -> Result<Statement, PackageError> {
        let malformed = || PackageError::new(Refusal::Malformed, "not a signed file");
        let mut read = |length: usize| {
            let mut part = vec![0; length];
            file.read_exact(&mut part).map_err(|_| malformed()).map(|()| part)
        };
        if read(MAGIC.len())? != MAGIC {
            return Err(malformed());
        }
        let length = read(4)?.try_into().map(u32::from_le_bytes).map_err(|_| malformed())? as usize;
        if length > MAX_STATEMENT {
            return Err(malformed());
        }
        let message = read(length)?;
        let statement: Statement = serde_json::from_slice(&message).map_err(|_| malformed())?;
        if serde_json::to_vec(&statement).map_err(|_| malformed())? != message {
            return Err(malformed());
        }
        let named = statement.signatures.iter().map(|signer| signer.algorithm.as_str());
        if !named.eq(ALGORITHMS.iter().map(|algorithm| algorithm.name())) {
            return Err(PackageError::new(Refusal::BadSignature, "not signed with the two algorithms asked for"));
        }
        let (channel, context) = (statement.subject.channel().name(), statement.subject.context());
        for (algorithm, signer) in ALGORITHMS.iter().zip(&statement.signatures) {
            let signature = read(algorithm.signature_length())?;
            let id = (channel.to_string(), signer.algorithm.clone(), signer.key.clone());
            let unknown = || {
                let detail = format!("{} key {:?} for {channel}", signer.algorithm, signer.key);
                PackageError::new(Refusal::UnknownKey, detail)
            };
            let key = self.0.get(&id).ok_or_else(unknown)?;
            if !algorithm.verify(key, &message, context, &signature) {
                let detail = format!("the {} signature doesn't hold", signer.algorithm);
                return Err(PackageError::new(Refusal::BadSignature, detail));
            }
        }
        Ok(statement)
    }
}

impl Statement {
    fn is_of(&self, size: u64, sha512: &str) -> Result<(), PackageError> {
        let same = size == self.size && sha512 == self.sha512;
        same.then_some(()).ok_or_else(|| PackageError::new(Refusal::BadSignature, "the content is not what was signed"))
    }
}

pub(crate) fn sha512(data: &[u8]) -> String {
    Sha512::digest(data).iter().map(|byte| format!("{byte:02x}")).collect()
}
