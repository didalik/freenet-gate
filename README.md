# freenet-gate

A proof of concept for using [Freenet](https://freenet.org) contracts as a signed admission log,
gating access to a second ("composing") contract -- without any platform-level tokenomics.
Payment verification itself happens on [Stellar](https://stellar.org); Freenet only stores and checks the
*proof* that it happened.

This is exploratory, not production code. See "Known limitations" below before building on it.

**New here? [QUICKSTART.md](QUICKSTART.md) gets you a real local Freenet node gating a chat room
in about 5 minutes, no Stellar account needed.** The rest of this README is the deeper reference.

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
├── delegate/    Freenet delegate: holds the trustee secret, signs + publishes Records
└── demo/        small CLI (keygen/admit/post/get) QUICKSTART.md uses to drive Gate+Room by hand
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
cargo test --workspace     # run all unit tests (contracts + delegate + watcher + demo + gate-format)
cargo check --workspace    # type-check only, fastest
cargo clippy --workspace --all-targets              # lint

# The Gate/Room contracts and the delegate all compile to wasm32; the watcher and demo are native
# binaries (they need real network I/O, which WASM contracts/delegates cannot do) and are excluded:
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

### Deploying to a real node

`contract/freenet.toml` and `delegate/freenet.toml` are `fdev`'s packaging config (`cargo install
freenet fdev` to get both the node and the dev tool). From each crate's own directory:

```sh
fdev build --package-type contract                      # or --package-type delegate
fdev publish --code build/freenet/<name> --parameters <params-file> contract --state <state-file>
# or:                                                     ... delegate
```

This is the exact recipe used to verify this repo end to end against a real `freenet local` node
(freenet-core 1.0.0) -- see "Publishing to the delegate" under "Watcher" above for what that
confirmed. The Gate's parameters file is the trustee's raw 32-byte Ed25519 public key; the
delegate's parameters file is the published Gate's raw 32-byte `ContractInstanceId`
(`fdev publish`'s own output prints the instance id after publishing a contract).

## Parameters

The Gate/Room contracts and the delegate all take their composition wiring as `Parameters` (fixed
at instantiation, part of the content-addressed key):

- **Gate**: the trustee's 32-byte raw Ed25519 public key (the key that signs admission `Record`s).
- **Room**: the Gate contract's 32-byte `ContractInstanceId` (`ContractInstanceId::as_bytes()`) --
  a Room is permanently wired to exactly one Gate; gating a different Gate means instantiating a
  different Room.
- **Delegate**: also the Gate contract's 32-byte `ContractInstanceId` -- the contract it publishes
  signed `Record`s to.

## Room

Room's whole reason for existing is `validate_state`'s `RelatedContracts` resolution: when a
message's author isn't yet known to be a Gate member, `validate_state` returns
`ValidateResult::RequestRelated(vec![gate])` instead of a verdict, and the *node* is responsible
for fetching the Gate's real live state and re-invoking `validate_state` with it. This has been
run against a real local `freenet local` node (freenet-core 1.0.0), not just unit-tested in
isolation, with both the positive and negative case:

- A real Ed25519 keypair, encoded as a genuine Stellar G-address (`stellar_strkey::ed25519::
  PublicKey`), was admitted to the already-live Gate contract via a normal `ContractOp::Update`
  (append a trustee-signed `Record`, same as the watcher/delegate path would). A Room message
  signed by that same key was then sent to the published Room contract. The node resolved the
  related Gate on its own and the message landed in Room's live state -- confirmed by reading it
  back with `fdev execute get`.
- A second real keypair, with a well-formed Stellar address and a correctly signed message, but
  **never** admitted to the Gate, had its message sent the same way. The node rejected the update
  (`"invalid outcome state"`) and Room's live state, read back again, was unchanged -- still only
  the admitted member's message. This confirms the documented "rejects the whole batch, doesn't
  partially apply it" behavior actually holds on a real node, not just in `validate_state`'s own
  unit tests.

`room/freenet.toml` is `fdev`'s packaging config for this, the same pattern as `contract/` and
`delegate/` (see "Deploying to a real node" under "Build & test").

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

### Publishing to the delegate

Add four more flags and the watcher also sends each newly admitted payment, live, to an
already-registered `GateDelegate` as an `AdmitPayment` request over Freenet's client WebSocket API
(`freenet_stdlib::client_api::regular::WebApi`) -- in addition to, not instead of, the local
`records.json` write above, which stays as the always-on audit trail:

```sh
cargo run -p freenet-gate-watcher -- \
  --collection-account GCOLLECTOR... \
  --trustee-seed-file trustee-seed.hex \
  --node-ws-url ws://127.0.0.1:7509/v1/contract/command?encodingProtocol=native \
  --delegate-code-hash <base58, from `fdev build --package-type delegate`'s reported code hash> \
  --gate-contract-id <base58 ContractInstanceId of the deployed Gate, from `fdev publish ... contract`> \
  --gate-code-hash <base58, from `fdev build --package-type contract`'s reported code hash> \
  --once
```

All four delegate flags must be given together, or not at all; `--gate-code-hash` plus the
trustee's own public key (already loaded from `--trustee-seed-file`) must derive the exact
`--gate-contract-id` given, or the watcher refuses to start (a wrong code hash or the wrong
trustee seed for this Gate is caught at startup, not after wasting a live payment). A delegate
publish failure is logged and the poll continues -- the local write already succeeded, so this is
a best-effort second channel, not a replacement for it.

**This has been run against a real local `freenet local` node (freenet-core 1.0.0), not just
mocked.** Concretely verified, not assumed:

- The client WS URL is `ws://127.0.0.1:7509/v1/contract/command?encodingProtocol=native` on a
  default local node (`freenet local`'s own startup log: "HTTP client API listening on
  127.0.0.1:7509"; the path/query come from `fdev`'s own `--node-url` doc comment). `--node-ws-url`
  still has no hardcoded default in the watcher, since a real deployment's node may bind elsewhere
  (`--ws-api-port`/`--ws-api-address`), but the shape above is confirmed, not guessed.
- `DelegateKey::from_params(delegate_code_hash, params)` -- what the watcher computes locally --
  produces *exactly* the same key `fdev publish ... delegate` registers on the node (bit-for-bit
  compared).
- A live `ProvisionTrustee` then `AdmitPayment` round trip against the registered delegate returned
  exactly `Response::Provisioned` then `Response::Admitted { record }`, and that `record` matched
  what the delegate's own unit tests predict.
- **Important correction found by this live test, now fixed:** the node does *not* itself apply
  the `UpdateContractRequest` a delegate emits in response to a client's `ApplicationMessages`
  call -- it only echoes it back to the calling client as part of the `DelegateResponse`. The
  Gate contract's live state (read back with `fdev execute get`) stayed unchanged even after
  several seconds with the connection held open. Confirmed in `freenet-core` 1.0.0's own source
  (`contract.rs`): a notification-driven delegate run applies `UpdateContractRequest`s itself, but
  a client-`ApplicationMessages`-driven run just returns them to the caller. So `send_admit_payment`
  does a second round trip on the same connection: it re-sends the delegate's returned update as
  its own `ClientRequest::ContractOp(ContractRequest::Update { key, data })`, using the Gate's own
  `ContractKey` (derived from `--gate-code-hash` and the trustee's public key, *not* the delegate's
  parameters). Verified end to end: after this fix, `fdev execute get` on the Gate contract shows
  the signed record in its live state.
- The wire-level send/receive path (bincode framing over the real `WebApi`) is also covered by a
  mock-WebSocket-server test in `watcher/src/main.rs`'s test suite, simulating both round trips.

Getting the delegate registered with a node, and the Gate contract published, are one-time
operator steps this watcher does not perform (`fdev publish --code <wasm> --parameters <params>
delegate` / `... contract --state <state>`); it assumes both are already installed. The Gate
contract's own parameters are the trustee's raw 32-byte Ed25519 public key (see `contract/`'s
header); the delegate's parameters are the Gate's `ContractInstanceId` bytes.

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
outside Freenet, so something off-network still has to poll Horizon. The watcher keeps polling
Horizon exactly as it does on its own, but can additionally send this delegate an `AdmitPayment`
request (as a Freenet client `ApplicationMessage`, over the client WebSocket API) and let the
delegate do the signing and publishing instead -- see "Publishing to the delegate" under
"Watcher" above. That send-side wiring has been run against a real local `freenet local` node and
does successfully get the signed record into the Gate contract's live state.

Two requests, both JSON-encoded `ApplicationMessage` payloads (see `delegate/src/lib.rs::Request`):

- `ProvisionTrustee { seed_hex }` -- one-time bootstrap. Refused if a secret is already stored:
  this delegate never overwrites a live signing key: a new key means a new delegate instance.
- `AdmitPayment { applicant_pk, stellar_tx_hash, amount, timestamp }` -- signs and publishes.
  Trusts the caller's claim that the payment is real (the watcher already verified it against
  Horizon); this delegate does not re-verify it, which is why only a request with `origin: None`
  (confirmed, not just inferred, to mean "came directly from my own local client," not relayed
  through a web app or another delegate -- see below) is honored.

**Almost none of this is testable by calling `process()` directly.** `DelegateCtx`'s secret/context
methods are host-import calls that only exist under `target_family = "wasm"` and stub to
`None`/`false` on every other target (confirmed in `freenet-stdlib`'s source) -- a plain
`cargo test` of `process()` itself would see every secret as permanently absent. So the real
decision logic lives in two plain functions, `handle_provision`/`handle_admit`, which take "what
the secret store currently holds" as an ordinary argument instead of a live `ctx`; those are what
the unit tests exercise (including a cross-check of the signed `Record` against the real
`GateContract::validate_state`), and `process()` itself is a thin shim between them and `ctx` --
not covered by `cargo test` for the reason above, but exercised live (`ProvisionTrustee` then
`AdmitPayment`, both via the real compiled WASM on a real local node) in the testing described
under "Publishing to the delegate" above.

**"`origin: None` means a direct, trusted client" -- confirmed against a real node, not a guess.**
`MessageOrigin`'s own doc comment only establishes that a web app's message is wrapped in `WebApp`
and a delegate's in `Delegate`, leaving `None` as the only reading for neither case; a live test
against a local `freenet local` node confirmed it directly: a raw `WebApi` client's
`ProvisionTrustee`/`AdmitPayment` requests were both accepted (not met with the "untrusted origin"
reply `process()` returns otherwise), which is only possible if such a connection really does
produce `origin: None` on the delegate side.

## Known limitations (v0 / PoC scope)

These are deliberate, documented shortcuts, not oversights -- see the `// ...` comments in each
file for the specific rationale:

- **The watcher does not register the delegate or publish the Gate contract itself.** Both are
  one-time operator steps (`fdev publish ... delegate` / `... contract`) this watcher assumes are
  already done; see "Publishing to the delegate" under "Watcher" above for the verified recipe.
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
