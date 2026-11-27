use super::*;
use solana_hash::Hash;
use solana_message::Message;
use std::{
    collections::VecDeque,
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
};

#[derive(Debug, PartialEq, Eq)]
struct Mint {
    owner: Principal,
    amount: u64,
    time: u64,
    memo: Vec<u8>,
}

struct Network {
    time: Cell<u64>,
    deposit_reads: Cell<usize>,
    deposit_results: RefCell<VecDeque<Result<u64, String>>>,
    mint_results: RefCell<VecDeque<Result<Nat, String>>>,
    mints: RefCell<Vec<Mint>>,
    burn_results: RefCell<VecDeque<Result<Nat, TransferFromError>>>,
    burns: RefCell<Vec<(u64, Principal, u64, u64)>>,
    payout_results: RefCell<VecDeque<Result<Option<bool>, String>>>,
    signed: RefCell<Vec<Transaction>>,
    sent: RefCell<Vec<Transaction>>,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            time: Cell::new(100),
            deposit_reads: Cell::default(),
            deposit_results: RefCell::default(),
            mint_results: RefCell::default(),
            mints: RefCell::default(),
            burn_results: RefCell::default(),
            burns: RefCell::default(),
            payout_results: RefCell::default(),
            signed: RefCell::default(),
            sent: RefCell::default(),
        }
    }
}

impl Bridge for Network {
    fn time(&self) -> u64 {
        self.time.get()
    }

    async fn wallet(&self) -> Result<Address, String> {
        Ok(custody())
    }

    async fn deposit_amount(&self, _: Signature, _: Principal) -> Result<u64, String> {
        self.deposit_reads.set(self.deposit_reads.get() + 1);
        self.deposit_results
            .borrow_mut()
            .pop_front()
            .expect("unexpected deposit lookup")
    }

    async fn mint(
        &self,
        owner: Principal,
        amount: u64,
        time: u64,
        memo: Vec<u8>,
    ) -> Result<Nat, String> {
        self.mints.borrow_mut().push(Mint {
            owner,
            amount,
            time,
            memo,
        });
        self.mint_results
            .borrow_mut()
            .pop_front()
            .expect("unexpected mint")
    }

    async fn burn(
        &self,
        id: u64,
        request: &Withdrawal,
        time: u64,
    ) -> Result<Result<(), String>, String> {
        self.burns
            .borrow_mut()
            .push((id, request.owner, request.amount, time));
        interpret_burn(
            self.burn_results
                .borrow_mut()
                .pop_front()
                .expect("unexpected burn"),
        )
    }

    async fn sign_payout(
        &self,
        custody: Address,
        _: Address,
        _: u64,
        _: Option<&[u8]>,
    ) -> Result<Transaction, String> {
        let nonce = Hash::new_from_array([7; 32]);
        let mut transaction =
            Transaction::new_unsigned(Message::new_with_blockhash(&[], Some(&custody), &nonce));
        transaction.signatures = vec![Signature::from([9; 64])];
        self.signed.borrow_mut().push(transaction.clone());
        Ok(transaction)
    }

    async fn payout_succeeded(&self, signature: Signature) -> Result<Option<bool>, String> {
        assert_eq!(signature, self.signed.borrow()[0].signatures[0]);
        self.payout_results
            .borrow_mut()
            .pop_front()
            .expect("unexpected finality check")
    }

    async fn broadcast(&self, transaction: Transaction) {
        self.sent.borrow_mut().push(transaction);
    }
}

fn run<T>(work: impl Future<Output = T>) -> T {
    let mut work = pin!(work);
    match work.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("the test network should resolve calls immediately"),
    }
}

fn custody() -> Address {
    Address::new_from_array([1; 32])
}

fn recipient() -> String {
    (2..=u8::MAX)
        .map(|byte| Address::new_from_array([byte; 32]))
        .find(Address::is_on_curve)
        .unwrap()
        .to_string()
}

const OWNER: Principal = Principal::from_slice(&[1]);
const OTHER_OWNER: Principal = Principal::from_slice(&[2]);
const AMOUNT: u64 = 1_000_000;

#[test]
fn ledger_duplicate_acknowledges_the_original_mint_block() {
    let block = Nat::from(30u64);
    assert_eq!(interpret_mint(Ok(block.clone())), Ok(block.clone()));
    assert_eq!(
        interpret_mint(Err(TransferError::Duplicate {
            duplicate_of: block.clone()
        })),
        Ok(block),
    );
    assert!(interpret_mint(Err(TransferError::TooOld)).is_err());
    assert!(interpret_burn(Err(TransferFromError::TooOld)).is_err());
}

#[test]
fn deposit_retries_reuse_the_same_mint_and_completed_deposits_are_idempotent() {
    let network = Network::default();
    network.deposit_results.borrow_mut().extend([
        Err("Deposit transaction is not finalized".into()),
        Ok(AMOUNT),
    ]);
    network
        .mint_results
        .borrow_mut()
        .extend([Err("Ledger response lost".into()), Ok(Nat::from(30u64))]);
    let signature = Signature::from([8; 64]).to_string();

    assert!(run(credit_deposit_with(&network, signature.clone(), OWNER)).is_err());
    assert!(network.mints.borrow().is_empty());
    assert!(run(credit_deposit_with(&network, signature.clone(), OWNER)).is_err());
    assert!(
        run(credit_deposit_with(
            &network,
            signature.clone(),
            OTHER_OWNER
        ))
        .is_err()
    );
    network.time.set(500);
    for _ in 0..2 {
        assert_eq!(
            run(credit_deposit_with(&network, signature.clone(), OWNER)),
            Ok(Nat::from(30u64)),
        );
    }
    assert_eq!(network.deposit_reads.get(), 2);
    let mints = network.mints.borrow();
    assert_eq!(mints.len(), 2);
    assert_eq!(mints[0], mints[1]);
    assert_eq!(mints[0].owner, OWNER);
    assert_eq!(mints[0].amount, AMOUNT);
    assert_eq!(mints[0].time, 100);
}

