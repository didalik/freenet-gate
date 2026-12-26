// The off-network watcher: the only part of this project that is allowed to talk to Stellar.
// Freenet contract code is deterministic WASM with no I/O (see ../contract/src/lib.rs's header),
// so verifying a payment against the chain has to happen somewhere else -- here. This binary
// polls Horizon for successful "payment" operations into a configured collection account, signs
// a gate_format::Record for each one that matches the configured asset/minimum, and appends it to
// a local, canonically-encoded record store.
//
// Optionally (when --node-ws-url, --delegate-code-hash, and --gate-contract-id are all given),
// each newly admitted payment is ALSO sent live to the Gate delegate (../delegate) as an
// AdmitPayment request over Freenet's client WebSocket API, reusing freenet_gate_delegate::Request
// directly rather than hand-rolling a second copy of its JSON shape. This is additive, not a
// replacement: the local records.json write always happens regardless, since it is the only path
// that has actually been run against a real endpoint (real Horizon testnet traffic) -- the
// delegate-publishing path has not, for lack of a running freenet-core node in this environment
// (see the README's "Known limitations"). A delegate-publish failure is logged and the poll
// continues; the local write already gives every payment a durable, auditable record regardless.
//
// The exact client WebSocket URL path freenet-core expects is NOT known (the freenet-stdlib
// client (`WebApi`) accepts any already-connected WebSocket, and its own tests connect to a
// bare "ws://localhost:{port}/" against a throwaway mock server, which says nothing about the
// real node's path) -- `--node-ws-url` therefore takes the operator's full URL verbatim, with
// no default and no assumed path.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

use clap::Parser;
use ed25519_dalek::{Signer, SigningKey};
use freenet_gate_delegate::Request as DelegateRequestPayload;
use freenet_stdlib::client_api::{ClientRequest, ContractRequest, DelegateRequest, HostResponse, WebApi};
use freenet_stdlib::prelude::*;
use gate_format::{canonical_bytes, parse_records, record_id, Record};
use serde::Deserialize;

#[derive(Parser, Debug)]
#[command(about = "Polls Stellar Horizon for payments and signs Gate admission records for them")]
struct Args {
    /// Horizon base URL. Defaults to the public testnet instance.
    #[arg(long, default_value = "https://horizon-testnet.stellar.org")]
    horizon_url: String,

    /// The trustee's own Stellar account: incoming payments to this address are admission claims.
    #[arg(long)]
    collection_account: String,

    /// Asset to accept: "native" for XLM, or "CODE:ISSUER" for a credit asset.
    #[arg(long, default_value = "native")]
    asset: String,

    /// Minimum payment amount to admit, as a decimal string with up to 7 fraction digits (Stellar's
    /// own precision). Payments below this are recorded in the log as skipped, not admitted.
    #[arg(long, default_value = "0")]
    min_amount: String,

    /// Directory for this watcher's own state: the Horizon paging cursor and the signed record
    /// store. Created if missing.
    #[arg(long, default_value = "./watcher-state")]
    state_dir: PathBuf,

    /// Path to a file holding the trustee's 32-byte Ed25519 secret key, hex-encoded (64 hex
    /// chars). Never pass this on the command line directly -- it would land in shell history
    /// and `ps`.
    #[arg(long)]
    trustee_seed_file: PathBuf,

    /// Poll once and exit, instead of looping. Useful for testing and cron-driven operation.
    #[arg(long)]
    once: bool,

    /// Seconds to sleep between polls when not running --once.
    #[arg(long, default_value_t = 10)]
    interval_secs: u64,

    /// Freenet node client WebSocket URL (e.g. ws://127.0.0.1:50509/...) -- the operator's own,
    /// verbatim; see this file's header for why there is no default. Must be given together with
    /// --delegate-code-hash and --gate-contract-id, or not at all.
    #[arg(long)]
    node_ws_url: Option<String>,

    /// Base58 code hash of the compiled freenet_gate_delegate.wasm, e.g. via
    /// `DelegateCode::load_raw("freenet_gate_delegate.wasm")?.hash_str()`.
    #[arg(long)]
    delegate_code_hash: Option<String>,

    /// The Gate contract's base58 ContractInstanceId -- also the delegate's own Parameters.
    #[arg(long)]
    gate_contract_id: Option<String>,

