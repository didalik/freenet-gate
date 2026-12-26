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
  helpers both contracts (and the watcher) use, so Room depends on Gate's *data format*, not on
  Gate's own crate -- the ordinary dependency pattern a real multi-contract Freenet app would use.

## Layout

```
freenet-gate/
├── Cargo.toml          workspace root
├── gate-format/        shared Record type, canonical encoding, Ed25519 verify/sign helpers
├── contract/           the Gate contract (signed admission log)
├── room/               the Room contract (gated message board, composes against Gate)
└── watcher/            off-network binary: polls Horizon, signs admission Records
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
cargo test --workspace     # run all unit tests (contracts + watcher + gate-format)
cargo check --workspace    # type-check only, fastest
cargo clippy --workspace --all-targets              # lint

# The two Freenet contracts compile to wasm32; the watcher is a native binary and is excluded here:
cargo build --release --target wasm32-unknown-unknown -p freenet-gate-contract -p freenet-room-contract
```

The built contracts land at:

```
target/wasm32-unknown-unknown/release/freenet_gate_contract.wasm
target/wasm32-unknown-unknown/release/freenet_room_contract.wasm
```

To work on a single crate, pass `-p`, e.g. `cargo test -p freenet-room-contract`.

## Parameters

Both contracts take their composition wiring as `Parameters` (fixed at instantiation, part of the
contract's content-addressed key):

- **Gate**: the trustee's 32-byte raw Ed25519 public key (the key that signs admission `Record`s).
- **Room**: the Gate contract's 32-byte `ContractInstanceId` (`ContractInstanceId::as_bytes()`) --
  a Room is permanently wired to exactly one Gate; gating a different Gate means instantiating a
  different Room.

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

## Known limitations (v0 / PoC scope)

These are deliberate, documented shortcuts, not oversights -- see the `// ...` comments in each
file for the specific rationale:

- **The watcher doesn't publish to a live Freenet node.** Its output (`records.json`) is already
  in the exact format a Gate contract's `update_state` accepts as a `Delta` -- wiring that up to a
  running node over Freenet's client API is future work.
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
