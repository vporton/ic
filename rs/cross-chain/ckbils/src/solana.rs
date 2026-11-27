use ic_canister_runtime::IcRuntime;
use ic_cdk_management_canister::{
    SchnorrAlgorithm, SchnorrKeyId, SchnorrPublicKeyArgs, SignWithSchnorrArgs, schnorr_public_key,
    sign_with_schnorr,
};
use sol_rpc_client::SolRpcClient;
use sol_rpc_types::{
    CommitmentLevel, ConsensusStrategy, GetAccountInfoEncoding, GetTransactionEncoding,
    MultiRpcResult, RpcSources, SolanaCluster,
};
use solana_address::Address;
use solana_message::{AccountMeta, Instruction, Message};
use solana_nonce::{state::State, versions::Versions};
use solana_sdk_ids::system_program;
use solana_signature::Signature;
use solana_transaction::{Transaction, versioned::VersionedTransaction};
use solana_transaction_status_client_types::{
    UiTransactionStatusMeta, UiTransactionTokenBalance, option_serializer::OptionSerializer,
};

use crate::Config;

pub const MINT: Address = Address::from_str_const("CDxFUPSRK4dC68jWV7SCPezU1vNYXz87Y6fjhhRvsuhd");
pub const DECIMALS: u8 = 6;
const ATA_PROGRAM: Address =
    Address::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const MEMO_PROGRAM: Address =
    Address::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");
const RPC_CYCLES: u128 = 50_000_000_000;
const TOKEN_PROGRAM: Address =
    Address::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");

fn payout_transfer(custody: Address, recipient_ata: Address, amount: u64) -> Instruction {
    // Token-2022 TransferFeeExtension (26), TransferCheckedWithFee (1).
    // The reference SDK brings in browser-only imports, so compare wire
    // encodings in a host test and keep that SDK out of the canister build.
    let mut data = vec![26, 1];
    data.extend_from_slice(&amount.to_le_bytes());
    data.push(DECIMALS);
    data.extend_from_slice(&0u64.to_le_bytes());
    Instruction {
        program_id: TOKEN_PROGRAM,
        accounts: vec![
            AccountMeta::new(token_account(&custody), false),
            AccountMeta::new_readonly(MINT, false),
            AccountMeta::new(recipient_ata, false),
            AccountMeta::new_readonly(custody, true),
        ],
        data,
    }
}

pub fn token_account(wallet: &Address) -> Address {
    Address::find_program_address(
        &[wallet.as_ref(), TOKEN_PROGRAM.as_ref(), MINT.as_ref()],
        &ATA_PROGRAM,
    )
    .0
}

pub fn deposit_memo(owner: candid::Principal) -> String {
    format!("ckBILS:{}:{owner}", ic_cdk::api::canister_self())
}

fn rpc(config: &Config) -> SolRpcClient<IcRuntime> {
    SolRpcClient::builder(IcRuntime::new(), config.sol_rpc)
        .with_rpc_sources(RpcSources::Default(SolanaCluster::Mainnet))
        .with_consensus_strategy(ConsensusStrategy::Threshold {
            min: 3,
            total: Some(4),
        })
        .build()
}

fn key_id(config: &Config) -> SchnorrKeyId {
    SchnorrKeyId {
        algorithm: SchnorrAlgorithm::Ed25519,
        name: config.key_name.clone(),
    }
}

fn path() -> Vec<Vec<u8>> {
    vec![b"ckBILS/v1".to_vec()]
}

pub async fn wallet(config: &Config) -> Result<Address, String> {
    let response = schnorr_public_key(&SchnorrPublicKeyArgs {
        canister_id: None,
        derivation_path: path(),
        key_id: key_id(config),
    })
    .await
    .map_err(|err| err.to_string())?;
    let bytes: [u8; 32] = response
        .public_key
        .try_into()
        .map_err(|_| "Invalid public key length")?;
    Ok(bytes.into())
}

pub async fn finalized(
    config: &Config,
    signature: Signature,
) -> Result<Option<(VersionedTransaction, UiTransactionStatusMeta)>, String> {
    let result = rpc(config)
        .get_transaction(signature)
        .with_encoding(GetTransactionEncoding::Base64)
        .with_commitment(CommitmentLevel::Finalized)
        .with_max_supported_transaction_version(0)
        .with_cycles(RPC_CYCLES)
        .try_send()
        .await
        .map_err(|err| err.to_string())?;
    match result {
        MultiRpcResult::Consistent(Ok(Some(response))) => {
            let tx = response
                .transaction
                .transaction
                .decode()
                .ok_or("Invalid Solana transaction")?;
            if tx.signatures.first() != Some(&signature)
                || tx.verify_with_results().first() != Some(&true)
            {
                return Err("Solana transaction signature mismatch".into());
            }
            let meta = response
                .transaction
                .meta
                .ok_or("Missing transaction outcome")?;
            if meta.err.is_some() != meta.status.is_err() {
                return Err("Solana reported conflicting transaction outcomes".into());
            }
            Ok(Some((tx, meta)))
        }
        MultiRpcResult::Consistent(Ok(None)) => Ok(None),
        _ => Err("Solana RPC providers could not confirm the transaction".into()),
    }
}

