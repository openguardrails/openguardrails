//! The fleet CA: generation and leaf signing.

use anyhow::Context as _;
use ogr_edge_proto::SignResponse;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PublicKeyData as _, SubjectPublicKeyInfo,
};
use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};

const CA_DAYS: i64 = 5 * 365;
/// Short, so a revoked device loses interception soon.
const LEAF_HOURS: i64 = 24;

#[derive(Serialize, Deserialize)]
pub struct Ca {
    pub cert_pem: String,
    pub(crate) key_pem: String,
}

fn der(cert_pem: &str) -> anyhow::Result<Vec<u8>> {
    let (_, pem) = x509_parser::pem::parse_x509_pem(cert_pem.as_bytes())
        .map_err(|_| anyhow::anyhow!("the certificate is not valid PEM"))?;
    if pem.label != "CERTIFICATE" {
        anyhow::bail!("the certificate is not valid PEM");
    }
    Ok(pem.contents)
}

/// Uppercase, colon-separated SHA-256 of a certificate.
pub fn fingerprint(cert_pem: &str) -> Option<String> {
    use sha2::{Digest as _, Sha256};
    let hex: Vec<String> = Sha256::digest(der(cert_pem).ok()?)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
    Some(hex.join(":"))
}

impl Ca {
    pub fn generate() -> anyhow::Result<Self> {
        let key = KeyPair::generate()?;
        let mut p = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        // The id keeps a rotated CA distinguishable in trust stores.
        let id = uuid::Uuid::new_v4().simple().to_string();
        dn.push(
            DnType::CommonName,
            format!("OpenGuardrails Edge CA {}", &id[..8]),
        );
        p.distinguished_name = dn;
        p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        p.not_before = OffsetDateTime::now_utc() - Duration::hours(1);
        p.not_after = OffsetDateTime::now_utc() + Duration::days(CA_DAYS);
        let cert = p.self_signed(&key)?;
        Ok(Self {
            cert_pem: cert.pem(),
            key_pem: key.serialize_pem(),
        })
    }

    /// An organization's own CA. It must be a CA certificate, valid now, and the
    /// key must be its key: otherwise every device would fail at its first
    /// handshake.
    pub fn import(cert_pem: &str, key_pem: &str) -> anyhow::Result<Self> {
        let key = KeyPair::from_pem(key_pem).context("the private key is not valid PEM")?;
        let der = der(cert_pem)?;
        let (_, cert) = x509_parser::parse_x509_certificate(&der)
            .map_err(|_| anyhow::anyhow!("the certificate cannot be parsed"))?;
        if !cert.is_ca() {
            anyhow::bail!("the certificate is not a CA certificate");
        }
        if !cert.validity().is_valid() {
            anyhow::bail!("the certificate is not valid now");
        }
        if cert.public_key().raw != key.subject_public_key_info() {
            anyhow::bail!("the private key does not belong to the certificate");
        }
        Ok(Self {
            cert_pem: format!("{}\n", cert_pem.trim()),
            key_pem: key_pem.to_string(),
        })
    }

    /// Everything but the public key is ours: a device cannot pick names,
    /// usages or lifetime.
    pub fn sign(&self, host: &str, public_key_pem: &str) -> anyhow::Result<SignResponse> {
        let spki = SubjectPublicKeyInfo::from_pem(public_key_pem).context("public_key_pem")?;
        let issuer = Issuer::from_ca_cert_pem(&self.cert_pem, KeyPair::from_pem(&self.key_pem)?)?;
        let mut p = CertificateParams::new(vec![host.to_string()])?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, host);
        p.distinguished_name = dn;
        p.use_authority_key_identifier_extension = true;
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        p.not_before = OffsetDateTime::now_utc() - Duration::hours(1);
        p.not_after = OffsetDateTime::now_utc() + Duration::hours(LEAF_HOURS);
        let not_after = p.not_after.unix_timestamp();
        let cert = p.signed_by(&spki, &issuer)?;
        Ok(SignResponse {
            cert_pem: cert.pem(),
            not_after,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_checks_what_it_is_given() {
        let a = Ca::generate().unwrap();
        let b = Ca::generate().unwrap();
        let ok = Ca::import(&a.cert_pem, &a.key_pem).unwrap();
        assert_eq!(fingerprint(&ok.cert_pem), fingerprint(&a.cert_pem));
        assert_eq!(fingerprint(&a.cert_pem).unwrap().len(), 95);
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = ok
            .sign("x.example.com", &leaf_key.public_key_pem())
            .unwrap();

        let err = |c: &str, k: &str| Ca::import(c, k).err().unwrap().to_string();
        assert!(err(&a.cert_pem, &b.key_pem).contains("does not belong"));
        assert!(err("junk", &a.key_pem).contains("PEM"));
        assert!(err(&a.cert_pem, "junk").contains("PEM"));
        assert!(err(&leaf.cert_pem, &leaf_key.serialize_pem()).contains("not a CA"));
    }
}
