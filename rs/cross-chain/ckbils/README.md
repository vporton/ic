# ckBILS

ckBILS exchanges the public balance of Bits of Gold's BILS on Solana mainnet
for an ICRC ledger token on ICP. Both use six decimal places. A deposit is
credited for the amount the bridge actually received, after any Solana-side
token fee. A payout requires the Solana-side token fee to be zero so that the
recipient receives the full claimed amount.

## Build

```sh
cargo test --locked --manifest-path rs/cross-chain/ckbils/Cargo.toml
cargo build --locked --release --target wasm32-unknown-unknown \
    --manifest-path rs/cross-chain/ckbils/Cargo.toml
```

## Set up the canisters

1. Create a new minter canister and a new
   [ICRC ledger](../../ledger_suite/icrc1/ledger/ledger.did). Initialize the
   ledger with symbol and name `ckBILS`, six decimals, no initial balances,
   ICRC-2 enabled, and the minter's principal as the minting account with no
   subaccount. Use a ledger memo limit of at least 32 bytes. Configure the
   ICRC transfer fee and the ledger's archive options for the deployment.
2. Install the minter with the ledger principal, the SOL RPC canister
   principal, an available chain-key Ed25519 key name, the address of a
   dedicated Solana nonce account, and a minimum withdrawal in base units.
   Set the minimum at or above the ledger's minimum burn amount.
3. As a minter controller, call `deposit_instructions` for an ICP principal.
   This returns the bridge's Solana wallet and its BILS token account. Create
   that token account before accepting deposits. Fund the bridge wallet with
   enough SOL to cover Solana transaction fees and the creation of recipients'
   token accounts. Initialize the dedicated nonce account with the bridge
   wallet as its authority. Fund the minter with cycles to pay for Solana
   lookups and signatures.

## Deposit and withdraw

Deposit processing and withdrawal settlement are operated by a minter
controller. To deposit, ask the controller for the BILS account and the memo
for your ICP principal. Send BILS to that account in a Solana transaction
with the exact memo. The deposit account must exist before the transaction.
Give the controller the Solana transaction signature so they can call
`credit_deposit`. Repeating the call with the same signature returns the
original ledger block when the credit is complete.

To withdraw, approve the minter to spend the amount on the ckBILS ledger
using `icrc2_approve`, then call `request_withdrawal` with your Solana wallet
address and the amount in base units. Give the controller the returned ID.
The controller calls `advance_withdrawal` repeatedly to burn the ckBILS,
prepare and submit the payment, and confirm its result. If Solana confirms
that the payment failed, the same amount of ckBILS is returned. Check
`withdrawal_status` using the ID. One withdrawal can settle at a time.

A controller should retry unsettled ledger operations promptly while the
ledger still recognizes duplicate requests. If the ledger's duplicate window
expires after an ambiguous response, the minter cannot automatically tell
whether the old operation took effect. Resolve the ledger history before
any manual intervention. Preserve the minter's stable records across upgrades
and use a fresh principal when installing a new bridge.

The BILS issuer can freeze accounts, pause transfers, set token fees or a
transfer hook, and move funds held in the bridge's BILS account. These issuer
controls apply to the backing held for ckBILS.