#[test]
fn withdrawal_waits_for_finality_and_rebroadcasts_only_the_saved_transaction() {
    let network = Network::default();
    network.burn_results.borrow_mut().extend([
        Err(TransferFromError::TemporarilyUnavailable),
        Err(TransferFromError::Duplicate {
            duplicate_of: 10u64.into(),
        }),
    ]);
    network.payout_results.borrow_mut().extend([
        Ok(None),
        Err("The RPC providers disagree".into()),
        Ok(None),
        Ok(Some(true)),
    ]);
    let first = enqueue_withdrawal(OWNER, recipient(), AMOUNT, 1).unwrap();
    let second = enqueue_withdrawal(OTHER_OWNER, recipient(), AMOUNT, 1).unwrap();
    let advance = || run(advance_withdrawal_with(&network, first));

    assert!(matches!(
        advance(),
        Ok(Progress::Burning { created_at: 100 })
    ));
    assert!(run(advance_withdrawal_with(&network, second)).is_err());
    assert!(advance().is_err());
    assert!(network.signed.borrow().is_empty());
    network.time.set(200);
    assert!(matches!(advance(), Ok(Progress::PreparingPayout)));
    assert_eq!(
        network.burns.borrow().as_slice(),
        &[(first, OWNER, AMOUNT, 100); 2]
    );
    assert!(matches!(advance(), Ok(Progress::Paying { .. })));
    assert!(network.sent.borrow().is_empty());
    assert!(matches!(advance(), Ok(Progress::Paying { .. })));
    assert!(advance().is_err());
    assert_eq!(network.sent.borrow().len(), 1);
    assert!(matches!(advance(), Ok(Progress::Paying { .. })));
    assert!(matches!(advance(), Ok(Progress::Paid { .. })));
    assert!(matches!(advance(), Ok(Progress::Paid { .. })));

    let signed = network.signed.borrow();
    let sent = network.sent.borrow();
    assert_eq!(signed.len(), 1);
    assert_eq!(sent.as_slice(), &[signed[0].clone(), signed[0].clone()]);
    assert!(network.mints.borrow().is_empty());
    assert_eq!(
        read::<Vec<u8>>(&SETTINGS, LAST_NONCE_KEY),
        Some(vec![7; 32])
    );
    assert!(matches!(
        run(advance_withdrawal_with(&network, second)),
        Ok(Progress::Burning { .. })
    ));
}

#[test]
fn confirmed_failure_refunds_once_and_retains_the_refund_timestamp_on_retry() {
    let network = Network::default();
    network
        .burn_results
        .borrow_mut()
        .push_back(Ok(10u64.into()));
    network
        .payout_results
        .borrow_mut()
        .extend([Ok(None), Ok(Some(false))]);
    network
        .mint_results
        .borrow_mut()
        .extend([Err("Ledger response lost".into()), Ok(Nat::from(20u64))]);
    let id = enqueue_withdrawal(OWNER, recipient(), AMOUNT, 1).unwrap();
    let advance = || run(advance_withdrawal_with(&network, id));

    for _ in 0..4 {
        advance().unwrap();
    }
    assert!(network.mints.borrow().is_empty());
    network.time.set(200);
    assert!(matches!(
        advance(),
        Ok(Progress::Refunding { created_at: 200 })
    ));
    assert!(advance().is_err());
    assert_eq!(read::<u64>(&SETTINGS, ACTIVE_KEY), Some(id));
    network.time.set(300);
    for _ in 0..2 {
        assert!(matches!(advance(), Ok(Progress::Refunded { block }) if block == Nat::from(20u64)));
    }
    let mints = network.mints.borrow();
    assert_eq!(mints.len(), 2);
    assert_eq!(mints[0], mints[1]);
    assert_eq!(mints[0].owner, OWNER);
    assert_eq!(mints[0].amount, AMOUNT);
    assert_eq!(mints[0].time, 200);
    assert_eq!(read::<u64>(&SETTINGS, ACTIVE_KEY), None);
}

#[test]
fn ledger_refusal_releases_the_withdrawal_slot_without_paying_or_refunding() {
    let network = Network::default();
    network
        .burn_results
        .borrow_mut()
        .push_back(Err(TransferFromError::InsufficientAllowance {
            allowance: 0u64.into(),
        }));
    assert!(enqueue_withdrawal(OWNER, "invalid".into(), AMOUNT, 1).is_err());
    assert!(enqueue_withdrawal(OWNER, recipient(), 0, 1).is_err());
    let id = enqueue_withdrawal(OWNER, recipient(), AMOUNT, 1).unwrap();
    assert!(matches!(
        run(advance_withdrawal_with(&network, id)),
        Ok(Progress::Burning { .. })
    ));
    assert!(matches!(
        run(advance_withdrawal_with(&network, id)),
        Ok(Progress::Rejected { .. })
    ));
    assert_eq!(read::<u64>(&SETTINGS, ACTIVE_KEY), None);
    assert!(network.signed.borrow().is_empty());
    assert!(network.mints.borrow().is_empty());
}
