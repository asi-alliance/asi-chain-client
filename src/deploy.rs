//! Building and signing deploys, separately from sending them.
//!

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use f1r3fly_crypto::rust::public_key::PublicKey as NodePublicKey;
use f1r3fly_crypto::rust::signatures::secp256k1::Secp256k1 as NodeSecp256k1;
use f1r3fly_crypto::rust::signatures::signed::{Signed, ToMessage};
use f1r3fly_models::casper::DeployDataProto;
use f1r3fly_models::rust::casper::protocol::casper_message::DeployData;
use f1r3fly_models::ByteString;
use f1r3fly_shared::rust::token_amount::TokenAmount;
use prost::Message as _;
use secp256k1::ecdsa::Signature;
use secp256k1::{Message, PublicKey, Secp256k1, SecretKey};

use crate::error::{Error, Result};

/// Phlo limit of a deploy when the caller does not choose one.
pub const DEFAULT_PHLO_LIMIT: u64 = 50_000;
/// Phlo price of a deploy when the caller does not choose one.
pub const DEFAULT_PHLO_PRICE: i64 = 1;
/// Shard a client signs for when it is not configured with another.
pub const DEFAULT_SHARD_ID: &str = "root";

const SIG_ALGORITHM: &str = "secp256k1";

/// What a deploy commits to, beyond its term. All of it is signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployOptions {
    pub phlo_limit: u64,
    pub phlo_price: i64,
    /// Unix milliseconds after which the deploy is invalid; `None` never expires.
    pub expiration: Option<i64>,
    /// Exact Unix-millisecond timestamp to sign, for contracts that check it,
    /// such as `insertSigned`. `None` takes the next automatic timestamp.
    pub timestamp: Option<i64>,
}

impl Default for DeployOptions {
    fn default() -> Self {
        DeployOptions {
            phlo_limit: DEFAULT_PHLO_LIMIT,
            phlo_price: DEFAULT_PHLO_PRICE,
            expiration: None,
            timestamp: None,
        }
    }
}

impl DeployOptions {
    pub fn with_phlo_limit(mut self, phlo_limit: u64) -> Self {
        self.phlo_limit = phlo_limit;
        self
    }
}

/// A deploy with every field fixed but no signature yet.
#[derive(Debug, Clone, PartialEq)]
pub struct UnsignedDeploy {
    data: DeployDataProto,
}

impl UnsignedDeploy {
    /// Fix a deploy's fields. `valid_after_block_number` anchors its validity
    /// window; [`crate::F1r3flyApi::prepare`] takes it from the node's tip.
    pub fn new(
        term: impl Into<String>,
        options: &DeployOptions,
        valid_after_block_number: i64,
        shard_id: impl Into<String>,
    ) -> Result<Self> {
        let phlo_limit = i64::try_from(options.phlo_limit)
            .map_err(|_| Error::invalid("phlo limit", options.phlo_limit))?;
        if options.phlo_price < 1 {
            return Err(Error::invalid("phlo price", options.phlo_price));
        }
        if valid_after_block_number < 0 {
            return Err(Error::invalid(
                "valid-after block number",
                valid_after_block_number,
            ));
        }
        if let Some(expiration) = options.expiration.filter(|e| *e <= 0) {
            return Err(Error::invalid("expiration", expiration));
        }
        Ok(UnsignedDeploy {
            data: DeployDataProto {
                term: term.into(),
                timestamp: options.timestamp.unwrap_or_else(next_timestamp),
                phlo_price: TokenAmount::from(options.phlo_price as u64)
                    .to_wire()
                    .to_vec()
                    .into(),
                phlo_limit,
                valid_after_block_number,
                shard_id: shard_id.into(),
                sig: ByteString::new(),
                deployer: ByteString::new(),
                sig_algorithm: String::new(),
                expiration_timestamp: options.expiration.unwrap_or(0),
                parameters: Vec::new(),
                ..Default::default()
            },
        })
    }