    /// Base58 code hash of the compiled freenet_gate_contract.wasm (the Gate, not the delegate),
    /// e.g. via `ContractCode::load_raw("freenet_gate_contract.wasm")?.hash_str()`. Needed to
    /// re-send the delegate's contract update ourselves -- see this file's header.
    #[arg(long)]
    gate_code_hash: Option<String>,
}

/// Where to reach the already-registered Gate delegate, built once at startup from
/// --node-ws-url/--delegate-code-hash/--gate-contract-id/--gate-code-hash.
struct DelegateTarget {
    node_ws_url: String,
    key: DelegateKey,
    params: Parameters<'static>,
    gate_key: ContractKey,
}

fn delegate_target(
    node_ws_url: Option<&str>,
    delegate_code_hash: Option<&str>,
    gate_contract_id: Option<&str>,
    gate_code_hash: Option<&str>,
    trustee_pubkey: [u8; 32],
) -> Result<Option<DelegateTarget>, String> {
    match (node_ws_url, delegate_code_hash, gate_contract_id, gate_code_hash) {
        (Some(node_ws_url), Some(code_hash), Some(gate_contract_id), Some(gate_code_hash)) => {
            let gate = ContractInstanceId::from_base58(gate_contract_id)
                .map_err(|e| format!("--gate-contract-id is not valid base58: {e}"))?;
            let params = Parameters::from(gate.as_bytes().to_vec());
            let key = DelegateKey::from_params(code_hash, &params)
                .map_err(|e| format!("--delegate-code-hash is not valid base58: {e}"))?;
            // The Gate contract's OWN parameters (the trustee's public key -- see
            // contract/src/lib.rs), not to be confused with `params` above (the delegate's
            // parameters, which happen to be the Gate's instance id).
            let gate_key = ContractKey::from_params(gate_code_hash, Parameters::from(trustee_pubkey.to_vec()))
                .map_err(|e| format!("--gate-code-hash is not valid base58: {e}"))?;
            if gate_key.id() != &gate {
                return Err(format!(
                    "--gate-code-hash and the trustee key derive a contract id ({}) that does not \
                     match --gate-contract-id ({gate_contract_id}) -- wrong code hash, or wrong \
                     --trustee-seed-file for this Gate",
                    gate_key.id().encode()
                ));
            }
            Ok(Some(DelegateTarget { node_ws_url: node_ws_url.to_string(), key, params, gate_key }))
        }
        (None, None, None, None) => Ok(None),
        _ => Err(
            "--node-ws-url, --delegate-code-hash, --gate-contract-id, and --gate-code-hash must \
             all be given together, or none of them"
                .to_string(),
        ),
    }
}

fn delegate_target_from_args(args: &Args, trustee_pubkey: [u8; 32]) -> Option<DelegateTarget> {
    delegate_target(
        args.node_ws_url.as_deref(),
        args.delegate_code_hash.as_deref(),
        args.gate_contract_id.as_deref(),
        args.gate_code_hash.as_deref(),
        trustee_pubkey,
    )
    .unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    })
}

