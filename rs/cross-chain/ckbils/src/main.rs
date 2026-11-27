use candid::{CandidType, Decode, Encode, Nat, Principal};
use ic_canister_runtime::{IcRuntime, Runtime};
use ic_stable_structures::{
    DefaultMemoryImpl, StableBTreeMap,
    memory_manager::{MemoryId, MemoryManager, VirtualMemory},
};
use icrc_ledger_types::{
    icrc1::{
        account::Account,
        transfer::{TransferArg, TransferError},
    },
    icrc2::transfer_from::{TransferFromArgs, TransferFromError},
};
use serde::Deserialize;
use solana_address::Address;
use solana_signature::Signature;
use solana_transaction::Transaction;
use std::cell::{Cell, RefCell};

mod solana;

#[cfg(target_arch = "wasm32")]
use ic_dummy_getrandom_for_wasm as _;

#[derive(Clone, CandidType, Deserialize)]
struct Config {
    ledger: Principal,
    sol_rpc: Principal,
    key_name: String,
    nonce_account: String,
    min_withdrawal: u64,
}

#[derive(Clone, CandidType, Deserialize)]
struct Deposit {
    owner: Principal,
    amount: u64,
    created_at: u64,
    block: Option<Nat>,
}

#[derive(Clone, CandidType, Deserialize)]
enum Progress {
    Requested,
    Burning { created_at: u64 },
    PreparingPayout,
    Paying { transaction: Vec<u8> },
    Refunding { created_at: u64 },
    Paid { signature: String },
    Refunded { block: Nat },
    Rejected { reason: String },
}

#[derive(Clone, CandidType, Deserialize)]
struct Withdrawal {
    owner: Principal,
    recipient: String,
    amount: u64,
    progress: Progress,
}

type Memory = VirtualMemory<DefaultMemoryImpl>;
type Map = StableBTreeMap<Vec<u8>, Vec<u8>, Memory>;
thread_local! {
    static MEMORY: MemoryManager<DefaultMemoryImpl> =
        MemoryManager::init(DefaultMemoryImpl::default());
    static SETTINGS: RefCell<Map> = open_map(0);
    static DEPOSITS: RefCell<Map> = open_map(1);
    static WITHDRAWALS: RefCell<Map> = open_map(2);
    static DEPOSIT_BUSY: Cell<bool> = const { Cell::new(false) };
    static WITHDRAWAL_BUSY: Cell<bool> = const { Cell::new(false) };
}

fn open_map(number: u8) -> RefCell<Map> {
    RefCell::new(StableBTreeMap::init(
        MEMORY.with(|m| m.get(MemoryId::new(number))),
    ))
}

const CONFIG_KEY: &[u8] = b"config";
const ACTIVE_KEY: &[u8] = b"active";
const COUNTER_KEY: &[u8] = b"counter";
const LAST_NONCE_KEY: &[u8] = b"last_nonce";

fn read<T: for<'de> Deserialize<'de> + CandidType>(
    map: &'static std::thread::LocalKey<RefCell<Map>>,
    key: &[u8],
) -> Option<T> {
    map.with_borrow(|map| map.get(&key.to_vec()))
        .map(|bytes| Decode!(&bytes, T).expect("invalid stored ckBILS record"))
}

fn write<T: CandidType>(map: &'static std::thread::LocalKey<RefCell<Map>>, key: &[u8], value: &T) {
    let bytes = Encode!(value).expect("failed to encode ckBILS record");
    map.with_borrow_mut(|map| map.insert(key.to_vec(), bytes));
}

fn config() -> Config {
    read(&SETTINGS, CONFIG_KEY).expect("ckBILS is not initialized")
}

async fn checked_config() -> Result<Config, String> {
    let config = config();
    let runtime = IcRuntime::new();
    let account: Option<Account> = runtime
        .update_call(config.ledger, "icrc1_minting_account", (), 0)
        .await
        .map_err(|err| err.to_string())?;
    let symbol: String = runtime
        .update_call(config.ledger, "icrc1_symbol", (), 0)
        .await
        .map_err(|err| err.to_string())?;
    let decimals: u8 = runtime
        .update_call(config.ledger, "icrc1_decimals", (), 0)
        .await
        .map_err(|err| err.to_string())?;
    if account != Some(ic_cdk::api::canister_self().into())
        || symbol != "ckBILS"
        || decimals != solana::DECIMALS
    {
        return Err("The configured ledger is not the ckBILS ledger of this bridge".into());
    }
    Ok(config)
}