    pub fn digest(&self, public_key: &PublicKey) -> Result<[u8; 32]> {
        let payload = self.payload(public_key)?;
        Signed::<DeployData>::signature_hash(SIG_ALGORITHM, payload.to_message().encode_to_vec())
            .try_into()
            .map_err(|_| Error::invalid("deploy digest", "expected 32 bytes"))
    }

    pub fn sign(self, key: &SecretKey) -> Result<SignedDeploy> {
        let secp = Secp256k1::signing_only();
        let public_key = key.public_key(&secp);
        let signature = secp.sign_ecdsa(Message::from_digest(self.digest(&public_key)?), key);
        self.into_signed(&public_key, &signature)
    }

    pub fn with_signature(
        self,
        public_key: &PublicKey,
        der_signature: &[u8],
    ) -> Result<SignedDeploy> {
        let mut signature = Signature::from_der(der_signature)
            .map_err(|e| Error::invalid("deploy signature", e))?;
        signature.normalize_s();
        verify(&self.digest(public_key)?, public_key, &signature)?;
        self.into_signed(public_key, &signature)
    }

    fn payload(&self, public_key: &PublicKey) -> Result<DeployData> {
        let mut proto = self.data.clone();
        proto.deployer = public_key.serialize_uncompressed().to_vec().into();
        proto.sig_algorithm = SIG_ALGORITHM.into();
        let data = DeployData::from_proto_unverified(proto)
            .map_err(|e| Error::invalid("deploy body", e))?
            .data;
        data.validate_amounts()
            .map_err(|e| Error::invalid("deploy amount", e))?;
        Ok(data)
    }

    fn into_signed(self, public_key: &PublicKey, signature: &Signature) -> Result<SignedDeploy> {
        let signed = Signed::from_signed_data(
            self.payload(public_key)?,
            NodePublicKey::from_bytes(&public_key.serialize_uncompressed()),
            signature.serialize_der().to_vec().into(),
            Box::new(NodeSecp256k1),
        )
        .ok_or_else(|| Error::invalid("deploy signature", "signature verification failed"))?;
        let data = DeployData::to_proto(signed);
        Ok(SignedDeploy { data })
    }
}

/// A signed deploy, ready to send to any node of its shard.
#[derive(Debug, Clone, PartialEq)]
pub struct SignedDeploy {
    data: DeployDataProto,
}

impl SignedDeploy {
    pub fn id(&self) -> String {
        hex::encode(&self.data.sig)
    }

    /// The deploy as bytes, to store and send again later.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.data.encode_to_vec()
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let data =
            DeployDataProto::decode(bytes).map_err(|e| Error::invalid("stored deploy", e))?;
        let signed =
            DeployData::from_proto(data.clone()).map_err(|e| Error::invalid("stored deploy", e))?;
        signed
            .data
            .validate_amounts()
            .map_err(|e| Error::invalid("stored deploy", e))?;
        Ok(SignedDeploy { data })
    }

    pub(crate) fn proto(&self) -> &DeployDataProto {
        &self.data
    }
}

fn verify(digest: &[u8; 32], public_key: &PublicKey, signature: &Signature) -> Result<()> {
    Secp256k1::verification_only()
        .verify_ecdsa(Message::from_digest(*digest), signature, public_key)
        .map_err(|e| Error::invalid("deploy signature", e))
}

static LAST_TIMESTAMP: AtomicI64 = AtomicI64::new(0);

