// The in-network half of "automating" admission: a Freenet delegate that holds the trustee's
// Ed25519 secret key in Freenet's own encrypted per-delegate secret store (never a file on disk,
// unlike the watcher's --trustee-seed-file) and, on request, signs a gate_format::Record and
// pushes it straight into the Gate contract's live state via UpdateContractRequest.
//
// Why a delegate can't replace the watcher (confirmed against freenet-stdlib 0.12.4's source, not
// assumed): OutboundDelegateMsg has no HTTP/network variant at all -- a delegate can talk to
// contracts, other delegates, and the user, nothing else. Stellar is outside Freenet, so something
// off-network still has to poll Horizon; that remains ../watcher's job. What moves here is
// everything *after* "a payment happened": the secret lives in the delegate's own store instead
// of a plaintext hex file, and a confirmed payment gets written to the live Gate contract instead
// of a local records.json the watcher can only append to offline.
//
// Division of labor, concretely: the watcher polls Horizon as before, but for each matching
// payment sends this delegate an `AdmitPayment` request (as a Freenet client `ApplicationMessage`,
// over the client WebSocket API) instead of signing it itself. This delegate signs the Record and
// emits an `UpdateContractRequest` targeting the Gate contract named in its own `Parameters` (the
// same wiring pattern Room uses for the Gate it composes against).
//
// Caveat (unverified -- no running freenet-core available to confirm against): this delegate
// trusts `origin.is_none()` as "this came directly from my own local client, not relayed through a
// web app or another delegate" (see `is_trusted_origin` below). That reading follows from
// `MessageOrigin`'s own doc comment -- a web app's message is wrapped in `WebApp`, a delegate's in
// `Delegate` -- but the crate's docs never spell out what a direct, non-web-app client connection
// produces. Confirm this against a real node before trusting it with a production key.
//
// Almost none of this is testable by calling `process()` directly: `DelegateCtx`'s secret/context
// methods are host-import calls that only exist under `target_family = "wasm"` and stub to
// None/false on any other target (confirmed in delegate_host.rs) -- so a plain `cargo test` run of
// `process()` itself would just see every secret as absent. To keep this genuinely tested rather
// than merely type-checked, the actual decision logic lives in `handle_provision`/`handle_admit`,
// plain functions that take "what the secret store currently holds" as an ordinary argument;
// `process()` is intentionally a thin, mostly-unexercised shim between those and `ctx`.

use ed25519_dalek::{Signer, SigningKey};
use freenet_stdlib::prelude::*;
use gate_format::Record;
use serde::{Deserialize, Serialize};