/// Sends one AdmitPayment request to the Gate delegate over Freenet's client WebSocket API and
/// returns its reply. The delegate must already be registered with the node -- this does not do
/// that (a one-time operator step, not part of the per-payment loop).
///
/// Confirmed against a real local freenet-core 1.0.0 node (not assumed): the node does NOT itself
/// apply the `UpdateContractRequest` a delegate emits in response to a client's `ApplicationMessages`
/// call -- it only echoes it back to the calling client as part of the `DelegateResponse`. The
/// contract's live state stayed unchanged, even after several seconds with the connection held
/// open, until this function itself re-sent that update as its own `ContractOp::Update` on the
/// same connection, at which point the Gate contract's real state updated. So this function does
/// both steps on purpose, not just the AdmitPayment call.
async fn send_admit_payment(
    target: &DelegateTarget,
    request: &DelegateRequestPayload,
) -> Result<freenet_gate_delegate::Response, Box<dyn std::error::Error>> {
    let (ws_conn, _) = tokio_tungstenite::connect_async(&target.node_ws_url).await?;
    let mut client = WebApi::start(ws_conn);

    let payload = serde_json::to_vec(request)?;
    let inbound = vec![InboundDelegateMsg::ApplicationMessage(ApplicationMessage::new(payload))];
    client
        .send(ClientRequest::DelegateOp(DelegateRequest::ApplicationMessages {
            key: target.key.clone(),
            params: target.params.clone(),
            inbound,
        }))
        .await?;

    let response = client.recv().await?;
    let HostResponse::DelegateResponse { values, .. } = response else {
        return Err(format!("unexpected host response to DelegateOp: {response:?}").into());
    };
    let mut reply = None;
    let mut update = None;
    for value in values {
        match value {
            OutboundDelegateMsg::ApplicationMessage(app_msg) => {
                reply = Some(serde_json::from_slice(&app_msg.payload)?);
            }
            OutboundDelegateMsg::UpdateContractRequest(req) => update = Some(req.update),
            _ => {}
        }
    }
    if let Some(data) = update {
        client.send(ClientRequest::ContractOp(ContractRequest::Update { key: target.gate_key, data })).await?;
        match client.recv().await {
            Ok(_) => {}
            Err(e) => eprintln!("delegate signed the record, but re-sending its contract update failed: {e}"),
        }
    }
    reply.ok_or_else(|| "delegate sent no ApplicationMessage reply".into())
}

#[derive(Debug, Deserialize)]
struct PaymentsPage {
    #[serde(rename = "_embedded")]
    embedded: Embedded,
}

#[derive(Debug, Deserialize)]
struct Embedded {
    records: Vec<Payment>,
}

/// Fields confirmed against a real Horizon testnet response (`GET /payments`), not guessed:
/// `from`/`to` are documented as sender/recipient; `source_account` is not (and for a plain
/// payment it is always equal to `from`, so it is not used here). Fields this watcher doesn't
/// need (`id`, the various `_links`) are simply not listed -- serde ignores unknown fields.
#[derive(Debug, Clone, Deserialize)]
struct Payment {
    paging_token: String,
    transaction_successful: bool,
    #[serde(rename = "type")]
    kind: String,
    created_at: String,
    transaction_hash: String,
    // Other operation types this same endpoint returns (create_account, account_merge) omit
    // this field entirely -- confirmed against a real account's live payment history, not
    // assumed from the docs.
    #[serde(default)]
    asset_type: Option<String>,
    #[serde(default)]
    asset_code: Option<String>,
    #[serde(default)]
    asset_issuer: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    amount: Option<String>,
}

/// Parses a Stellar decimal amount (up to 7 fraction digits) into integer ten-millionths, so
/// comparisons never go through floating point.
fn parse_amount_as_stroops(amount: &str) -> Option<i64> {
    let (whole, frac) = amount.split_once('.').unwrap_or((amount, ""));
    if frac.len() > 7 || !whole.chars().all(|c| c.is_ascii_digit()) || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let frac_padded = format!("{frac:0<7}");
    let whole: i64 = whole.parse().ok()?;
    let frac: i64 = frac_padded.parse().ok()?;
    Some(whole * 10_000_000 + frac)
}

fn asset_matches(configured: &str, payment: &Payment) -> bool {
    if configured.eq_ignore_ascii_case("native") {
        return payment.asset_type.as_deref() == Some("native");
    }
    let Some((code, issuer)) = configured.split_once(':') else { return false };
    payment.asset_code.as_deref() == Some(code) && payment.asset_issuer.as_deref() == Some(issuer)
}

struct State {
    cursor_path: PathBuf,
    records_path: PathBuf,
}

impl State {
    fn new(dir: &Path) -> std::io::Result<Self> {
        fs::create_dir_all(dir)?;
        Ok(Self { cursor_path: dir.join("cursor.txt"), records_path: dir.join("records.json") })
    }

    fn load_cursor(&self) -> String {
        fs::read_to_string(&self.cursor_path).unwrap_or_default().trim().to_string()
    }

    fn save_cursor(&self, cursor: &str) -> std::io::Result<()> {
        fs::write(&self.cursor_path, cursor)
    }

    fn load_records(&self) -> Vec<Record> {
        fs::read(&self.records_path).ok().and_then(|bytes| parse_records(&bytes)).unwrap_or_default()
    }

