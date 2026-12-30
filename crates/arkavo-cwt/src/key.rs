//! One verifying-key type for every CWT the edge checks. Permits carry the
//! key inline in `cnf`; bearer tokens look it up by `kid`. Both end here.

use crate::CwtError;
use ciborium::Value;
use coset::iana::{
    Algorithm, Ec2KeyParameter, EllipticCurve, EnumI64, KeyOperation, KeyType, OkpKeyParameter,
};
use coset::{CoseKey, CoseKeyBuilder, Label, RegisteredLabel};
use p256::ecdsa::signature::Verifier as _;

#[derive(Clone, Debug)]
pub enum VerifyingKey {
    Ed25519(ed25519_dalek::VerifyingKey),
    P256(p256::ecdsa::VerifyingKey),
}

impl VerifyingKey {
    pub fn algorithm(&self) -> Algorithm {
        match self {
            Self::Ed25519(_) => Algorithm::EdDSA,
            Self::P256(_) => Algorithm::ES256,
        }
    }

    /// Recover a verification key from a COSE_Key.
    ///
    /// `alg` and `key_ops` are honoured when present (RFC 8152 section 7):
    /// a key that declares an algorithm must declare the one its type signs
    /// with, and a key that enumerates its operations must include `verify`.
    /// Both are optional in COSE, and a key that states neither is used as
    /// its `kty` and curve describe it.
    pub fn from_cose_key(key: &CoseKey) -> Result<Self, CwtError> {
        expect_key_ops(key)?;
        match key.kty {
            RegisteredLabel::Assigned(KeyType::OKP) => {
                expect_curve(key, OkpKeyParameter::Crv.to_i64(), EllipticCurve::Ed25519)?;
                expect_algorithm(key, Algorithm::EdDSA)?;
                let x = bytes_param(key, OkpKeyParameter::X.to_i64(), "x")?;
                let raw: [u8; 32] = x
                    .try_into()
                    .map_err(|_| CwtError::Key("Ed25519 x must be 32 bytes".into()))?;
                ed25519_dalek::VerifyingKey::from_bytes(&raw)
                    .map(Self::Ed25519)
                    .map_err(|e| CwtError::Key(e.to_string()))
            }
            RegisteredLabel::Assigned(KeyType::EC2) => {
                expect_curve(key, Ec2KeyParameter::Crv.to_i64(), EllipticCurve::P_256)?;
                expect_algorithm(key, Algorithm::ES256)?;
                let x = bytes_param(key, Ec2KeyParameter::X.to_i64(), "x")?;
                let y = bytes_param(key, Ec2KeyParameter::Y.to_i64(), "y")?;
                let (Ok(x), Ok(y)) = (
                    <&p256::FieldBytes>::try_from(x),
                    <&p256::FieldBytes>::try_from(y),
                ) else {
                    return Err(CwtError::Key("P-256 coordinates must be 32 bytes".into()));
                };
                let point = p256::Sec1Point::from_affine_coordinates(x, y, false);
                p256::ecdsa::VerifyingKey::from_sec1_point(&point)
                    .map(Self::P256)
                    .map_err(|e| CwtError::Key(e.to_string()))
            }
            _ => Err(CwtError::Key("key type is neither OKP nor EC2".into())),
        }
    }

    pub fn to_cose_key(&self) -> CoseKey {
        match self {
            Self::Ed25519(key) => CoseKeyBuilder::new_okp_key()
                .param(
                    OkpKeyParameter::Crv.to_i64(),
                    Value::from(EllipticCurve::Ed25519.to_i64()),
                )
                .param(
                    OkpKeyParameter::X.to_i64(),
                    Value::Bytes(key.to_bytes().to_vec()),
                )
                .algorithm(Algorithm::EdDSA)
                .build(),
            Self::P256(key) => {
                let point = key.to_sec1_point(false);
                let x = point.x().map(|c| c.to_vec()).unwrap_or_default();
                let y = point.y().map(|c| c.to_vec()).unwrap_or_default();
                CoseKeyBuilder::new_ec2_pub_key(EllipticCurve::P_256, x, y)
                    .algorithm(Algorithm::ES256)
                    .build()
            }
        }
    }