fn amount(balance: &UiTransactionTokenBalance, custody: &Address) -> Result<u64, String> {
    if balance.mint != MINT.to_string()
        || balance.program_id.as_ref() != OptionSerializer::Some(&TOKEN_PROGRAM.to_string())
        || balance.owner.as_ref() != OptionSerializer::Some(&custody.to_string())
        || balance.ui_token_amount.decimals != DECIMALS
    {
        return Err("Unexpected BILS account metadata".into());
    }
    balance
        .ui_token_amount
        .amount
        .parse()
        .map_err(|_| "Invalid BILS amount".into())
}

pub fn deposit_amount(
    tx: &VersionedTransaction,
    meta: &UiTransactionStatusMeta,
    custody: &Address,
    memo: &str,
) -> Result<u64, String> {
    if meta.err.is_some() || meta.status.is_err() {
        return Err("The deposit transaction failed".into());
    }
    let keys = tx.message.static_account_keys();
    let mut memos = tx
        .message
        .instructions()
        .iter()
        .filter(|ix| keys.get(usize::from(ix.program_id_index)) == Some(&MEMO_PROGRAM));
    if !memos.next().is_some_and(|ix| ix.data == memo.as_bytes()) || memos.next().is_some() {
        return Err("Expected one deposit memo addressed to this ICP account".into());
    }
    let account = token_account(custody);
    let index = keys
        .iter()
        .position(|key| key == &account)
        .ok_or("BILS deposit account missing")?;
    let get_amount = |balances: &OptionSerializer<Vec<UiTransactionTokenBalance>>| {
        let OptionSerializer::Some(balances) = balances else {
            return Err("Missing transaction balances".to_string());
        };
        let mut matches = balances
            .iter()
            .filter(|balance| usize::from(balance.account_index) == index);
        let entry = matches
            .next()
            .ok_or("Missing BILS balance for the deposit account")?;
        if matches.next().is_some() {
            return Err("Duplicate BILS balance".into());
        }
        amount(entry, custody)
    };
    let before = get_amount(&meta.pre_token_balances)?;
    let after = get_amount(&meta.post_token_balances)?;
    after
        .checked_sub(before)
        .filter(|value| *value > 0)
        .ok_or_else(|| "The bridge did not receive BILS".into())
}

pub async fn sign_payout(
    config: &Config,
    custody: Address,
    recipient: Address,
    amount: u64,
    previous_nonce: Option<&[u8]>,
) -> Result<Transaction, String> {
    let nonce_account: Address = config
        .nonce_account
        .parse()
        .map_err(|_| "Invalid nonce account")?;
    let result = rpc(config)
        .get_account_info(nonce_account)
        .with_encoding(GetAccountInfoEncoding::Base64)
        .with_commitment(CommitmentLevel::Finalized)
        .with_cycles(RPC_CYCLES)
        .try_send()
        .await
        .map_err(|err| err.to_string())?;
    let MultiRpcResult::Consistent(Ok(Some(account))) = result else {
        return Err("Solana RPC providers could not confirm the nonce account".into());
    };
    if account.executable || account.owner != system_program::ID.to_string() {
        return Err("Invalid nonce account owner".into());
    }
    let data = account.data.decode().ok_or("Invalid nonce account data")?;
    let Versions::Current(state) =
        bincode::deserialize(&data).map_err(|_| "Invalid nonce account")?
    else {
        return Err("Legacy nonce account".into());
    };
    let State::Initialized(nonce) = *state else {
        return Err("Uninitialized nonce account".into());
    };
    if nonce.authority != custody {
        return Err("The bridge does not control the nonce account".into());
    }
    if previous_nonce == Some(nonce.blockhash().as_ref()) {
        return Err("The last payout's nonce is still visible on Solana".into());
    }
    let recipient_ata = token_account(&recipient);
    let create = Instruction {
        program_id: ATA_PROGRAM,
        accounts: vec![
            AccountMeta::new(custody, true),
            AccountMeta::new(recipient_ata, false),
            AccountMeta::new_readonly(recipient, false),
            AccountMeta::new_readonly(MINT, false),
            AccountMeta::new_readonly(system_program::ID, false),
            AccountMeta::new_readonly(TOKEN_PROGRAM, false),
        ],
        data: vec![1], // CreateIdempotent.
    };
    let transfer = payout_transfer(custody, recipient_ata, amount);
    let instructions = [
        solana_system_interface::instruction::advance_nonce_account(&nonce_account, &custody),
        create,
        transfer,
    ];
    let mut tx = Transaction::new_unsigned(Message::new_with_blockhash(
        &instructions,
        Some(&custody),
        &nonce.blockhash(),
    ));
    let signed = sign_with_schnorr(&SignWithSchnorrArgs {
        message: tx.message_data(),
        derivation_path: path(),
        key_id: key_id(config),
        aux: None,
    })
    .await
    .map_err(|err| err.to_string())?;
    let signature: [u8; 64] = signed
        .signature
        .try_into()
        .map_err(|_| "Invalid threshold signature length")?;
    tx.signatures = vec![signature.into()];
    tx.verify().map_err(|_| "Invalid threshold signature")?;
    Ok(tx)
}

