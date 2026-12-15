//! The DKIM private key in the form SES's BYODKIM takes: base64 of the PKCS#1 `RSAPrivateKey`
//! DER, no PEM armour. Ours are stored as PKCS#8 (`DkimKey::private_pkcs8_b64`). P0-MAIL-8: the
//! decoded bytes are zeroed on drop, and errors never carry key bytes.

use super::api::SigningKey;
use anyhow::{Result, anyhow};
use base64::Engine;
use jkbase_control::mail::dkim::DkimKey;
use rsa::RsaPrivateKey;
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::pkcs8::DecodePrivateKey;
use zeroize::Zeroizing;

const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

pub(crate) fn byodkim_private_key(key: &DkimKey) -> Result<SigningKey> {
    let invalid = || anyhow!("stored DKIM key ({}) is not a PKCS#8 RSA key", key.selector);
    let pkcs8 = Zeroizing::new(B64.decode(&key.private_pkcs8_b64).map_err(|_| invalid())?);
    let private = RsaPrivateKey::from_pkcs8_der(&pkcs8).map_err(|_| invalid())?;
    // `SecretDocument` zeroes its buffer on drop.
    let pkcs1 = private.to_pkcs1_der().map_err(|_| invalid())?;
    Ok(SigningKey(B64.encode(pkcs1.as_bytes())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_control::mail::dkim::{Selector, generate_dkim_key};
    use rsa::pkcs1::DecodeRsaPrivateKey;
    use rsa::pkcs8::EncodePublicKey;

    #[test]
    fn pkcs8_round_trips_to_pkcs1_of_the_same_key() {
        let key = generate_dkim_key(Selector::Jk2, 1).unwrap();
        let out = byodkim_private_key(&key).unwrap();
        assert!(!out.0.contains("-----"), "no PEM armour");
        let der = B64.decode(&out.0).unwrap();
        let back = RsaPrivateKey::from_pkcs1_der(&der).expect("PKCS#1 RSAPrivateKey DER");
        // Same key: its public half is exactly the DKIM `p=` we publish.
        let spki = back.to_public_key().to_public_key_der().unwrap();
        assert_eq!(B64.encode(spki.as_bytes()), key.public_spki_b64);
        assert_eq!(rsa::traits::PublicKeyParts::size(&back), 256, "RSA-2048");
        // And it is not still PKCS#8 (which SES would also have to accept).
        assert!(RsaPrivateKey::from_pkcs8_der(&der).is_err());
    }

    #[test]
    fn a_corrupt_key_errors_without_its_bytes() {
        let mut key = generate_dkim_key(Selector::Jk1, 1).unwrap();
        key.private_pkcs8_b64 = "QUJDREVGRw==".into();
        let err = format!("{:#}", byodkim_private_key(&key).err().unwrap());
        assert!(!err.contains("QUJD"), "{err}");
        assert!(err.contains("jk1"), "{err}");
    }
}
