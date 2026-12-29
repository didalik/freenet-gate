# Quickstart: watch Freenet gate a chat room, live, in about 5 minutes

This walks you through running this repo's two contracts (`contract/` = **Gate**, `room/` =
**Room**) on your own machine, against a real local Freenet node -- not a simulation. By the end
you'll have:

- admitted a real identity to a membership log (the **Gate**),
- watched a **Room** contract accept a message from that identity, and
- watched it **reject** a message from an identity that was never admitted --

all by sending plain WebSocket requests to a node running on your laptop. No Stellar account, no
testnet, no money involved -- this quickstart skips the watcher/delegate pieces that talk to
Stellar and admits an identity directly, so you can see the interesting part (Freenet's own
composition mechanism) first. See the main [README](README.md) for the full picture, including
how a *real* payment ends up admitting someone.

## 0. Install

You need a Rust toolchain (`rustup`) with the `wasm32-unknown-unknown` target, plus Freenet's own
node and dev-tool binaries:

```sh
rustup target add wasm32-unknown-unknown
cargo install freenet fdev
```

`freenet` is the node; `fdev` builds/publishes contracts and delegates to one. Both are real,
officially published crates (`cargo info freenet`), not this repo's own tooling.

Clone this repo and build its demo helper (a tiny CLI that signs the right messages so you don't
have to write Rust to try this out):

```sh
git clone https://github.com/didalik/freenet-gate.git
cd freenet-gate
cargo build --release -p freenet-gate-demo
WORKDIR="$PWD"                      # absolute: every file path below is $WORKDIR/..., so it
DEMO="$WORKDIR/target/release/demo" # keeps working no matter which directory `cd` leaves you in
```

## 1. Start a local node

In a separate terminal (it stays running):

```sh
freenet local
```

**Over SSH:** a plain foreground `freenet local` dies the moment that SSH session closes or
drops -- and a command further down that's mid-request when it does will fail with something like
`WebSocket protocol error: Connection reset without closing handshake`, which has nothing to do
with Freenet itself. Use `tmux`/`screen`, or detach it outright:

```sh
pgrep -fa "freenet local" || (nohup freenet local > freenet-local.log 2>&1 < /dev/null & disown)
```

(the `pgrep` check matters if you've done this before and are coming back to it later -- a second
`freenet local` while the first is still running fails fast with `Database already open. Cannot
acquire lock.`, which is harmless but looks alarming in the log; the first one just keeps running)

Leave it running. It logs `HTTP client API listening on 127.0.0.1:7509` -- that's the client
WebSocket API every command below talks to. The rest of this quickstart runs in your original
terminal. If any command below fails with a connection-reset error, check this node is still
running (`pgrep -fa "freenet local"`) before looking anywhere else.

```sh
NODE="ws://127.0.0.1:7509/v1/contract/command?encodingProtocol=native"
```

## 2. Create the trustee and publish the Gate

The Gate is a public, replicated log: "this Ed25519 key signed a claim that this address is
admitted." Its `Parameters` (fixed at publish time) are the trustee's own public key -- whoever
holds that key controls who gets admitted.

```sh
$DEMO keygen --out "$WORKDIR/trustee-seed.hex"
$DEMO pubkey --seed-file "$WORKDIR/trustee-seed.hex" --out "$WORKDIR/trustee-pubkey.bin"

cd "$WORKDIR/contract"
fdev build --package-type contract
```

`fdev build` prints a line like `compiled contract code hash: G2U4kuwh...`. Copy that value:

```sh
export GATE_CODE_HASH=<paste the code hash here>
```

Now publish it, with an empty admission log (`[]`) as the initial state:

```sh
printf '[]' > /tmp/gate-state.json
fdev publish --code build/freenet/freenet_gate_contract --parameters "$WORKDIR/trustee-pubkey.bin" \
  contract --state /tmp/gate-state.json
```

This prints `Publishing contract <base58 id>`. Copy that id too:

```sh
export GATE_ID=<paste the contract id here>
```

## 3. Publish the Room

Room is permanently wired to one Gate: its `Parameters` are the Gate's own `ContractInstanceId`.
A message in Room is only valid if it's signed by its claimed author **and** that author is
really in the related Gate's live state -- checked fresh, every time, never from a cache.

```sh
$DEMO id-bytes "$GATE_ID" --out "$WORKDIR/gate-id-bytes.bin"

cd "$WORKDIR/room"
fdev build --package-type contract
```

Copy the code hash it prints:

```sh
export ROOM_CODE_HASH=<paste the code hash here>
```

