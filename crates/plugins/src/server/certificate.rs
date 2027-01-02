//! The certificate of all plugins' servers, which this computer makes itself
//! when one is turned on for the first time.
//!
//! Nobody vouches for it, and no phone is asked to install anything: its browser
//! warns, and the person goes on. It can't vouch for others either. Its key never
//! leaves this computer, and only its user can read the file.

use super::{clock, hex, random};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rcgen::{CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert, ServerConfig};
use rustls::sign::CertifiedKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use time::{Duration, OffsetDateTime};

/// Apple's systems take none that is valid for more than 825 days.
const DAYS: i64 = 820;
/// With less than this left, a server that is turned on gets a new one.
const LEFT: u64 = 60 * super::DAY;
/// As many as it is made for: this computer's present ones, and some it had.
const ADDRESSES: usize = 16;

type Failure = Box<dyn std::error::Error + Send + Sync>;

pub(crate) struct Certificate {
    file: PathBuf,
    provider: Arc<CryptoProvider>,
    own: Mutex<Option<Own>>,
}

struct Own {
    key: Arc<CertifiedKey>,
    kept: Kept,
}

/// The file. Without `Debug`: the key is in it.
#[derive(Serialize, Deserialize)]
struct Kept {
    certificate: String,
    key: String,
    addresses: Vec<IpAddr>,
    /// In seconds since 1970.
    until: u64,
}

/// For rustls, which wants to print it.
struct Shared(Arc<Certificate>);

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the app's certificate")
    }
}

impl ResolvesServerCert for Shared {
    /// The present one, also in a server that was turned on with another.
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        super::lock(&self.0.own).as_ref().map(|own| own.key.clone())
    }
}

impl Certificate {
    pub fn new(file: PathBuf) -> Self {
        Self { file, provider: Arc::new(rustls::crypto::aws_lc_rs::default_provider()), own: Mutex::default() }
    }

    /// For a server at `address`. The certificate stays the same while it names
    /// the address and is valid; a new one names the addresses of before as well,
    /// so that going back to one of them needs no other.
    pub fn serve(
        self: &Arc<Self>,
        address: IpAddr,
        others: impl Iterator<Item = IpAddr>,
    ) -> Result<Arc<ServerConfig>, Failure> {
        {
            let mut own = super::lock(&self.own);
            self.load(&mut own);
            let fits = |own: &Own| own.kept.addresses.contains(&address) && own.kept.until > clock() + LEFT;
            if !own.as_ref().is_some_and(fits) {
                let before = own.as_ref().map(|own| own.kept.addresses.clone()).unwrap_or_default();
                let made = self.make(std::iter::once(address).chain(others).chain(before))?;
                // Without the file it works too, and the next start makes another.
                let saved = write(&self.file, &made.kept);
                saved.unwrap_or_else(|error| tracing::warn!(%error, "the servers' certificate not saved"));
                *own = Some(made);
            }
        }
        let config =
            ServerConfig::builder_with_provider(self.provider.clone()).with_safe_default_protocol_versions()?;
        let mut config = config.with_no_client_auth().with_cert_resolver(Arc::new(Shared(self.clone())));
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        // Every connection shows the certificate: after a change none goes on with
        // what was agreed under the one before.
        config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        config.send_tls13_tickets = 0;
        Ok(Arc::new(config))
    }

    /// Another one, now.
    pub fn renew(&self, addresses: impl Iterator<Item = IpAddr>) -> std::io::Result<()> {
        let made = self.make(addresses).map_err(std::io::Error::other)?;
        let mut own = super::lock(&self.own);
        write(&self.file, &made.kept)?;
        *own = Some(made);
        Ok(())
    }

    /// How its SHA-256 fingerprint begins, as browsers write it.
    pub fn print(&self) -> Option<String> {
        let mut own = super::lock(&self.own);
        self.load(&mut own);
        let hash = hex(&Sha256::digest(own.as_ref()?.key.cert.first()?));
        let bytes: Vec<_> = (0..8).map(|i| hash[2 * i..2 * i + 2].to_uppercase()).collect();
        Some(bytes.join(" "))
    }

