//! The cryptography of signing identities: RSA keys (PKCS#8 PEM), certificate requests for Apple, the self-signed TEST
//! certificate, CMS-signed profiles, certificates read back out of a signature, and the App Store Connect API's
//! ES256 tokens. Platform-neutral (ship-mac uses it too).
use anyhow::{Context, Result};
use base64::Engine;
use cms::cert::{CertificateChoices, IssuerAndSerialNumber};
use cms::content_info::{CmsVersion, ContentInfo};
use cms::signed_data::{CertificateSet, EncapsulatedContentInfo, SignedData, SignerIdentifier, SignerInfo, SignerInfos};
use rand_core::{OsRng, RngCore};
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey, LineEnding};
use rsa::signature::{SignatureEncoding, Signer};
use rsa::RsaPrivateKey;
use sha2::{Digest, Sha256};
use std::str::FromStr;
use std::time::{Duration, SystemTime};
use x509_cert::attr::Attribute;
use x509_cert::der::asn1::{BitString, OctetString, SetOfVec, UtcTime};
use x509_cert::der::oid::db::{rfc4519, rfc5280, rfc5911, rfc5912};
use x509_cert::der::{Any, Decode, Encode, EncodePem, Tag, Tagged};
use x509_cert::ext::pkix::{ExtendedKeyUsage, KeyUsage, KeyUsages};
use x509_cert::ext::Extension;
use x509_cert::name::Name;
use x509_cert::request::{CertReq, CertReqInfo};
use x509_cert::serial_number::SerialNumber;
use x509_cert::spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned};
use x509_cert::time::{Time, Validity};
use x509_cert::{Certificate, TbsCertificate, Version};

/// A new 2048-bit RSA key and its PKCS#8 PEM (what Apple's portal and rcodesign take)
pub fn new_key() -> Result<(RsaPrivateKey, String)> {
    let key = RsaPrivateKey::new(&mut OsRng, 2048)?;
    let pem = key.to_pkcs8_pem(LineEnding::LF)?.to_string();
    Ok((key, pem))
}

pub fn rsa_key(pem: &str) -> Result<RsaPrivateKey> {
    RsaPrivateKey::from_pkcs8_pem(pem).or_else(|_| RsaPrivateKey::from_pkcs1_pem(pem)).context("not an RSA private key (PEM)")
}

fn sha256_rsa() -> AlgorithmIdentifierOwned {
    AlgorithmIdentifierOwned { oid: rfc5912::SHA_256_WITH_RSA_ENCRYPTION, parameters: Some(Any::null()) }
}

fn sign(key: &RsaPrivateKey, data: &[u8]) -> Vec<u8> {
    rsa::pkcs1v15::SigningKey::<Sha256>::new(key.clone()).sign(data).to_vec()
}

fn spki(key: &RsaPrivateKey) -> Result<SubjectPublicKeyInfoOwned> {
    Ok(SubjectPublicKeyInfoOwned::from_der(key.to_public_key().to_public_key_der()?.as_bytes())?)
}

/// A name from RFC 4514 attributes in the order they are listed (the first is the outermost)
fn name(rdns: &[(&str, &str)]) -> Result<Name> {
    let s: Vec<String> = rdns.iter().rev().map(|(k, v)| format!("{k}={}", v.replace('\\', "\\\\").replace(',', "\\,").replace('+', "\\+"))).collect();
    Ok(Name::from_str(&s.join(","))?)
}

/// A PKCS#10 certificate request for CN (PEM), as Apple's certificates API takes it
pub fn csr(key: &RsaPrivateKey, common_name: &str) -> Result<String> {
    let info = CertReqInfo { version: x509_cert::request::Version::V1, subject: name(&[("CN", common_name)])?, public_key: spki(key)?, attributes: Default::default() };
    let signature = BitString::from_bytes(&sign(key, &info.to_der()?))?;
    Ok(CertReq { info, algorithm: sha256_rsa(), signature }.to_pem(LineEnding::LF)?)
}

/// A self-signed code-signing certificate (DER) valid for a year: subject CN and OU (the team, as Apple's)
pub fn self_signed(key: &RsaPrivateKey, common_name: &str, unit: &str) -> Result<Vec<u8>> {
    let subject = name(&[("CN", common_name), ("OU", unit)])?;
    let mut serial = [0u8; 20];
    OsRng.fill_bytes(&mut serial);
    serial[0] &= 0x7f;
    serial[0] |= 0x01;
    let now = SystemTime::now();
    let time = |t: SystemTime| -> Result<Time> { Ok(Time::UtcTime(UtcTime::from_system_time(t)?)) };
    let ext = |oid, value: Vec<u8>| -> Result<Extension> { Ok(Extension { extn_id: oid, critical: true, extn_value: OctetString::new(value)? }) };
    let tbs = TbsCertificate {
        version: Version::V3,
        serial_number: SerialNumber::new(&serial)?,
        signature: sha256_rsa(),
        issuer: subject.clone(),
        validity: Validity { not_before: time(now)?, not_after: time(now + Duration::from_secs(365 * 86400))? },
        subject,
        subject_public_key_info: spki(key)?,
        issuer_unique_id: None,
        subject_unique_id: None,
        extensions: Some(vec![
            ext(rfc5280::ID_CE_EXT_KEY_USAGE, ExtendedKeyUsage(vec![rfc5280::ID_KP_CODE_SIGNING]).to_der()?)?,
            ext(rfc5280::ID_CE_KEY_USAGE, KeyUsage(KeyUsages::DigitalSignature.into()).to_der()?)?,
        ]),
    };
    let signature = BitString::from_bytes(&sign(key, &tbs.to_der()?))?;
    Ok(Certificate { tbs_certificate: tbs, signature_algorithm: sha256_rsa(), signature }.to_der()?)
}

