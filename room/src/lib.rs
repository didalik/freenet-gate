// A Room contract: a members-only message board, gated on admission recorded by a Gate contract
// (../contract) via Freenet's RelatedContracts mechanism -- the "reputation tokens issued by
// another contract" pattern the Freenet whitepaper names (S6.3) as the platform's intended
// extension point for identity/admission control, rather than a platform-level economic model.
//
// A message's author proves they really are the admitted Stellar account -- not merely someone
// who typed its address -- by signing with the same Ed25519 key Stellar StrKey-encodes (decoded
// here via the `stellar-strkey` crate); this contract never talks to Stellar either, same reason
// the Gate contract doesn't (determinism).
//
// Parameters (fixed at instantiation): the Gate contract's 32-byte ContractInstanceId. A Room is
// permanently wired to exactly one Gate; gating a different Gate means a different Room contract.
//
// Split of responsibility between the two methods (this follows the whitepaper's own design,
// S4.1: "The validity predicate is checked at the boundary... and never merged into local
// replicas"), not a corner cut: `update_state` has no reliable way to learn the gate's current
// membership (it is not handed `RelatedContracts`, only `validate_state` is), so it merges in
// every well-*signed* candidate message optimistically. `validate_state` is the sole, strict
// gatekeeper -- it re-derives the gate's real membership from `related` fresh every time (no
// cache to go stale or be lied about) and rejects the *entire* state if even one message's author
// isn't really admitted. Known v0 consequence: a batch mixing a genuine member's message with a
// non-member's gets rejected as a whole until resubmitted without the bad one -- acceptable for a
// proof of concept, worth a pending-message queue in a production build.

use std::collections::BTreeSet;

use ed25519_dalek::VerifyingKey;
use freenet_stdlib::prelude::*;
use gate_format::{parse_records, verify_ed25519};
use serde::{Deserialize, Serialize};

/// One message, signed by its author's own Stellar account key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct Message {
    /// The Stellar G... address of the author -- must appear in the related Gate's admission log.
    author_pk: String,
    body: String,
    timestamp: u64,
    /// Hex-encoded Ed25519 signature by `author_pk`'s own key over
    /// `canonical_message(author_pk, body, timestamp)`.
    sig: String,
}

impl Message {
    fn canonical_message(author_pk: &str, body: &str, timestamp: u64) -> Vec<u8> {
        format!("{author_pk}|{body}|{timestamp}").into_bytes()
    }

    fn verify(&self) -> bool {
        let Ok(decoded) = stellar_strkey::ed25519::PublicKey::from_string(&self.author_pk) else {
            return false;
        };
        let Ok(key) = VerifyingKey::from_bytes(&decoded.0) else { return false };
        verify_ed25519(&key, &Self::canonical_message(&self.author_pk, &self.body, self.timestamp), &self.sig)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RoomState {
    messages: Vec<Message>,
}

impl RoomState {
    fn canonical(mut self) -> Vec<u8> {
        self.messages.sort();
        self.messages.dedup();
        serde_json::to_vec(&self).expect("RoomState always serializes")
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() {
            return Some(Self::default());
        }
        serde_json::from_slice(bytes).ok()
    }
}

fn gate_id(parameters: &Parameters<'static>) -> Option<ContractInstanceId> {
    let bytes: [u8; 32] = parameters.as_ref().try_into().ok()?;
    Some(ContractInstanceId::new(bytes))
}

/// The Gate's admitted Stellar addresses, read directly out of its real (related-contract)
/// state -- ground truth, never a locally-stored cache that could be stale or forged.
fn real_gate_members(gate_state: &State<'static>) -> Option<BTreeSet<String>> {
    Some(parse_records(gate_state.as_ref())?.into_iter().map(|record| record.applicant_pk).collect())
}

pub struct RoomContract;

#[contract]
impl ContractInterface for RoomContract {
    fn validate_state(
        parameters: Parameters<'static>,
        state: State<'static>,
        related: RelatedContracts<'static>,
    ) -> Result<ValidateResult, ContractError> {
        let Some(room) = RoomState::parse(state.as_ref()) else {
            return Ok(ValidateResult::Invalid);
        };
        if room.messages.is_empty() {
            return Ok(ValidateResult::Valid); // the identity element: nothing to check against the gate
        }
        let Some(gate) = gate_id(&parameters) else {
            return Ok(ValidateResult::Invalid);
        };
        let real_members = match related.states().find(|(id, _)| **id == gate) {
            Some((_, Some(gate_state))) => match real_gate_members(gate_state) {
                Some(members) => members,
                None => return Ok(ValidateResult::Invalid),
            },
            _ => return Ok(ValidateResult::RequestRelated(vec![gate])),
        };

        for message in &room.messages {
            if !message.verify() || !real_members.contains(&message.author_pk) {
                return Ok(ValidateResult::Invalid);
            }
        }
        Ok(ValidateResult::Valid)
    }

    fn update_state(
        _parameters: Parameters<'static>,
        state: State<'static>,
        data: Vec<UpdateData<'static>>,
    ) -> Result<UpdateModification<'static>, ContractError> {
        let mut room = RoomState::parse(state.as_ref()).ok_or(ContractError::InvalidState)?;

        let mut candidates = vec![];
        for update in &data {
            let messages: Vec<Message> = match update {
                UpdateData::State(full) => serde_json::from_slice(full.as_ref()).unwrap_or_default(),
                UpdateData::Delta(delta) => serde_json::from_slice(delta.as_ref()).unwrap_or_default(),
                // This contract does not use related-contract data inside update_state (see this
                // file's header) -- membership is checked only by validate_state, at the boundary.
                _ => vec![],
            };
            candidates.extend(messages);
        }
        // A bad signature never becomes good, so it is safe to drop permanently here. Whether the
        // author is really gate-admitted is NOT checked here (update_state has no related-contract
        // context) -- validate_state alone decides that, for the state as a whole.
        room.messages.extend(candidates.into_iter().filter(Message::verify));

        Ok(UpdateModification::valid(State::from(room.canonical())))
    }

    fn summarize_state(
        _parameters: Parameters<'static>,
        state: State<'static>,
    ) -> Result<StateSummary<'static>, ContractError> {
        let room = RoomState::parse(state.as_ref()).ok_or(ContractError::InvalidState)?;
        let ids: Vec<(String, u64)> = room.messages.iter().map(|m| (m.author_pk.clone(), m.timestamp)).collect();
        Ok(StateSummary::from(serde_json::to_vec(&ids).expect("ids always serialize")))
    }