    pub fn verify(
        &self,
        algorithm: Algorithm,
        data: &[u8],
        signature: &[u8],
    ) -> Result<(), CwtError> {
        if algorithm != self.algorithm() {
            return Err(CwtError::KeyAlgorithmMismatch);
        }
        match self {
            Self::Ed25519(key) => {
                let sig = ed25519_dalek::Signature::from_slice(signature)
                    .map_err(|_| CwtError::BadSignature)?;
                key.verify_strict(data, &sig)
                    .map_err(|_| CwtError::BadSignature)
            }
            Self::P256(key) => {
                let sig = p256::ecdsa::Signature::from_slice(signature)
                    .map_err(|_| CwtError::BadSignature)?;
                key.verify(data, &sig).map_err(|_| CwtError::BadSignature)
            }
        }
    }

    /// 32 raw bytes for Ed25519, 65-byte uncompressed SEC1 for P-256.
    pub fn public_key_bytes(&self) -> Vec<u8> {
        match self {
            Self::Ed25519(key) => key.to_bytes().to_vec(),
            Self::P256(key) => key.to_sec1_point(false).as_bytes().to_vec(),
        }
    }
}

fn param(key: &CoseKey, label: i64) -> Option<&Value> {
    key.params
        .iter()
        .find(|(candidate, _)| *candidate == Label::Int(label))
        .map(|(_, value)| value)
}

fn bytes_param<'a>(key: &'a CoseKey, label: i64, name: &str) -> Result<&'a [u8], CwtError> {
    param(key, label)
        .and_then(Value::as_bytes)
        .map(Vec::as_slice)
        .ok_or_else(|| CwtError::Key(format!("COSE key is missing its {name} coordinate")))
}

/// A COSE key may restrict itself to one algorithm (RFC 8152 section 7,
/// label 3). When it does, it must be the algorithm its key type signs with:
/// honouring a key that names something else would let a publisher's stated
/// restriction be ignored.
/// The polymorphic algorithm `alg` fully specifies, if it is one of RFC
/// 9864's: ESP256 is ES256 over P-256, and Ed25519 is EdDSA over Ed25519.
/// This edge's keys are only those curves, so each pair signs and verifies
/// alike. Tokens and keys are read under either identifier; what this edge
/// writes keeps the polymorphic one until the identity provider and KAS that
/// read it accept the new ones (#766).
pub(crate) fn polymorphic(alg: Algorithm) -> Algorithm {
    match alg {
        Algorithm::ESP256 => Algorithm::ES256,
        Algorithm::Ed25519 => Algorithm::EdDSA,
        other => other,
    }
}

fn expect_algorithm(key: &CoseKey, expected: Algorithm) -> Result<(), CwtError> {
    match &key.alg {
        None => Ok(()),
        Some(coset::RegisteredLabelWithPrivate::Assigned(actual))
            if polymorphic(*actual) == expected =>
        {
            Ok(())
        }
        Some(actual) => Err(CwtError::Key(format!(
            "COSE key declares alg {actual:?}, which is not {expected:?}"
        ))),
    }
}

/// A COSE key may enumerate the operations it is for (label 4). A key that
/// does must include `verify`; one that does not is unrestricted.
fn expect_key_ops(key: &CoseKey) -> Result<(), CwtError> {
    if key.key_ops.is_empty()
        || key
            .key_ops
            .contains(&RegisteredLabel::Assigned(KeyOperation::Verify))
    {
        Ok(())
    } else {
        Err(CwtError::Key(
            "COSE key's key_ops does not include verify".into(),
        ))
    }
}

fn expect_curve(key: &CoseKey, label: i64, curve: EllipticCurve) -> Result<(), CwtError> {
    let actual = param(key, label).and_then(Value::as_integer);
    if actual == Some(curve.to_i64().into()) {
        Ok(())
    } else {
        Err(CwtError::Key(format!("unexpected curve {actual:?}")))
    }
}

/// A fresh Ed25519 signing key for tests. `SigningKey::generate` wants a
/// `rand_core` 0.10 generator, which the workspace's `rand` does not provide;
/// a signing key is exactly its 32-byte seed, so drawing the seed is the same
/// operation.
#[cfg(test)]
pub(crate) fn random_ed25519_signing_key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&rand::random())
}