    /// From the file, the first time. One that can't be read is none.
    fn load(&self, own: &mut Option<Own>) {
        if own.is_some() || !self.file.exists() {
            return;
        }
        let read = || -> Result<Own, Failure> { self.open(serde_json::from_slice(&std::fs::read(&self.file)?)?) };
        *own = read().inspect_err(|error| tracing::warn!(%error, "the servers' certificate can't be read")).ok();
    }

    fn open(&self, kept: Kept) -> Result<Own, Failure> {
        let certificate = CertificateDer::from(STANDARD.decode(&kept.certificate)?);
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(STANDARD.decode(&kept.key)?));
        let key = CertifiedKey::from_der(vec![certificate], key, &self.provider)?;
        Ok(Own { key: Arc::new(key), kept })
    }

    fn make(&self, wanted: impl Iterator<Item = IpAddr>) -> Result<Own, Failure> {
        let mut addresses = Vec::new();
        for address in wanted {
            if addresses.len() < ADDRESSES && !addresses.contains(&address) {
                addresses.push(address);
            }
        }
        let now = OffsetDateTime::now_utc();
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        // Anybody in the network can read it: nothing of the computer or its user.
        params.distinguished_name.push(DnType::CommonName, "SCToolBox");
        params.subject_alt_names = addresses.iter().copied().map(rcgen::SanType::IpAddress).collect();
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        // Firefox lets nobody past two of one name and number.
        let mut serial = random::<16>()?;
        serial[0] = serial[0] & 0x7f | 0x40;
        params.serial_number = Some(serial.to_vec().into());
        // A phone's clock may be behind.
        params.not_before = now - Duration::DAY;
        params.not_after = params.not_before + Duration::days(DAYS);
        let until = params.not_after.unix_timestamp().unsigned_abs();
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let certificate = STANDARD.encode(params.self_signed(&key)?.der());
        self.open(Kept { certificate, key: STANDARD.encode(key.serialize_der()), addresses, until })
    }
}

/// In one step, and never readable by others, not even for a moment. On Windows
/// the folder is in the user's own, which others can't read.
fn write(file: &Path, kept: &Kept) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let part = file.with_extension("part");
    // One that is left from before could have other permissions.
    if let Err(error) = std::fs::remove_file(&part)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error);
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&part)?.write_all(&serde_json::to_vec(kept)?)?;
    std::fs::rename(&part, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn it_is_made_once_and_kept() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("plugins/certificate.json");
        let first = Arc::new(Certificate::new(file.clone()));
        assert_eq!(first.print(), None);
        first.serve(at("192.168.1.5"), [at("10.0.0.2"), at("192.168.1.5")].into_iter()).unwrap();
        let print = first.print().unwrap();
        assert_eq!(print.len(), 23, "{print}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(!file.with_extension("part").exists());
        // Another server, and the next start of the app, also at the other address.
        first.serve(at("10.0.0.2"), std::iter::empty()).unwrap();
        let again = Arc::new(Certificate::new(file.clone()));
        again.serve(at("10.0.0.2"), std::iter::empty()).unwrap();
        assert_eq!((first.print(), again.print()), (Some(print.clone()), Some(print.clone())));

        // A new address needs a new one, and then there is a way back.
        again.serve(at("192.168.7.7"), std::iter::empty()).unwrap();
        let moved = again.print().unwrap();
        assert_ne!(moved, print);
        again.serve(at("192.168.1.5"), std::iter::empty()).unwrap();
        assert_eq!(again.print().unwrap(), moved);
        again.renew([at("192.168.1.5")].into_iter()).unwrap();
        assert_ne!(again.print().unwrap(), moved);
    }

    #[test]
    fn an_old_or_broken_one_is_replaced() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("certificate.json");
        let print = |file: &Path| {
            let own = Arc::new(Certificate::new(file.into()));
            own.serve(at("10.0.0.2"), std::iter::empty()).unwrap();
            own.print().unwrap()
        };
        let first = print(&file);
        let mut kept: Kept = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let days = (kept.until - clock()) / super::super::DAY;
        assert!((800..=825).contains(&days), "{days}");
        kept.until = clock() + LEFT - 10;
        std::fs::write(&file, serde_json::to_vec(&kept).unwrap()).unwrap();
        let second = print(&file);
        assert_ne!(first, second);
        std::fs::write(&file, "{").unwrap();
        assert_ne!(print(&file), second);
    }
}