```sh
printf '' > /tmp/room-state.bin   # empty state is valid: no messages yet
fdev publish --code build/freenet/freenet_room_contract --parameters "$WORKDIR/gate-id-bytes.bin" \
  contract --state /tmp/room-state.bin
```

Copy the contract id it prints:

```sh
export ROOM_ID=<paste the contract id here>
```

## 4. The flashy part

Generate two identities -- a soon-to-be member, and someone who's never going to be admitted:

```sh
$DEMO keygen --out "$WORKDIR/member-seed.hex"       # prints its Stellar-style G-address
$DEMO keygen --out "$WORKDIR/outsider-seed.hex"     # ditto
export MEMBER_ADDR=$($DEMO address "$WORKDIR/member-seed.hex")
export OUTSIDER_ADDR=$($DEMO address "$WORKDIR/outsider-seed.hex")
```

Admit the member to the Gate (the trustee signs a claim; this is the step a real deployment would
have a `watcher` do automatically after seeing a real payment -- see the README):

```sh
$DEMO admit --node-ws-url "$NODE" --trustee-seed-file "$WORKDIR/trustee-seed.hex" \
  --gate-code-hash "$GATE_CODE_HASH" --applicant-pk "$MEMBER_ADDR"
```

Now have the member post to Room:

```sh
$DEMO post --node-ws-url "$NODE" --gate-contract-id "$GATE_ID" \
  --room-code-hash "$ROOM_CODE_HASH" --signing-key-file "$WORKDIR/member-seed.hex" \
  --body "hello from a real admitted member"
```

```
room contract id: ...
posting as: GB56FDXZ...
update accepted
```

And have the outsider try the exact same thing:

```sh
$DEMO post --node-ws-url "$NODE" --gate-contract-id "$GATE_ID" \
  --room-code-hash "$ROOM_CODE_HASH" --signing-key-file "$WORKDIR/outsider-seed.hex" \
  --body "let me in too"
```

```
room contract id: ...
posting as: GBM7SKWN...
update rejected: client error: ... reason: invalid outcome state
```

Now look at Room's actual state:

```sh
$DEMO get --node-ws-url "$NODE" "$ROOM_ID"
```

```json
{"messages":[{"author_pk":"GB56FDXZ...","body":"hello from a real admitted member", ...}]}
```

Only the member's message is there. The outsider's message was well-formed and genuinely signed
by a real key -- it just wasn't *that* key, according to the Gate -- and the node rejected the
whole update rather than silently dropping half of it.

## What just happened, under the hood

Nothing above was this repo's logic running locally and pretending -- it all ran as real WASM
inside the `freenet local` node you started in step 1, which is the same binary used in Freenet's
real network. Specifically:

1. **A contract can't reach out to check anything.** Both `Gate` and `Room`'s code is
   deterministic WASM with no I/O -- no network, no filesystem, no clock. That's a deliberate
   Freenet design constraint (replicated state has to produce the same result everywhere), and
   it's *why* this project exists: something off-network (normally the `watcher`, skipped here)
   has to do the actual payment check, then hand the contract a *signature* it can verify on its
   own.
2. **Room's `validate_state` didn't have the Gate's state cached.** On your very first `post`,
   Room returned `RequestRelated([gate_id])` instead of a yes/no -- "I can't decide without
   seeing that contract's state." *The node* is what then fetched the Gate's real, live state and
   handed it back to `validate_state` to finish the check. You can watch the exact mechanism in
   `room/src/lib.rs`'s `validate_state`.
3. **Rejection is all-or-nothing.** Freenet's contract model doesn't let a contract "partially"
   accept an update -- `validate_state` returns Valid or Invalid for the *whole* resulting state.
   That's why the outsider's message didn't get silently merged and then hidden; the update
   simply never happened.

This is the Freenet whitepaper's own worked example (S4.2, "signed log," and S6.3's "a contract
that publishes authoritative information can require its writers to hold reputation tokens issued
by another contract") -- running for real, not as a slide.

## Going further

- The full `README.md` explains the **watcher** (polls Stellar Horizon for real payments) and
  **delegate** (holds the trustee's key inside Freenet itself and signs/publishes automatically)
  pieces this quickstart skipped, plus exactly what's been verified live vs. what's still a known
  PoC-scope limitation.
- `demo/src/main.rs` is short and worth reading if you want to see the raw `ClientRequest`/
  `ContractKey` calls this quickstart's commands wrap.
- Try breaking it: tamper with a message's `body` after signing (the signature check fails),
  or admit the outsider too and re-run their `post` (it should now succeed).
