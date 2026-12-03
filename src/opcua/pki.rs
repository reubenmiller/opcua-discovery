//! A tedge-dot PKI directory, made readable for async-opcua.
//!
//! tedge-dot keeps its PKI in the OPC UA Part 12 layout: trusted server
//! certificates in `trusted/certs/`, rejected ones in `rejected/certs/`.
//! async-opcua's certificate store reads a flat `trusted/` directory and
//! trusts a certificate only when a copy named `<CN> [<thumbprint>].der` is
//! there, so it never finds the certificates `tedge-dot pki trust` added, and
//! it would write rejected certificates into tedge-dot's directory.
//!
//! [`StagedPki`] copies the trusted certificates into a private temporary
//! directory in async-opcua's layout. The session uses that directory; the
//! tedge-dot directory is only read. Only pinned certificates work: async-opcua
//! does not build chains, so a server trusted through a CA in `trusted/certs`
//! is not trusted here.

use std::fs;
use std::path::{Path, PathBuf};

use opcua::crypto::{CertificateStore, X509};
use tracing::debug;

use crate::error::{Result, ScanError};

/// Where tedge-dot keeps trusted certificates inside its PKI directory.
const TEDGE_DOT_TRUSTED: &str = "trusted/certs";
/// async-opcua's directories inside its PKI directory.
const TRUSTED: &str = "trusted";
const REJECTED: &str = "rejected";

/// A temporary async-opcua PKI directory holding a tedge-dot PKI's trusted
/// certificates. Removed when dropped.
#[derive(Debug)]
pub struct StagedPki {
    dir: tempfile::TempDir,
    /// The tedge-dot PKI directory the certificates came from.
    source: PathBuf,
    /// How many certificates were copied.
    trusted: usize,
}

/// A certificate async-opcua refused, described for an error message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertificateInfo {
    /// The subject's common name, when it has one.
    pub common_name: Option<String>,
    /// SHA-1 thumbprint, lower-case hex.
    pub thumbprint: String,
}

impl StagedPki {
    /// Stage the trusted certificates of the tedge-dot PKI directory `source`.
    /// A missing `trusted/certs` stages an empty trust list; files that are no
    /// certificate (CRLs, notes) are skipped.
    pub fn stage(source: &Path) -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("opcua-scan-pki-")
            .tempdir()
            .map_err(|e| ScanError::ClientBuild(format!("cannot create a PKI directory: {e}")))?;
        for sub in [TRUSTED, REJECTED] {
            fs::create_dir(dir.path().join(sub)).map_err(|e| {
                ScanError::ClientBuild(format!("cannot create a PKI directory: {e}"))
            })?;
        }

        let mut trusted = 0;
        let from = source.join(TEDGE_DOT_TRUSTED);
        if let Ok(entries) = fs::read_dir(&from) {
            let mut paths: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_file())
                .collect();
            paths.sort();
            for path in paths {
                let Some(cert) = read_certificate(&path) else {
                    debug!(file = %path.display(), "not a certificate; skipped");
                    continue;
                };
                let der = cert.to_der().map_err(|e| {
                    ScanError::ClientBuild(format!("cannot copy '{}': {e}", path.display()))
                })?;
                let target = dir
                    .path()
                    .join(TRUSTED)
                    .join(CertificateStore::cert_file_name(&cert));
                fs::write(&target, der).map_err(|e| {
                    ScanError::ClientBuild(format!("cannot copy '{}': {e}", path.display()))
                })?;
                trusted += 1;
            }
        } else {
            debug!(dir = %from.display(), "no trusted certificates");
        }
        debug!(
            source = %source.display(),
            staged = %dir.path().display(),
            trusted,
            "staged the tedge-dot trust list"
        );
        Ok(Self {
            dir,
            source: source.to_path_buf(),
            trusted,
        })
    }

    /// The directory to hand to async-opcua as its PKI directory.
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// The tedge-dot PKI directory the trust list came from.
    pub fn source(&self) -> &Path {
        &self.source
    }

    /// How many trusted certificates were staged.
    pub fn trusted(&self) -> usize {
        self.trusted
    }

    /// The certificate async-opcua rejected during this session, if any.
    pub fn rejected(&self) -> Option<CertificateInfo> {
        rejected_in(&self.dir.path().join(REJECTED))
    }
}

