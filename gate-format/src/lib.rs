// Shared wire format and verification helpers for the Gate contract and anything that composes
// against it (e.g. the Room contract). Pulled into its own crate so a composing contract depends
// on this, not on the Gate contract's own crate -- exactly the "a dependency crate which
// implements composable types" pattern a real multi-contract Freenet app would use (an ordinary
// Rust crate dependency, nothing Freenet-specific needed for this part).

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use freenet_stdlib::prelude::Parameters;
use serde::{Deserialize, Serialize};

/// One trustee-signed admission claim in a Gate contract's state. `sig` is a hex-encoded Ed25519
/// signature over `canonical_message`, made with the trustee secret key whose public half is the
/// gate's `Parameters`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Record {
    /// The Stellar G... address that paid and is admitted. Opaque to the Gate contract: Freenet
    /// never verifies Stellar keys itself, since the on-chain payment already proves control of
    /// it -- only the trustee's signature over this record is checked here. A composing contract
    /// (Room) that wants to authenticate messages *from* this address decodes it itself (it is a
    /// standard Stellar StrKey-encoded Ed25519 public key).
    pub applicant_pk: String,
    /// The Stellar transaction hash the watcher verified. Opaque; recorded for audit, not parsed.
    pub stellar_tx_hash: String,
    /// The paid amount, as the watcher read it off-chain. Opaque decimal string.
    pub amount: String,
    pub timestamp: u64,
    /// Hex-encoded Ed25519 signature by the trustee key (the gate's `Parameters`) over
    /// `canonical_message(applicant_pk, stellar_tx_hash, amount, timestamp)`.
    pub sig: String,
}

impl Record {
    /// The exact bytes the trustee signs and the Gate contract verifies. Pipe-delimited: good
    /// enough for a proof of concept, but a field containing `|` could blur a boundary -- a real
    /// build should length-prefix each field instead before this gate holds anything of value.
    pub fn canonical_message(applicant_pk: &str, stellar_tx_hash: &str, amount: &str, timestamp: u64) -> Vec<u8> {
        format!("{applicant_pk}|{stellar_tx_hash}|{amount}|{timestamp}").into_bytes()
    }

    pub fn message(&self) -> Vec<u8> {
        Self::canonical_message(&self.applicant_pk, &self.stellar_tx_hash, &self.amount, self.timestamp)
    }

    pub fn verify(&self, trustee: &VerifyingKey) -> bool {
        verify_ed25519(trustee, &self.message(), &self.sig)
    }
}

/// Verifies a hex-encoded Ed25519 signature over `message` against `key`. Shared by the Gate
/// contract (trustee signatures over Records) and the Room contract (author signatures over
/// Messages, where the key comes from decoding a Stellar StrKey address instead of `Parameters`).
pub fn verify_ed25519(key: &VerifyingKey, message: &[u8], sig_hex: &str) -> bool {
    let Ok(sig_bytes) = hex::decode(sig_hex) else { return false };
    let Ok(sig_array): Result<[u8; 64], _> = sig_bytes.try_into() else { return false };
    let signature = Signature::from_bytes(&sig_array);
    key.verify(message, &signature).is_ok()
}

/// Reads an Ed25519 verifying key out of a gate's `Parameters` (32 raw bytes, fixed at the
/// contract's instantiation).
pub fn trustee_key(parameters: &Parameters<'static>) -> Option<VerifyingKey> {
    let bytes: [u8; 32] = parameters.as_ref().try_into().ok()?;
    VerifyingKey::from_bytes(&bytes).ok()
}

/// The record set, canonically ordered: sorted and deduplicated by (applicant_pk,
/// stellar_tx_hash), so two replicas holding the same records always encode to the same bytes
/// regardless of insertion order (required: the runtime compares states by their encoded bytes).
pub fn canonical_bytes(mut records: Vec<Record>) -> Vec<u8> {
    records.sort();
    records.dedup_by(|a, b| a.applicant_pk == b.applicant_pk && a.stellar_tx_hash == b.stellar_tx_hash);
    serde_json::to_vec(&records).expect("Vec<Record> always serializes")
}

pub fn parse_records(bytes: &[u8]) -> Option<Vec<Record>> {
    if bytes.is_empty() {
        return Some(vec![]);
    }
    serde_json::from_slice(bytes).ok()
}

/// The compact identifier a summary carries per record: enough to tell "do you already have
/// this one", nothing more. An exact set (not a Bloom filter), so it has no false-positive case
/// to handle -- the simpler, safer choice named in the whitepaper's S4.3 for a signed log.
pub type RecordId = (String, String);

pub fn record_id(record: &Record) -> RecordId {
    (record.applicant_pk.clone(), record.stellar_tx_hash.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use rand::rngs::OsRng;

    #[test]
    fn canonical_bytes_is_order_independent() {
        let signing_key = SigningKey::generate(&mut OsRng);
        let sign = |pk: &str, tx: &str, amount: &str, ts: u64| -> Record {
            let message = Record::canonical_message(pk, tx, amount, ts);
            let sig = signing_key.sign(&message);
            Record {
                applicant_pk: pk.into(),
                stellar_tx_hash: tx.into(),
                amount: amount.into(),
                timestamp: ts,
                sig: hex::encode(sig.to_bytes()),
            }
        };
        let a = sign("A", "tx-a", "5", 1);
        let b = sign("B", "tx-b", "5", 2);
        assert_eq!(
            canonical_bytes(vec![a.clone(), b.clone()]),
            canonical_bytes(vec![b, a]),
        );
    }
}