#[cfg(test)]
mod tests {
    use super::*;
    use coset::iana::Algorithm;
    // One trait signs for both curves: ed25519-dalek and p256 re-export the
    // same `signature` crate.
    use p256::ecdsa::signature::Signer as _;
    use p256::elliptic_curve::Generate;

    #[test]
    fn ed25519_round_trips_through_cose_key() {
        let signing = random_ed25519_signing_key();
        let key = VerifyingKey::Ed25519(signing.verifying_key());
        let back = VerifyingKey::from_cose_key(&key.to_cose_key()).unwrap();
        assert_eq!(back.public_key_bytes(), key.public_key_bytes());
        let sig = signing.sign(b"data");
        back.verify(Algorithm::EdDSA, b"data", &sig.to_bytes())
            .unwrap();
    }

    #[test]
    fn p256_round_trips_and_rejects_wrong_algorithm() {
        let signing = p256::ecdsa::SigningKey::generate();
        let key = VerifyingKey::P256(*signing.verifying_key());
        let back = VerifyingKey::from_cose_key(&key.to_cose_key()).unwrap();
        let sig: p256::ecdsa::Signature = signing.sign(b"data");
        back.verify(Algorithm::ES256, b"data", &sig.to_bytes())
            .unwrap();
        assert!(matches!(
            back.verify(Algorithm::EdDSA, b"data", &sig.to_bytes()),
            Err(CwtError::KeyAlgorithmMismatch)
        ));
    }

    #[test]
    fn tampered_signature_is_bad_signature() {
        let signing = random_ed25519_signing_key();
        let key = VerifyingKey::Ed25519(signing.verifying_key());
        let mut sig = signing.sign(b"data").to_bytes();
        sig[0] ^= 0x01;
        assert!(matches!(
            key.verify(Algorithm::EdDSA, b"data", &sig),
            Err(CwtError::BadSignature)
        ));
    }

    /// RFC 8152 section 7: `alg` restricts the key to one algorithm. A key
    /// published as ES256 must not be accepted as an Ed25519 verifier just
    /// because its `kty` and curve line up.
    #[test]
    fn declared_algorithm_must_match_the_key_type() {
        let signing = random_ed25519_signing_key();
        let mut cose = VerifyingKey::Ed25519(signing.verifying_key()).to_cose_key();
        cose.alg = Some(coset::RegisteredLabelWithPrivate::Assigned(
            Algorithm::ES256,
        ));
        assert!(matches!(
            VerifyingKey::from_cose_key(&cose),
            Err(CwtError::Key(message)) if message.contains("alg")
        ));

        // A key that declares nothing is used as its type describes it.
        cose.alg = None;
        assert!(VerifyingKey::from_cose_key(&cose).is_ok());
    }

    /// RFC 8032 section 7.1, test 1, as a COSE_Key (RFC 8152 section 13.2):
    /// `{1: 1 (OKP), 3: -8 (EdDSA), -1: 6 (Ed25519), -2: x}`. A published key
    /// set is read by other implementations, so the bytes are pinned rather
    /// than only round-tripped.
    #[test]
    fn ed25519_cose_key_and_signature_match_the_rfc8032_vector() {
        use coset::CborSerializable;

        const PUBLIC: [u8; 32] = [
            0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64,
            0x07, 0x3a, 0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68,
            0xf7, 0x07, 0x51, 0x1a,
        ];
        const SIGNATURE: [u8; 64] = [
            0xe5, 0x56, 0x43, 0x00, 0xc3, 0x60, 0xac, 0x72, 0x90, 0x86, 0xe2, 0xcc, 0x80, 0x6e,
            0x82, 0x8a, 0x84, 0x87, 0x7f, 0x1e, 0xb8, 0xe5, 0xd9, 0x74, 0xd8, 0x73, 0xe0, 0x65,
            0x22, 0x49, 0x01, 0x55, 0x5f, 0xb8, 0x82, 0x15, 0x90, 0xa3, 0x3b, 0xac, 0xc6, 0x1e,
            0x39, 0x70, 0x1c, 0xf9, 0xb4, 0x6b, 0xd2, 0x5b, 0xf5, 0xf0, 0x59, 0x5b, 0xbe, 0x24,
            0x65, 0x51, 0x41, 0x43, 0x8e, 0x7a, 0x10, 0x0b,
        ];
        let mut expected = vec![0xa4, 0x01, 0x01, 0x03, 0x27, 0x20, 0x06, 0x21, 0x58, 0x20];
        expected.extend_from_slice(&PUBLIC);

        let key = VerifyingKey::Ed25519(ed25519_dalek::VerifyingKey::from_bytes(&PUBLIC).unwrap());
        assert_eq!(key.to_cose_key().to_vec().unwrap(), expected);
        assert_eq!(key.public_key_bytes(), PUBLIC);

        let back = VerifyingKey::from_cose_key(&CoseKey::from_slice(&expected).unwrap()).unwrap();
        assert_eq!(back.public_key_bytes(), PUBLIC);
        back.verify(Algorithm::EdDSA, b"", &SIGNATURE).unwrap();
    }