#[ic_cdk::init]
fn init(config: Config) {
    assert_ne!(config.ledger, Principal::anonymous());
    assert_ne!(config.sol_rpc, Principal::anonymous());
    assert_ne!(config.ledger, config.sol_rpc);
    assert!(!config.key_name.is_empty());
    assert!(config.nonce_account.parse::<Address>().is_ok());
    assert!(config.min_withdrawal > 0);
    write(&SETTINGS, CONFIG_KEY, &config);
}

fn caller() -> Result<Principal, String> {
    let caller = ic_cdk::api::msg_caller();
    if caller == Principal::anonymous() {
        return Err("Sign in with an ICP account".into());
    }
    Ok(caller)
}

// Entry points that contact Solana or the ledger are restricted to controllers
// until a caller fee policy is configured. User accounts remain independently owned.
fn operator() -> Result<(), String> {
    if !ic_cdk::api::is_controller(&ic_cdk::api::msg_caller()) {
        return Err("Only a bridge controller can process requests".into());
    }
    Ok(())
}

#[derive(CandidType)]
struct DepositInstructions {
    wallet: String,
    token_account: String,
    mint: String,
    memo: String,
}

#[ic_cdk::update]
async fn deposit_instructions(owner: Principal) -> Result<DepositInstructions, String> {
    operator()?;
    if owner == Principal::anonymous() {
        return Err("Invalid ICP recipient".into());
    }
    let wallet = solana::wallet(&config()).await?;
    Ok(DepositInstructions {
        wallet: wallet.to_string(),
        token_account: solana::token_account(&wallet).to_string(),
        mint: solana::MINT.to_string(),
        memo: solana::deposit_memo(owner),
    })
}

async fn mint(
    config: &Config,
    owner: Principal,
    amount: u64,
    created_at: u64,
    memo: Vec<u8>,
) -> Result<Nat, String> {
    let args = TransferArg {
        from_subaccount: None,
        to: Account::from(owner),
        fee: None,
        created_at_time: Some(created_at),
        memo: Some(memo.into()),
        amount: Nat::from(amount),
    };
    let result: Result<Nat, TransferError> = IcRuntime::new()
        .update_call(config.ledger, "icrc1_transfer", (args,), 0)
        .await
        .map_err(|err| err.to_string())?;
    interpret_mint(result)
}

fn interpret_mint(result: Result<Nat, TransferError>) -> Result<Nat, String> {
    match result {
        Ok(block)
        | Err(TransferError::Duplicate {
            duplicate_of: block,
        }) => Ok(block),
        Err(err) => Err(format!("ckBILS ledger mint: {err:?}")),
    }
}

#[ic_cdk::update]
async fn credit_deposit(signature: String, owner: Principal) -> Result<Nat, String> {
    operator()?;
    credit_deposit_with(&CanisterBridge, signature, owner).await
}

async fn credit_deposit_with(
    bridge: &impl Bridge,
    signature: String,
    owner: Principal,
) -> Result<Nat, String> {
    if owner == Principal::anonymous() {
        return Err("Invalid ICP recipient".into());
    }
    if DEPOSIT_BUSY.with(|busy| busy.replace(true)) {
        return Err("Another deposit is in progress".into());
    }
    let _lock = scopeguard::guard((), |_| DEPOSIT_BUSY.with(|busy| busy.set(false)));
    let signature: Signature = signature.parse().map_err(|_| "Invalid Solana signature")?;
    let key = signature.as_ref();
    let mut deposit: Deposit = match read(&DEPOSITS, key) {
        Some(record) => record,
        None => {
            let amount = bridge.deposit_amount(signature, owner).await?;
            let record = Deposit {
                owner,
                amount,
                created_at: bridge.time(),
                block: None,
            };
            write(&DEPOSITS, key, &record);
            record
        }
    };
    if deposit.owner != owner {
        return Err("The deposit belongs to another ICP account".into());
    }
    if let Some(block) = deposit.block {
        return Ok(block);
    }
    let mut memo = vec![0];
    memo.extend_from_slice(&key[..31]);
    let block = bridge
        .mint(owner, deposit.amount, deposit.created_at, memo)
        .await?;
    deposit.block = Some(block.clone());
    write(&DEPOSITS, key, &deposit);
    Ok(block)
}

#[ic_cdk::update]
fn request_withdrawal(recipient: String, amount: u64) -> Result<u64, String> {
    let owner = caller()?;
    enqueue_withdrawal(owner, recipient, amount, config().min_withdrawal)
}

