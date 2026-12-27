// A small CLI that wraps the raw Freenet client-API calls needed to drive the Gate/Room demo by
// hand, for anyone trying this repo out against a real local node without writing Rust. It is
// deliberately thin: everything it does, `fdev`/`freenet_stdlib::client_api` already provide --
// this just saves re-deriving the exact wire shapes (gate_format::Record, Room's message format,
// the two different key-derivation calls) that a newcomer would otherwise have to read three
// crates' source to get right. See ../QUICKSTART.md for the full walkthrough this supports.
//
// Room's message wire format (`{author_pk, body, timestamp, sig}`, signed over
// `"{author_pk}|{body}|{timestamp}"`) is duplicated here rather than imported, because `room`'s
// `Message` type is private (an internal implementation detail of that contract, not a public
// API) -- this mirrors it exactly; see room/src/lib.rs's own `Message` struct and
// `canonical_message` if the two ever need to be checked against each other.

use clap::Parser;
use ed25519_dalek::{Signer, SigningKey};
use freenet_stdlib::client_api::{ClientRequest, ContractRequest, HostResponse};
use freenet_stdlib::prelude::*;
use rand::rngs::OsRng;
use serde::Serialize;
use std::fs;
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Drives the freenet-gate demo (Gate/Room) by hand against a running local node")]
enum Args {
    /// Generates a new Ed25519 keypair and prints its Stellar G-address.
    Keygen {
        /// Where to write the 32-byte secret seed, hex-encoded. Never share this file's contents.
        #[arg(long)]
        out: PathBuf,
    },
    /// Writes a seed file's raw 32-byte public key to a file -- the shape `fdev publish`'s
    /// `--parameters` flag wants for the Gate contract (the trustee's public key).
    Pubkey {
        #[arg(long)]
        seed_file: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Prints a seed file's Stellar G-address (the same one `keygen` printed when it made the
    /// file -- use this if you didn't keep that output).
    Address { seed_file: PathBuf },
    /// Signs a Gate admission Record with the trustee's key and sends it to the live Gate contract.
    Admit {
        #[arg(long)]
        node_ws_url: String,
        /// The trustee's seed file, as written by `keygen` (or the watcher's own --trustee-seed-file).
        #[arg(long)]
        trustee_seed_file: PathBuf,
        /// Base58 code hash of the compiled freenet_gate_contract.wasm (from `fdev build`).
        #[arg(long)]
        gate_code_hash: String,
        /// The Stellar G-address being admitted (a real one, e.g. from `keygen` -- Room will
        /// reject anything that doesn't decode as a Stellar StrKey address).
        #[arg(long)]
        applicant_pk: String,
        #[arg(long, default_value = "demo-tx")]
        tx_hash: String,
        #[arg(long, default_value = "1.0000000")]
        amount: String,
        #[arg(long, default_value_t = 0)]
        timestamp: u64,
    },
    /// Signs a Room message with the given key and sends it to the live Room contract.
    Post {
        #[arg(long)]
        node_ws_url: String,
        /// The Gate's base58 ContractInstanceId -- also Room's own Parameters.
        #[arg(long)]
        gate_contract_id: String,
        /// Base58 code hash of the compiled freenet_room_contract.wasm (from `fdev build`).
        #[arg(long)]
        room_code_hash: String,
        /// The seed file (from `keygen`) belonging to the message's claimed author.
        #[arg(long)]
        signing_key_file: PathBuf,
        #[arg(long)]
        body: String,
        #[arg(long, default_value_t = 0)]
        timestamp: u64,
    },
    /// Writes a base58 ContractInstanceId's raw 32 bytes to a file -- the shape `fdev publish`'s
    /// `--parameters` flag wants for the Room contract (the Gate's instance id).
    IdBytes {
        contract_id: String,
        #[arg(long)]
        out: PathBuf,
    },
    /// Fetches and prints a contract's current state (as UTF-8, best-effort).
    Get {
        #[arg(long)]
        node_ws_url: String,
        /// The contract's base58 ContractInstanceId.
        contract_id: String,
    },
}

#[derive(Serialize)]
struct RoomMessage {
    author_pk: String,
    body: String,
    timestamp: u64,
    sig: String,
}

fn room_message(signing_key: &SigningKey, author_pk: &str, body: &str, timestamp: u64) -> RoomMessage {
    let canonical = format!("{author_pk}|{body}|{timestamp}").into_bytes();
    let sig = signing_key.sign(&canonical);
    RoomMessage { author_pk: author_pk.to_string(), body: body.to_string(), timestamp, sig: hex::encode(sig.to_bytes()) }
}

fn load_signing_key(path: &PathBuf) -> SigningKey {
    let seed_hex = fs::read_to_string(path).unwrap_or_else(|e| panic!("could not read {}: {e}", path.display()));
    let bytes = hex::decode(seed_hex.trim()).unwrap_or_else(|e| panic!("{} is not valid hex: {e}", path.display()));
    let seed: [u8; 32] =
        bytes.try_into().unwrap_or_else(|v: Vec<u8>| panic!("seed must be 32 bytes (64 hex chars), got {}", v.len()));
    SigningKey::from_bytes(&seed)
}

fn g_address(key: &SigningKey) -> String {
    format!("{}", stellar_strkey::ed25519::PublicKey(key.verifying_key().to_bytes()))
}

async fn connect(node_ws_url: &str) -> freenet_stdlib::client_api::WebApi {
    let (ws_conn, _) = tokio_tungstenite::connect_async(node_ws_url).await.expect("could not connect to node");
    freenet_stdlib::client_api::WebApi::start(ws_conn)
}

async fn send_update(client: &mut freenet_stdlib::client_api::WebApi, key: ContractKey, data: UpdateData<'static>) {
    client.send(ClientRequest::ContractOp(ContractRequest::Update { key, data })).await.expect("send update");
    match client.recv().await {
        Ok(_) => println!("update accepted"),
        Err(e) => println!("update rejected: {e}"),
    }
}

#[tokio::main]
async fn main() {
    match Args::parse() {
        Args::Keygen { out } => {
            let key = SigningKey::generate(&mut OsRng);
            fs::write(&out, hex::encode(key.to_bytes())).expect("could not write seed file");
            println!("G-address: {}", g_address(&key));
            println!("seed written to {}", out.display());
        }

        Args::Pubkey { seed_file, out } => {
            let key = load_signing_key(&seed_file);
            fs::write(&out, key.verifying_key().to_bytes()).expect("could not write pubkey file");
            println!("public key written to {}", out.display());
        }

        Args::Address { seed_file } => {
            println!("{}", g_address(&load_signing_key(&seed_file)));
        }

        Args::IdBytes { contract_id, out } => {
            let id = ContractInstanceId::from_base58(&contract_id).expect("not valid base58");
            fs::write(&out, id.as_bytes()).expect("could not write id-bytes file");
            println!("instance id bytes written to {}", out.display());
        }

        Args::Admit { node_ws_url, trustee_seed_file, gate_code_hash, applicant_pk, tx_hash, amount, timestamp } => {
            let trustee = load_signing_key(&trustee_seed_file);
            let gate_key = ContractKey::from_params(gate_code_hash, Parameters::from(trustee.verifying_key().to_bytes().to_vec()))
                .expect("--gate-code-hash is not valid base58");
            println!("gate contract id: {}", gate_key.id().encode());

            let message = gate_format::Record::canonical_message(&applicant_pk, &tx_hash, &amount, timestamp);
            let sig = trustee.sign(&message);
            let record = gate_format::Record {
                applicant_pk,
                stellar_tx_hash: tx_hash,
                amount,
                timestamp,
                sig: hex::encode(sig.to_bytes()),
            };
            let delta = gate_format::canonical_bytes(vec![record]);

            let mut client = connect(&node_ws_url).await;
            send_update(&mut client, gate_key, UpdateData::Delta(StateDelta::from(delta))).await;
        }

        Args::Post { node_ws_url, gate_contract_id, room_code_hash, signing_key_file, body, timestamp } => {
            let gate = ContractInstanceId::from_base58(&gate_contract_id).expect("--gate-contract-id is not valid base58");
            let room_key = ContractKey::from_params(room_code_hash, Parameters::from(gate.as_bytes().to_vec()))
                .expect("--room-code-hash is not valid base58");
            println!("room contract id: {}", room_key.id().encode());

            let signing_key = load_signing_key(&signing_key_file);
            let author_pk = g_address(&signing_key);
            println!("posting as: {author_pk}");
            let message = room_message(&signing_key, &author_pk, &body, timestamp);
            let delta = serde_json::to_vec(&vec![message]).expect("message always serializes");

            let mut client = connect(&node_ws_url).await;
            send_update(&mut client, room_key, UpdateData::Delta(StateDelta::from(delta))).await;
        }

        Args::Get { node_ws_url, contract_id } => {
            let id = ContractInstanceId::from_base58(&contract_id).expect("not valid base58");
            let mut client = connect(&node_ws_url).await;
            client
                .send(ClientRequest::ContractOp(ContractRequest::Get {
                    key: id,
                    return_contract_code: false,
                    subscribe: false,
                    blocking_subscribe: false,
                }))
                .await
                .expect("send get");
            match client.recv().await {
                Ok(HostResponse::ContractResponse(freenet_stdlib::client_api::ContractResponse::GetResponse {
                    state,
                    ..
                })) => {
                    println!("{}", String::from_utf8_lossy(state.as_ref()));
                }
                other => println!("unexpected response: {other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freenet_room_contract::RoomContract;
    use std::collections::HashMap;

    /// Cross-checks `room_message`'s JSON shape against the real `RoomContract` (not just
    /// against this file's own idea of what Room expects) -- the same technique
    /// `delegate/src/lib.rs`'s tests use against `GateContract`, for the same reason: matching a
    /// private wire format by hand is exactly the kind of thing that silently drifts.
    #[test]
    fn room_message_is_accepted_by_the_real_room_contract_when_the_author_is_admitted() {
        let trustee = SigningKey::generate(&mut OsRng);
        let member = SigningKey::generate(&mut OsRng);
        let member_pk = g_address(&member);

        let gate_message = gate_format::Record::canonical_message(&member_pk, "tx", "1.0000000", 1);
        let sig = trustee.sign(&gate_message);
        let record = gate_format::Record {
            applicant_pk: member_pk.clone(),
            stellar_tx_hash: "tx".into(),
            amount: "1.0000000".into(),
            timestamp: 1,
            sig: hex::encode(sig.to_bytes()),
        };
        let gate_id = ContractInstanceId::new([7u8; 32]);
        let gate_state = State::from(gate_format::canonical_bytes(vec![record]));

        let room_params = Parameters::from(gate_id.as_bytes().to_vec());
        let delta = serde_json::to_vec(&vec![room_message(&member, &member_pk, "hi", 0)]).unwrap();
        let modification =
            RoomContract::update_state(room_params.clone(), State::from(vec![]), vec![UpdateData::Delta(StateDelta::from(delta))])
                .unwrap();
        let merged = modification.unwrap_valid();

        let related = RelatedContracts::from(HashMap::from([(gate_id, Some(gate_state))]));
        let result = RoomContract::validate_state(room_params, merged, related).unwrap();
        assert_eq!(result, ValidateResult::Valid);
    }
}