    /// A key published under RFC 9864's fully-specified identifier is read
    /// as its type describes it; one naming the other curve is refused.
    #[arkavo_test_macros::spec("ACWT-004")]
    #[test]
    fn a_key_declaring_a_fully_specified_algorithm_is_read() {
        let ed25519 =
            VerifyingKey::Ed25519(crate::key::random_ed25519_signing_key().verifying_key());
        let p256 = VerifyingKey::P256(*p256::ecdsa::SigningKey::generate().verifying_key());
        for (key, declared, refused) in [
            (&ed25519, Algorithm::Ed25519, Algorithm::ESP256),
            (&p256, Algorithm::ESP256, Algorithm::Ed25519),
        ] {
            let mut cose = key.to_cose_key();
            cose.alg = Some(coset::RegisteredLabelWithPrivate::Assigned(declared));
            let read = VerifyingKey::from_cose_key(&cose).unwrap();
            assert_eq!(read.public_key_bytes(), key.public_key_bytes());

            cose.alg = Some(coset::RegisteredLabelWithPrivate::Assigned(refused));
            assert!(VerifyingKey::from_cose_key(&cose).is_err(), "{refused:?}");
        }
    }

    /// What this edge writes keeps the polymorphic identifiers, which the
    /// identity provider and KAS that read it accept.
    #[arkavo_test_macros::spec("ACWT-004")]
    #[test]
    fn keys_this_edge_writes_keep_the_polymorphic_identifiers() {
        let ed25519 =
            VerifyingKey::Ed25519(crate::key::random_ed25519_signing_key().verifying_key());
        let p256 = VerifyingKey::P256(*p256::ecdsa::SigningKey::generate().verifying_key());
        for (key, written) in [(ed25519, Algorithm::EdDSA), (p256, Algorithm::ES256)] {
            assert_eq!(
                key.to_cose_key().alg,
                Some(coset::RegisteredLabelWithPrivate::Assigned(written))
            );
        }
    }

    /// `key_ops` says what the key may be used for. One published for signing
    /// only is not a verification key, whatever its coordinates say.
    #[test]
    fn key_ops_must_include_verify_when_present() {
        let signing = p256::ecdsa::SigningKey::generate();
        let mut cose = VerifyingKey::P256(*signing.verifying_key()).to_cose_key();
        cose.key_ops = [RegisteredLabel::Assigned(KeyOperation::Sign)]
            .into_iter()
            .collect();
        assert!(matches!(
            VerifyingKey::from_cose_key(&cose),
            Err(CwtError::Key(message)) if message.contains("key_ops")
        ));

        cose.key_ops = [
            RegisteredLabel::Assigned(KeyOperation::Sign),
            RegisteredLabel::Assigned(KeyOperation::Verify),
        ]
        .into_iter()
        .collect();
        assert!(VerifyingKey::from_cose_key(&cose).is_ok());
    }

    #[test]
    fn short_p256_coordinate_is_rejected() {
        let mut cose =
            VerifyingKey::P256(*p256::ecdsa::SigningKey::generate().verifying_key()).to_cose_key();
        for (label, value) in cose.params.iter_mut() {
            if *label == coset::Label::Int(coset::iana::Ec2KeyParameter::X as i64)
                && let ciborium::Value::Bytes(bytes) = value
            {
                bytes.truncate(31);
            }
        }
        assert!(matches!(
            VerifyingKey::from_cose_key(&cose),
            Err(CwtError::Key(_))
        ));
    }
}