fn enqueue_withdrawal(
    owner: Principal,
    recipient: String,
    amount: u64,
    minimum: u64,
) -> Result<u64, String> {
    let address: Address = recipient.parse().map_err(|_| "Invalid Solana wallet")?;
    if !address.is_on_curve() || address == Address::default() || amount < minimum {
        return Err("Invalid Solana wallet or withdrawal amount".into());
    }
    let id = read::<u64>(&SETTINGS, COUNTER_KEY)
        .unwrap_or_default()
        .checked_add(1)
        .ok_or("Withdrawal ID exhausted")?;
    let request = Withdrawal {
        owner,
        recipient,
        amount,
        progress: Progress::Requested,
    };
    write(&SETTINGS, COUNTER_KEY, &id);
    write(&WITHDRAWALS, &id.to_be_bytes(), &request);
    Ok(id)
}

#[ic_cdk::query]
fn withdrawal_status(id: u64) -> Option<Withdrawal> {
    read(&WITHDRAWALS, &id.to_be_bytes())
}

async fn burn(
    config: &Config,
    id: u64,
    request: &Withdrawal,
    created_at: u64,
) -> Result<Result<(), String>, String> {
    let args = TransferFromArgs {
        spender_subaccount: None,
        from: request.owner.into(),
        to: ic_cdk::api::canister_self().into(),
        fee: None,
        created_at_time: Some(created_at),
        memo: Some(id.to_be_bytes().to_vec().into()),
        amount: Nat::from(request.amount),
    };
    let result: Result<Nat, TransferFromError> = IcRuntime::new()
        .update_call(config.ledger, "icrc2_transfer_from", (args,), 0)
        .await
        .map_err(|err| err.to_string())?;
    interpret_burn(result)
}

fn interpret_burn(result: Result<Nat, TransferFromError>) -> Result<Result<(), String>, String> {
    match result {
        Ok(_) | Err(TransferFromError::Duplicate { .. }) => Ok(Ok(())),
        Err(
            err @ (TransferFromError::InsufficientFunds { .. }
            | TransferFromError::InsufficientAllowance { .. }
            | TransferFromError::BadBurn { .. }
            | TransferFromError::BadFee { .. }),
        ) => Ok(Err(format!("ckBILS ledger burn: {err:?}"))),
        Err(err) => Err(format!("ckBILS ledger burn: {err:?}")),
    }
}

#[ic_cdk::update]
async fn advance_withdrawal(id: u64) -> Result<Progress, String> {
    operator()?;
    advance_withdrawal_with(&CanisterBridge, id).await
}

async fn advance_withdrawal_with(bridge: &impl Bridge, id: u64) -> Result<Progress, String> {
    if WITHDRAWAL_BUSY.with(|busy| busy.replace(true)) {
        return Err("A withdrawal is being processed".into());
    }
    let _lock = scopeguard::guard((), |_| WITHDRAWAL_BUSY.with(|busy| busy.set(false)));
    let key = id.to_be_bytes();
    let mut request: Withdrawal = read(&WITHDRAWALS, &key).ok_or("Unknown withdrawal")?;
    request.progress = match &request.progress {
        Progress::Requested => {
            let custody = bridge.wallet().await?;
            let recipient: Address = request.recipient.parse().map_err(|_| "Invalid recipient")?;
            if recipient == custody || recipient == solana::token_account(&custody) {
                Progress::Rejected {
                    reason: "The destination cannot be the bridge".into(),
                }
            } else {
                if read::<u64>(&SETTINGS, ACTIVE_KEY).is_some() {
                    return Err("Another withdrawal is being settled".into());
                }
                write(&SETTINGS, ACTIVE_KEY, &id);
                Progress::Burning {
                    created_at: bridge.time(),
                }
            }
        }
        Progress::Burning { created_at } => match bridge.burn(id, &request, *created_at).await? {
            Ok(()) => Progress::PreparingPayout,
            Err(reason) => Progress::Rejected { reason },
        },
        Progress::PreparingPayout => {
            let custody = bridge.wallet().await?;
            let recipient = request.recipient.parse().map_err(|_| "Invalid recipient")?;
            let previous_nonce: Option<Vec<u8>> = read(&SETTINGS, LAST_NONCE_KEY);
            let tx = bridge
                .sign_payout(
                    custody,
                    recipient,
                    request.amount,
                    previous_nonce.as_deref(),
                )
                .await?;
            Progress::Paying {
                transaction: bincode::serialize(&tx).map_err(|err| err.to_string())?,
            }
        }
        Progress::Paying { transaction } => {
            let tx: Transaction =
                bincode::deserialize(transaction).map_err(|err| err.to_string())?;
            let signature = tx.signatures[0];
            match bridge.payout_succeeded(signature).await? {
                None => {
                    bridge.broadcast(tx).await;
                    return Ok(request.progress);
                }
                Some(succeeded) => {
                    write(
                        &SETTINGS,
                        LAST_NONCE_KEY,
                        &tx.message.recent_blockhash.as_ref().to_vec(),
                    );
                    if succeeded {
                        Progress::Paid {
                            signature: signature.to_string(),
                        }
                    } else {
                        Progress::Refunding {
                            created_at: bridge.time(),
                        }
                    }
                }
            }
        }
        Progress::Refunding { created_at } => {
            let mut memo = vec![1];
            memo.extend_from_slice(&key);
            let block = bridge
                .mint(request.owner, request.amount, *created_at, memo)
                .await?;
            Progress::Refunded { block }
        }
        Progress::Paid { .. } | Progress::Refunded { .. } | Progress::Rejected { .. } => {
            return Ok(request.progress);
        }
    };
    write(&WITHDRAWALS, &key, &request);
    if matches!(
        request.progress,
        Progress::Paid { .. } | Progress::Refunded { .. } | Progress::Rejected { .. }
    ) && read::<u64>(&SETTINGS, ACTIVE_KEY) == Some(id)
    {
        SETTINGS.with_borrow_mut(|map| map.remove(&ACTIVE_KEY.to_vec()));
    }
    Ok(request.progress)
}