/// The current time in Unix milliseconds, but strictly later than any
/// timestamp this process handed out before, so two otherwise identical
/// deploys never share a signature, even when the clock steps back.
fn next_timestamp() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the system clock is set before 1970")
        .as_millis() as i64;
    let previous = LAST_TIMESTAMP
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |last| {
            Some(now.max(last + 1))
        })
        .expect("the update closure always returns Some");
    now.max(previous + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn key() -> SecretKey {
        SecretKey::from_byte_array([0x42; 32]).expect("32 bytes is a valid key")
    }

    fn unsigned(timestamp: Option<i64>) -> UnsignedDeploy {
        let options = DeployOptions {
            timestamp,
            ..DeployOptions::default()
        };
        UnsignedDeploy::new("new x in { x!(1) }", &options, 7, DEFAULT_SHARD_ID).unwrap()
    }

    #[test]
    fn a_signed_deploy_verifies_against_its_digest() {
        let deploy = unsigned(Some(1_000));
        let digest = deploy.digest(&key().public_key(&Secp256k1::new())).unwrap();
        let signed = deploy.sign(&key()).unwrap();
        let secp = Secp256k1::new();
        let signature = Signature::from_der(&signed.proto().sig).unwrap();
        assert!(verify(&digest, &key().public_key(&secp), &signature).is_ok());
        assert_eq!(signed.id(), hex::encode(&signed.proto().sig));
        assert!(signed.proto().language.is_empty());
        assert_eq!(signed.proto().shard_id, DEFAULT_SHARD_ID);
    }

    #[test]
    fn signing_matches_the_node_signed_deploy() {
        use f1r3fly_crypto::rust::private_key::PrivateKey;
        for (limit, price, expiration) in [(50_000, 1, None), (900_000, 2, Some(9_000))] {
            let options = DeployOptions {
                phlo_limit: limit,
                phlo_price: price,
                expiration,
                timestamp: Some(1_000),
            };
            let unsigned = UnsignedDeploy::new("Nil", &options, 7, DEFAULT_SHARD_ID).unwrap();
            let body = DeployData {
                term: "Nil".into(),
                time_stamp: 1_000,
                valid_after_block_number: 7,
                shard_id: DEFAULT_SHARD_ID.into(),
                expiration_timestamp: expiration,
                parameters: Vec::new(),
                phlo_limit: limit as i64,
                phlo_price: TokenAmount::from(price as u64),
                required_cosigners: Vec::new(),
                cosignatures: Vec::new(),
            };
            let expected = Signed::create(
                body,
                Box::new(NodeSecp256k1),
                PrivateKey::from_bytes(&key().secret_bytes()),
            )
            .unwrap();
            assert_eq!(
                unsigned.sign(&key()).unwrap().proto(),
                &DeployData::to_proto(expected)
            );
        }
    }

    #[test]
    fn an_external_signature_is_accepted_only_when_it_verifies() {
        let secp = Secp256k1::new();
        let deploy = unsigned(Some(1_000));
        let good = secp.sign_ecdsa(
            Message::from_digest(deploy.digest(&key().public_key(&Secp256k1::new())).unwrap()),
            &key(),
        );
        let signed = deploy
            .clone()
            .with_signature(&key().public_key(&secp), &good.serialize_der())
            .unwrap();
        assert_eq!(signed, deploy.clone().sign(&key()).unwrap());

        let other = SecretKey::from_byte_array([0x43; 32]).unwrap();
        let wrong = secp.sign_ecdsa(
            Message::from_digest(deploy.digest(&key().public_key(&Secp256k1::new())).unwrap()),
            &other,
        );
        assert!(matches!(
            deploy.with_signature(&key().public_key(&secp), &wrong.serialize_der()),
            Err(Error::InvalidInput {
                what: "deploy signature",
                ..
            })
        ));
    }

    /// The same signature with `s` replaced by `n - s`: equally valid ECDSA,
    /// but in the upper half that libsecp256k1 refuses to verify.
    fn high_s(signature: &Signature) -> Signature {
        let compact = signature.serialize_compact();
        let s: [u8; 32] = compact[32..].try_into().unwrap();
        let mut flipped = compact;
        flipped[32..].copy_from_slice(
            &SecretKey::from_byte_array(s)
                .unwrap()
                .negate()
                .secret_bytes(),
        );
        Signature::from_compact(&flipped).unwrap()
    }

    #[test]
    fn an_external_high_s_signature_is_accepted_in_low_s_form() {
        let secp = Secp256k1::new();
        let deploy = unsigned(Some(1_000));
        let low = secp.sign_ecdsa(
            Message::from_digest(deploy.digest(&key().public_key(&Secp256k1::new())).unwrap()),
            &key(),
        );
        let high = high_s(&low);
        assert_ne!(high, low);

        let signed = deploy
            .with_signature(&key().public_key(&secp), &high.serialize_der())
            .unwrap();
        assert_eq!(signed.proto().sig.to_vec(), low.serialize_der().to_vec());
    }

    #[test]
    fn a_stored_high_s_deploy_is_rejected_rather_than_given_a_new_id() {
        let signed = unsigned(Some(1_000)).sign(&key()).unwrap();
        let low = Signature::from_der(&signed.proto().sig).unwrap();
        let mut stored = signed.proto().clone();
        stored.sig = ByteString::from(high_s(&low).serialize_der().to_vec());

        let error = SignedDeploy::from_bytes(&stored.encode_to_vec()).unwrap_err();
        assert!(matches!(
            error,
            Error::InvalidInput {
                what: "stored deploy",
                ..
            }
        ));
    }

    #[test]
    fn a_stored_deploy_round_trips_and_tampering_is_rejected() {
        let signed = unsigned(Some(1_000)).sign(&key()).unwrap();
        assert_eq!(
            SignedDeploy::from_bytes(&signed.to_bytes()).unwrap(),
            signed
        );

        let mut tampered = signed.proto().clone();
        tampered.phlo_limit += 1;
        assert!(SignedDeploy::from_bytes(&tampered.encode_to_vec()).is_err());
        assert!(SignedDeploy::from_bytes(b"not a deploy").is_err());
    }

    #[test]
    fn concurrent_automatic_timestamps_are_distinct() {
        let ids: HashSet<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        (0..50)
                            .map(|_| unsigned(None).sign(&key()).unwrap().id())
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().unwrap())
                .collect()
        });
        assert_eq!(ids.len(), 400);
    }

    #[test]
    fn the_budget_is_signed_and_the_signature_binds_the_deployer() {
        let first = key().public_key(&Secp256k1::new());
        let other = SecretKey::from_byte_array([0x43; 32])
            .unwrap()
            .public_key(&Secp256k1::new());
        let deploy = unsigned(Some(1_000));
        assert_eq!(
            deploy.digest(&first).unwrap(),
            deploy.digest(&other).unwrap()
        );
        let mut changed = deploy.clone();
        changed.data.phlo_price = TokenAmount::from(2u64).to_wire().to_vec().into();
        assert_ne!(
            deploy.digest(&first).unwrap(),
            changed.digest(&first).unwrap()
        );
        let signed = deploy.sign(&key()).unwrap();
        let mut tampered = signed.proto().clone();
        tampered.deployer = other.serialize_uncompressed().to_vec().into();
        assert!(SignedDeploy::from_bytes(&tampered.encode_to_vec()).is_err());
    }

    #[test]
    fn an_explicit_timestamp_is_signed_exactly() {
        assert_eq!(unsigned(Some(1_234)).data.timestamp, 1_234);
        assert_eq!(
            unsigned(Some(1_234))
                .digest(&key().public_key(&Secp256k1::new()))
                .unwrap(),
            unsigned(Some(1_234))
                .digest(&key().public_key(&Secp256k1::new()))
                .unwrap()
        );
    }

    #[test]
    fn out_of_range_options_are_rejected() {
        let try_new = |options: DeployOptions| UnsignedDeploy::new("Nil", &options, 1, "root");
        assert!(try_new(DeployOptions::default().with_phlo_limit(u64::MAX)).is_err());
        assert!(try_new(DeployOptions {
            phlo_price: 0,
            ..DeployOptions::default()
        })
        .is_err());
        assert!(try_new(DeployOptions {
            expiration: Some(0),
            ..DeployOptions::default()
        })
        .is_err());
    }
}
