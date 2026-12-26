# freenet-gate

A proof of concept for using [Freenet](https://freenet.org) contracts as a signed admission log,
gating access to a second ("composing") contract -- without any platform-level tokenomics.
Payment verification itself happens off-network (Stellar); Freenet only stores and checks the
*proof* that it happened.

This is exploratory, not production code. See "Known limitations" below before building on it.

## Why

Freenet has no payment/identity layer of its own; the whitepaper (S6.3) names exactly this pattern
-- "a contract that publishes authoritative information can require its writers to hold reputation
tokens issued by another contract" -- as the intended way to add one, rather than a platform-wide
economic model. This repo is a concrete instance of that pattern:

- **Gate contract** (`contract/`) -- a public, replicated, trustee-signed log of admissions (the
  whitepaper S4.2 "Signed log" worked example). The **watcher** (`watcher/`) verifies a Stellar
  payment against Horizon and signs a `Record` admitting the payer; the contract itself only ever
  checks that signature, never talking to Stellar directly (contract execution has no I/O).
- **Room contract** (`room/`) -- a members-only message board that composes against the Gate via
  Freenet's `RelatedContracts`/`ValidateResult::RequestRelated` mechanism (the stable
  `ContractInterface` API, not the unstable `contract_composition` module). A message is valid
  only if it is signed by its claimed author *and* that author is currently admitted by the
  related Gate -- checked fresh against the Gate's real state every time, never from a cache.
- **`gate-format`** -- a small shared crate holding the wire format (`Record`) and verification
  helpers every other piece here uses, so nothing depends on the Gate *contract's* crate just to
  read or sign its data -- the ordinary dependency pattern a real multi-contract Freenet app
  would use.