trait Bridge {
    fn time(&self) -> u64;
    async fn wallet(&self) -> Result<Address, String>;
    async fn deposit_amount(&self, signature: Signature, owner: Principal) -> Result<u64, String>;
    async fn mint(
        &self,
        owner: Principal,
        amount: u64,
        created_at: u64,
        memo: Vec<u8>,
    ) -> Result<Nat, String>;
    async fn burn(
        &self,
        id: u64,
        request: &Withdrawal,
        created_at: u64,
    ) -> Result<Result<(), String>, String>;
    async fn sign_payout(
        &self,
        custody: Address,
        recipient: Address,
        amount: u64,
        previous_nonce: Option<&[u8]>,
    ) -> Result<Transaction, String>;
    async fn payout_succeeded(&self, signature: Signature) -> Result<Option<bool>, String>;
    async fn broadcast(&self, transaction: Transaction);
}

struct CanisterBridge;

impl Bridge for CanisterBridge {
    fn time(&self) -> u64 {
        ic_cdk::api::time()
    }

    async fn wallet(&self) -> Result<Address, String> {
        solana::wallet(&config()).await
    }

    async fn deposit_amount(&self, signature: Signature, owner: Principal) -> Result<u64, String> {
        let config = config();
        let wallet = solana::wallet(&config).await?;
        let (tx, meta) = solana::finalized(&config, signature)
            .await?
            .ok_or("Deposit transaction is not finalized")?;
        solana::deposit_amount(&tx, &meta, &wallet, &solana::deposit_memo(owner))
    }

    async fn mint(
        &self,
        owner: Principal,
        amount: u64,
        created_at: u64,
        memo: Vec<u8>,
    ) -> Result<Nat, String> {
        mint(&checked_config().await?, owner, amount, created_at, memo).await
    }

    async fn burn(
        &self,
        id: u64,
        request: &Withdrawal,
        created_at: u64,
    ) -> Result<Result<(), String>, String> {
        burn(&checked_config().await?, id, request, created_at).await
    }

    async fn sign_payout(
        &self,
        custody: Address,
        recipient: Address,
        amount: u64,
        previous_nonce: Option<&[u8]>,
    ) -> Result<Transaction, String> {
        solana::sign_payout(&config(), custody, recipient, amount, previous_nonce).await
    }

    async fn payout_succeeded(&self, signature: Signature) -> Result<Option<bool>, String> {
        Ok(solana::finalized(&config(), signature)
            .await?
            .map(|(_, meta)| meta.err.is_none() && meta.status.is_ok()))
    }

    async fn broadcast(&self, transaction: Transaction) {
        solana::broadcast(&config(), transaction).await;
    }
}

#[cfg(test)]
mod tests;

ic_cdk::export_candid!();

fn main() {
    #[cfg(not(target_arch = "wasm32"))]
    print!("{}", __export_service());
}

#[test]
fn candid_interface_matches_canister() {
    assert_eq!(
        __export_service().trim(),
        include_str!("../ckbils-minter.did").trim()
    );
}
