// A Gate contract: a public, replicated, signed admission log (the whitepaper's "Signed log"
// worked example, S4.2 of the Freenet whitepaper). State is a CRDT set of Records (shared type:
// `gate_format::Record`), each one a trustee-signed claim "this Stellar payment admits this
// applicant". The contract itself never talks to Stellar -- it can't (contract functions must be
// deterministic, no I/O). An off-network watcher (not part of this crate) verifies payments
// against Stellar Horizon, signs a Record with the trustee's Ed25519 secret key, and submits it
// as an UPDATE. From then on any peer can GET this contract and check admission without trusting
// the watcher at query time: the signature is the proof, checked locally by validate_state
// (S6.2's "update messages typically include a signature by an application-authorized key").
//
// Parameters (fixed at the contract's instantiation, part of its content-addressed key): the
// trustee's 32-byte Ed25519 public key. Baking it into params means the gate's identity and its
// signing authority can't be swapped out from under an existing key.
//
// The Room contract (../room) composes against this one via Freenet's RelatedContracts
// mechanism, reading this same `gate_format::Record` wire format out of this contract's state --
// see its own header for how.

use freenet_stdlib::prelude::*;
use gate_format::{canonical_bytes, parse_records, record_id, trustee_key, RecordId};

pub struct GateContract;

#[contract]
impl ContractInterface for GateContract {
    fn validate_state(
        parameters: Parameters<'static>,
        state: State<'static>,
        _related: RelatedContracts<'static>,
    ) -> Result<ValidateResult, ContractError> {
        let Some(trustee) = trustee_key(&parameters) else {
            return Ok(ValidateResult::Invalid);
        };
        let Some(records) = parse_records(state.as_ref()) else {
            return Ok(ValidateResult::Invalid);
        };
        if records.iter().all(|record| record.verify(&trustee)) {
            Ok(ValidateResult::Valid)
        } else {
            Ok(ValidateResult::Invalid)
        }
    }

    fn update_state(
        parameters: Parameters<'static>,
        state: State<'static>,
        data: Vec<UpdateData<'static>>,
    ) -> Result<UpdateModification<'static>, ContractError> {
        let Some(trustee) = trustee_key(&parameters) else {
            return Err(ContractError::InvalidUpdateWithInfo {
                reason: "gate parameters do not hold a valid Ed25519 trustee key".into(),
            });
        };
        let mut merged = parse_records(state.as_ref()).ok_or(ContractError::InvalidState)?;

        for update in &data {
            let candidates = match update {
                UpdateData::State(full) => parse_records(full.as_ref()).unwrap_or_default(),
                UpdateData::Delta(delta) => parse_records(delta.as_ref()).unwrap_or_default(),
                // Related-contract variants: out of scope for v0 (no related contracts used).
                _ => vec![],
            };
            // Only ever merge in records whose signature verifies. A record this contract would
            // itself reject in validate_state must never be written into state in the first
            // place -- otherwise the merged state as a whole would fail validity and the whole
            // update (good records included) would be rejected at the boundary.
            merged.extend(candidates.into_iter().filter(|record| record.verify(&trustee)));
        }

