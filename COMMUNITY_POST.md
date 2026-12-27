# Community post drafts

Two drafts, for the two real venues found for this (no dedicated "show and tell" category exists
on either): a longer post for **GitHub Discussions** on `freenet/freenet-core` (the "General"
category looks like the closest fit), and a short teaser for the **Matrix room**
(`#freenet-locutus:matrix.org`). Neither has been posted -- read and edit before sending either.

---

## GitHub Discussions draft

**Title:** A small PoC gating a Room contract with a signed admission log -- try it in ~5 min
(plus a finding on delegate `UpdateContractRequest`)

**Body:**

Hi all -- built a small proof-of-concept on Freenet and wanted to share it here. Partly for
feedback, partly because testing it against a real `freenet local` node surfaced something about
delegate execution I couldn't find documented anywhere, and would like a second opinion on.

**Repo:** https://github.com/didalik/freenet-gate (README + QUICKSTART.md)

### TL;DR, if you just want to see it run

```sh
rustup target add wasm32-unknown-unknown
cargo install freenet fdev
git clone https://github.com/didalik/freenet-gate.git && cd freenet-gate
cargo build --release -p freenet-gate-demo
freenet local &          # a real local node -- no testnet, no money involved
```

Follow [QUICKSTART.md](https://github.com/didalik/freenet-gate/blob/main/QUICKSTART.md) from
there (it's copy-paste commands, ~5 minutes). By the end you'll have:

- admitted a real Ed25519 identity to a membership log (the **Gate** contract),
- watched a **Room** contract accept a message from that identity -- which means the node
  resolved `ValidateResult::RequestRelated` for you, fetching the Gate's live state for real, and
- watched it **reject** a message from an identity that was never admitted, with the whole
  update simply not happening (not a partial merge).

### What it actually is

Freenet contracts can't do I/O by design -- deterministic replicated state means no network, no
clock, nothing external. So anything that needs a real-world fact (here: "did this person pay?")
has to live off-network and hand the contract a *proof* it can check on its own. This is the
whitepaper's own S4.2 "signed log" example, and S6.3's suggestion that "a contract that publishes
authoritative information can require its writers to hold reputation tokens issued by another
contract" -- I wanted to see that pattern actually running end to end, not just read about it.

Pieces:

- **Gate** (`contract/`) -- a signed admission log. An off-network **watcher** polls Stellar
  Horizon for real payments, signs a `Record` admitting the payer, and the Gate's
  `validate_state` checks nothing but that signature -- it never talks to Stellar itself.
- **Room** (`room/`) -- a members-only message board, composing against the Gate via
  `RelatedContracts`/`ValidateResult::RequestRelated` (the stable `ContractInterface` API, not
  the unstable `contract_composition` module).
- **Delegate** (`delegate/`) -- holds the trustee's signing key inside Freenet's own encrypted
  delegate secret store instead of a plaintext file, and signs + publishes admissions on request
  instead of the watcher doing it locally.

Everything above has been run against a real local `freenet local` node (freenet-core 1.0.0), not
mocked -- including both the Room accept/reject cases.

### A finding I'd like a second opinion on

I expected a delegate's `UpdateContractRequest` to just... happen. It doesn't, in one specific
case: when a delegate's `process()` (triggered by a client's `DelegateOp::ApplicationMessages`)
returns `OutboundDelegateMsg::UpdateContractRequest`, the node does **not** apply it
automatically -- it only echoes it back to the calling client inside the `DelegateResponse`.
Reading `freenet-core`'s own source (`contract.rs`) explained why: the auto-apply path in
`handle_delegate_with_contract_requests` is there for *notification-driven* delegate runs
(reacting to a contract-state-change subscription), not client-triggered ones. So a client that
wants the delegate's signed update to actually land has to re-send it itself, as its own
`ContractOp::Update`, using the same key and data the delegate named. (Our watcher does exactly
this now -- see `send_admit_payment` in `watcher/src/main.rs`, and the "Publishing to the
delegate" section of the README for the full story, including how this was actually confirmed
live.)

This might be obvious to people who've built more delegate-heavy apps than I have -- but I
couldn't find it written down anywhere, and the gap between "delegate replies with an update
request" and "the update actually happens" cost real debugging time. Flagging it here in case
it's either (a) worth a doc note somewhere, or (b) I'm missing a cleaner intended pattern for
this case entirely -- genuinely curious which.

### Known limitations (this is a PoC, not production)

- Pipe-delimited canonical messages (a field-boundary-ambiguity risk) -- fine for a demo, not for
  anything holding real value.
- The delegate trusts whatever sends it `AdmitPayment` completely (no re-verification against
  Stellar itself) -- only the watcher is meant to be the one calling it, today.
- Single trustee, no revocation, no expiry.
- Full list with rationale is in the README's "Known limitations" section.

Happy to answer questions about the Gate/Room composition design, and especially curious whether
the `UpdateContractRequest` behavior above matches what others have run into.

---

## Matrix room draft (short teaser)

Built a small Freenet PoC: a signed Stellar-payment admission log (**Gate**) gating a
members-only chat (**Room**) via `RelatedContracts` -- and a 5-minute quickstart to try it live
against your own `freenet local` node, no testnet or money needed:
https://github.com/didalik/freenet-gate/blob/main/QUICKSTART.md

Also ran into something worth a second opinion: a delegate's `UpdateContractRequest` doesn't
auto-apply when the delegate run was triggered by a client's `ApplicationMessages` call
(confirmed against freenet-core's own source) -- the client has to re-send it itself as its own
`ContractOp::Update`. Longer writeup in the GitHub Discussion: <link once posted>. Feedback
welcome, especially from anyone who's hit the same thing.