/// What signing needs to know of a certificate
pub struct CertInfo {
    /// the serial number in hex, upper case, no leading zeros (as App Store Connect lists it)
    pub serial: String,
    pub not_after: SystemTime,
    /// the subject's common name
    pub common_name: Option<String>,
    /// the public key (SubjectPublicKeyInfo, DER)
    pub spki: Vec<u8>,
}

/// The subject's organizational unit (a Developer ID certificate's team id)
pub fn subject_ou(der: &[u8]) -> Option<String> {
    let c = Certificate::from_der(der).ok()?;
    c.tbs_certificate.subject.0.iter().flat_map(|rdn| rdn.0.iter()).find(|a| a.oid == rfc4519::OU).map(|a| String::from_utf8_lossy(a.value.value()).into_owned())
}

pub fn cert_info(der: &[u8]) -> Result<CertInfo> {
    let c = Certificate::from_der(der).context("not an X.509 certificate (DER)")?;
    let t = &c.tbs_certificate;
    let serial: String = t.serial_number.as_bytes().iter().map(|b| format!("{b:02X}")).collect();
    let common_name = t.subject.0.iter().flat_map(|rdn| rdn.0.iter()).find(|a| a.oid == rfc4519::CN).map(|a| {
        let v = a.value.value();
        if a.value.tag() == Tag::BmpString {
            String::from_utf16_lossy(&v.chunks(2).map(|c| u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])).collect::<Vec<_>>())
        } else {
            String::from_utf8_lossy(v).into_owned()
        }
    });
    Ok(CertInfo {
        serial: serial.trim_start_matches('0').to_string(),
        not_after: t.validity.not_after.to_system_time(),
        common_name: common_name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        spki: t.subject_public_key_info.to_der()?,
    })
}

/// The public key (SubjectPublicKeyInfo DER) of a PEM private key: RSA (PKCS#8 / PKCS#1) or P-256 (PKCS#8 / SEC1)
pub fn public_key_of(pem: &str) -> Result<Vec<u8>> {
    if let Ok(k) = rsa_key(pem) {
        return Ok(k.to_public_key().to_public_key_der()?.into_vec());
    }
    let k = p256::SecretKey::from_pkcs8_pem(pem).or_else(|_| p256::SecretKey::from_sec1_pem(pem)).context("not an RSA or P-256 private key (PEM)")?;
    Ok(k.public_key().to_public_key_der()?.into_vec())
}

/// CMS SignedData (DER) carrying CONTENT, signed with KEY by CERT (DER) and carrying it: what a provisioning profile
/// is. Signed attributes: content type, signing time, message digest.
pub fn cms_sign(content: &[u8], key: &RsaPrivateKey, cert_der: &[u8]) -> Result<Vec<u8>> {
    let cert = Certificate::from_der(cert_der)?;
    let sha256 = AlgorithmIdentifierOwned { oid: rfc5912::ID_SHA_256, parameters: None };
    let attr = |oid, v: Any| -> Result<Attribute> { Ok(Attribute { oid, values: SetOfVec::try_from(vec![v])? }) };
    let signed_attrs = SetOfVec::try_from(vec![
        attr(rfc5911::ID_CONTENT_TYPE, Any::encode_from(&rfc5911::ID_DATA)?)?,
        attr(rfc5911::ID_SIGNING_TIME, Any::encode_from(&UtcTime::from_system_time(SystemTime::now())?)?)?,
        attr(rfc5911::ID_MESSAGE_DIGEST, Any::encode_from(&OctetString::new(Sha256::digest(content).to_vec())?)?)?,
    ])?;
    let signature = OctetString::new(sign(key, &signed_attrs.to_der()?))?;
    let signer = SignerInfo {
        version: CmsVersion::V1,
        sid: SignerIdentifier::IssuerAndSerialNumber(IssuerAndSerialNumber { issuer: cert.tbs_certificate.issuer.clone(), serial_number: cert.tbs_certificate.serial_number.clone() }),
        digest_alg: sha256.clone(),
        signed_attrs: Some(signed_attrs),
        signature_algorithm: AlgorithmIdentifierOwned { oid: rfc5912::RSA_ENCRYPTION, parameters: Some(Any::null()) },
        signature,
        unsigned_attrs: None,
    };
    let sd = SignedData {
        version: CmsVersion::V1,
        digest_algorithms: SetOfVec::try_from(vec![sha256])?,
        encap_content_info: EncapsulatedContentInfo { econtent_type: rfc5911::ID_DATA, econtent: Some(Any::encode_from(&OctetString::new(content)?)?) },
        certificates: Some(CertificateSet(SetOfVec::try_from(vec![CertificateChoices::Certificate(cert)])?)),
        crls: None,
        signer_infos: SignerInfos(SetOfVec::try_from(vec![signer])?),
    };
    Ok(ContentInfo { content_type: rfc5911::ID_SIGNED_DATA, content: Any::encode_from(&sd)? }.to_der()?)
}

