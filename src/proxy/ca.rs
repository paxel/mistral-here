//! The per-session CA. The host makes it for every proxy session; the key
//! goes to the sidecar only, the certificate to the session's trust store.
//! The sidecar issues a leaf certificate for each host it opens up.

use anyhow::{Context, Result};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

/// A CA certificate and its key, both PEM, and the CA's common name.
#[derive(Debug, Clone)]
pub struct Ca {
    pub name: String,
    pub cert_pem: String,
    pub key_pem: String,
}

/// The CA's parameters; the same for making it and for signing with it.
fn ca_params(name: &str) -> Result<CertificateParams> {
    let mut params = CertificateParams::new(Vec::<String>::new()).context("CA parameters")?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, name);
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    Ok(params)
}

/// Make a fresh CA for one session.
pub fn new_ca(session_id: &str) -> Result<Ca> {
    let name = format!("mistral_here secrets proxy {session_id}");
    let key = KeyPair::generate().context("generating the CA key")?;
    let cert = ca_params(&name)?
        .self_signed(&key)
        .context("signing the CA")?;
    Ok(Ca {
        name,
        cert_pem: cert.pem(),
        key_pem: key.serialize_pem(),
    })
}

/// A leaf certificate for `host`, signed by `ca`, as rustls takes it.
pub fn leaf(ca: &Ca, host: &str) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let ca_key = KeyPair::from_pem(&ca.key_pem).context("reading the CA key")?;
    let issuer = Issuer::new(ca_params(&ca.name)?, ca_key);
    let params = CertificateParams::new(vec![host.to_string()]).context("leaf parameters")?;
    let key = KeyPair::generate().context("generating a leaf key")?;
    let cert = params.signed_by(&key, &issuer).context("signing a leaf")?;
    Ok((
        vec![cert.der().clone()],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issues_leaves_for_hosts() -> Result<()> {
        let ca = new_ca("s")?;
        assert!(ca.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(ca.key_pem.contains("PRIVATE KEY"));
        let (chain, _key) = leaf(&ca, "api.mistral.ai")?;
        assert_eq!(chain.len(), 1);
        Ok(())
    }
}