const TRUSTEE_SECRET_KEY: &[u8] = b"trustee_signing_key";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Request {
    /// One-time bootstrap: store the trustee's 32-byte Ed25519 seed, hex-encoded. Refused if a
    /// trustee secret is already stored -- this delegate never overwrites a live signing key in
    /// response to a message; provisioning a new one means a new delegate instance.
    ProvisionTrustee { seed_hex: String },
    /// Sign and publish an admission record for a payment the watcher already verified against
    /// Stellar Horizon. This delegate does not re-verify the payment -- it trusts whatever sent
    /// it this request, which is why only a trusted origin (see this file's header) may send it.
    AdmitPayment { applicant_pk: String, stellar_tx_hash: String, amount: String, timestamp: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Response {
    Provisioned,
    Admitted { record: Record },
    Error { message: String },
}

fn error(message: impl Into<String>) -> Response {
    Response::Error { message: message.into() }
}

fn gate_id(parameters: &Parameters<'static>) -> Option<ContractInstanceId> {
    let bytes: [u8; 32] = parameters.as_ref().try_into().ok()?;
    Some(ContractInstanceId::new(bytes))
}

/// See this file's header: unverified against a real node, but the only reading `MessageOrigin`'s
/// own doc comment supports -- a web app's message is wrapped in `WebApp`, a delegate's in
/// `Delegate`, leaving `None` for a message with neither, i.e. a direct client connection.
fn is_trusted_origin(origin: &Option<MessageOrigin>) -> bool {
    origin.is_none()
}

/// Decides how to respond to `ProvisionTrustee`, and what (if anything) should be written to the
/// secret store. Pure: `existing_secret` stands in for `ctx.get_secret(TRUSTEE_SECRET_KEY)`.
fn handle_provision(existing_secret: Option<&[u8]>, seed_hex: &str) -> (Response, Option<[u8; 32]>) {
    if existing_secret.is_some() {
        return (error("trustee already provisioned; this delegate never overwrites a live key"), None);
    }
    let Ok(bytes) = hex::decode(seed_hex) else {
        return (error("seed_hex is not valid hex"), None);
    };
    let Ok(seed): Result<[u8; 32], _> = bytes.try_into() else {
        return (error("seed must be exactly 32 bytes (64 hex chars)"), None);
    };
    (Response::Provisioned, Some(seed))
}

/// Decides how to respond to `AdmitPayment`, and what (if anything) should be sent to the Gate
/// contract. Pure: `secret` stands in for `ctx.get_secret(TRUSTEE_SECRET_KEY)`.
fn handle_admit(
    secret: Option<&[u8]>,
    gate: Option<ContractInstanceId>,
    applicant_pk: &str,
    stellar_tx_hash: &str,
    amount: &str,
    timestamp: u64,
) -> (Response, Vec<OutboundDelegateMsg>) {
    let Some(gate) = gate else {
        return (error("delegate parameters are not a 32-byte Gate ContractInstanceId"), vec![]);
    };
    let Some(secret) = secret else {
        return (error("no trustee secret provisioned yet"), vec![]);
    };
    let Ok(seed): Result<[u8; 32], _> = secret.try_into() else {
        return (error("stored trustee secret is corrupt (not 32 bytes)"), vec![]);
    };
    let trustee = SigningKey::from_bytes(&seed);

    let message = Record::canonical_message(applicant_pk, stellar_tx_hash, amount, timestamp);
    let sig = trustee.sign(&message);
    let record = Record {
        applicant_pk: applicant_pk.to_string(),
        stellar_tx_hash: stellar_tx_hash.to_string(),
        amount: amount.to_string(),
        timestamp,
        sig: hex::encode(sig.to_bytes()),
    };

    let update = UpdateContractRequest::new(gate, UpdateData::Delta(StateDelta::from(gate_format::canonical_bytes(vec![record.clone()]))));
    (Response::Admitted { record }, vec![OutboundDelegateMsg::UpdateContractRequest(update)])
}

fn reply(request: &ApplicationMessage, response: &Response) -> OutboundDelegateMsg {
    let payload = serde_json::to_vec(response).expect("Response always serializes");
    OutboundDelegateMsg::ApplicationMessage(
        ApplicationMessage::new(payload).with_context(request.context.clone()).processed(true),
    )
}

pub struct GateDelegate;

#[delegate]
impl DelegateInterface for GateDelegate {
    fn process(
        ctx: &mut DelegateCtx,
        parameters: Parameters<'static>,
        origin: Option<MessageOrigin>,
        message: InboundDelegateMsg,
    ) -> Result<Vec<OutboundDelegateMsg>, DelegateError> {
        let InboundDelegateMsg::ApplicationMessage(app_msg) = message else {
            // Lifecycle/wakeup/contract-response variants: this delegate declares no manifest
            // (see the crate-level reasoning) and sends no GetContract/Subscribe requests, so none
            // of those should ever arrive. Nothing to do if one somehow does.
            return Ok(vec![]);
        };
        let request: Request = match serde_json::from_slice(&app_msg.payload) {
            Ok(r) => r,
            Err(e) => return Err(DelegateError::Deser(e.to_string())),
        };

        if !is_trusted_origin(&origin) {
            return Ok(vec![reply(&app_msg, &error("untrusted origin: only a direct client connection may use this delegate"))]);
        }

        match request {
            Request::ProvisionTrustee { seed_hex } => {
                let existing = ctx.get_secret(TRUSTEE_SECRET_KEY);
                let (response, to_store) = handle_provision(existing.as_deref(), &seed_hex);
                if let Some(seed) = to_store {
                    ctx.set_secret(TRUSTEE_SECRET_KEY, &seed);
                }
                Ok(vec![reply(&app_msg, &response)])
            }
            Request::AdmitPayment { applicant_pk, stellar_tx_hash, amount, timestamp } => {
                let secret = ctx.get_secret(TRUSTEE_SECRET_KEY);
                let (response, mut outbound) =
                    handle_admit(secret.as_deref(), gate_id(&parameters), &applicant_pk, &stellar_tx_hash, &amount, timestamp);
                let mut out = vec![reply(&app_msg, &response)];
                out.append(&mut outbound);
                Ok(out)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::OsRng;

    #[test]
    fn provisioning_with_no_existing_secret_stores_the_seed() {
        let seed = [7u8; 32];
        let (response, stored) = handle_provision(None, &hex::encode(seed));
        assert_eq!(response, Response::Provisioned);
        assert_eq!(stored, Some(seed));
    }

    #[test]
    fn provisioning_never_overwrites_an_existing_secret() {
        let existing = [1u8; 32];
        let (response, stored) = handle_provision(Some(&existing), &hex::encode([2u8; 32]));
        assert_eq!(response, error("trustee already provisioned; this delegate never overwrites a live key"));
        assert_eq!(stored, None);
    }

    #[test]
    fn provisioning_rejects_malformed_seeds() {
        let (response, stored) = handle_provision(None, "not hex at all");
        assert_eq!(response, error("seed_hex is not valid hex"));
        assert_eq!(stored, None);

        let (response, stored) = handle_provision(None, "ab"); // valid hex, wrong length
        assert_eq!(response, error("seed must be exactly 32 bytes (64 hex chars)"));
        assert_eq!(stored, None);
    }

    fn fake_gate() -> ContractInstanceId {
        ContractInstanceId::from_params_and_code(Parameters::from(vec![9u8; 32]), ContractCode::from(vec![0u8]))
    }

    #[test]
    fn admitting_without_a_provisioned_secret_is_refused() {
        let (response, outbound) = handle_admit(None, Some(fake_gate()), "GAPPLICANT", "tx-1", "5", 1);
        assert_eq!(response, error("no trustee secret provisioned yet"));
        assert!(outbound.is_empty());
    }

    #[test]
    fn admitting_without_a_valid_gate_parameter_is_refused() {
        let seed = SigningKey::generate(&mut OsRng).to_bytes();
        let (response, outbound) = handle_admit(Some(&seed), None, "GAPPLICANT", "tx-1", "5", 1);
        assert_eq!(response, error("delegate parameters are not a 32-byte Gate ContractInstanceId"));
        assert!(outbound.is_empty());
    }

    #[test]
    fn admitting_signs_a_record_the_real_gate_contract_accepts() {
        let trustee = SigningKey::generate(&mut OsRng);
        let seed = trustee.to_bytes();
        let gate = fake_gate();

        let (response, outbound) = handle_admit(Some(&seed), Some(gate), "GAPPLICANT", "tx-1", "5.0000000", 1_000);
        let Response::Admitted { record } = response else { panic!("expected Admitted") };
        assert!(record.verify(&trustee.verifying_key()), "the delegate's own signature must verify");

        assert_eq!(outbound.len(), 1);
        let OutboundDelegateMsg::UpdateContractRequest(update) = &outbound[0] else {
            panic!("expected an UpdateContractRequest")
        };
        assert_eq!(update.contract_id, gate);
        let UpdateData::Delta(delta) = &update.update else { panic!("expected a Delta") };
        let records = gate_format::parse_records(delta.as_ref()).unwrap();
        assert_eq!(records, vec![record]);

        // Cross-check against the real GateContract, not just gate_format::Record::verify in
        // isolation -- the same discipline used for the Room contract's tests.
        use freenet_gate_contract::GateContract;
        let gate_params = Parameters::from(trustee.verifying_key().to_bytes().to_vec());
        let gate_state = State::from(delta.as_ref().to_vec());
        let result = GateContract::validate_state(gate_params, gate_state, RelatedContracts::new()).unwrap();
        assert_eq!(result, ValidateResult::Valid);
    }

    #[test]
    fn a_corrupt_stored_secret_is_reported_not_panicked_on() {
        let (response, outbound) = handle_admit(Some(&[1u8; 10]), Some(fake_gate()), "GAPPLICANT", "tx-1", "5", 1);
        assert_eq!(response, error("stored trustee secret is corrupt (not 32 bytes)"));
        assert!(outbound.is_empty());
    }
}