        Ok(UpdateModification::valid(State::from(canonical_bytes(merged))))
    }

    fn summarize_state(
        _parameters: Parameters<'static>,
        state: State<'static>,
    ) -> Result<StateSummary<'static>, ContractError> {
        let records = parse_records(state.as_ref()).ok_or(ContractError::InvalidState)?;
        let ids: Vec<RecordId> = records.iter().map(record_id).collect();
        let bytes = serde_json::to_vec(&ids).expect("Vec<RecordId> always serializes");
        Ok(StateSummary::from(bytes))
    }

    fn get_state_delta(
        _parameters: Parameters<'static>,
        state: State<'static>,
        summary: StateSummary<'static>,
    ) -> Result<StateDelta<'static>, ContractError> {
        let records = parse_records(state.as_ref()).ok_or(ContractError::InvalidState)?;
        let known: Vec<RecordId> = serde_json::from_slice(summary.as_ref()).unwrap_or_default();
        let missing: Vec<_> = records.into_iter().filter(|record| !known.contains(&record_id(record))).collect();
        if missing.is_empty() {
            // The requesting peer already has everything: an explicit empty delta, the cheapest
            // and clearest "converged" signal (freenet-stdlib's own guidance on this method).
            return Ok(StateDelta::from(vec![]));
        }
        Ok(StateDelta::from(canonical_bytes(missing)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use gate_format::Record;
    use rand::rngs::OsRng;

    fn trustee() -> (SigningKey, Parameters<'static>) {
        let signing_key = SigningKey::generate(&mut OsRng);
        let params = Parameters::from(signing_key.verifying_key().to_bytes().to_vec());
        (signing_key, params)
    }

    fn sign(signing_key: &SigningKey, applicant_pk: &str, tx_hash: &str, amount: &str, timestamp: u64) -> Record {
        let message = Record::canonical_message(applicant_pk, tx_hash, amount, timestamp);
        let sig = signing_key.sign(&message);
        Record {
            applicant_pk: applicant_pk.into(),
            stellar_tx_hash: tx_hash.into(),
            amount: amount.into(),
            timestamp,
            sig: hex::encode(sig.to_bytes()),
        }
    }

    fn state_of(records: &[Record]) -> State<'static> {
        State::from(canonical_bytes(records.to_vec()))
    }

    #[test]
    fn empty_state_is_valid() {
        let (_signing_key, params) = trustee();
        let result = GateContract::validate_state(params, State::from(vec![]), RelatedContracts::new()).unwrap();
        assert_eq!(result, ValidateResult::Valid);
    }

    #[test]
    fn a_validly_signed_record_is_valid() {
        let (signing_key, params) = trustee();
        let record = sign(&signing_key, "GAPPLICANT", "txhash1", "5.0000000", 1_000);
        let result = GateContract::validate_state(params, state_of(&[record]), RelatedContracts::new()).unwrap();
        assert_eq!(result, ValidateResult::Valid);
    }

    #[test]
    fn a_record_signed_by_the_wrong_key_is_invalid() {
        let (_signing_key, params) = trustee();
        let (impostor, _impostor_params) = trustee();
        let record = sign(&impostor, "GAPPLICANT", "txhash1", "5.0000000", 1_000);
        let result = GateContract::validate_state(params, state_of(&[record]), RelatedContracts::new()).unwrap();
        assert_eq!(result, ValidateResult::Invalid);
    }

    #[test]
    fn a_tampered_amount_invalidates_the_signature() {
        let (signing_key, params) = trustee();
        let mut record = sign(&signing_key, "GAPPLICANT", "txhash1", "5.0000000", 1_000);
        record.amount = "500.0000000".into(); // paid 5, claiming 500 -- the signature no longer covers this
        let result = GateContract::validate_state(params, state_of(&[record]), RelatedContracts::new()).unwrap();
        assert_eq!(result, ValidateResult::Invalid);
    }

    #[test]
    fn update_state_drops_invalid_records_instead_of_poisoning_the_whole_state() {
        let (signing_key, params) = trustee();
        let (impostor, _) = trustee();
        let good = sign(&signing_key, "GOOD", "tx-good", "5.0000000", 1_000);
        let bad = sign(&impostor, "BAD", "tx-bad", "5.0000000", 1_001);

        let modification = GateContract::update_state(
            params.clone(),
            State::from(vec![]),
            vec![UpdateData::Delta(StateDelta::from(canonical_bytes(vec![good.clone(), bad])))],
        )
        .unwrap();
        let merged = parse_records(modification.unwrap_valid().as_ref()).unwrap();

        assert_eq!(merged, vec![good]);
        // And the result must itself validate -- a contract must never write a state its own
        // validate_state would reject.
        let result =
            GateContract::validate_state(params, State::from(canonical_bytes(merged)), RelatedContracts::new())
                .unwrap();
        assert_eq!(result, ValidateResult::Valid);
    }

    #[test]
    fn merge_is_commutative_and_idempotent() {
        let (signing_key, params) = trustee();
        let a = sign(&signing_key, "A", "tx-a", "5", 1);
        let b = sign(&signing_key, "B", "tx-b", "5", 2);

        let merge = |order: Vec<Record>| -> Vec<u8> {
            let modification = GateContract::update_state(
                params.clone(),
                State::from(vec![]),
                vec![UpdateData::Delta(StateDelta::from(canonical_bytes(order)))],
            )
            .unwrap();
            modification.unwrap_valid().into_bytes()
        };

        let a_then_b = merge(vec![a.clone(), b.clone()]);
        let b_then_a = merge(vec![b.clone(), a.clone()]);
        assert_eq!(a_then_b, b_then_a, "merge must not depend on arrival order");

        // Re-merging the same delta again must change nothing (idempotence).
        let modification = GateContract::update_state(
            params,
            State::from(a_then_b.clone()),
            vec![UpdateData::Delta(StateDelta::from(canonical_bytes(vec![a, b])))],
        )
        .unwrap();
        assert_eq!(modification.unwrap_valid().into_bytes(), a_then_b);
    }

    #[test]
    fn summarize_then_delta_sends_only_the_missing_records() {
        let (signing_key, params) = trustee();
        let a = sign(&signing_key, "A", "tx-a", "5", 1);
        let b = sign(&signing_key, "B", "tx-b", "5", 2);
        let full = state_of(&[a.clone(), b.clone()]);

        // A peer that already has `a` should get only `b` back as the delta.
        let partial_summary = StateSummary::from(serde_json::to_vec(&[record_id(&a)]).unwrap());
        let delta = GateContract::get_state_delta(params.clone(), full.clone(), partial_summary).unwrap();
        let delta_records = parse_records(delta.as_ref()).unwrap();
        assert_eq!(delta_records, vec![b.clone()]);

        // A peer that already has everything should get an explicit empty delta.
        let full_summary = GateContract::summarize_state(params, full).unwrap();
        let no_delta =
            GateContract::get_state_delta(Parameters::from(vec![]), state_of(&[a, b]), full_summary).unwrap();
        assert!(no_delta.as_ref().is_empty());
    }
}