/// The certificates (DER) a PEM CMS signature carries (rcodesign extract cms-pem)
pub fn cms_certificates(pem: &[u8]) -> Result<Vec<Vec<u8>>> {
    let (_, der) = x509_cert::der::pem::decode_vec(pem).map_err(|e| anyhow::anyhow!("not a PEM signature: {e}"))?;
    let sd = ContentInfo::from_der(&der)?.content.decode_as::<SignedData>()?;
    let mut out = vec![];
    for c in sd.certificates.map(|s| s.0.into_vec()).unwrap_or_default() {
        if let CertificateChoices::Certificate(c) = c {
            out.push(c.to_der()?);
        }
    }
    Ok(out)
}

pub fn b64url(b: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// An App Store Connect API token: an ES256 JWT for KEY_ID / ISSUER, signed with the .p8 key (PKCS#8 P-256 PEM),
/// valid 20 minutes
pub fn asc_token(p8: &str, key_id: &str, issuer: &str) -> Result<String> {
    let key = p256::ecdsa::SigningKey::from_pkcs8_pem(p8).context("the App Store Connect key (.p8) is not a P-256 private key")?;
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_secs();
    let head = b64url(serde_json::json!({"alg": "ES256", "kid": key_id, "typ": "JWT"}).to_string().as_bytes());
    let claims = b64url(serde_json::json!({"iss": issuer, "iat": now, "exp": now + 1200, "aud": "appstoreconnect-v1"}).to_string().as_bytes());
    let sig: p256::ecdsa::Signature = key.sign(format!("{head}.{claims}").as_bytes());
    Ok(format!("{head}.{claims}.{}", b64url(&sig.to_bytes())))
}

/// The XML plist inside a provisioning profile (CMS-signed; the payload is plain inside it)
pub fn profile_payload(prov: &[u8]) -> Result<plist::Dictionary> {
    let start = memchr::memmem::find(prov, b"<?xml").context("no plist in the profile")?;
    let end = memchr::memmem::rfind(prov, b"</plist>").filter(|&e| e > start).context("no plist in the profile")? + b"</plist>".len();
    plist::from_bytes(&prov[start..end]).context("the profile's plist")
}

pub fn sha1_hex(b: &[u8]) -> String {
    sha1_smol::Sha1::from(b).digest().to_string().to_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_round_trip() {
        let (key, pem) = new_key().unwrap();
        let der = self_signed(&key, "Apple Distribution: x (TEST000000)", "TEST000000").unwrap();
        let info = cert_info(&der).unwrap();
        assert_eq!(info.common_name.as_deref(), Some("Apple Distribution: x (TEST000000)"));
        assert_eq!(info.spki, public_key_of(&pem).unwrap());
        assert!(info.not_after > SystemTime::now() + Duration::from_secs(364 * 86400));
        // the subject is CN then OU, as rcodesign and Apple's tools read it
        let c = Certificate::from_der(&der).unwrap();
        assert_eq!(c.tbs_certificate.subject.0[0].0.as_slice()[0].oid, rfc4519::CN);
        let plist = b"<?xml version=\"1.0\"?><plist><dict><key>A</key><string>b</string></dict></plist>";
        let prov = cms_sign(plist, &key, &der).unwrap();
        assert_eq!(profile_payload(&prov).unwrap().get("A").unwrap().as_string(), Some("b"));
        let pem_sig = x509_cert::der::pem::encode_string("PKCS7", LineEnding::LF, &prov).unwrap();
        assert_eq!(cms_certificates(pem_sig.as_bytes()).unwrap(), vec![der]);
        assert!(csr(&key, "omarchy-apple-dev").unwrap().starts_with("-----BEGIN CERTIFICATE REQUEST-----\n"));
    }

    #[test]
    fn es256_token() {
        let k = p256::SecretKey::random(&mut OsRng);
        let pem = k.to_pkcs8_pem(LineEnding::LF).unwrap();
        let t = asc_token(&pem, "KEY", "ISS").unwrap();
        let parts: Vec<_> = t.split('.').collect();
        let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(sig.len(), 64);
        use p256::ecdsa::signature::Verifier;
        let vk = p256::ecdsa::VerifyingKey::from(k.public_key());
        vk.verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &p256::ecdsa::Signature::from_slice(&sig).unwrap()).unwrap();
    }
}