    fn get_state_delta(
        _parameters: Parameters<'static>,
        state: State<'static>,
        summary: StateSummary<'static>,
    ) -> Result<StateDelta<'static>, ContractError> {
        let room = RoomState::parse(state.as_ref()).ok_or(ContractError::InvalidState)?;
        let known: Vec<(String, u64)> = serde_json::from_slice(summary.as_ref()).unwrap_or_default();
        let missing: Vec<Message> =
            room.messages.into_iter().filter(|m| !known.contains(&(m.author_pk.clone(), m.timestamp))).collect();
        if missing.is_empty() {
            return Ok(StateDelta::from(vec![]));
        }
        Ok(StateDelta::from(serde_json::to_vec(&missing).expect("messages always serialize")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use gate_format::{canonical_bytes, Record};
    use rand::rngs::OsRng;

    struct Account {
        pk: String, // Stellar G... address
        signing_key: SigningKey,
    }

    fn account() -> Account {
        let signing_key = SigningKey::generate(&mut OsRng);
        let pk = stellar_strkey::ed25519::PublicKey(signing_key.verifying_key().to_bytes());
        Account { pk: format!("{pk}"), signing_key }
    }

    fn message_from(account: &Account, body: &str, timestamp: u64) -> Message {
        let canonical = Message::canonical_message(&account.pk, body, timestamp);
        let sig = account.signing_key.sign(&canonical);
        Message { author_pk: account.pk.clone(), body: body.into(), timestamp, sig: hex::encode(sig.to_bytes()) }
    }

    // A Gate's trustee key and ContractInstanceId, with a signed admission record for `member`.
    fn gate_admitting(trustee: &SigningKey, member: &Account) -> (ContractInstanceId, State<'static>) {
        let gate_params = Parameters::from(trustee.verifying_key().to_bytes().to_vec());
        let gate_code = ContractCode::from(vec![0u8]); // arbitrary stand-in: only the id's shape matters here
        let gate = ContractInstanceId::from_params_and_code(&gate_params, &gate_code);
        let message = Record::canonical_message(&member.pk, "tx-1", "5.0000000", 1);
        let sig = trustee.sign(&message);
        let record = Record {
            applicant_pk: member.pk.clone(),
            stellar_tx_hash: "tx-1".into(),
            amount: "5.0000000".into(),
            timestamp: 1,
            sig: hex::encode(sig.to_bytes()),
        };
        (gate, State::from(canonical_bytes(vec![record])))
    }

    fn room_params(gate: ContractInstanceId) -> Parameters<'static> {
        Parameters::from(gate.as_bytes().to_vec())
    }

    fn related_with(gate: ContractInstanceId, gate_state: State<'static>) -> RelatedContracts<'static> {
        RelatedContracts::from([(gate, Some(gate_state))].into_iter().collect::<std::collections::HashMap<_, _>>())
    }

    #[test]
    fn empty_state_is_valid_without_consulting_the_gate() {
        let trustee = SigningKey::generate(&mut OsRng);
        let member = account();
        let (gate, _gate_state) = gate_admitting(&trustee, &member);
        let result =
            RoomContract::validate_state(room_params(gate), State::from(vec![]), RelatedContracts::new()).unwrap();
        assert_eq!(result, ValidateResult::Valid);
    }

    #[test]
    fn a_message_from_an_admitted_member_is_valid() {
        let trustee = SigningKey::generate(&mut OsRng);
        let member = account();
        let (gate, gate_state) = gate_admitting(&trustee, &member);
        let room_state = State::from(RoomState { messages: vec![message_from(&member, "hello", 10)] }.canonical());

        let result = RoomContract::validate_state(room_params(gate), room_state, related_with(gate, gate_state)).unwrap();
        assert_eq!(result, ValidateResult::Valid);
    }

    #[test]
    fn a_message_from_a_non_member_is_invalid_even_if_well_signed() {
        let trustee = SigningKey::generate(&mut OsRng);
        let member = account();
        let outsider = account(); // never admitted by the gate
        let (gate, gate_state) = gate_admitting(&trustee, &member);
        let room_state = State::from(RoomState { messages: vec![message_from(&outsider, "let me in", 10)] }.canonical());

        let result = RoomContract::validate_state(room_params(gate), room_state, related_with(gate, gate_state)).unwrap();
        assert_eq!(result, ValidateResult::Invalid);
    }

    #[test]
    fn a_tampered_message_body_invalidates_the_signature() {
        let trustee = SigningKey::generate(&mut OsRng);
        let member = account();
        let (gate, gate_state) = gate_admitting(&trustee, &member);
        let mut message = message_from(&member, "original", 10);
        message.body = "tampered".into();
        let room_state = State::from(RoomState { messages: vec![message] }.canonical());

        let result = RoomContract::validate_state(room_params(gate), room_state, related_with(gate, gate_state)).unwrap();
        assert_eq!(result, ValidateResult::Invalid);
    }

    #[test]
    fn a_nonempty_state_with_no_related_gate_data_yet_requests_it() {
        let trustee = SigningKey::generate(&mut OsRng);
        let member = account();
        let (gate, _gate_state) = gate_admitting(&trustee, &member);
        let room_state = State::from(RoomState { messages: vec![message_from(&member, "hello", 10)] }.canonical());

        let result = RoomContract::validate_state(room_params(gate), room_state, RelatedContracts::new()).unwrap();
        assert_eq!(result, ValidateResult::RequestRelated(vec![gate]));
    }

    #[test]
    fn update_state_merges_signed_messages_regardless_of_membership_validate_state_is_the_gatekeeper() {
        let trustee = SigningKey::generate(&mut OsRng);
        let member = account();
        let outsider = account();
        let (gate, gate_state) = gate_admitting(&trustee, &member);

        let candidates = vec![message_from(&member, "hi", 1), message_from(&outsider, "me too", 2)];
        let modification = RoomContract::update_state(
            room_params(gate),
            State::from(vec![]),
            vec![UpdateData::Delta(StateDelta::from(serde_json::to_vec(&candidates).unwrap()))],
        )
        .unwrap();
        let merged = modification.unwrap_valid();
        let room = RoomState::parse(merged.as_ref()).unwrap();
        assert_eq!(room.messages.len(), 2, "update_state merges every well-signed message, membership unchecked");

        // ...but validate_state rejects the whole thing while the outsider's message is in it --
        // exactly the "checked at the boundary" split this file's header documents.
        let result = RoomContract::validate_state(room_params(gate), merged, related_with(gate, gate_state)).unwrap();
        assert_eq!(result, ValidateResult::Invalid);
    }

    #[test]
    fn update_state_drops_a_badly_signed_message_permanently() {
        let trustee = SigningKey::generate(&mut OsRng);
        let member = account();
        let (gate, _gate_state) = gate_admitting(&trustee, &member);
        let mut bad = message_from(&member, "hi", 1);
        bad.sig = hex::encode([0u8; 64]); // garbage signature

        let modification = RoomContract::update_state(
            room_params(gate),
            State::from(vec![]),
            vec![UpdateData::Delta(StateDelta::from(serde_json::to_vec(&vec![bad]).unwrap()))],
        )
        .unwrap();
        let room = RoomState::parse(modification.unwrap_valid().as_ref()).unwrap();
        assert!(room.messages.is_empty());
    }

    #[test]
    fn summarize_then_delta_sends_only_the_missing_messages() {
        let trustee = SigningKey::generate(&mut OsRng);
        let member = account();
        let (gate, _gate_state) = gate_admitting(&trustee, &member);
        let a = message_from(&member, "a", 1);
        let b = message_from(&member, "b", 2);
        let full = State::from(RoomState { messages: vec![a.clone(), b.clone()] }.canonical());

        let partial_summary =
            StateSummary::from(serde_json::to_vec(&[(a.author_pk.clone(), a.timestamp)]).unwrap());
        let delta = RoomContract::get_state_delta(room_params(gate), full.clone(), partial_summary).unwrap();
        let delta_messages: Vec<Message> = serde_json::from_slice(delta.as_ref()).unwrap();
        assert_eq!(delta_messages, vec![b]);

        let full_summary = RoomContract::summarize_state(room_params(gate), full.clone()).unwrap();
        let no_delta = RoomContract::get_state_delta(room_params(gate), full, full_summary).unwrap();
        assert!(no_delta.as_ref().is_empty());
    }
}