/// A certificate file in DER or PEM form.
fn read_certificate(path: &Path) -> Option<X509> {
    let bytes = fs::read(path).ok()?;
    X509::from_der(&bytes)
        .or_else(|_| X509::from_pem(&bytes))
        .ok()
}

/// The first certificate in an async-opcua `rejected/` directory.
pub fn rejected_in(dir: &Path) -> Option<CertificateInfo> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    paths.sort();
    paths
        .iter()
        .find_map(|p| read_certificate(p))
        .map(|cert| CertificateInfo {
            common_name: cert
                .common_name()
                .ok()
                .map(|c| c.trim().trim_start_matches("CN=").to_string())
                .filter(|c| !c.is_empty()),
            thumbprint: cert.thumbprint().as_hex_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua::crypto::{PrivateKey, X509Data};
    use opcua::types::ByteString;

    fn certificate(common_name: &str) -> X509 {
        let key = PrivateKey::new(2048).expect("key");
        let data = X509Data {
            key_size: 2048,
            common_name: common_name.into(),
            organization: "test".into(),
            organizational_unit: "test".into(),
            country: "DE".into(),
            state: "BW".into(),
            alt_host_names: vec!["urn:test".to_string(), "localhost".to_string()].into(),
            certificate_duration_days: 30,
        };
        X509::from_pkey(&key, &data).expect("certificate")
    }

    fn pem(cert: &X509) -> String {
        let b64 = ByteString::from(cert.to_der().unwrap()).as_base64();
        let lines: Vec<&str> = b64
            .as_bytes()
            .chunks(64)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            lines.join("\n")
        )
    }

    #[test]
    fn copies_trusted_certificates_under_async_opcua_names() {
        let source = tempfile::tempdir().unwrap();
        let certs = source.path().join(TEDGE_DOT_TRUSTED);
        fs::create_dir_all(&certs).unwrap();
        let der = certificate("TM262-10-OPCUA");
        let pem_cert = certificate("plc-7");
        fs::write(certs.join("server.der"), der.to_der().unwrap()).unwrap();
        fs::write(certs.join("plc-7.pem"), pem(&pem_cert)).unwrap();
        fs::write(certs.join("README"), "not a certificate").unwrap();
        fs::create_dir_all(source.path().join("trusted/crl")).unwrap();

        let staged = StagedPki::stage(source.path()).unwrap();

        assert_eq!(staged.trusted(), 2);
        for cert in [&der, &pem_cert] {
            let name = CertificateStore::cert_file_name(cert);
            let copy = fs::read(staged.path().join(TRUSTED).join(&name)).unwrap();
            assert_eq!(copy, cert.to_der().unwrap(), "{name}");
        }
        assert!(staged.path().join(REJECTED).is_dir());
        assert!(staged.rejected().is_none());
    }

    #[test]
    fn leaves_the_tedge_dot_directory_alone() {
        let source = tempfile::tempdir().unwrap();
        let staged = StagedPki::stage(source.path()).unwrap();
        assert_eq!(staged.trusted(), 0);
        assert_eq!(fs::read_dir(source.path()).unwrap().count(), 0);
        let path = staged.path().to_path_buf();
        drop(staged);
        assert!(!path.exists(), "the staged directory is removed");
    }

    #[test]
    fn describes_a_rejected_certificate() {
        let source = tempfile::tempdir().unwrap();
        let staged = StagedPki::stage(source.path()).unwrap();
        let cert = certificate("TM262-10-OPCUA");
        fs::write(
            staged
                .path()
                .join(REJECTED)
                .join(CertificateStore::cert_file_name(&cert)),
            cert.to_der().unwrap(),
        )
        .unwrap();
        assert_eq!(
            staged.rejected(),
            Some(CertificateInfo {
                common_name: Some("TM262-10-OPCUA".into()),
                thumbprint: cert.thumbprint().as_hex_string(),
            })
        );
    }
}
