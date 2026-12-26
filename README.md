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
  whitepaper S4.2 "Signed log" worked example). An off-network watcher (not part of this repo)
  would verify a Stellar payment against Horizon and sign a `Record` admitting the payer; this
  contract only ever checks that signature, never talking to Stellar itself (contract execution
  has no I/O).
- **Room contract** (`room/`) -- a members-only message board that composes against the Gate via
  Freenet's `RelatedContracts`/`ValidateResult::RequestRelated` mechanism (the stable
  `ContractInterface` API, not the unstable `contract_composition` module). A message is valid
  only if it is signed by its claimed author *and* that author is currently admitted by the
  related Gate -- checked fresh against the Gate's real state every time, never from a cache.
- **`gate-format`** -- a small shared crate holding the wire format (`Record`) and verification
  helpers both contracts use, so Room depends on Gate's *data format*, not on Gate's own crate --
  the ordinary dependency pattern a real multi-contract Freenet app would use.

## Layout

```
freenet-gate/
├── Cargo.toml          workspace root
├── gate-format/        shared Record type, canonical encoding, Ed25519 verify helpers
├── contract/           the Gate contract (signed admission log)
└── room/               the Room contract (gated message board, composes against Gate)
```

## Setup

You need a Rust toolchain with the `wasm32-unknown-unknown` target (Freenet contracts compile to
WASM):

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
rustup target add wasm32-unknown-unknown
```

No Freenet node, `fdev`, or network access is needed to build or test this repo -- everything
here is unit-tested in isolation against the `freenet-stdlib` contract ABI.

## Build & test

From the workspace root (`freenet-gate/`):

```sh
cargo test --workspace                                            # run all unit tests
cargo check --workspace                                           # type-check only, fastest
cargo build --release --target wasm32-unknown-unknown --workspace # the actual .wasm contracts
cargo clippy --workspace --all-targets                            # lint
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

## Known limitations (v0 / PoC scope)

These are deliberate, documented shortcuts, not oversights -- see the `// ...` comments in each
file for the specific rationale:

- **No watcher.** Nothing in this repo talks to Stellar. A real deployment needs an off-network
  process that verifies payments against Horizon and signs `Record`s with the trustee key.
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
