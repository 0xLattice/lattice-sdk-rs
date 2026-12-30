//! Transaction composition; construction/signing does not prove node admission.
use ed25519_dalek::{Signer, SigningKey};
use lattice_cashew::cbor;
pub use lattice_multikey::KeyType;
use lattice_multikey::Multikey;
use lattice_primitives::{
    AccountAction, Transaction, TransactionBody, content_id, crypto, signing_preimage,
};
use rand_core::RngCore;
use slh_dsa::Sha2_128s;
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum TransactionError {
    #[error("invalid transaction input: {0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Content(#[from] lattice_cashew::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
#[derive(Debug)]
pub struct EncodedContent {
    pub bytes: Vec<u8>,
    pub cid: String,
}
enum Secret {
    Ed25519(Box<SigningKey>),
    SlhDsa(Box<slh_dsa::SigningKey<Sha2_128s>>),
}
/// Secret material is not exposed by Debug or Serialize.
pub struct SigningAccount {
    secret: Secret,
    public_key: String,
    address: String,
}
impl SigningAccount {
    pub fn public_key(&self) -> &str {
        &self.public_key
    }
    pub fn address(&self) -> &str {
        &self.address
    }
    /// The private key as `from_private_key` takes it: a secret to keep.
    pub fn private_key(&self) -> Vec<u8> {
        match &self.secret {
            Secret::Ed25519(key) => key.to_bytes().to_vec(),
            Secret::SlhDsa(key) => key.to_vec(),
        }
    }
    /// An Ed25519 private key is 32 bytes. An SLH-DSA-SHA2-128s one is the 64
    /// bytes `SK.seed || SK.prf || PK.seed || PK.root`, and is refused when its
    /// root does not belong to its seeds.
    pub fn from_private_key(bytes: &[u8]) -> Result<Self, TransactionError> {
        match bytes.len() {
            32 => Self::new(Secret::Ed25519(Box::new(SigningKey::from_bytes(
                bytes.try_into().expect("32 bytes"),
            )))),
            64 => {
                let key = slh_dsa_key(&bytes[..48]);
                if key.to_vec() != bytes {
                    return Err(TransactionError::Invalid(
                        "private key's root does not belong to its seeds",
                    ));
                }
                Self::new(Secret::SlhDsa(Box::new(key)))
            }
            _ => Err(TransactionError::Invalid("private key length")),
        }
    }
    pub fn generate(key_type: KeyType) -> Result<Self, TransactionError> {
        let mut seed = [0; 48];
        rand_core::OsRng.fill_bytes(&mut seed);
        match key_type {
            KeyType::Ed25519 => Self::from_private_key(&seed[..32]),
            KeyType::SlhDsaSha2_128s => Self::new(Secret::SlhDsa(Box::new(slh_dsa_key(&seed)))),
            _ => Err(TransactionError::Invalid("no signatures of this key type")),
        }
    }
    fn new(secret: Secret) -> Result<Self, TransactionError> {
        let (key_type, key_bytes) = match &secret {
            Secret::Ed25519(key) => (KeyType::Ed25519, key.verifying_key().as_bytes().to_vec()),
            Secret::SlhDsa(key) => (KeyType::SlhDsaSha2_128s, key.as_ref().as_ref().to_vec()),
        };
        let public_key = Multikey {
            key_type,
            key_bytes,
        }
        .hex_encoded();
        let address = crypto::create_address(&public_key)?;
        Ok(Self {
            secret,
            public_key,
            address,
        })
    }
    pub fn sign_body(&self, body: &TransactionBody) -> Result<SignedBody, TransactionError> {
        let encoded = encode_transaction_body(body)?;
        let preimage = signing_preimage(&encoded.cid, &body.chain_path, body.nonce);
        let message = crypto::signature_payload(&preimage);
        let signature = match &self.secret {
            Secret::Ed25519(key) => hex::encode(key.sign(&message).to_bytes()),
            // Pure, with an empty context and no added randomness: the same
            // body is signed the same way every time.
            Secret::SlhDsa(key) => hex::encode(
                key.try_sign_with_context(&message, &[], None)
                    .expect("an empty context")
                    .to_vec(),
            ),
        };
        Ok(SignedBody {
            body_cid: encoded.cid,
            public_key: self.public_key.clone(),
            signature,
        })
    }
}
/// FIPS 205 key generation from `SK.seed || SK.prf || PK.seed`.
fn slh_dsa_key(seeds: &[u8]) -> slh_dsa::SigningKey<Sha2_128s> {
    slh_dsa::SigningKey::slh_keygen_internal(&seeds[..16], &seeds[16..32], &seeds[32..48])
}
#[derive(Debug)]
pub struct SignedBody {
    pub body_cid: String,
    pub public_key: String,
    pub signature: String,
}
fn assert_body(body: &TransactionBody) -> Result<(), TransactionError> {
    if body.chain_path.is_empty() || body.chain_path.iter().any(String::is_empty) {
        return Err(TransactionError::Invalid(
            "chain path must contain nonempty components",
        ));
    }
    if body
        .deposit_actions
        .iter()
        .any(|a| a.nonce > u64::MAX.into())
        || body
            .receipt_actions
            .iter()
            .any(|a| a.nonce > u64::MAX.into())
        || body
            .withdrawal_actions
            .iter()
            .any(|a| a.nonce > u64::MAX.into())
    {
        return Err(TransactionError::Invalid(
            "cross-chain nonce is not encodable as UInt64",
        ));
    }
    Ok(())
}
pub fn encode_transaction_body(body: &TransactionBody) -> Result<EncodedContent, TransactionError> {
    assert_body(body)?;
    Ok(EncodedContent {
        bytes: cbor::encode(body)?,
        cid: content_id(body)?,
    })
}
pub fn encode_signed_transaction(
    signatures: &BTreeMap<String, String>,
    body_cid: &str,
) -> Result<EncodedContent, TransactionError> {
    let mut normalized = BTreeMap::new();
    for (key, value) in signatures {
        let key = key.strip_prefix("0x").unwrap_or(key);
        let value = value.strip_prefix("0x").unwrap_or(value);
        let key =
            hex::decode(key).map_err(|_| TransactionError::Invalid("signature key is not hex"))?;
        let value =
            hex::decode(value).map_err(|_| TransactionError::Invalid("signature is not hex"))?;
        let key = Multikey::decode(&key)
            .map_err(|_| TransactionError::Invalid("signature key is of no known type"))?;
        if !matches!(
            (key.key_type, key.key_bytes.len(), value.len()),
            (KeyType::Ed25519, 32, 64) | (KeyType::SlhDsaSha2_128s, 32, 7856)
        ) {
            return Err(TransactionError::Invalid(
                "signature key or signature length",
            ));
        }
        if normalized
            .insert(key.hex_encoded(), hex::encode(value))
            .is_some()
        {
            return Err(TransactionError::Invalid("duplicate signature key"));
        }
    }
    let signed = Transaction::new(normalized, lattice_cashew::Header::from_cid(body_cid)?);
    Ok(EncodedContent {
        bytes: cbor::encode(&signed)?,
        cid: content_id(&signed)?,
    })
}
/// The size once every signer has signed with an Ed25519 key.
pub fn signed_transaction_size(body: &TransactionBody) -> Result<usize, TransactionError> {
    let encoded = encode_transaction_body(body)?;
    let signatures = body
        .signers
        .iter()
        .enumerate()
        .map(|(index, _)| (format!("ed01{index:064x}"), "0".repeat(128)))
        .collect();
    Ok(encoded.bytes.len()
        + encode_signed_transaction(&signatures, &encoded.cid)?
            .bytes
            .len())
}
pub fn transaction_payload(
    signatures: &BTreeMap<String, String>,
    body: &TransactionBody,
) -> Result<serde_json::Value, TransactionError> {
    assert_body(body)?;
    let mut wire = serde_json::to_value(body)?;
    wire["nonce"] = body.nonce.to_string().into();
    for (family, fields) in [
        ("accountActions", &["delta"][..]),
        (
            "depositActions",
            &["nonce", "amountDemanded", "amountDeposited"][..],
        ),
        ("receiptActions", &["nonce", "amountDemanded"][..]),
        (
            "withdrawalActions",
            &["nonce", "amountDemanded", "amountWithdrawn"][..],
        ),
    ] {
        for action in wire[family].as_array_mut().expect("serialized action list") {
            for field in fields {
                action[*field] = action[*field].to_string().into();
            }
        }
    }
    Ok(serde_json::json!({"transaction":{"signatures":signatures,"body":wire}}))
}
pub fn build_transfer(
    from: &str,
    to: &str,
    amount: u64,
    fee: u64,
    nonce: u64,
    chain_path: &[String],
) -> Result<TransactionBody, TransactionError> {
    let debit = amount
        .checked_add(fee)
        .and_then(|n| i64::try_from(n).ok())
        .ok_or(TransactionError::Invalid("amount plus fee too large"))?;
    if amount == 0 || from == to {
        return Err(TransactionError::Invalid(
            "positive amount and distinct parties required",
        ));
    }
    Ok(TransactionBody {
        account_actions: vec![
            AccountAction {
                owner: from.into(),
                delta: -debit,
            },
            AccountAction {
                owner: to.into(),
                delta: amount as i64,
            },
        ],
        actions: vec![],
        deposit_actions: vec![],
        receipt_actions: vec![],
        withdrawal_actions: vec![],
        signers: vec![from.into()],
        nonce,
        chain_path: chain_path.to_vec(),
    })
}
/// State-growth upper bound used to price a transaction before reading state.
pub fn state_growth_ceiling(body: &TransactionBody) -> i128 {
    use num_bigint::BigInt;
    let len = |s: &str| s.len() as i128;
    let mut growth = 0;
    for a in &body.actions {
        growth += match (&a.old_value, &a.new_value) {
            (None, new) => len(&a.key) + new.as_deref().map(&len).unwrap_or(0),
            (Some(old), None) => -len(&a.key) - len(old),
            (Some(old), Some(new)) => len(new) - len(old),
        };
    }
    for a in &body.deposit_actions {
        growth += 32 + len(&a.demander);
    }
    for a in &body.receipt_actions {
        growth += 24 + len(&a.withdrawer) + len(&a.demander) + len(&a.directory);
    }
    for a in &body.withdrawal_actions {
        growth += 32 + len(&a.withdrawer) + len(&a.demander);
    }
    let mut net: BTreeMap<&str, BigInt> = BTreeMap::new();
    for a in &body.account_actions {
        *net.entry(&a.owner).or_default() += a.delta;
    }
    for a in &body.receipt_actions {
        *net.entry(&a.withdrawer).or_default() -= a.amount_demanded;
        *net.entry(&a.demander).or_default() += a.amount_demanded;
    }
    for (owner, delta) in net {
        if delta > BigInt::default() {
            growth += len(owner) + 8;
        }
    }
    if let Some(signer) = body.signers.first() {
        growth += len(signer) + 15;
    }
    growth
}