    fn save_records(&self, records: Vec<Record>) -> std::io::Result<()> {
        fs::write(&self.records_path, canonical_bytes(records))
    }
}

fn load_trustee_key(path: &Path) -> SigningKey {
    let hex_seed = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("could not read trustee seed file {}: {e}", path.display()));
    let bytes = hex::decode(hex_seed.trim())
        .unwrap_or_else(|e| panic!("trustee seed file {} is not valid hex: {e}", path.display()));
    let seed: [u8; 32] = bytes
        .try_into()
        .unwrap_or_else(|v: Vec<u8>| panic!("trustee seed must be 32 bytes (64 hex chars), got {}", v.len()));
    SigningKey::from_bytes(&seed)
}

fn fetch_payments_page(base_url: &str, account: &str, cursor: &str) -> reqwest::Result<PaymentsPage> {
    let url = format!("{base_url}/accounts/{account}/payments");
    reqwest::blocking::Client::new()
        .get(&url)
        .query(&[("cursor", cursor), ("order", "asc"), ("limit", "200"), ("include_failed", "false")])
        .send()?
        .error_for_status()?
        .json()
}

/// One poll: fetch everything newer than the saved cursor, sign a Record for each payment that
/// matches the configured asset and minimum amount, and persist. Returns how many were admitted.
/// When `delegate` is set, each admission is also sent live to the Gate delegate (best-effort:
/// logged and skipped on failure, never aborting the poll -- the local write already succeeded).
fn poll_once(
    args: &Args,
    state: &State,
    trustee: &SigningKey,
    delegate: Option<&DelegateTarget>,
    runtime: &tokio::runtime::Runtime,
) -> Result<usize, Box<dyn std::error::Error>> {
    let cursor = state.load_cursor();
    let page = fetch_payments_page(&args.horizon_url, &args.collection_account, &cursor)?;
    if page.embedded.records.is_empty() {
        return Ok(0);
    }

    let min_stroops = parse_amount_as_stroops(&args.min_amount).ok_or("--min-amount is not a valid decimal")?;
    let mut records = state.load_records();
    let known: HashSet<(String, String)> = records.iter().map(record_id).collect();
    let mut admitted = 0;
    let mut last_cursor = cursor;

    for payment in &page.embedded.records {
        last_cursor = payment.paging_token.clone();
        if payment.kind != "payment" || !payment.transaction_successful {
            continue;
        }
        let (Some(from), Some(to), Some(amount)) = (&payment.from, &payment.to, &payment.amount) else { continue };
        if to != &args.collection_account || !asset_matches(&args.asset, payment) {
            continue;
        }
        let Some(stroops) = parse_amount_as_stroops(amount) else {
            eprintln!("skipping {}: unparseable amount {amount:?}", payment.transaction_hash);
            continue;
        };
        if stroops < min_stroops {
            eprintln!("skipping {}: {amount} below minimum {}", payment.transaction_hash, args.min_amount);
            continue;
        }
        if known.contains(&(from.clone(), payment.transaction_hash.clone())) {
            continue; // already admitted in an earlier poll
        }
        let timestamp = chrono::DateTime::parse_from_rfc3339(&payment.created_at)
            .map(|dt| dt.timestamp() as u64)
            .unwrap_or_else(|e| {
                eprintln!("warning: could not parse created_at {:?} ({e}), using 0", payment.created_at);
                0
            });
        let message = Record::canonical_message(from, &payment.transaction_hash, amount, timestamp);
        let sig = trustee.sign(&message);
        records.push(Record {
            applicant_pk: from.clone(),
            stellar_tx_hash: payment.transaction_hash.clone(),
            amount: amount.clone(),
            timestamp,
            sig: hex::encode(sig.to_bytes()),
        });
        admitted += 1;
        println!("admitted {from} for tx {} ({amount})", payment.transaction_hash);

        if let Some(target) = delegate {
            let request = DelegateRequestPayload::AdmitPayment {
                applicant_pk: from.clone(),
                stellar_tx_hash: payment.transaction_hash.clone(),
                amount: amount.clone(),
                timestamp,
            };
            match runtime.block_on(send_admit_payment(target, &request)) {
                Ok(response) => println!("delegate replied: {response:?}"),
                Err(e) => eprintln!("delegate publish failed for tx {}: {e}", payment.transaction_hash),
            }
        }
    }

    state.save_records(records)?;
    state.save_cursor(&last_cursor)?;
    Ok(admitted)
}