- **Delegate** (`delegate/`) -- a Freenet delegate (a private, device-side WASM agent, as opposed
  to a contract's public replicated state) that holds the trustee's secret key in Freenet's own
  encrypted secret store and, on request, signs a `Record` and pushes it straight into the Gate
  contract's live state. See "Delegate" below for why this *doesn't* replace the watcher.

## Layout

```
freenet-gate/
├── Cargo.toml          workspace root
├── gate-format/        shared Record type, canonical encoding, Ed25519 verify/sign helpers
├── contract/    the Gate contract (signed admission log)
├── room/        the Room contract (gated message board, composes against Gate)
├── watcher/     off-network binary: polls Horizon, verifies payments
└── delegate/    Freenet delegate: holds the trustee secret, signs + publishes Records
```

## Setup

You need a Rust toolchain with the `wasm32-unknown-unknown` target (Freenet contracts compile to
WASM):

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
rustup target add wasm32-unknown-unknown
```

No Freenet node or `fdev` is needed to build or test this repo -- the contracts are unit-tested in
isolation against the `freenet-stdlib` contract ABI. The watcher's own tests are offline too; only
actually running the watcher needs network access to a Horizon instance.

## Build & test

From the workspace root (`freenet-gate/`):

```sh
cargo test --workspace     # run all unit tests (contracts + delegate + watcher + gate-format)
cargo check --workspace    # type-check only, fastest
cargo clippy --workspace --all-targets              # lint

# The Gate/Room contracts and the delegate all compile to wasm32; the watcher is a native
# binary (it needs real network I/O, which WASM contracts/delegates cannot do) and is excluded:
cargo build --release --target wasm32-unknown-unknown \
  -p freenet-gate-contract -p freenet-room-contract -p freenet-gate-delegate
```

The built WASM lands at:

```
target/wasm32-unknown-unknown/release/freenet_gate_contract.wasm
target/wasm32-unknown-unknown/release/freenet_room_contract.wasm
target/wasm32-unknown-unknown/release/freenet_gate_delegate.wasm
```

To work on a single crate, pass `-p`, e.g. `cargo test -p freenet-room-contract`.

## Parameters

The Gate/Room contracts and the delegate all take their composition wiring as `Parameters` (fixed
at instantiation, part of the content-addressed key):

- **Gate**: the trustee's 32-byte raw Ed25519 public key (the key that signs admission `Record`s).
- **Room**: the Gate contract's 32-byte `ContractInstanceId` (`ContractInstanceId::as_bytes()`) --
  a Room is permanently wired to exactly one Gate; gating a different Gate means instantiating a
  different Room.
- **Delegate**: also the Gate contract's 32-byte `ContractInstanceId` -- the contract it publishes
  signed `Record`s to.

## Watcher

The watcher is the only part of this project that talks to Stellar. It polls a Horizon instance
for successful `payment` operations into a configured collection account, and for each one that
matches the configured asset and minimum amount, signs a `gate_format::Record` with the trustee
key and appends it to a local, canonically-encoded record store -- byte-for-byte what the Gate
contract's `update_state` would accept as a `Delta`.

```sh
# The trustee's 32-byte Ed25519 secret key, hex-encoded (64 hex chars). Generate one with:
openssl rand -hex 32 > trustee-seed.hex
# Never pass the seed on the command line -- it would land in shell history and `ps`.

cargo run -p freenet-gate-watcher -- \
  --collection-account GCOLLECTOR... \
  --trustee-seed-file trustee-seed.hex \
  --state-dir ./watcher-state \
  --once          # poll once and exit; omit for a continuous --interval-secs loop
```

Useful flags: `--horizon-url` (defaults to the public testnet), `--asset native|CODE:ISSUER`,
`--min-amount`, `--interval-secs`. State lives under `--state-dir` as `cursor.txt` (the Horizon
paging cursor, so a restart never re-processes old payments) and `records.json` (the signed
record store).

This has been run against real Horizon testnet traffic (a real `payment` operation into a real
testnet account), and the Record it signed was independently confirmed `Valid` by the real
`GateContract::validate_state` -- not just unit-tested in isolation.

## Delegate

A Freenet delegate is a private, device-side WASM agent (as opposed to a contract's public,
replicated state) -- Freenet's own mechanism for "store private data on behalf of the user" and
"create, read, and modify contracts" on the user's behalf. `delegate/` holds the trustee's Ed25519
secret in Freenet's own encrypted per-delegate secret store, instead of the watcher's plaintext
`--trustee-seed-file`, and automates the step after a payment is confirmed: given an
`AdmitPayment` request, it signs the `Record` itself and emits an `UpdateContractRequest` that
pushes it straight into the Gate contract's live state -- no local `records.json`, no manual step.

**This delegate does not replace the watcher**, and can't: confirmed directly against
`freenet-stdlib` 0.12.4's source, a delegate's only outbound capabilities are talking to
contracts, other delegates, and the user -- there is no HTTP/network variant at all. Stellar is
outside Freenet, so something off-network still has to poll Horizon. The intended wiring is: the
watcher keeps polling Horizon exactly as it does today, but instead of signing a payment itself,
it sends this delegate an `AdmitPayment` request (as a Freenet client `ApplicationMessage`, over
the client WebSocket API) and the delegate does the signing and publishing. That client-side
wiring is not built yet -- see "Known limitations".

Two requests, both JSON-encoded `ApplicationMessage` payloads (see `delegate/src/lib.rs::Request`):

- `ProvisionTrustee { seed_hex }` -- one-time bootstrap. Refused if a secret is already stored:
  this delegate never overwrites a live signing key: a new key means a new delegate instance.
- `AdmitPayment { applicant_pk, stellar_tx_hash, amount, timestamp }` -- signs and publishes.
  Trusts the caller's claim that the payment is real (the watcher already verified it against
  Horizon); this delegate does not re-verify it, which is why only a request with `origin: None`
  (read as "came directly from my own local client," not relayed through a web app or another
  delegate -- see the caveat below) is honored.

**Almost none of this is testable by calling `process()` directly.** `DelegateCtx`'s secret/context
methods are host-import calls that only exist under `target_family = "wasm"` and stub to
`None`/`false` on every other target (confirmed in `freenet-stdlib`'s source) -- a plain
`cargo test` of `process()` itself would see every secret as permanently absent. So the real
decision logic lives in two plain functions, `handle_provision`/`handle_admit`, which take "what
the secret store currently holds" as an ordinary argument instead of a live `ctx`; those are what
the unit tests exercise (including a cross-check of the signed `Record` against the real
`GateContract::validate_state`), and `process()` itself is a thin, largely-unverified shim between
them and `ctx`.

**Unverified caveat:** the "`origin: None` means a direct, trusted client" reading above follows
from `MessageOrigin`'s own doc comment (a web app's message is wrapped in `WebApp`, a delegate's in
`Delegate`) but the crate's docs never spell out what a direct, non-web-app connection produces.
There is no running freenet-core node in this environment to confirm it against. Treat this
authorization check as a reasonable guess, not a verified security boundary, until it's checked
against a real node.

## Known limitations (v0 / PoC scope)

These are deliberate, documented shortcuts, not oversights -- see the `// ...` comments in each
file for the specific rationale:

- **The watcher doesn't talk to the delegate (or to any live Freenet node) yet.** It still only
  writes `records.json` locally. The delegate can publish straight to a live Gate contract once
  asked, but nothing yet sends it the `AdmitPayment` request over Freenet's client WebSocket API --
  that wiring, plus building/installing the delegate on a real node, is future work.
- **The delegate's origin-based authorization is unverified** (no running freenet-core node
  available to confirm what a direct client connection's `origin` actually is) -- see "Delegate"
  above.
- **The delegate never re-verifies a payment.** It trusts whatever sent it `AdmitPayment`
  completely; today that's only ever meant to be the watcher. A production build would want the
  delegate to be the thing deciding trust (e.g. requiring its own signature from the watcher),
  not origin-checking alone.
- **Pipe-delimited canonical messages** (`gate-format::Record::canonical_message`,
  `room::Message::canonical_message`) are a known field-boundary-ambiguity risk; a real build
  should length-prefix each field instead before this gate holds anything of value.
- **Room's `update_state` can't see related-contract state** (only `validate_state` receives
  `RelatedContracts`), so it merges every well-*signed* candidate message optimistically,
  regardless of membership; `validate_state` is the sole, strict gatekeeper and rejects the whole
  state if any message's author isn't really admitted. A batch mixing a genuine member's message
  with a non-member's is rejected as a whole until resubmitted without the bad one -- a production
  build would want a pending-message queue instead.
- **Single trustee, no revocation, no expiry.** The Gate's admission log only ever grows.

## License

Not yet decided -- treat as all-rights-reserved until a LICENSE file is added.
