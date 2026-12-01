//! Local provider trust. Never deserialize TLS settings from a gateway catalog.
use super::{Error, Path, Result};
use ureq::tls::{Certificate, TlsConfig};

pub(super) fn load(path: Option<&Path>) -> Result<Option<TlsConfig>> {
    let Some(path) = path else { return Ok(None) };
    let pem = std::fs::read(path)
        .map_err(|err| Error::new(format!("cannot read tlsCaFile {}: {err}", path.display())))?;
    let invalid = || {
        Error::new(format!(
            "tlsCaFile {}: expected a PEM bundle of X.509 certificates",
            path.display()
        ))
    };
    let mut certificates = Vec::new();
    let mut roots = rustls::RootCertStore::empty();
    // parse_pem skips arbitrary text and unknown PEM labels. Require the
    // entire file (not just one recognizable block) to be a certificate bundle.
    let mut rest = std::str::from_utf8(&pem).map_err(|_| invalid())?.trim();
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    while !rest.is_empty() {
        let (body, tail) = rest
            .strip_prefix(BEGIN)
            .and_then(|s| s.split_once(END))
            .ok_or_else(invalid)?;
        if body.contains("-----") {
            return Err(invalid());
        }
        let block = &rest[..rest.len() - tail.len()];
        let cert = Certificate::from_pem(block.as_bytes()).map_err(|_| invalid())?;
        rest = tail.trim_start();
        // ureq skips unparseable DER in a Specific root list; reject a partially
        // invalid bundle instead of silently accepting its remaining anchors.
        roots.add(cert.der().into()).map_err(|_| invalid())?;
        certificates.push(cert);
    }
    if certificates.is_empty() {
        return Err(invalid());
    }
    Ok(Some(
        TlsConfig::builder().root_certs(certificates.into()).build(),
    ))
}

pub(crate) fn certificate_error(error: &ureq::Error) -> bool {
    // Rustls handshake errors from complete_io arrive inside std::io::Error.
    let tls = match error {
        ureq::Error::Rustls(err) => Some(err),
        ureq::Error::Io(err) => err
            .get_ref()
            .and_then(|e| e.downcast_ref::<rustls::Error>()),
        _ => None,
    };
    matches!(tls, Some(rustls::Error::InvalidCertificate(_)))
}