fn main() {
    let args = Args::parse();
    let state = State::new(&args.state_dir).expect("could not create --state-dir");
    let trustee = load_trustee_key(&args.trustee_seed_file);
    let delegate = delegate_target_from_args(&args, trustee.verifying_key().to_bytes());
    let runtime = tokio::runtime::Runtime::new().expect("could not start the tokio runtime");

    loop {
        match poll_once(&args, &state, &trustee, delegate.as_ref(), &runtime) {
            Ok(admitted) if admitted > 0 => println!("poll complete: {admitted} new admission(s)"),
            Ok(_) => {}
            Err(e) => eprintln!("poll failed: {e}"),
        }
        if args.once {
            break;
        }
        sleep(Duration::from_secs(args.interval_secs));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payment(asset_type: Option<&str>, code: Option<&str>, issuer: Option<&str>) -> Payment {
        Payment {
            paging_token: "1".into(),
            transaction_successful: true,
            kind: "payment".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            transaction_hash: "tx".into(),
            asset_type: asset_type.map(String::from),
            asset_code: code.map(String::from),
            asset_issuer: issuer.map(String::from),
            from: Some("GFROM".into()),
            to: Some("GTO".into()),
            amount: Some("5.0000000".into()),
        }
    }

    #[test]
    fn amounts_parse_as_exact_integer_stroops() {
        assert_eq!(parse_amount_as_stroops("5"), Some(50_000_000));
        assert_eq!(parse_amount_as_stroops("5.0000000"), Some(50_000_000));
        assert_eq!(parse_amount_as_stroops("0.0000001"), Some(1));
        assert_eq!(parse_amount_as_stroops("10000.0000000"), Some(100_000_000_000));
    }

    #[test]
    fn malformed_amounts_are_rejected_not_guessed() {
        assert_eq!(parse_amount_as_stroops("5.00000001"), None); // more than 7 fraction digits
        assert_eq!(parse_amount_as_stroops("abc"), None);
        assert_eq!(parse_amount_as_stroops("5.ab"), None);
    }

    #[test]
    fn native_asset_matches_only_native_payments() {
        assert!(asset_matches("native", &payment(Some("native"), None, None)));
        assert!(!asset_matches("native", &payment(Some("credit_alphanum4"), Some("USD"), Some("GISSUER"))));
        // create_account/account_merge operations carry no asset_type at all.
        assert!(!asset_matches("native", &payment(None, None, None)));
    }

    #[test]
    fn credit_asset_matches_on_code_and_issuer() {
        let usd = payment(Some("credit_alphanum4"), Some("USD"), Some("GISSUER"));
        assert!(asset_matches("USD:GISSUER", &usd));
        assert!(!asset_matches("USD:SOMEONE-ELSE", &usd));
        assert!(!asset_matches("EUR:GISSUER", &usd));
    }

    #[test]
    fn a_create_account_operation_deserializes_without_asset_type() {
        // Confirmed against real Horizon testnet data: this endpoint's create_account records
        // omit `asset_type`/`from`/`to`/`amount` entirely.
        let json = r#"{
            "paging_token": "1",
            "transaction_successful": true,
            "type": "create_account",
            "created_at": "2026-01-01T00:00:00Z",
            "transaction_hash": "tx",
            "funder": "GFUNDER",
            "account": "GACCOUNT",
            "starting_balance": "100.0000000"
        }"#;
        let parsed: Payment = serde_json::from_str(json).expect("must deserialize without asset_type");
        assert_eq!(parsed.kind, "create_account");
        assert!(parsed.asset_type.is_none());
    }

    fn some_base58_32_bytes() -> String {
        ContractInstanceId::new([9u8; 32]).encode()
    }

    /// A self-consistent (gate_code_hash, trustee_pubkey, gate_contract_id) fixture: the id is
    /// derived from the other two via the real `ContractKey::from_params`, exactly as a real
    /// Gate's instance id is derived, so `delegate_target`'s cross-check accepts it.
    fn consistent_gate_fixture() -> (String, [u8; 32], String) {
        let gate_code_hash = some_base58_32_bytes();
        let trustee_pubkey = [7u8; 32];
        let gate_contract_id =
            ContractKey::from_params(gate_code_hash.clone(), Parameters::from(trustee_pubkey.to_vec()))
                .unwrap()
                .id()
                .encode();
        (gate_code_hash, trustee_pubkey, gate_contract_id)
    }

    #[test]
    fn delegate_target_is_none_when_nothing_is_configured() {
        assert!(delegate_target(None, None, None, None, [0u8; 32]).unwrap().is_none());
    }

    #[test]
    fn delegate_target_requires_all_four_flags_together() {
        let gate_id = some_base58_32_bytes();
        assert!(delegate_target(Some("ws://x"), None, None, None, [0u8; 32]).is_err());
        assert!(delegate_target(Some("ws://x"), Some(&gate_id), None, None, [0u8; 32]).is_err());
        assert!(delegate_target(Some("ws://x"), Some(&gate_id), Some(&gate_id), None, [0u8; 32]).is_err());
        assert!(delegate_target(None, Some(&gate_id), Some(&gate_id), Some(&gate_id), [0u8; 32]).is_err());
    }

    #[test]
    fn delegate_target_rejects_malformed_base58() {
        let (gate_code_hash, trustee_pubkey, gate_id) = consistent_gate_fixture();
        assert!(delegate_target(
            Some("ws://x"),
            Some(&gate_id),
            Some("not base58 at all!"),
            Some(&gate_code_hash),
            trustee_pubkey
        )
        .is_err());
        assert!(delegate_target(
            Some("ws://x"),
            Some("not base58 at all!"),
            Some(&gate_id),
            Some(&gate_code_hash),
            trustee_pubkey
        )
        .is_err());
        assert!(delegate_target(
            Some("ws://x"),
            Some(&gate_id),
            Some(&gate_id),
            Some("not base58 at all!"),
            trustee_pubkey
        )
        .is_err());
    }

    #[test]
    fn delegate_target_rejects_a_gate_code_hash_or_trustee_key_that_does_not_match_the_contract_id() {
        let (gate_code_hash, _trustee_pubkey, gate_id) = consistent_gate_fixture();
        let code_hash = some_base58_32_bytes();
        let wrong_pubkey = [8u8; 32];
        assert!(delegate_target(Some("ws://x"), Some(&code_hash), Some(&gate_id), Some(&gate_code_hash), wrong_pubkey)
            .is_err());
    }

    #[test]
    fn delegate_target_builds_from_valid_flags() {
        let code_hash = some_base58_32_bytes();
        let (gate_code_hash, trustee_pubkey, gate_id) = consistent_gate_fixture();
        let target = delegate_target(
            Some("ws://127.0.0.1:1234"),
            Some(&code_hash),
            Some(&gate_id),
            Some(&gate_code_hash),
            trustee_pubkey,
        )
        .unwrap()
        .expect("all four flags were given");
        assert_eq!(target.node_ws_url, "ws://127.0.0.1:1234");
        assert_eq!(target.params.as_ref(), ContractInstanceId::from_base58(&gate_id).unwrap().as_bytes());
        assert_eq!(target.gate_key.encoded_contract_id(), gate_id);
    }

    // Exercises the real wire path (bincode framing over a WebSocket, via the real `WebApi`)
    // end to end, against a throwaway mock server -- the same technique freenet-stdlib's own
    // `client_api::regular` tests use for the same reason: there is no running freenet-core node
    // in this environment to test against for real, but the framing/encoding is real, not
    // hand-waved. Two round trips are exercised, matching what a real local freenet-core 1.0.0
    // node actually required (confirmed live, not assumed -- see `send_admit_payment`'s doc
    // comment): the DelegateOp::ApplicationMessages call, then this function's own follow-up
    // ContractOp::Update re-sending the delegate's UpdateContractRequest.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_admit_payment_round_trips_over_a_real_websocket() {
        use futures_util::{SinkExt, StreamExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::Message;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let (gate_code_hash, trustee_pubkey, gate_id) = consistent_gate_fixture();
        let code_hash = some_base58_32_bytes();
        let target = delegate_target(
            Some(&format!("ws://127.0.0.1:{port}/")),
            Some(&code_hash),
            Some(&gate_id),
            Some(&gate_code_hash),
            trustee_pubkey,
        )
        .unwrap()
        .unwrap();
        let expected_key = target.key.clone();
        let expected_gate_key = target.gate_key;

        let record = Record {
            applicant_pk: "GAPPLICANT".into(),
            stellar_tx_hash: "txhash".into(),
            amount: "5.0000000".into(),
            timestamp: 1234,
            sig: "aa".repeat(64),
        };
        let reply_record = record.clone();
        let update_delta = StateDelta::from(canonical_bytes(vec![record.clone()]));
        let expected_delta = update_delta.clone();

        let server = tokio::spawn(async move {
            let (tcp_stream, _) = listener.accept().await.unwrap();
            let mut stream = tokio_tungstenite::accept_async(tcp_stream).await.unwrap();

            let msg = stream.next().await.unwrap().unwrap();
            let Message::Binary(bytes) = msg else { panic!("expected a binary frame") };
            let request: ClientRequest = bincode::deserialize(&bytes).unwrap();
            let ClientRequest::DelegateOp(DelegateRequest::ApplicationMessages { key, inbound, .. }) = request
            else {
                panic!("expected a DelegateOp::ApplicationMessages request")
            };
            assert_eq!(key, expected_key);
            assert_eq!(inbound.len(), 1);
            let InboundDelegateMsg::ApplicationMessage(app_msg) = &inbound[0] else {
                panic!("expected an ApplicationMessage")
            };
            let sent: DelegateRequestPayload = serde_json::from_slice(&app_msg.payload).unwrap();
            assert_eq!(
                sent,
                DelegateRequestPayload::AdmitPayment {
                    applicant_pk: "GAPPLICANT".into(),
                    stellar_tx_hash: "txhash".into(),
                    amount: "5.0000000".into(),
                    timestamp: 1234,
                }
            );

            let reply_payload = serde_json::to_vec(&freenet_gate_delegate::Response::Admitted {
                record: reply_record,
            })
            .unwrap();
            // The wire type is `HostResult = Result<HostResponse, ClientError>`, not a bare
            // `HostResponse` -- confirmed from freenet-stdlib's own client_api.rs.
            let host_result: Result<HostResponse, freenet_stdlib::client_api::ClientError> =
                Ok(HostResponse::DelegateResponse {
                    key: key.clone(),
                    values: vec![
                        OutboundDelegateMsg::ApplicationMessage(ApplicationMessage::new(reply_payload)),
                        OutboundDelegateMsg::UpdateContractRequest(UpdateContractRequest::new(
                            *expected_gate_key.id(),
                            UpdateData::Delta(update_delta),
                        )),
                    ],
                });
            let bytes = bincode::serialize(&host_result).unwrap();
            stream.send(Message::Binary(bytes.into())).await.unwrap();

            // The follow-up ContractOp::Update this function must send on its own.
            let msg = stream.next().await.unwrap().unwrap();
            let Message::Binary(bytes) = msg else { panic!("expected a binary frame") };
            let request: ClientRequest = bincode::deserialize(&bytes).unwrap();
            let ClientRequest::ContractOp(ContractRequest::Update { key: update_key, data }) = request else {
                panic!("expected a ContractOp::Update request")
            };
            assert_eq!(update_key, expected_gate_key);
            assert_eq!(data, UpdateData::Delta(expected_delta));

            let host_result: Result<HostResponse, freenet_stdlib::client_api::ClientError> =
                Ok(HostResponse::Ok);
            let bytes = bincode::serialize(&host_result).unwrap();
            stream.send(Message::Binary(bytes.into())).await.unwrap();
        });

        let request = DelegateRequestPayload::AdmitPayment {
            applicant_pk: "GAPPLICANT".into(),
            stellar_tx_hash: "txhash".into(),
            amount: "5.0000000".into(),
            timestamp: 1234,
        };
        let response = send_admit_payment(&target, &request).await.unwrap();
        assert_eq!(response, freenet_gate_delegate::Response::Admitted { record });

        server.await.unwrap();
    }
}
