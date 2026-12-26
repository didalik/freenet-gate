// The off-network watcher: the only part of this project that is allowed to talk to Stellar.
// Freenet contract code is deterministic WASM with no I/O (see ../contract/src/lib.rs's header),
// so verifying a payment against the chain has to happen somewhere else -- here. This binary
// polls Horizon for successful "payment" operations into a configured collection account, signs
// a gate_format::Record for each one that matches the configured asset/minimum, and appends it to
// a local, canonically-encoded record store.
//
// What this does NOT do (documented, not an oversight -- see the repo README's "Known
// limitations"): publish to a live Freenet node. Its output file is already byte-for-byte what a
// Gate contract's `update_state` would accept as a `Delta` (same `gate_format::canonical_bytes`
// encoding) -- wiring that up to a running node over Freenet's client API is future work.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

use clap::Parser;
use ed25519_dalek::{Signer, SigningKey};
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
fn poll_once(args: &Args, state: &State, trustee: &SigningKey) -> Result<usize, Box<dyn std::error::Error>> {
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
    }

    state.save_records(records)?;
    state.save_cursor(&last_cursor)?;
    Ok(admitted)
}

fn main() {
    let args = Args::parse();
    let state = State::new(&args.state_dir).expect("could not create --state-dir");
    let trustee = load_trustee_key(&args.trustee_seed_file);

    loop {
        match poll_once(&args, &state, &trustee) {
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
}