pub async fn broadcast(config: &Config, tx: Transaction) {
    // Resubmissions use the same signed bytes and nonce.
    let _ = rpc(config)
        .send_transaction(tx)
        .with_skip_preflight(true)
        .with_cycles(RPC_CYCLES)
        .try_send()
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use spl_token_2022_interface::extension::transfer_fee::instruction::transfer_checked_with_fee;

    #[test]
    fn payout_matches_the_token_2022_checked_zero_fee_instruction() {
        let custody = Address::new_from_array([1; 32]);
        let recipient = token_account(&Address::new_from_array([2; 32]));
        let expected = transfer_checked_with_fee(
            &spl_token_2022_interface::ID,
            &token_account(&custody),
            &MINT,
            &recipient,
            &custody,
            &[],
            1000,
            DECIMALS,
            0,
        )
        .unwrap();
        assert_eq!(payout_transfer(custody, recipient, 1000), expected);
    }

    #[test]
    fn credits_only_the_net_bils_received_by_the_bridge() {
        let custody = Address::new_from_array([1; 32]);
        let account = token_account(&custody);
        let memo = "ckBILS:bridge:recipient";
        let message = Message::new(
            &[Instruction::new_with_bytes(
                MEMO_PROGRAM,
                memo.as_bytes(),
                vec![AccountMeta::new(account, false)],
            )],
            Some(&custody),
        );
        let index = message
            .account_keys
            .iter()
            .position(|key| *key == account)
            .unwrap();
        let tx: VersionedTransaction = Transaction::new_unsigned(message).into();
        let balance = |amount: &str, mint: Address| {
            json!({
                "accountIndex": index,
                "mint": mint.to_string(),
                "owner": custody.to_string(),
                "programId": TOKEN_PROGRAM.to_string(),
                "uiTokenAmount": {"uiAmount": null, "amount": amount, "decimals": 6, "uiAmountString": ""}
            })
        };
        let meta = |after: &str, mint: Address| {
            serde_json::from_value::<UiTransactionStatusMeta>(json!({
                "err": null, "status": {"Ok": null}, "fee": 5000, "preBalances": [], "postBalances": [],
                "preTokenBalances": [balance("100", MINT)],
                "postTokenBalances": [balance(after, mint)]
            })).unwrap()
        };
        assert_eq!(
            deposit_amount(&tx, &meta("255", MINT), &custody, memo),
            Ok(155)
        );
        assert!(deposit_amount(&tx, &meta("255", MINT), &custody, "other recipient").is_err());
        assert!(deposit_amount(&tx, &meta("255", Address::default()), &custody, memo).is_err());
        assert!(deposit_amount(&tx, &meta("100", MINT), &custody, memo).is_err());
        assert!(deposit_amount(&tx, &meta("99", MINT), &custody, memo).is_err());

        let mut missing = meta("255", MINT);
        missing.pre_token_balances = OptionSerializer::None;
        assert!(deposit_amount(&tx, &missing, &custody, memo).is_err());

        let mut duplicate = meta("255", MINT);
        let OptionSerializer::Some(balances) = &mut duplicate.post_token_balances else {
            panic!("test transaction must contain balances");
        };
        balances.push(balances[0].clone());
        assert!(deposit_amount(&tx, &duplicate, &custody, memo).is_err());

        let mut wrong_program = meta("255", MINT);
        let OptionSerializer::Some(balances) = &mut wrong_program.post_token_balances else {
            panic!("test transaction must contain balances");
        };
        balances[0].program_id = OptionSerializer::Some(system_program::ID.to_string());
        assert!(deposit_amount(&tx, &wrong_program, &custody, memo).is_err());
    }
}
