#[cfg(test)]
use super::client::{
    active_check, code_hash_check, inference_orderbook_generation_check, is_uninit_account_404,
    private_note_pin_check, rootoracle_generation_check, rootpn_generation_check,
    superroot_generation_check, ChainDoctorReport, ChainDoctorStatus,
    TokenContractSettlementReceipt,
};
use super::client::{
    MessagePostRequestError, MessagePostResponseDecodeError, RealChainBackend, RetryingReads,
    SellerOfferEvents, SubmittedBuyerStopReceipt, TokenContractSettlementEvent,
    TokenContractSettlementReceipts,
};
use super::contracts_provision::*;
use crate::machine::Settlement;
use crate::manifest::model_hash_for;
use crate::market::{
    check_buy_deposit_headroom, coalesce_equivalent_resting_asks, validate_seller_resume_state,
    BuyerStopTerminalFact, BuyerStopTerminalReceipt, ChainBackend, ChainError, ClaimBounds,
    DealChainSnapshot, DealChainState, DealOfferLatch, DealRole, DealSellerBond, DealSubscription,
    DealTerminalSettlement, DealView, Match, MatchWatchCursor, MatchedFill, OrderBookOrder,
    OrderBookSnapshot, OrderBookStats, RestingSellCancelStartError, RestingSellCancelWatch,
    SellOffer, SellOfferOutcome, StreamSnapshot, TokenContract,
};
use crate::note::{LocalNote, Note, NoteError, NotePubkey, Signature};
#[cfg(test)]
use crate::params::SUBSCRIPTION_WEEKS;
// The refusal literals and the classifier they resolve to live in `crate::params`, next to the class
// constants -- `dexdo executable-book` reads the very same `buy_refusal_class`, so one book at one
// ceiling cannot be given two different answers.
use crate::params::{
    buy_refusal_class, cli_buy_deadline_is_valid, default_buy_deadline, ClaimConfirmationParams,
    Shell, EMPTY_MODEL_BOOK_REASON, MATCH_OPEN_TIMEOUT_SECS, OFFER_ACCEPTANCE_TIMEOUT,
    POST_SELL_OFFER_SUBMIT_TIMEOUT, RAW_MATCHER_NO_SUBMIT_SAFE_ASK, SELLER_READ_BACKOFF, TICK_SIZE,
};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use gosh_ackinacki::sdk::{Address, KeyPair};
use serde_json::{json, Value};

#[cfg(test)]
#[path = "backends_issue_2108_tests.rs"]
mod backends_issue_2108_tests;

#[cfg(test)]
#[path = "backends_issue_2122_tests.rs"]
mod backends_issue_2122_tests;

#[cfg(test)]
#[path = "backends_issue_2207_tests.rs"]
mod backends_issue_2207_tests;

#[cfg(all(test, unix))]
#[path = "backends_issue_2196_live.rs"]
mod backends_issue_2196_live;

fn display_dexdo_address(address: impl ToString) -> String {
    crate::address::display(&address.to_string())
}

fn display_token_contract(address: impl ToString) -> String {
    crate::address::display_self_dapp(&address.to_string())
}

/// The charge source depends on the operation, not on the native balance.
#[derive(Clone, Copy)]
enum TcGasOperation<'a> {
    SettleWeek,
    Stop(&'a Address),
    Dispute(&'a Address),
    CleanupUnopened(&'a Address),
}

fn now_secs_at(now: std::time::SystemTime) -> Result<u64, ChainError> {
    now.duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|error| {
            ChainError::Chain(format!(
                "cannot derive a finite BUY deadline from the system clock: {error}"
            ))
        })
}

fn now_secs() -> Result<u64, ChainError> {
    now_secs_at(std::time::SystemTime::now())
}

fn buy_deadline_now_secs_at(now: std::time::SystemTime) -> Result<u64, ChainError> {
    now_secs_at(now)
}

fn buy_deadline_now_secs() -> Result<u64, ChainError> {
    buy_deadline_now_secs_at(std::time::SystemTime::now())
}

#[cfg(test)]
#[path = "render_clock_refusal_1042.rs"]
mod render_clock_refusal_1042;

#[cfg(test)]
#[path = "buy_clock_refusal_unchanged_1042.rs"]
mod buy_clock_refusal_unchanged_1042;

fn canonical_cli_buy_deadline(context: &str) -> Result<u64, ChainError> {
    let now = buy_deadline_now_secs()?;
    default_buy_deadline(now).ok_or_else(|| {
        ChainError::Chain(format!(
            "{context}: current unix time {now} plus the canonical BUY lifetime overflows u64"
        ))
    })
}

fn validate_cli_buy_deadline_at(context: &str, deadline: u64, now: u64) -> Result<(), ChainError> {
    if cli_buy_deadline_is_valid(deadline, now) {
        return Ok(());
    }
    if deadline == 0 {
        return Err(ChainError::Chain(format!(
            "{context}: deadline 0 requests GTC, which the contract permits but the strict dexdo CLI \
             policy forbids; provide a finite future deadline"
        )));
    }
    Err(ChainError::Chain(format!(
        "{context}: BUY deadline {deadline} must be strictly later than current unix time {now}"
    )))
}

fn validate_cli_buy_deadline(context: &str, deadline: u64) -> Result<(), ChainError> {
    validate_cli_buy_deadline_at(context, deadline, buy_deadline_now_secs()?)
}

#[cfg(test)]
mod buy_deadline_policy_tests {
    use super::*;

    #[test]
    fn strict_cli_policy_rejects_gtc_present_and_past_deadlines() {
        let now = 1_900_000_000;
        for deadline in [0, now - 1, now] {
            assert!(
                validate_cli_buy_deadline_at("test buyer", deadline, now).is_err(),
                "deadline {deadline} must fail before a money write"
            );
        }
        assert!(validate_cli_buy_deadline_at("test buyer", now + 1, now).is_ok());
        let gtc = validate_cli_buy_deadline_at("test buyer", 0, now)
            .expect_err("strict client policy must reject GTC")
            .to_string();
        assert!(gtc.contains("contract permits"), "{gtc}");
        assert!(gtc.contains("dexdo CLI"), "{gtc}");
    }

    #[test]
    fn canonical_real_buy_deadline_is_finite_and_strictly_future() {
        let before = buy_deadline_now_secs().expect("clock before canonical BUY deadline");
        let deadline =
            canonical_cli_buy_deadline("behavioral GUARD-11").expect("canonical BUY deadline");
        let after = buy_deadline_now_secs().expect("clock after canonical BUY deadline");
        assert!(
            deadline > after && deadline > before && deadline != 0,
            "canonical real BUY deadline must be a finite strict-future absolute time: before={before} after={after} deadline={deadline}"
        );
        validate_cli_buy_deadline_at("behavioral GUARD-11", deadline, after)
            .expect("the derived deadline passes the same behavioral money-boundary guard");
    }
}

const DUPLICATE_SELL_MESSAGE: &str = "this TokenContract already has a live resting SELL";

/// turn the book's *refusal* into a statement about the fact that causes it.

/// A returned placement value proves only that the post did not become an order. It does not name
/// the reason, and reading a reason out of an observed message outcome is how the client came to
/// tell an operator "this TokenContract already has a live resting SELL" right after its own book
/// read proved nothing rests for that TC. The deal's `getOffer()` latch is the reason: while
/// `_offerPosted` is set, `postFromNote` returns without posting
/// (`contracts/airegistry/TokenContract.sol:713`), and the same latch is what the relist path
/// already treats as authoritative (`dexdo::seller::liveness::reap_state`). So the duplicate verdict
/// is only reported when the latch confirms it; otherwise the caller is told exactly what is known.
fn duplicate_sell_from_offer_latch(tc: &Address, latch: Option<DealOfferLatch>) -> ChainError {
    let tc = display_token_contract(tc);
    match latch {
        Some(latch) if latch.offer_posted => {
            ChainError::DuplicateSell(DUPLICATE_SELL_MESSAGE.to_string())
        }
        Some(_) => ChainError::Chain(format!(
            "TokenContract {tc} returned the seller placement value, but its getOffer() reports no \
             live offer (offerPosted=false); the book refused this post for another reason"
        )),
        None => ChainError::Chain(format!(
            "TokenContract {tc} returned the seller placement value and its getOffer() is \
             unreadable; whether a live offer blocks a successor post is unknown"
        )),
    }
}

fn classify_seller_offer_outcome(
    events: SellerOfferEvents,
    matched_state: bool,
) -> Result<Option<SellOfferOutcome>, ChainError> {
    if events.matched || matched_state {
        return Ok(Some(SellOfferOutcome::Matched));
    }
    if let Some(order_id) = events.placed_order_id {
        return Ok(Some(SellOfferOutcome::Rested { order_id }));
    }
    if events.placement_value_returned {
        return Err(ChainError::DuplicateSell(
            DUPLICATE_SELL_MESSAGE.to_string(),
        ));
    }
    Ok(None)
}

fn normalized_hash_eq(left: &str, right: &str) -> bool {
    let norm = |s: &str| {
        s.trim()
            .strip_prefix("0x")
            .or_else(|| s.trim().strip_prefix("0X"))
            .unwrap_or(s.trim())
            .to_ascii_lowercase()
    };
    norm(left) == norm(right)
}

struct ModelOnlyResumeFacts<'a> {
    state: Option<DealChainState>,
    model_name: Option<&'a str>,
    model_hash: Option<&'a str>,
    buyer_note: Option<&'a str>,
    buyer_pubkey: Option<&'a [u8; 32]>,
    order_book: Option<&'a str>,
}

fn validate_model_only_resume_facts(
    token_contract: &str,
    facts: ModelOnlyResumeFacts<'_>,
    expected_model_hash: &str,
    expected_buyer_note: &str,
    expected_buyer_pubkey: &[u8; 32],
    now: u64,
) -> Result<(), ChainError> {
    let token_contract = display_token_contract(token_contract);
    let state = facts.state.ok_or_else(|| {
        ChainError::Chain(format!(
            "model-only resume: TokenContract {token_contract} is not active on-chain"
        ))
    })?;
    if !state.funded {
        return Err(ChainError::Chain(format!(
            "model-only resume: TokenContract {token_contract} is not funded by-fact (funded=false)"
        )));
    }
    if state.disputed {
        return Err(ChainError::Chain(format!(
            "model-only resume: TokenContract {token_contract} is disputed by-fact"
        )));
    }
    // funded + !opened is either "the seller has not opened yet" (resumable) or "it already ran and
    // settled". Every terminal path drains the deposit, so a zeroed deposit on a funded deal means the
    // latter and there is nothing left to resume.
    if state.is_stopped() {
        return Err(ChainError::Chain(format!(
            "model-only resume: TokenContract {token_contract} is funded with opened=false and the \
             deposit already drained (tokensFinal={}) -- it was opened and settled earlier",
            state.tokens_final
        )));
    }
    if !state.opened {
        let funded_time = state.funded_time.ok_or_else(|| {
            ChainError::Chain(format!(
                "model-only resume: TokenContract {token_contract} is funded but getState has no fundedTime"
            ))
        })?;
        let cleanup_at = funded_time.saturating_add(MATCH_OPEN_TIMEOUT_SECS);
        if now >= cleanup_at {
            return Err(ChainError::Chain(format!(
                "model-only resume: TokenContract {token_contract} is stale never-opened by-fact \
                 (fundedTime {funded_time} + MATCH_OPEN_TIMEOUT {MATCH_OPEN_TIMEOUT_SECS} <= now {now}); \
                 run buyer recovery/cleanup instead of waiting for handover"
            )));
        }
    }

    let model_name = facts.model_name.ok_or_else(|| {
        ChainError::Chain(format!(
            "model-only resume: TokenContract {token_contract} exposes no on-chain model name"
        ))
    })?;
    if !normalized_hash_eq(&model_hash_for(model_name), expected_model_hash) {
        return Err(ChainError::Chain(format!(
            "model-only resume: TokenContract {token_contract} is for wrong model `{model_name}`"
        )));
    }
    let model_hash = facts.model_hash.ok_or_else(|| {
        ChainError::Chain(format!(
            "model-only resume: TokenContract {token_contract} exposes no on-chain model hash"
        ))
    })?;
    if !normalized_hash_eq(model_hash, expected_model_hash) {
        return Err(ChainError::Chain(format!(
            "model-only resume: TokenContract {token_contract} model_hash {model_hash} does not match \
             expected {expected_model_hash}"
        )));
    }

    let buyer_note = facts.buyer_note.ok_or_else(|| {
        ChainError::Chain(format!(
            "model-only resume: TokenContract {token_contract} has no recorded buyer note"
        ))
    })?;
    let norm =
        |s: &str| crate::normalize_wallet_address(s).unwrap_or_else(|_| s.trim().to_string());
    if norm(buyer_note) != norm(expected_buyer_note) {
        return Err(ChainError::Chain(format!(
            "model-only resume: TokenContract {token_contract} buyer note {} is not this buyer note {}",
            display_dexdo_address(buyer_note),
            display_dexdo_address(expected_buyer_note)
        )));
    }
    let buyer_pubkey = facts.buyer_pubkey.ok_or_else(|| {
        ChainError::Chain(format!(
            "model-only resume: TokenContract {token_contract} has no recorded buyer pubkey"
        ))
    })?;
    if buyer_pubkey != expected_buyer_pubkey {
        return Err(ChainError::Chain(format!(
            "model-only resume: TokenContract {token_contract} buyer pubkey is not this buyer key"
        )));
    }
    if facts.order_book.is_none() {
        return Err(ChainError::Chain(format!(
            "model-only resume: current model order book is not active for TokenContract {token_contract}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod model_only_resume_tests {
    use super::*;

    fn open_state() -> DealChainState {
        DealChainState {
            funded: true,
            opened: true,
            probe_accepted: true,
            disputed: false,
            deposit: 1_000,
            finalized_owed: 0,
            tokens_final: 0,
            tokens_pending: 0,
            funded_time: Some(1_000),
            probe_tick: 0,
            probe_time: 0,
            last_claim_time: 1_010,
            dispute_time: 0,
        }
    }

    fn facts<'a>(
        state: Option<DealChainState>,
        model_name: &'a str,
        model_hash: &'a str,
        buyer_note: &'a str,
        buyer_pubkey: &'a [u8; 32],
    ) -> ModelOnlyResumeFacts<'a> {
        ModelOnlyResumeFacts {
            state,
            model_name: Some(model_name),
            model_hash: Some(model_hash),
            buyer_note: Some(buyer_note),
            buyer_pubkey: Some(buyer_pubkey),
            order_book: Some("0:book"),
        }
    }

    #[test]
    fn model_only_resume_rejects_wrong_model() {
        let pk = [7u8; 32];
        let expected_hash = model_hash_for("qwen--qwen3--32b");
        let wrong_hash = model_hash_for("llama--llama3--8b");

        let err = validate_model_only_resume_facts(
            "0:tc",
            facts(
                Some(open_state()),
                "llama--llama3--8b",
                &wrong_hash,
                "0:buyer",
                &pk,
            ),
            &expected_hash,
            "0:buyer",
            &pk,
            1_100,
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("wrong model"), "{err}");
    }

    #[test]
    fn model_only_resume_rejects_wrong_market_buyer_note() {
        let pk = [7u8; 32];
        let expected_hash = model_hash_for("qwen--qwen3--32b");

        let err = validate_model_only_resume_facts(
            "0:tc",
            facts(
                Some(open_state()),
                "qwen--qwen3--32b",
                &expected_hash,
                "0:other",
                &pk,
            ),
            &expected_hash,
            "0:buyer",
            &pk,
            1_100,
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("buyer note"), "{err}");
        assert!(err.contains("not this buyer note"), "{err}");
    }

    #[test]
    fn model_only_resume_rejects_wrong_token_contract_state() {
        let pk = [7u8; 32];
        let expected_hash = model_hash_for("qwen--qwen3--32b");
        let mut unfunded = open_state();
        unfunded.funded = false;

        let err = validate_model_only_resume_facts(
            "0:tc",
            facts(
                Some(unfunded),
                "qwen--qwen3--32b",
                &expected_hash,
                "0:buyer",
                &pk,
            ),
            &expected_hash,
            "0:buyer",
            &pk,
            1_100,
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("funded=false"), "{err}");
    }

    #[test]
    fn model_only_resume_rejects_stale_never_opened_match() {
        let pk = [7u8; 32];
        let expected_hash = model_hash_for("qwen--qwen3--32b");
        let mut stale = open_state();
        stale.opened = false;
        stale.funded_time = Some(1_000);

        let err = validate_model_only_resume_facts(
            "0:tc",
            facts(
                Some(stale),
                "qwen--qwen3--32b",
                &expected_hash,
                "0:buyer",
                &pk,
            ),
            &expected_hash,
            "0:buyer",
            &pk,
            1_000 + MATCH_OPEN_TIMEOUT_SECS,
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains("stale never-opened"), "{err}");
    }
}

/// A note on top of `gosh.ackinacki`. The **ed25519 signature** of the chain/challenge -- from
/// the SDK [`KeyPair`] (the same pubkey is registered on-chain as `buyerPubkey`, against which the gateway checks
/// the signature). The **x25519 handover** -- on the dexdo crypto of ([`LocalNote`]): the SDK
/// by-design does not expose X25519 (the agent's root identity is a different layer). `pubkey()` carries both pubkeys, as in the mock.
pub struct RealNote {
    handover: LocalNote,
    keypair: KeyPair,
}

impl RealNote {
    /// A fresh note: ed25519 SDK `KeyPair` (signature/chain) + x25519 handover, **derived from
    /// it** (see `from_keypair`). A freshly generated `KeyPair` always carries a valid
    /// 32-byte ed25519 seed (the `KeyPair::generate` invariant), so the reconstruction does not fail.
    pub fn generate() -> Self {
        Self::from_keypair(KeyPair::generate())
            .expect("freshly generated SDK KeyPair carries a valid 32-byte ed25519 seed")
    }

    /// A note on a given ed25519 key (an on-chain actor).: the x25519 handover **is derived from
    /// ed25519** (Montgomery form), so that the seller reconstructs the buyer's pubkey from on-chain
    /// `getBuyerPubkey` (ed25519) -- no separate x25519 channel is needed. Requires a standard ed25519 seed
    /// for the SDK key (the invariant is pinned by the test `realnote_x25519_handover_derives_from_ed25519`).

    /// This is the **production path** (the actor loads the key from `--note-key`): the external secret may be malformed,
    /// so we return a typed [`NoteError::BadKey`] rather than panic.
    pub fn from_keypair(keypair: KeyPair) -> Result<Self, NoteError> {
        let secret = keypair.secret_hex();
        let bytes = decode_hex(secret.trim_start_matches("0x")).map_err(|_| NoteError::BadKey)?;
        if bytes.len() < 32 {
            return Err(NoteError::BadKey);
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&bytes[..32]);
        let handover =
            LocalNote::from_ed25519_signing(ed25519_dalek::SigningKey::from_bytes(&seed));
        Ok(Self { handover, keypair })
    }

    /// A note from an SDK key's hex secret -- a convenience constructor for the CLI: the actor loads the owner key
    /// of the minted `PrivateNote` from `--note-key`. Builds a `KeyPair` from hex and derives the handover from ed25519.
    /// Malformed hex / non-ed25519 seed -> a typed [`NoteError::BadKey`] (not a panic).
    pub fn from_secret_hex(secret_hex: &str) -> Result<Self, NoteError> {
        let keypair = KeyPair::from_secret_hex(secret_hex.trim()).map_err(|_| NoteError::BadKey)?;
        Self::from_keypair(keypair)
    }
}

impl Note for RealNote {
    fn pubkey(&self) -> NotePubkey {
        let bytes = decode_hex(self.keypair.public_hex().trim_start_matches("0x"))
            .expect("ed25519 public hex from SDK");
        let mut ed = [0u8; 32];
        ed.copy_from_slice(&bytes);
        NotePubkey {
            x: self.handover.pubkey().x,
            ed,
        }
    }

    fn encrypt_to(&self, peer: &NotePubkey, msg: &[u8]) -> Vec<u8> {
        self.handover.encrypt_to(peer, msg)
    }

    fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>, NoteError> {
        self.handover.decrypt(ciphertext)
    }

    fn sign(&self, msg: &[u8]) -> Signature {
        let sig = self.keypair.sign(msg).expect("ed25519 sign");
        let bytes = decode_hex(sig.hex().trim_start_matches("0x")).expect("signature hex from SDK");
        let mut arr = [0u8; 64];
        arr.copy_from_slice(&bytes);
        Signature(arr)
    }
}

/// The context of a SINGLE deal on the real chain for the [`RealDealBackend`] adapter: everything not present in
/// the mock form of the `ChainBackend` trait -- the book address, the actors' notes+keys (+ nonce), the buyer's
/// x25519 pubkey and the deal terms. The seller side is **note-funded**: the exact `2P` seller bond is posted by
/// the seller note itself (`fundDeal` from `getDetails().balance[2]`) -- no operator wallet. Provisioned ahead of
/// time by [`RealChainBackend::provision_market`] (note-funded), then placed here.
pub struct DealContext {
    pub order_book: Address,
    /// `modelHash` (uint256 hex) - buyer placement, book deployment, and getters use it.
    /// The 4.0.26 seller note instead derives the model and book from its runtime fields.
    pub model_hash: String,
    /// The seller's deal nonce: the `_nonce` static the per-deal `TokenContract` is deployed with and the
    /// only deal identifier forwarded by the client in 4.0.26 `note.postSellOffer(flags, nonce)`.
    pub nonce: u64,
    pub seller_note: Address,
    pub seller_keys: KeyPair,
    pub buyer_note: Address,
    pub buyer_keys: KeyPair,
    pub buyer_pubkey: NotePubkey,
    pub price_per_tick: u128,
    pub max_ticks: u128,
    /// How many ticks the buyer buys (budget/escrow for `placeInferenceBuy`).
    pub ticks: u128,
    pub escrow: u128,
}

/// A `ChainBackend` trait adapter on top of [`RealChainBackend`] for a SINGLE deal on the chain
/// . The trait `token_contract: String` = the on-chain `TokenContract` address.

/// **Impedance**:
/// - `Shell`(u64) <- the raw on-chain value (testnet magnitudes fit);
/// - `Settlement` (`stop`/`seller_timeout`) is computed from the TC state **before** the call -- without events;
/// - `snapshot.burned`/`buyer_refunded` are not in `getState` (payout/burn are outside the getter) -- `0` in the snapshot;
/// the actual magnitudes are carried by `Settlement` from `stop`/`seller_timeout`.
pub struct RealDealBackend {
    chain: RealChainBackend,
    ctx: DealContext,
}

impl RealDealBackend {
    /// Assemble the adapter from an (already connected) low-level backend and a provisioned deal context.
    pub fn new(chain: RealChainBackend, ctx: DealContext) -> Self {
        Self { chain, ctx }
    }

    /// Wait for a boolean TC state flag. `submit` is asynchronous (the contract executes across blocks),
    /// so the trait's transition methods wait for the effect to be applied before returning (the trait's synchronous semantics).
    async fn wait_state_bool(&self, tc: &Address, key: &str, want: bool) -> Result<(), ChainError> {
        wait_tc_bool(&self.chain, tc, key, want).await
    }
}

/// Pre-settlement view of a deal (`getState` + `getSellerBond`) -- enough to validate a terminal write
/// and project its outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TcSettleState {
    opened: bool,
    /// The trial tick has been accepted, so the deal is claimable and settles by fact. While false a STOP
    /// burns the probe on both sides instead.
    probe_accepted: bool,
    /// SHELL held as the unaccepted probe -- owed to nobody.
    probe_tick: u128,
    /// Promoted consumption: irrevocably the seller's.
    tokens_final: u128,
    /// Newest claim, still contestable. `tokens_pending - tokens_final` is the contested tail.
    tokens_pending: u128,
    /// Buyer escrow still held.
    deposit: u128,
    /// Seller bond still held.
    seller_bond: u128,
}

impl TcSettleState {
    /// The contested tail -- the only value a dispute puts at stake.
    #[cfg(test)]
    fn contested_tokens(&self) -> u128 {
        self.tokens_pending.saturating_sub(self.tokens_final)
    }

    /// Whole ticks of promoted consumption, i.e. what the seller has actually earned so far.
    #[cfg(test)]
    fn trusted_ticks(&self) -> u64 {
        u64::try_from(self.tokens_final / crate::params::TICK_SIZE).unwrap_or(u64::MAX)
    }
}

/// Read the pre-settlement view from the TC -- for computing `Settlement`/the snapshot.
async fn tc_settle_state(chain: &RealChainBackend, tc: &Address) -> Result<TcSettleState> {
    let snapshot = chain
        .token_contract_deal_snapshot(tc)
        .await?
        .ok_or_else(|| anyhow!("TC is not active"))?;
    let st = snapshot.state;
    Ok(TcSettleState {
        opened: st.opened,
        probe_accepted: st.probe_accepted,
        probe_tick: st.probe_tick,
        tokens_final: st.tokens_final,
        tokens_pending: st.tokens_pending,
        deposit: st.deposit,
        seller_bond: snapshot.seller_bond.bond_held,
    })
}

/// Strict pre-STOP read: every field a settlement depends on must be present and well-formed, or the
/// client refuses to send rather than letting the contract revert mid-money-path.
#[cfg(test)]
fn tc_stop_settle_state_from_json(
    tc: &str,
    state: &Value,
    bond: Option<&Value>,
) -> Result<TcSettleState> {
    let state = DealChainState::decode_getter(state).map_err(|reason| {
        anyhow!("TokenContract {tc}: {reason}; refusing STOP before money moves")
    })?;
    let bond = bond.ok_or_else(|| {
        anyhow!(
            "TokenContract {tc}: getSellerBond() returned no data; refusing STOP before money moves"
        )
    })?;
    let bond = DealSellerBond::decode_getter(bond).map_err(|reason| {
        anyhow!("TokenContract {tc}: {reason}; refusing STOP before money moves")
    })?;
    Ok(TcSettleState {
        opened: state.opened,
        probe_accepted: state.probe_accepted,
        probe_tick: state.probe_tick,
        tokens_final: state.tokens_final,
        tokens_pending: state.tokens_pending,
        deposit: state.deposit,
        seller_bond: bond.bond_held,
    })
}

/// Compatibility wrapper retained for the STOP-reader source boundary test below.
#[allow(dead_code)]
fn reqwest_error_is_transport(error: &reqwest::Error) -> bool {
    super::client::reqwest_error_is_transient(error)
}

fn message_is_contract_failure(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let has_exit_code = lower.contains("exit_code=")
        || lower.contains("exit_code ")
        || lower.contains("exit code:")
        || lower.contains("exit code ");
    let block_manager_compute_revert = lower.contains("block manager rejected message")
        && (lower.contains("tvm_error") || lower.contains("compute phase"));
    let explicit_onchain_failure = lower.contains("on-chain revert")
        || lower.contains("on-chain submit failed")
        || lower.contains("action_result_code=");

    // Some SDK paths expose only the named contract error. Do not turn our own fail-closed
    // preflight explanations (which describe what *would* revert) into chain results.
    let named_contract_error = message.contains("ERR_")
        && !lower.contains("would revert")
        && !lower.contains("would fail")
        && !lower.contains("pre-accept")
        && !lower.contains("refusing")
        && (lower.trim_start().starts_with("err_")
            || lower.contains("revert")
            || lower.contains("rejected")
            || lower.contains("failed"));

    has_exit_code
        || block_manager_compute_revert
        || explicit_onchain_failure
        || named_contract_error
}

fn map_err(error: anyhow::Error) -> ChainError {
    // Alternate Display preserves every anyhow context and source, including the reqwest
    // cause or the contract exit code, in the user-visible machine error.
    let message = format!("{error:#}");
    if let Some(outcome) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::MoneySubmitError>())
    {
        return match outcome {
            crate::MoneySubmitError::Preparation { .. } => {
                ChainError::MoneySubmitPreparation(message)
            }
            crate::MoneySubmitError::Ambiguous { .. } => ChainError::AmbiguousSubmit(format!(
                "{message}; the BOC was not retried; reconcile from chain facts before any resubmit"
            )),
            crate::MoneySubmitError::Rejected { .. } => ChainError::MoneySubmitRejected(message),
        };
    }
    if error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<ChainError>(),
            Some(ChainError::OrderUnavailable(_))
        )
    }) {
        return ChainError::OrderUnavailable(message);
    }
    if super::client::is_transient_transport_failure(&error) {
        ChainError::Transport(message)
    } else if message_is_contract_failure(&message) {
        ChainError::Contract(message)
    } else {
        ChainError::Chain(message)
    }
}

// Read-only supervision and buyer snapshots share this mapping. Exhausting a bounded
// read retry must preserve recovery without broadening money-submit retries.
fn map_read_err(error: anyhow::Error) -> ChainError {
    if super::client::is_transient_read_failure(&error)
        || error
            .chain()
            .any(|cause| cause.is::<tokio::time::error::Elapsed>())
    {
        ChainError::Transport(format!("{error:#}"))
    } else {
        map_err(error)
    }
}

fn map_seller_deal_read_err(error: anyhow::Error) -> ChainError {
    if super::client::is_non_monotonic_deal_state(&error) {
        return ChainError::UnsafeClaimState(format!("{error:#}"));
    }
    map_read_err(error)
}

fn map_claim_submit_err(error: anyhow::Error) -> ChainError {
    if error
        .chain()
        .any(|cause| cause.is::<MessagePostRequestError>())
    {
        return ChainError::AmbiguousSubmit(format!(
            "{error:#}; claim message POST may have applied; \
             reconcile tokensPending before any resubmit"
        ));
    }
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<MessagePostResponseDecodeError>()
            .is_some()
    }) {
        return ChainError::AmbiguousSubmit(format!(
            "{error:#}; claim message POST received HTTP success, but its response was unusable; \
             reconcile tokensPending before any resubmit"
        ));
    }
    if super::client::is_duplicate_message_submit(&error) {
        return ChainError::AmbiguousSubmit(format!(
            "{error:#}; reconcile tokensPending before accepting a duplicate claim"
        ));
    }
    if super::client::is_block_producer_forwarding_timeout(&error)
        || super::client::is_producer_rate_limit_submit(&error)
    {
        return ChainError::AmbiguousSubmit(format!(
            "{error:#}; reconcile tokensPending after an inconclusive producer response"
        ));
    }
    if super::client::is_claim_replay_refusal(&error) {
        return ChainError::ClaimReplayRecovery {
            message: format!("{error:#}; external message failed replay protection"),
            observed: None,
            read_failure: None,
        };
    }
    if super::client::is_claim_window_refusal(&error) {
        return ChainError::ClaimWindowRefused(format!("{error:#}"));
    }
    map_err(error)
}

fn map_sell_offer_submit_err(error: anyhow::Error) -> ChainError {
    if super::client::is_block_producer_forwarding_timeout(&error)
        || error
            .downcast_ref::<super::client::MoneySubmitError>()
            .is_some_and(|e| e.is_ambiguous())
    {
        ChainError::AmbiguousSubmit(format!("{error:#}"))
    } else {
        map_err(error)
    }
}

async fn retry_seller_read<T, F, Fut>(label: &str, mut read: F) -> Result<T, ChainError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ChainError>>,
{
    for (attempt, delay) in SELLER_READ_BACKOFF.iter().enumerate() {
        match read().await {
            Ok(value) => return Ok(value),
            Err(ChainError::Transport(error)) => {
                tracing::warn!(
                    read = label,
                    attempt = attempt + 1,
                    backoff_ms = delay.as_millis(),
                    error,
                    "transient seller chain read failed; retrying"
                );
                tokio::time::sleep(*delay).await;
            }
            Err(error) => return Err(error),
        }
    }
    read().await
}

#[cfg(test)]
mod chain_error_mapping_tests {
    use super::*;

    #[test]
    fn issue_2096_forwarding_timeout_is_ambiguous_only_for_sell_offer_recovery() {
        let error = crate::validate_onchain_submit_response(serde_json::json!({
            "error": {
                "code": "INTERNAL_ERROR",
                "message": "The message redirection to the Block Producer has failed: error sending request for url (http://producer/v2/messages) (source: operation timed out)"
            }
        })).unwrap_err();
        assert!(matches!(
            map_sell_offer_submit_err(anyhow::Error::new(error)),
            ChainError::AmbiguousSubmit(_)
        ));
        assert!(matches!(
            map_sell_offer_submit_err(anyhow::anyhow!(
                "on-chain revert exit_code=101 ERR_INVALID_SENDER"
            )),
            ChainError::Contract(_)
        ));
        assert!(
            matches!(
                map_sell_offer_submit_err(anyhow::anyhow!("operation timed out")),
                ChainError::Chain(_)
            ),
            "untyped text must not become a retry permission"
        );
    }

    fn http_status_error(status: reqwest::StatusCode) -> anyhow::Error {
        let response: reqwest::Response = http::Response::builder()
            .status(status)
            .body(Vec::<u8>::new())
            .expect("build HTTP response")
            .into();
        anyhow::Error::new(
            response
                .error_for_status()
                .expect_err("status must produce reqwest error"),
        )
    }

    #[test]
    fn buyer_adapter_preserves_transport_and_contract_causes() {
        for status in [
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let mapped = map_err(http_status_error(status));
            let ChainError::Transport(cause) = mapped else {
                panic!("HTTP {status} must map to ChainError::Transport");
            };
            assert!(cause.contains(status.as_str()), "{cause}");
            assert!(!cause.contains("CHAIN_TRANSPORT"), "{cause}");
        }

        let submit_error = crate::onchain_diagnostics::validate_onchain_submit_response(json!({
            "error": {
                "code": "TVM_ERROR",
                "message": "compute phase failed",
                "data": { "exit_code": 321 }
            }
        }))
        .expect_err("contract revert must fail submit validation");
        let mapped = map_err(anyhow::Error::new(submit_error));
        let ChainError::Contract(cause) = mapped else {
            panic!("contract revert must map to ChainError::Contract");
        };
        assert!(cause.contains("compute phase failed"), "{cause}");
        assert!(cause.contains("exit_code=321"), "{cause}");
        assert!(cause.contains("ERR_ALREADY_OPEN"), "{cause}");

        let unknown = map_err(anyhow!("buyer adapter invariant failed"));
        assert!(matches!(unknown, ChainError::Chain(_)));

        let preflight = map_err(anyhow!(
            "buyer aborted pre-accept: placeInferenceBuy would revert ERR_INVALID_SENDER 101"
        ));
        assert!(matches!(preflight, ChainError::Chain(_)));
    }

    #[test]
    fn consumer_errors_1450_order_cause_survives_the_backend_adapter() {
        let typed = anyhow::Error::new(ChainError::OrderUnavailable("changed wording".into()))
            .context("outer diagnostic");
        assert!(matches!(map_err(typed), ChainError::OrderUnavailable(_)));
        let prose = anyhow!("order_unavailable; no escrow was sent");
        assert!(matches!(map_err(prose), ChainError::Chain(_)));
    }

    #[test]
    fn issue_1185_match_watch_403_mapping_uses_the_unified_classification() {
        let mapped = map_err(http_status_error(reqwest::StatusCode::FORBIDDEN));
        let ChainError::Transport(message) = mapped else {
            panic!("an ordinary HTTP 403 must reach the match watcher as transient transport");
        };
        assert!(message.contains("403 Forbidden"), "{message}");

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::HeaderName::from_static("cf-ray"),
            reqwest::header::HeaderValue::from_static("a290bd7b-ATH"),
        );
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("text/plain"),
        );
        let mapped = map_err(anyhow::Error::new(
            super::super::client::ChainHttpResponseError::forbidden(
                "https://net-a.example/graphql",
                &headers,
                "error code: 1010",
            ),
        ));
        let ChainError::Chain(message) = mapped else {
            panic!("a Cloudflare client-signature ban must remain permanent");
        };
        assert!(
            message.contains("client's HTTP signature is banned"),
            "{message}"
        );
    }
}

fn parse_tc(tc: &TokenContract) -> Result<Address, ChainError> {
    Address::parse(tc).map_err(|e| ChainError::Chain(format!("bad token_contract {tc}: {e}")))
}

fn required_subscription_week_index(
    token_contract: &TokenContract,
    phase: &str,
    subscription: Option<DealSubscription>,
) -> Result<u8, ChainError> {
    subscription.map(|state| state.week_index).ok_or_else(|| {
        ChainError::Chain(format!(
            "TC {}: getSubscription() returned no data {phase}",
            display_token_contract(token_contract)
        ))
    })
}

fn settle_week_post_confirmed(
    token_contract: &TokenContract,
    pre_week_index: u8,
    subscription: Option<DealSubscription>,
    token_contract_active: bool,
) -> Result<bool, ChainError> {
    match subscription {
        Some(state) => Ok(state.week_index > pre_week_index),
        None if !token_contract_active => Ok(true),
        None => Err(ChainError::Chain(format!(
            "TC {}: getSubscription() returned no data after settleWeek while the TokenContract is \
             still active",
            display_token_contract(token_contract)
        ))),
    }
}

#[cfg(test)]
mod settle_week_fail_closed_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn missing_subscription_is_fail_closed_before_submit() {
        let tc = "0:tc".to_string();
        let gas_calls = Cell::new(0);
        let write_calls = Cell::new(0);
        let preflight_then_submit = || -> Result<(), ChainError> {
            required_subscription_week_index(&tc, "before settleWeek", None)?;
            gas_calls.set(gas_calls.get() + 1);
            write_calls.set(write_calls.get() + 1);
            Ok(())
        };
        let pre_error = preflight_then_submit().expect_err("missing pre-read must fail");
        assert!(pre_error.to_string().contains("before settleWeek"));
        assert_eq!(gas_calls.get(), 0);
        assert_eq!(write_calls.get(), 0);
    }

    #[test]
    fn missing_subscription_after_submit_requires_terminal_account_evidence() {
        let tc = "0:tc".to_string();
        let active_error = settle_week_post_confirmed(&tc, 3, None, true)
            .expect_err("missing getter on an active TC must fail");
        assert!(active_error.to_string().contains("still active"));
        assert!(settle_week_post_confirmed(&tc, 3, None, false)
            .expect("an inactive account proves the final transition"));
    }

    #[test]
    fn both_real_settle_week_paths_preflight_before_write() {
        let source = include_str!("backends.rs");
        for adapter in ["RealDealBackend", "RealSellerBackend"] {
            let marker = format!("impl ChainBackend for {adapter} {{");
            let implementation = source
                .split_once(&marker)
                .unwrap_or_else(|| panic!("missing {adapter}"))
                .1;
            let function = implementation
                .split_once("    async fn settle_week(")
                .unwrap_or_else(|| panic!("missing settle_week in {adapter}"))
                .1;
            let body = function
                .split_once("\n    async fn ")
                .map(|(body, _)| body)
                .expect("next adapter method");
            let pre = body.find("required_subscription_week_index(").unwrap();
            let write = body.find("self.chain.settle_week(&tc)").unwrap();
            let post = body[write + 1..]
                .find("settle_week_post_confirmed(")
                .map(|index| write + 1 + index)
                .expect("strict post-read");
            assert!(
                pre < write && write < post,
                "{adapter} must read strictly before and after the write"
            );
            assert!(!body.contains("unwrap_or(0)"));
            assert!(body.contains("ClaimConfirmationParams::canonical()"));
            assert!(body.contains("confirmation.max_reads"));
            assert!(body.contains("confirmation.poll_interval"));
            assert!(!body.contains("0..40"));
            assert!(!body.contains("Duration::from_secs(3)"));
        }
    }
}

fn seller_bond_prewrite_state(
    token_contract: &TokenContract,
    bond: &Value,
    price_per_tick: u128,
) -> Result<(bool, u128), ChainError> {
    let display_tc = display_token_contract(token_contract);
    let bond = DealSellerBond::decode_getter(bond).map_err(|reason| {
        ChainError::Chain(format!(
            "TokenContract {display_tc}: strict getSellerBond() decode failed: {reason}; \
             refusing seller-bond/open writes before money moves because a malformed or missing \
             contract getter value must not be inferred as 0"
        ))
    })?;
    let funded = bond.bond_funded;
    let held = bond.bond_held;
    let required = bond.bond_required;
    let expected = price_per_tick.checked_mul(2).ok_or_else(|| {
        ChainError::Chain(format!(
            "TokenContract {display_tc}: pricePerTick {price_per_tick} cannot form the exact seller bond 2P \
             without overflowing u128; refusing seller-bond/open writes before money moves"
        ))
    })?;
    if required != expected {
        return Err(ChainError::Chain(format!(
            "TokenContract {display_tc}: getSellerBond().bondRequired {required} does not equal the \
             canonical seller bond 2P = {expected} for pricePerTick {price_per_tick}; refusing \
             seller-bond/open writes before money moves"
        )));
    }
    let consistent = if funded { held == required } else { held == 0 };
    if !consistent {
        return Err(ChainError::Chain(format!(
            "TokenContract {display_tc}: getSellerBond() tuple is inconsistent: bondFunded={funded}, \
             bondHeld={held}, bondRequired={required}; expected bondHeld=bondRequired when funded and \
             bondHeld=0 when unfunded; refusing seller-bond/open writes before money moves"
        )));
    }
    Ok((funded, required))
}

fn seller_bond_not_funded_after_post_reason(
    token_contract: &TokenContract,
    seller_note: &Address,
    post_amount: u128,
    note_spendable_shell: Option<u128>,
    state: Option<&Value>,
    bond: Option<&Value>,
) -> String {
    let display_tc = display_token_contract(token_contract);
    let display_note = display_dexdo_address(seller_note);
    format!(
        "TokenContract {display_tc}: fundDeal submitted but getSellerBond().bondFunded stayed false; \
         refusing TokenContract.open because open() would revert with airegistry::ERR_BOND_NOT_FUNDED (332). \
         seller note {display_note} getDetails.balance[2] SHELL after submit={}, \
         exact_seller_bond_2P={post_amount}, state={state:?}, seller_bond={bond:?}. \
         Keep the recovery files and reconcile the submitted note and TC transactions; settlement is unconfirmed.",
         note_spendable_shell.map_or_else(|| "unavailable".to_string(), |value| value.to_string()),
    )
}

async fn seller_note_spendable_shell(
    chain: &RealChainBackend,
    seller_note: &Address,
) -> Result<u128, ChainError> {
    let details = chain
        .private_note_details(seller_note)
        .await
        .map_err(|error| ChainError::Transport(format!("{error:#}")))?;
    chain
        .private_note_shell_balance_from_details(seller_note, details.as_ref())
        .map_err(map_err)
}

/// The single seller-bond record predicate, shared by every point that must hold an action back for a
/// note that cannot cover the bond. The mirror bond is the contract's own figure --
/// `TokenContract._bondAmount()` is `2 * _pricePerTick` and `fundDeal` hard-requires `amount >= need`
/// (`contracts/airegistry/TokenContract.sol`) -- so a record of exactly `2P` may proceed and `2P - 1` may
/// not. The pot is the note's RECORD (`getDetails().balance[2]`); the physical ECC[2] gas pocket is a
/// different pot and can never stand in for it. `refusing` names the action this call site holds back.
fn validate_seller_bond_note_record(
    token_contract: &TokenContract,
    seller_note: &Address,
    note_spendable_shell: u128,
    post_amount: u128,
    refusing: &str,
) -> Result<(), ChainError> {
    let display_tc = display_token_contract(token_contract);
    let display_note = display_dexdo_address(seller_note);
    if note_spendable_shell < post_amount {
        return Err(ChainError::Chain(format!(
            "seller note {display_note} has getDetails.balance[2] SHELL raw units {note_spendable_shell}, \
             below required seller bond 2P = {post_amount} for TokenContract {display_tc}; refusing \
             {refusing} before money moves. Re-mint the seller note with enough nominal SHELL."
        )));
    }
    Ok(())
}

/// E2E-ADV-14 -- "the note covers the `2P` security deposit before the offer is posted". The same record
/// predicate the pre-`fundDeal` reserve applies, evaluated at the only moment it can still stop a fill
/// from landing on a deal the seller cannot bond: before the ask rests. `bondRequired` comes from the
/// deal's own `getSellerBond()` and is cross-checked against the canonical `2P`, so the figure gated on
/// is the contract's and not ours. A deal whose bond is already funded asks nothing more of the record.
async fn assert_note_record_covers_seller_bond(
    chain: &RealChainBackend,
    seller_note: &Address,
    token_contract: &TokenContract,
    tc: &Address,
) -> Result<(), ChainError> {
    let display_tc = display_token_contract(token_contract);
    let bond = chain
        .token_contract_seller_bond(tc)
        .await
        .map_err(|error| ChainError::Transport(format!("{error:#}")))?
        .ok_or_else(|| {
            ChainError::Chain(format!(
                "TokenContract {display_tc}: getSellerBond() returned no data; refusing \
                 postSellOffer before the exact seller bond 2P is proven affordable"
            ))
        })?;
    let price_per_tick = chain
        .token_contract_price_per_tick(tc)
        .await
        .map_err(|error| ChainError::Transport(format!("{error:#}")))?
        .ok_or_else(|| {
            ChainError::Chain(format!(
                "TokenContract {display_tc}: getDeal().pricePerTick returned no data; refusing \
                 postSellOffer because the exact seller bond 2P cannot be derived"
            ))
        })?;
    let (bond_funded, post_amount) =
        seller_bond_prewrite_state(token_contract, &bond, price_per_tick)?;
    if bond_funded {
        return Ok(());
    }
    let note_spendable_shell = seller_note_spendable_shell(chain, seller_note).await?;
    validate_seller_bond_note_record(
        token_contract,
        seller_note,
        note_spendable_shell,
        post_amount,
        "postSellOffer",
    )
}

pub(super) async fn post_seller_bond_and_wait(
    chain: &RealChainBackend,
    seller_note: &Address,
    seller_keys: &KeyPair,
    nonce: u64,
    token_contract: &TokenContract,
    tc: &Address,
) -> Result<(), ChainError> {
    let display_tc = display_token_contract(token_contract);
    tracing::event!(name: "seller_bond_preflight", tracing::Level::DEBUG,
        token_contract = %display_tc, "checking seller bond before open");
    let bond_before = chain
        .token_contract_seller_bond(tc)
        .await
        .map_err(map_read_err)?
        .ok_or_else(|| {
            ChainError::Chain(format!(
                "TokenContract {display_tc}: getSellerBond() returned no data before the seller-bond fundDeal"
            ))
        })?;
    let price_per_tick = chain
        .token_contract_price_per_tick(tc)
        .await
        .map_err(map_read_err)?
        .ok_or_else(|| {
            ChainError::Chain(format!(
                "TokenContract {display_tc}: getDeal().pricePerTick returned no data; refusing \
                 fundDeal before money moves because the exact seller bond 2P cannot be derived"
            ))
        })?;
    let (bond_funded, post_amount) =
        seller_bond_prewrite_state(token_contract, &bond_before, price_per_tick)?;
    if bond_funded {
        return Ok(());
    }

    let note_spendable_shell = seller_note_spendable_shell(chain, seller_note).await?;
    validate_seller_bond_note_record(
        token_contract,
        seller_note,
        note_spendable_shell,
        post_amount,
        "fundDeal",
    )?;
    // Initial provisioning funded the TC reserve. This message posts only the 2P bond.
    let (_, message_hash) = chain
        .note_fund_deal_with_identity(seller_note, seller_keys, nonce, 0, post_amount)
        .await
        .map_err(
            |error| match error.downcast_ref::<crate::MoneySubmitError>() {
                Some(crate::MoneySubmitError::Preparation { .. }) => map_read_err(error),
                _ => map_err(error),
            },
        )?;
    let confirmation = async {
        let mut reads = 0;
        while reads < crate::params::SELLER_BOND_CONFIRM_MAX_READS {
            match chain
                .token_contract_deal_seller_bond(tc)
                .await
                .map_err(map_read_err)
            {
                Ok(Some(bond)) if bond.bond_funded => return Ok(()),
                Ok(_) => reads += 1,
                Err(ChainError::Transport(error)) => tracing::warn!(
                    token_contract = %display_tc,
                    %error,
                    "seller fundDeal readback failed; retaining submitted funding"
                ),
                Err(error) => return Err(error),
            }
            tokio::time::sleep(crate::params::SELLER_BOND_CONFIRM_POLL_INTERVAL).await;
        }

        let state = chain.token_contract_state(tc).await.map_err(map_err)?;
        let bond = chain
            .token_contract_seller_bond(tc)
            .await
            .map_err(map_err)?;
        let note_spendable_shell = seller_note_spendable_shell(chain, seller_note).await.ok();
        Err(ChainError::Chain(seller_bond_not_funded_after_post_reason(
            token_contract,
            seller_note,
            post_amount,
            note_spendable_shell,
            state.as_ref(),
            bond.as_ref(),
        )))
    }
    .await;
    match confirmation {
        Ok(()) => Ok(()),
        Err(error) => {
            let error = chain
                .diagnose_note_tc_failure(
                    seller_note,
                    tc,
                    "fundDeal",
                    &message_hash,
                    anyhow::Error::new(error),
                )
                .await;
            Err(match map_err(error) {
                ChainError::Transport(message) => ChainError::AmbiguousSubmit(message),
                error => error,
            })
        }
    }
}

#[cfg(test)]
mod seller_bond_open_guard_tests {
    use super::*;

    fn assert_prewrite_rejection_precedes_all_money_writes() {
        let source = include_str!("backends.rs");
        let start = source
            .find("async fn post_seller_bond_and_wait(")
            .expect("seller-bond pre-write path");
        let end = source[start..]
            .find("\n#[cfg(test)]")
            .map(|offset| start + offset)
            .expect("end of seller-bond pre-write path");
        let body = &source[start..end];
        let validation = body
            .find("seller_bond_prewrite_state(")
            .expect("strict tuple validation");
        let validation_error_return = body[validation..]
            .find("?;")
            .map(|offset| validation + offset)
            .expect("tuple validation propagates errors");

        let write = body
            .find("note_fund_deal_with_identity(")
            .expect("seller-bond money write");
        assert!(
            validation < validation_error_return && validation_error_return < write,
            "malformed/inconsistent getSellerBond tuples must return before {write}"
        );
    }

    #[test]
    fn seller_bond_prewrite_state_accepts_consistent_exact_two_p_tuples() {
        let unfunded = json!({
            "bondFunded": false,
            "bondHeld": "0",
            "bondRequired": "50"
        });
        assert_eq!(
            seller_bond_prewrite_state(&"0:tc".to_string(), &unfunded, 25).unwrap(),
            (false, 50)
        );

        let funded = json!({
            "bondFunded": true,
            "bondHeld": "50",
            "bondRequired": "50"
        });
        assert_eq!(
            seller_bond_prewrite_state(&"0:tc".to_string(), &funded, 25).unwrap(),
            (true, 50)
        );
    }

    #[test]
    fn seller_bond_prewrite_state_requires_exact_two_p() {
        let tc = "0:9754c903354dfba45c66898e5fcb840c23a892e0829906bea1b554c15b6d7c8c".to_string();
        let bond = json!({
            "bondFunded": false,
            "bondHeld": "0",
            "bondRequired": "50"
        });

        assert_eq!(
            seller_bond_prewrite_state(&tc, &bond, 25).expect("contract getter equals 2P"),
            (false, 50)
        );
        let err =
            seller_bond_prewrite_state(&tc, &bond, 24).expect_err("contract getter is not 2P");
        let reason = err.to_string();
        assert!(reason.contains("bondRequired 50"), "{reason}");
        assert!(reason.contains("seller bond 2P = 48"), "{reason}");
        assert!(reason.contains("before money moves"), "{reason}");
    }

    #[test]
    fn seller_bond_prewrite_state_fails_closed_when_required_missing() {
        let tc = "0:9754c903354dfba45c66898e5fcb840c23a892e0829906bea1b554c15b6d7c8c".to_string();
        let bond = json!({
            "bondFunded": false,
            "bondHeld": "0"
        });

        let err = seller_bond_prewrite_state(&tc, &bond, 25).expect_err("missing seller bond");
        let reason = err.to_string();
        assert!(reason.contains("missing fields: bondRequired"), "{reason}");
        assert!(reason.contains("must not be inferred as 0"), "{reason}");
        assert!(reason.contains("before money moves"), "{reason}");
    }

    #[test]
    fn seller_bond_prewrite_state_fails_closed_when_required_non_string() {
        let tc = "0:9754c903354dfba45c66898e5fcb840c23a892e0829906bea1b554c15b6d7c8c".to_string();
        let bond = json!({
            "bondFunded": false,
            "bondHeld": "0",
            "bondRequired": 25
        });

        let err = seller_bond_prewrite_state(&tc, &bond, 25).expect_err("non-string seller bond");
        let reason = err.to_string();
        assert!(
            reason.contains("bondRequired is not a decimal string"),
            "{reason}"
        );
        assert!(reason.contains("must not be inferred as 0"), "{reason}");
        assert!(reason.contains("before money moves"), "{reason}");
    }

    #[test]
    fn seller_bond_prewrite_state_fails_closed_when_required_malformed() {
        let tc = "0:9754c903354dfba45c66898e5fcb840c23a892e0829906bea1b554c15b6d7c8c".to_string();
        let bond = json!({
            "bondFunded": false,
            "bondHeld": "0",
            "bondRequired": "not-a-number"
        });

        let err = seller_bond_prewrite_state(&tc, &bond, 25).expect_err("malformed seller bond");
        let reason = err.to_string();
        assert!(reason.contains("bondRequired value"), "{reason}");
        assert!(reason.contains("malformed"), "{reason}");
        assert!(reason.contains("must not be inferred as 0"), "{reason}");
        assert!(reason.contains("before money moves"), "{reason}");
    }

    #[test]
    fn seller_bond_prewrite_state_rejects_malformed_funded_and_held_before_writes() {
        assert_prewrite_rejection_precedes_all_money_writes();
        let tc = "0:9754c903354dfba45c66898e5fcb840c23a892e0829906bea1b554c15b6d7c8c".to_string();
        for (label, bond, field) in [
            (
                "missing bondFunded",
                json!({"bondHeld": "0", "bondRequired": "50"}),
                "bondFunded",
            ),
            (
                "non-bool bondFunded",
                json!({"bondFunded": "false", "bondHeld": "0", "bondRequired": "50"}),
                "bondFunded",
            ),
            (
                "missing bondHeld",
                json!({"bondFunded": false, "bondRequired": "50"}),
                "bondHeld",
            ),
            (
                "non-string bondHeld",
                json!({"bondFunded": false, "bondHeld": 0, "bondRequired": "50"}),
                "bondHeld",
            ),
            (
                "malformed bondHeld",
                json!({"bondFunded": false, "bondHeld": "bad", "bondRequired": "50"}),
                "bondHeld",
            ),
        ] {
            let err = seller_bond_prewrite_state(&tc, &bond, 25).expect_err(label);
            let reason = err.to_string();
            assert!(reason.contains(field), "{label}: {reason}");
            assert!(reason.contains("before money moves"), "{label}: {reason}");
        }
    }

    #[test]
    fn seller_bond_prewrite_state_rejects_inconsistent_tuple_before_writes() {
        assert_prewrite_rejection_precedes_all_money_writes();
        let tc = "0:9754c903354dfba45c66898e5fcb840c23a892e0829906bea1b554c15b6d7c8c".to_string();
        for (label, bond) in [
            (
                "funded without held bond",
                json!({"bondFunded": true, "bondHeld": "0", "bondRequired": "50"}),
            ),
            (
                "funded with partial held bond",
                json!({"bondFunded": true, "bondHeld": "49", "bondRequired": "50"}),
            ),
            (
                "unfunded with held bond",
                json!({"bondFunded": false, "bondHeld": "50", "bondRequired": "50"}),
            ),
        ] {
            let err = seller_bond_prewrite_state(&tc, &bond, 25).expect_err(label);
            let reason = err.to_string();
            assert!(
                reason.contains("tuple is inconsistent"),
                "{label}: {reason}"
            );
            assert!(reason.contains("before money moves"), "{label}: {reason}");
        }
    }

    #[test]
    fn seller_bond_not_funded_reason_names_open_revert_code() {
        let seller_note =
            Address::parse("0:d154e18f92f422b3879ee860842f3bbe634fc95be8e595bce009de00acdb61d2")
                .expect("seller note");
        let state = json!({
            "funded": true,
            "opened": false,
            "deposit": "2050"
        });
        let bond = json!({
            "bondFunded": false,
            "bondHeld": "0",
            "bondRequired": "25"
        });
        let reason = seller_bond_not_funded_after_post_reason(
            &"0:9754c903354dfba45c66898e5fcb840c23a892e0829906bea1b554c15b6d7c8c".to_string(),
            &seller_note,
            1_000_000,
            Some(0),
            Some(&state),
            Some(&bond),
        );
        assert!(reason.contains("ERR_BOND_NOT_FUNDED (332)"), "{reason}");
        assert!(reason.contains("bondFunded"), "{reason}");
        assert!(
            reason.contains("getDetails.balance[2] SHELL after submit=0"),
            "{reason}"
        );
    }
}

fn parse_order_u128(s: &str) -> Option<u128> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u128::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u128>().ok()
    }
}

fn order_u128(order: &Value, keys: &[&str]) -> Option<u128> {
    keys.iter().find_map(|k| {
        order[*k]
            .as_str()
            .and_then(parse_order_u128)
            .or_else(|| order[*k].as_u64().map(u128::from))
    })
}

fn order_u64(order: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| {
        order[*k]
            .as_str()
            .and_then(|s| parse_order_u128(s).and_then(|v| v.try_into().ok()))
            .or_else(|| order[*k].as_u64())
    })
}

pub(super) fn is_canonical_zero_address(addr: &str) -> bool {
    let Some(account_id) = addr.strip_prefix("0:") else {
        return false;
    };
    account_id.len() == 64 && account_id.bytes().all(|byte| byte == b'0')
}

/// True when an ABI `address` field carries no address at all.

/// TVM has TWO such shapes and `getOrder` returns both. A field written as `address(0)` is
/// `addr_std` and decodes to `0:` + 64 zeros -- that is the `tokenContract` of a resting BUY. A
/// field that was never written is `addr_none`, which the ABI decoder renders as the empty
/// string, and every field of a struct read back from an absent mapping slot is in that state:
/// `getOrder` is `Order o = _orders[id]` on a plain mapping
/// (`contracts/airegistry/InferenceOrderBook.sol:1775`), so after `delete _orders[orderId]`
/// (`:716`) the whole row comes back default-constructed.

/// A reader that accepts only the `addr_std` shape therefore calls the contract's own deletion
/// tombstone malformed, and a successful cancellation is reported as a corrupt read.
pub(super) fn is_absent_address(addr: &str) -> bool {
    addr.trim().is_empty() || is_canonical_zero_address(addr)
}

enum Uint256ToU128 {
    Value(u128),
    ExceedsU128,
    Invalid,
}

fn parse_uint256_to_u128(value: &str) -> Uint256ToU128 {
    const U256_MAX_DECIMAL: &str =
        "115792089237316195423570985008687907853269984665640564039457584007913129639935";

    let value = value.trim();
    let (digits, radix, max_digits) = if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        (hex, 16, 64)
    } else {
        (value, 10, U256_MAX_DECIMAL.len())
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return Uint256ToU128::Invalid;
    }

    let significant = digits.trim_start_matches('0');
    let significant = if significant.is_empty() {
        "0"
    } else {
        significant
    };
    let within_uint256 = if significant.len() < max_digits {
        true
    } else if significant.len() > max_digits {
        false
    } else if radix == 16 {
        true
    } else {
        significant <= U256_MAX_DECIMAL
    };
    if !within_uint256 {
        return Uint256ToU128::Invalid;
    }

    match u128::from_str_radix(significant, radix) {
        Ok(value) => Uint256ToU128::Value(value),
        Err(_) => Uint256ToU128::ExceedsU128,
    }
}

fn orderbook_order_from_getter(order_id: u128, order: &Value) -> Result<Option<OrderBookOrder>> {
    let ticks = order_u128(order, &["amount"])
        .ok_or_else(|| anyhow!("getOrder({order_id}) missing/invalid amount: {order}"))?;
    // A zero-tick slot is not a live, matchable order: either a cleanly removed slot
    // (`_removeFromBook` -> `delete _orders[id]`, all fields zero) or an order filled /
    // consumed to zero remaining ticks but not yet swept from the book (its owner note can
    // linger until a `cancelInferenceOrder`). Neither can be matched, so skip it rather than
    // letting a strict parse of a lingering filled order abort the whole book scan.
    if ticks == 0 {
        return Ok(None);
    }
    let owner_note = order["note"]
        .as_str()
        .filter(|note| !note.trim().is_empty())
        .ok_or_else(|| anyhow!("getOrder({order_id}) missing/invalid note: {order}"))?
        .to_string();
    // A non-zero amount with a zero/absent owner note is genuinely malformed (ticks with no
    // owner) -- keep it fail-loud.
    if is_canonical_zero_address(&owner_note) {
        return Err(anyhow!(
            "getOrder({order_id}) malformed: non-zero amount with zero owner note: {order}"
        ));
    }
    let is_buy = order["isBuy"]
        .as_bool()
        .ok_or_else(|| anyhow!("getOrder({order_id}) missing/invalid isBuy: {order}"))?;
    let token_contract = order["tokenContract"]
        .as_str()
        .filter(|token_contract| !token_contract.trim().is_empty())
        .ok_or_else(|| anyhow!("getOrder({order_id}) missing/invalid tokenContract: {order}"))?;
    let token_contract = if is_canonical_zero_address(token_contract) {
        None
    } else {
        Some(token_contract.to_string())
    };
    let price_per_tick = match order["price"].as_str() {
        Some(price) => match parse_uint256_to_u128(price) {
            Uint256ToU128::Value(price) => price,
            Uint256ToU128::ExceedsU128 => {
                return Err(anyhow!(
                    "getOrder({order_id}) price exceeds downstream u128: {order}"
                ));
            }
            Uint256ToU128::Invalid => {
                return Err(anyhow!(
                    "getOrder({order_id}) missing/invalid price: {order}"
                ));
            }
        },
        None => order["price"]
            .as_u64()
            .map(u128::from)
            .ok_or_else(|| anyhow!("getOrder({order_id}) missing/invalid price: {order}"))?,
    };
    let escrow = order_u128(order, &["escrow"])
        .ok_or_else(|| anyhow!("getOrder({order_id}) missing/invalid escrow: {order}"))?;
    let deadline = order_u64(order, &["deadline"])
        .ok_or_else(|| anyhow!("getOrder({order_id}) missing/invalid deadline: {order}"))?;
    let flags = order_u64(order, &["flags"])
        .ok_or_else(|| anyhow!("getOrder({order_id}) missing/invalid flags: {order}"))?
        .try_into()
        .map_err(|_| anyhow!("getOrder({order_id}) flags exceed uint8: {order}"))?;
    let timestamp = order_u64(order, &["ts"])
        .ok_or_else(|| anyhow!("getOrder({order_id}) missing/invalid ts: {order}"))?;
    Ok(Some(OrderBookOrder {
        order_id,
        owner_note,
        token_contract,
        is_buy,
        price_per_tick,
        ticks,
        escrow,
        deadline,
        flags,
        timestamp,
    }))
}

/// Parse one already-correlated order id. Unlike a whole-book scan, a fixed-id read may classify
/// the row as absent only when the getter returns the contract's complete all-zero tombstone.
fn expected_orderbook_order_from_getter(
    order_id: u128,
    order: &Value,
) -> Result<Option<OrderBookOrder>> {
    let canonical_tombstone = order
        .get("note")
        .and_then(Value::as_str)
        .is_some_and(is_absent_address)
        && order
            .get("tokenContract")
            .and_then(Value::as_str)
            .is_some_and(is_absent_address)
        && ["price", "amount", "escrow", "deadline", "flags", "ts"]
            .iter()
            .all(|field| order_u128(order, &[*field]) == Some(0))
        && order.get("isBuy").and_then(Value::as_bool) == Some(false);
    if canonical_tombstone {
        return Ok(None);
    }
    if order_u128(order, &["amount"]) == Some(0) {
        return Err(anyhow!(
            "getOrder({order_id}) returned a non-canonical zero-amount row for the expected \
             fixed order id: {order}"
        ));
    }
    let Some(parsed) = orderbook_order_from_getter(order_id, order)? else {
        return Err(anyhow!(
            "getOrder({order_id}) did not return either a live order or an all-zero tombstone: \
             {order}"
        ));
    };
    Address::parse(&parsed.owner_note).map_err(|error| {
        anyhow!(
            "getOrder({order_id}) has malformed owner note {}: {error}",
            parsed.owner_note
        )
    })?;
    if let Some(token_contract) = &parsed.token_contract {
        Address::parse(token_contract).map_err(|error| {
            anyhow!("getOrder({order_id}) has malformed tokenContract {token_contract}: {error}")
        })?;
    }
    Ok(Some(parsed))
}

/// Build the live-order list from raw per-id `getOrder` reads, skipping empty/filled slots
/// (`Ok(None)`) and lingering/unparseable slots (`Err`, logged) so one non-live or corrupt
/// order never blinds the whole book scan. Transport/chain read errors are surfaced by
/// the caller before the raw values reach here.
/// The live orders of a book, read out of its decoded storage.

/// Split from the account read so the parsing has a seam a test can reach: the decode itself needs
/// a real account BOC, this needs only the JSON that comes out of one.
/// The `_orders` slots of a decoded book, by id, unparsed.

/// Kept separate from parsing because the two questions asked of a book want opposite treatment of
/// a row that will not parse. A whole-book view must skip it and carry on; a per-deal
/// uniqueness proof must fail on it. Handing both the same pre-parsed list makes one of them wrong.
fn orderbook_slots_from_storage(fields: &Value, display_book: &str) -> Result<Vec<(u128, Value)>> {
    let slots = fields
        .get("_orders")
        .and_then(|orders| orders.as_object())
        .ok_or_else(|| {
            anyhow!("InferenceOrderBook {display_book} storage exposes no _orders map")
        })?;
    let mut raw = Vec::with_capacity(slots.len());
    for (id, order) in slots {
        let order_id: u128 = id.parse().map_err(|error| {
            anyhow!("InferenceOrderBook {display_book} _orders key {id} is not an id: {error}")
        })?;
        raw.push((order_id, order.clone()));
    }
    // The map arrives keyed by id, and a JSON object carries no order. Downstream re-sorts by
    // (price, order_id), but two reads of one unchanged book should not differ before that either.
    raw.sort_by_key(|(id, _)| *id);
    Ok(raw)
}

fn orderbook_orders_from_storage(
    fields: &Value,
    display_book: &str,
) -> Result<Vec<OrderBookOrder>> {
    Ok(collect_live_orders(orderbook_slots_from_storage(
        fields,
        display_book,
    )?))
}

/// One book row, judged against the TokenContract whose uniqueness is being proved.

/// `Ok(None)` means the row is PROVEN unable to affect the answer; `Ok(Some)` is a resting SELL of
/// this deal; `Err` is a row that cannot be classified at all.

/// The rows are judged HERE rather than taken pre-parsed, because this question wants the opposite
/// of what a whole-book view wants. `collect_live_orders` logs and drops a row it cannot parse,
/// which is right for a view and wrong for this.

/// The order of the checks below is the answer's proof, not a style choice, and it is the walk's
/// order unchanged. To answer "this deal has no resting offer" every row must be shown to be either
/// not a live SELL or not this deal's -- and a field that will not read shows neither. So `amount`
/// and `isBuy` are read BEFORE the row can be attributed to anyone: a slot whose `amount` will not
/// parse might be a live SELL of this very deal, and skipping it turns an unreadable book into a
/// silent "no offer". Only once a row is a live SELL does the missing `tokenContract` become
/// decisive, and only once it is attributed elsewhere do its remaining fields stop mattering.
fn resting_sell_for_tc(
    order_id: u128,
    raw: &Value,
    wanted: &str,
    display_book: &str,
) -> Result<Option<OrderBookOrder>> {
    let display_wanted = display_token_contract(wanted);

    // A spent slot is the honest answer "this deal has no resting offer": `_removeFromBook` zeroes
    // the row, and a filled order can linger at zero ticks until its owner cancels. An `amount`
    // that will not read is not that, and it is not skippable either.
    let ticks = order_u128(raw, &["amount"]).ok_or_else(|| {
        anyhow!(
            "InferenceOrderBook {display_book} getOrder({order_id}) missing/invalid amount; cannot \
             prove whether TokenContract {display_wanted} already has a resting SELL: {raw}"
        )
    })?;
    if ticks == 0 {
        return Ok(None);
    }
    // A BUY cannot be any seller's offer, so it is out of the question -- but only once it is known
    // to be one.
    let is_buy = raw["isBuy"].as_bool().ok_or_else(|| {
        anyhow!(
            "InferenceOrderBook {display_book} getOrder({order_id}) missing/invalid isBuy; cannot \
             prove whether TokenContract {display_wanted} already has a resting SELL: {raw}"
        )
    })?;
    if is_buy {
        return Ok(None);
    }

    // The row is a live SELL. It belongs to some deal, and a row that will not say which cannot be
    // ruled out as this one's.
    let raw_tc = raw["tokenContract"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "InferenceOrderBook {display_book} active SELL getOrder({order_id}) has no \
                 tokenContract; cannot prove uniqueness for TokenContract {display_wanted}: {raw}"
            )
        })?;
    let parsed_tc = Address::parse(raw_tc).map_err(|error| {
        anyhow!(
            "InferenceOrderBook {display_book} active SELL getOrder({order_id}) has invalid \
             tokenContract {}: {error}",
            display_token_contract(raw_tc)
        )
    })?;
    if !parsed_tc.with_workchain().eq_ignore_ascii_case(wanted) {
        return Ok(None);
    }

    // From here the row is the target's, live, and a SELL -- every failure is fatal.
    let parsed = orderbook_order_from_getter(order_id, raw)
        .map_err(|error| {
            anyhow!(
                "InferenceOrderBook {display_book} raw SELL for TokenContract {display_wanted} is \
                 incomplete: {error}"
            )
        })?
        .ok_or_else(|| {
            anyhow!(
                "InferenceOrderBook {display_book} getOrder({order_id}) for TokenContract \
                 {display_wanted} has ticks but did not parse as an order"
            )
        })?;
    if !parsed.is_resting_ask() {
        return Err(anyhow!(
            "InferenceOrderBook {display_book} getOrder({order_id}) for TokenContract \
             {display_wanted} is not an active unmatched SELL"
        ));
    }
    Ok(Some(parsed))
}

fn collect_live_orders(raw: impl IntoIterator<Item = (u128, Value)>) -> Vec<OrderBookOrder> {
    let mut orders = Vec::new();
    for (id, order) in raw {
        match orderbook_order_from_getter(id, &order) {
            Ok(Some(parsed)) => orders.push(parsed),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(order_id = id, error = %format!("{error:#}"), "skipping unparseable order in book scan");
            }
        }
    }
    orders
}

#[cfg(test)]
fn resting_ask_from_order(order_id: u128, order: &Value) -> Option<OrderBookOrder> {
    orderbook_order_from_getter(order_id, order)
        .expect("valid getOrder fixture")
        .filter(|o| o.is_resting_ask())
}

/// Split resting asks into the candidates this buy may still cross and the ones their own deadline
/// already removed from the book's matcher.

/// Runs BEFORE `coalesce_equivalent_resting_asks`, never after. Coalescing rejects duplicate rows
/// for one `TokenContract` whose terms disagree, and a lapsed row must not be able to raise that
/// refusal: the contract drops the dead rows and matches the live ask, so two conflicting expired
/// rows may not block a live buy.
fn live_selection_candidates(
    asks: &[OrderBookOrder],
    now: u64,
) -> (Vec<OrderBookOrder>, Vec<OrderBookOrder>) {
    let mut live = Vec::with_capacity(asks.len());
    let mut lapsed = Vec::new();
    for ask in asks.iter().filter(|ask| ask.is_resting_ask()) {
        // The matcher treats deadline 0 as non-expiring (`_isExpired` checks `deadline != 0`).
        // SELL ingress rejects that shape, but selection must still mirror the matcher exactly.
        if ask.deadline == 0 || ask.deadline > now {
            live.push(ask.clone());
        } else {
            lapsed.push(ask.clone());
        }
    }
    (live, lapsed)
}

/// Live candidates, coalesced -- the order every selection below must use: expiry first, then
/// coalescing of what survives.
type CoalescedLiveCandidates = (Vec<OrderBookOrder>, Vec<OrderBookOrder>);

fn coalesced_live_candidates(
    asks: &[OrderBookOrder],
    now: u64,
) -> Result<CoalescedLiveCandidates, String> {
    let (live, lapsed) = live_selection_candidates(asks, now);
    Ok((coalesce_equivalent_resting_asks(&live)?, lapsed))
}

fn no_selectable_ask_reason(
    live: &[OrderBookOrder],
    lapsed: &[OrderBookOrder],
    max_price_per_tick: u128,
    ticks: u128,
) -> String {
    if live.is_empty() && !lapsed.is_empty() {
        return format!(
            "no matchable ask for max_price_per_tick {}, requested ticks {ticks}",
            crate::params::shell_amount(max_price_per_tick)
        );
    }
    no_matching_ask_reason(live, max_price_per_tick, ticks)
}

/// The ask this AON buy would actually cross: cheapest first, but only among asks whose own size can
/// carry the whole request.

/// The size filter is not an optimisation, it mirrors `_match`. Every buy this client submits carries
/// `FLAG_AON` (`buyer_order_flags`), and for an AON taker the book SKIPS a maker that cannot cover the
/// full remainder and walks on -- `contracts/airegistry/InferenceOrderBook.sol:1056`, `cur = nextOrd;
/// continue;` -- with the FOK simulation doing the same (`:870`, and `:1405` says so: "AON-incompatible
/// sizes; `_executableCrosses` skips those, mirroring `_match`"). Selecting the cheapest ask outright
/// and then refusing because it is too small answered "nothing to match with" for a book the contract
/// would have crossed: one cheap two-tick ask hid every larger ask behind it, and no ceiling brought
/// them back. The order-book reference states the same rule from the book's side -- AON-size-incompatible
/// makers are not crossing liquidity.
fn next_matching_ask(
    asks: &[OrderBookOrder],
    max_price_per_tick: u128,
    ticks: u128,
) -> Option<&OrderBookOrder> {
    asks.iter()
        .filter(|ask| ask.price_per_tick <= max_price_per_tick && ask_matches_buy_size(ask, ticks))
        .min_by_key(|ask| (ask.price_per_tick, ask.order_id))
}

fn ask_matches_buy_size(ask: &OrderBookOrder, ticks: u128) -> bool {
    ask.ticks >= ticks && (ask.flags & crate::market::flags::AON == 0 || ask.ticks == ticks)
}

fn is_subscription_ask(ask: &OrderBookOrder) -> bool {
    ask.flags & crate::market::flags::SUBSCRIPTION != 0
}

fn no_matching_ask_reason(
    asks: &[OrderBookOrder],
    max_price_per_tick: u128,
    ticks: u128,
) -> String {
    // The sentence names a figure the operator is told to type back, so it is stated in the unit
    // `--max-price-per-tick` takes: whole SHELL a tick. Told in raw units, the remedy asked him to
    // type four billion SHELL for a four-SHELL ask.
    let ceiling = crate::params::shell_amount(max_price_per_tick);
    match asks.iter().min_by_key(|ask| (ask.price_per_tick, ask.order_id)) {
        Some(best) if best.price_per_tick > max_price_per_tick => format!(
            "best ask price {} is above buyer max_price_per_tick {ceiling}; requested ticks {ticks}. \
             Raise --max-price-per-tick to at least {} or wait for a cheaper ask",
            crate::params::shell_amount(best.price_per_tick),
            crate::params::price_ceiling_shell(best.price_per_tick)
        ),
        Some(best) => format!(
            "no matchable ask for max_price_per_tick {ceiling}, requested ticks {ticks}. \
             Best ask is order #{} tokenContract {} (price {}, ticks {})",
            best.order_id,
            best.token_contract.as_deref().unwrap_or("<none>"),
            crate::params::shell_amount(best.price_per_tick),
            best.ticks
        ),
        None => format!(
            "{EMPTY_MODEL_BOOK_REASON} for max_price_per_tick {ceiling}, requested ticks {ticks}"
        ),
    }
}

/// Reported when NO crossing ask can carry the whole request on its own -- never because one ask that
/// happens to be cheapest is short. A buy carries `FLAG_AON`, so the volume has to come from a single
/// seller; asks too small for it are skipped by the book itself and cannot be added together.
fn check_single_head_capacity(ask: &OrderBookOrder, ticks: u128) -> Result<(), String> {
    if ask_matches_buy_size(ask, ticks) {
        return Ok(());
    }
    if ask.ticks > ticks {
        return Err(format!(
            "{} {} is all-or-none and requires {} ticks, buyer requested {ticks}",
            crate::params::INSUFFICIENT_HEAD_ASK_REASON,
            describe_buy_ask(ask),
            ask.ticks
        ));
    }
    Err(format!(
        "{} order #{} tokenContract {} has only {} ticks, buyer requested {ticks}, and no other \
         crossing ask carries the whole request either. The whole volume must come from one seller, \
         so asks smaller than the request cannot be added together.",
        crate::params::INSUFFICIENT_HEAD_ASK_REASON,
        ask.order_id,
        ask.token_contract.as_deref().unwrap_or("<none>"),
        ask.ticks,
    ))
}

#[cfg(test)]
fn check_model_buy_full_fill(
    asks: &[OrderBookOrder],
    max_price_per_tick: u128,
    ticks: u128,
    now: u64,
) -> Result<(), String> {
    selected_model_buy_ask(asks, max_price_per_tick, ticks, now).map(|_| ())
}

/// Pick the ask this buy would cross, as of `now` -- the wall clock read at the moment of the call,
/// never a value carried over from an earlier book snapshot. An ask past its own deadline is skipped
/// exactly as the book skips and removes it before continuing to later makers.
fn selected_model_buy_ask(
    asks: &[OrderBookOrder],
    max_price_per_tick: u128,
    ticks: u128,
    now: u64,
) -> Result<OrderBookOrder, String> {
    let (mut live, lapsed) = coalesced_live_candidates(asks, now)?;
    live.retain(|ask| !is_subscription_ask(ask));
    let Some(best) = next_matching_ask(&live, max_price_per_tick, ticks) else {
        // Crossing asks exist but none is big enough: that is a different state from "nothing
        // crosses this ceiling", and it keeps its own class so the operator is told the size is
        // short rather than the price. Reported against the cheapest crossing ask, which is the one
        // the book would offer first.
        if let Some(crossing) = live
            .iter()
            .filter(|ask| ask.price_per_tick <= max_price_per_tick)
            .min_by_key(|ask| (ask.price_per_tick, ask.order_id))
        {
            return Err(check_single_head_capacity(crossing, ticks)
                .expect_err("no ask carries the request, so the cheapest crossing one cannot"));
        }
        return Err(no_selectable_ask_reason(
            &live,
            &lapsed,
            max_price_per_tick,
            ticks,
        ));
    };
    Ok(best.clone())
}

fn describe_buy_ask(ask: &OrderBookOrder) -> String {
    let token_contract = ask
        .token_contract
        .as_deref()
        .map(display_token_contract)
        .unwrap_or_else(|| "<none>".to_string());
    format!(
        "order #{} tokenContract {} (price {}, ticks {})",
        ask.order_id, token_contract, ask.price_per_tick, ask.ticks
    )
}

/// Both sides of the raw/executable cross-check are selected against the same `now`, so a lapsed
/// ask can never be a candidate on one side and be compared away on the other.

/// The raw side is NOT coalesced here: `selected_model_buy_ask` coalesces what survives the expiry
/// filter, so a lapsed duplicate cannot raise a conflicting-duplicate refusal against a live buy.
fn selected_model_buy_ask_matching_executable_depth(
    raw_asks: &[OrderBookOrder],
    executable_asks: &[OrderBookOrder],
    max_price_per_tick: u128,
    ticks: u128,
    now: u64,
) -> Result<OrderBookOrder, String> {
    let raw_selected = selected_model_buy_ask(raw_asks, max_price_per_tick, ticks, now)
        .map_err(|e| format!("{RAW_MATCHER_NO_SUBMIT_SAFE_ASK}: {e}"))?;
    let executable_selected =
        selected_model_buy_ask(executable_asks, max_price_per_tick, ticks, now).map_err(|e| {
            format!(
                "raw order-book matcher would select {}, but executable-depth check has no matching ask: {e}. \
                 Refusing to send escrow while stale/unreadable rows block the real matcher",
                describe_buy_ask(&raw_selected)
            )
        })?;
    let same_tc = raw_selected
        .token_contract
        .as_deref()
        .zip(executable_selected.token_contract.as_deref())
        .is_some_and(|(raw, executable)| raw.eq_ignore_ascii_case(executable));
    if !same_tc || raw_selected.order_id != executable_selected.order_id {
        return Err(format!(
            "raw order-book matcher would select {}, but executable quote selected {}. \
             Refusing to send escrow while stale/unreadable rows block the real matcher",
            describe_buy_ask(&raw_selected),
            describe_buy_ask(&executable_selected)
        ));
    }
    Ok(executable_selected)
}

fn same_token_contract(left: &OrderBookOrder, right: &OrderBookOrder) -> bool {
    left.token_contract
        .as_deref()
        .zip(right.token_contract.as_deref())
        .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))
}

fn submit_safe_executable_book_asks(
    raw_asks: &[OrderBookOrder],
    executable_asks: &[OrderBookOrder],
    max_price_per_tick: u128,
    ticks: u128,
    now: u64,
) -> Result<(Vec<OrderBookOrder>, Option<String>), String> {
    enum ListingBlocker {
        NonExecutable(OrderBookOrder),
        InsufficientHead(OrderBookOrder),
    }

    // Coalesce FIRST: the duplicate-TokenContract check is about the shape of the book and stays
    // deadline-blind, so a lapsed duplicate is still reported as unsafe rather than quietly dropped.
    let raw_asks = coalesce_equivalent_resting_asks(raw_asks)?;
    let executable_asks = coalesce_equivalent_resting_asks(executable_asks)?;
    // drop lapsed rows from BOTH sides. On the executable side because an expired ask is not
    // executable; on the raw side because the on-chain matcher sweeps expired makers inline as it
    // crosses (`_match`, IOB:1016-1021) -- it does not stop at one. Leaving a lapsed row in the raw set
    // would make it a listing blocker and hide the live asks queued behind a dead order.
    let had_lapsed_raw_asks = raw_asks.iter().any(|ask| !ask.is_live_resting_ask_at(now));
    let raw_asks = raw_asks
        .into_iter()
        .filter(|ask| ask.is_live_resting_ask_at(now))
        .collect::<Vec<_>>();
    let executable_asks = executable_asks
        .into_iter()
        .filter(|ask| ask.is_live_resting_ask_at(now))
        .collect::<Vec<_>>();
    let mut rows = Vec::new();
    let mut blocker = None;

    for raw in raw_asks
        .iter()
        .filter(|ask| ask.price_per_tick <= max_price_per_tick && !is_subscription_ask(ask))
    {
        // The AON matcher skips size-incompatible rows, even if their TC is unusable.
        if !ask_matches_buy_size(raw, ticks) {
            blocker.get_or_insert(ListingBlocker::InsufficientHead(raw.clone()));
            continue;
        }
        let Some(executable) = executable_asks
            .iter()
            .find(|executable| same_token_contract(raw, executable))
        else {
            blocker = Some(ListingBlocker::NonExecutable(raw.clone()));
            break;
        };
        rows.push(executable.clone());
    }

    if !rows.is_empty() {
        return Ok((rows, None));
    }

    let reason = if let Some(blocker) = blocker {
        match blocker {
            ListingBlocker::NonExecutable(blocker) => format!(
                "raw order-book matcher would hit non-executable {} before any later executable ask. \
                 Refusing to list stale/unreadable-blocked rows",
                describe_buy_ask(&blocker)
            ),
            ListingBlocker::InsufficientHead(blocker) => {
                let capacity = check_single_head_capacity(&blocker, ticks)
                    .expect_err("insufficient head blocker was checked before listing");
                format!(
                    "raw order-book matcher would hit executable but insufficient head {} before any later \
                     executable ask: {capacity}. Refusing to list rows the model-wide matcher cannot reach",
                    describe_buy_ask(&blocker)
                )
            }
        }
    } else if raw_asks.is_empty() && had_lapsed_raw_asks {
        // The matcher removes expired rows and keeps walking. If nothing live remains, report only
        // the buyer-visible result: this request has no matchable liquidity. Internal stale-row
        // details and cleanup advice are neither required nor actionable for the buyer.
        format!(
            "no matchable ask for max_price_per_tick {max_price_per_tick}, requested ticks {ticks}"
        )
    } else if raw_asks.is_empty() {
        // The RAW book itself is empty. Carry the wrapper the buy preflight's raw side carries, so
        // the one classifier reads this emptiness as the raw book's and not as an empty EXECUTABLE
        // set over a full book -- those are different states and only this one is `empty_model_book`.
        format!(
            "{RAW_MATCHER_NO_SUBMIT_SAFE_ASK}: {}",
            no_matching_ask_reason(&raw_asks, max_price_per_tick, ticks)
        )
    } else if raw_asks
        .iter()
        .all(|ask| ask.price_per_tick > max_price_per_tick)
    {
        no_matching_ask_reason(&raw_asks, max_price_per_tick, ticks)
    } else if let Some(best) = executable_asks
        .iter()
        .filter(|ask| ask.price_per_tick <= max_price_per_tick)
        .min_by_key(|ask| (ask.price_per_tick, ask.order_id))
    {
        format!(
            "no executable ask has at least requested ticks {ticks}. Best executable ask is {}",
            describe_buy_ask(best)
        )
    } else {
        format!(
            "no executable matching ask for max_price_per_tick {max_price_per_tick}, requested ticks {ticks}. \
             The raw book has crossing rows, but none are live, funded, fresh, and unblocked"
        )
    };
    Ok((Vec::new(), Some(reason)))
}

fn orderbook_stats_for_error(snapshot: &OrderBookSnapshot) -> String {
    snapshot
        .stats
        .as_ref()
        .map(|s| format!("{s:?}"))
        .unwrap_or_else(|| "<book not active>".to_string())
}

fn check_expected_buy_target(
    asks: &[OrderBookOrder],
    expected_tc_lower: &str,
    max_price_per_tick: u128,
    ticks: u128,
    now: u64,
) -> Result<OrderBookOrder, String> {
    let expected_tc_display = display_token_contract(expected_tc_lower);
    let display_ask_tc = |ask: &OrderBookOrder| {
        ask.token_contract
            .as_deref()
            .map(display_token_contract)
            .unwrap_or_else(|| "<none>".to_string())
    };
    let is_expected = |ask: &OrderBookOrder| {
        ask.token_contract
            .as_deref()
            .is_some_and(|tc| tc.eq_ignore_ascii_case(expected_tc_lower))
    };
    let (mut live, _lapsed) = coalesced_live_candidates(asks, now)?;
    live.retain(|ask| !is_subscription_ask(ask));
    let expected = live.iter().find(|ask| is_expected(ask));
    let Some(best) = next_matching_ask(&live, max_price_per_tick, ticks) else {
        return Err(match expected {
            // Named ask is within the ceiling but too small to carry the request on its own: answer
            // with the capacity reason, the same one the model-wide path gives, so the operator is
            // told the size is short and not left to infer it from the price.
            Some(ask) if ask.price_per_tick <= max_price_per_tick => {
                check_single_head_capacity(ask, ticks)
                    .expect_err("no ask carries the request, so the named one cannot either")
            }
            Some(ask) => format!(
                "the expected ask exists but is not matchable by this buy: tokenContract {}, price {}, ticks {}, \
                 buyer max_price_per_tick {max_price_per_tick}, requested ticks {ticks}",
                display_ask_tc(ask), ask.price_per_tick, ask.ticks,
            ),
            None => format!(
                "no resting ask for expected tokenContract {expected_tc_display}, and no matchable ask for \
                 max_price_per_tick {max_price_per_tick}, requested ticks {ticks}"
            ),
        });
    };
    if best
        .token_contract
        .as_deref()
        .is_some_and(|tc| tc.eq_ignore_ascii_case(expected_tc_lower))
    {
        check_single_head_capacity(best, ticks)?;
        return Ok(best.clone());
    }
    Err(match expected {
        Some(ask) => format!(
            "placeInferenceBuy cannot target a TokenContract; the shared model book would match order #{} \
             tokenContract {} (price {}, ticks {}) before expected tokenContract {} (order #{}, price {}, ticks {}). \
             Refusing to send escrow into the wrong deal; buy the best matching market or clear/cancel the \
            earlier ask first",
            best.order_id,
            display_ask_tc(best),
            best.price_per_tick,
            best.ticks,
            display_ask_tc(ask),
            ask.order_id,
            ask.price_per_tick,
            ask.ticks,
        ),
        None => format!(
            "no resting ask for expected tokenContract {expected_tc_display}; the shared model book would match \
             order #{} tokenContract {} (price {}, ticks {}) instead. Refusing to send escrow into the wrong deal",
            best.order_id, display_ask_tc(best), best.price_per_tick, best.ticks,
        ),
    })
}

#[allow(clippy::too_many_arguments)]
fn seller_post_sell_offer_timeout_message(
    ob: &Address,
    token_contract: &str,
    model_hash: &str,
    nonce: u64,
    seller_note: &Address,
    timeout: std::time::Duration,
    canonical_evidence: &str,
    tc_state_evidence: &str,
) -> String {
    format!(
        "seller postSellOffer submit timed out after {}s before the chain returned an accepted/rejected \
         /v2/messages response; no message_hash/tx_hash is available. InferenceOrderBook {} model_hash={model_hash} \
         nonce={nonce} seller_note={} token_contract={}. {canonical_evidence}. \
         {tc_state_evidence}. This is  submit-timeout evidence; retry may be safe only after checking \
         whether the chain later shows a matching message/order for this exact TC.",
        timeout.as_secs(),
        display_dexdo_address(ob),
        display_dexdo_address(seller_note),
        display_token_contract(token_contract)
    )
}

fn orderbook_stats_from_getter(stats: &Value) -> OrderBookStats {
    OrderBookStats {
        next_order_id: order_u128(stats, &["nextOrderId"]).unwrap_or(0),
        order_count: order_u128(stats, &["orderCount"]).unwrap_or(0),
        executed_notional: order_u128(stats, &["executedNotional"]).unwrap_or(0),
        executed_ticks: order_u128(stats, &["executedTicks"]).unwrap_or(0),
    }
}

#[cfg(test)]
mod offer_rested_match_tests {
    use super::{
        buy_refusal_class, check_expected_buy_target, check_model_buy_full_fill, code_hash,
        collect_live_orders, expected_orderbook_order_from_getter, next_matching_ask,
        orderbook_order_from_getter, orderbook_orders_from_storage, resting_ask_from_order,
        resting_sell_for_tc, selected_model_buy_ask,
        selected_model_buy_ask_matching_executable_depth, submit_safe_executable_book_asks,
        Address, KeyPair, RealBuyerBackend, RealChainBackend, TcGasOperation, TICK_SIZE,
        TOKENCONTRACT_ABI, TOKENCONTRACT_TVC,
    };
    use base64::Engine as _;
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn manifest() -> std::path::PathBuf {
        crate::params::committed_manifest_for_tests()
    }

    fn zero_address() -> String {
        format!("0:{}", "0".repeat(64))
    }

    /// Wall clock every selection test reads "at the moment of the call": the incident, to the
    /// second -- the moment the operator read the book, 779 seconds after SELL 11's deadline had
    /// lapsed, still being offered 956 ticks of liquidity no buyer could reach.
    const NOW: u64 = 1_785_679_304;

    /// The same instant, named for the book-view tests that read a snapshot rather than select a row.
    const ASK_OBSERVED_AT: u64 = NOW;

    /// SELL 11's own deadline in that incident.
    const LAPSED_ASK_DEADLINE: u64 = 1_785_678_525;

    /// A deadline far past `NOW`, so a row carrying it is live under every clock in this module.
    const LIVE_ASK_DEADLINE: u64 = 1_900_000_000;

    fn parsed_ask(
        order_id: u128,
        token_contract: &str,
        price: u128,
        amount: u128,
    ) -> crate::market::OrderBookOrder {
        parsed_ask_with_deadline(order_id, token_contract, price, amount, LIVE_ASK_DEADLINE)
    }

    fn parsed_ask_with_deadline(
        order_id: u128,
        token_contract: &str,
        price: u128,
        amount: u128,
        deadline: u64,
    ) -> crate::market::OrderBookOrder {
        resting_ask_from_order(
            order_id,
            &json!({
                "note": "0:seller",
                "tokenContract": token_contract,
                "price": price.to_string(),
                "amount": amount.to_string(),
                "escrow": "0",
                "deadline": deadline.to_string(),
                "flags": "0",
                "ts": "0",
                "isBuy": false
            }),
        )
        .unwrap()
    }

    fn fresh_tc_state() -> Value {
        super::test_get_state(false, false, false, false, 0, 0, 0)
    }

    fn used_tc_state() -> Value {
        super::test_get_state(true, false, false, false, 104_448, 0, 0)
    }

    #[derive(Clone)]
    struct TokenContractAccountFixture {
        boc: String,
        code_hash: String,
        native_balance: u128,
        ecc_balance: u128,
        active: bool,
    }

    struct ExecutableFilterServer(tokio::task::JoinHandle<()>);

    impl Drop for ExecutableFilterServer {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    fn token_contract_account_fixture(
        address: &str,
        getter_state: &Value,
        native_balance: u128,
        ecc_balance: u128,
        max_ticks: u128,
        seller_bond_funded: bool,
    ) -> TokenContractAccountFixture {
        use tvm_block::{
            Account as TvmAccount, CurrencyCollection, Deserializable, MsgAddressInt, Serializable,
            StateInit,
        };

        let state = crate::market::DealChainState::decode_getter(getter_state)
            .expect("exact executable-filter test state");
        let model_name = "fixture--model--v1";
        let mut fields = json!({
            "_pubkey": "0x0",
            "_timestamp": "0",
            "_constructorFlag": true,
            "_sellerPubkey": "0x0",
            "_rootModelAddress": format!("0:{}", "0".repeat(64)),
            "_nonce": "0",
            "_iobHash": "0x1",
            "_iobDepth": "1",
            "_noteAuthorized": true,
            "_offerPosted": false,
            "_modelName": model_name,
            "_modelHash": crate::manifest::model_hash_for(model_name),
            "_pricePerTick": "10",
            "_maxTicks": max_ticks.to_string(),
            "_buyer": format!("0:{}", "2".repeat(64)),
            "_buyerPubkey": "0x0",
            "_sellerNote": format!("0:{}", "3".repeat(64)),
            "_endpointCipher": "",
        });
        let lifecycle = json!({
            "_funded": state.funded,
            "_opened": state.opened,
            "_everOpened": state.opened,
            "_disputed": state.disputed,
            "_probeAccepted": state.probe_accepted,
            "_probeTick": state.probe_tick.to_string(),
            "_probeTime": state.probe_time.to_string(),
            "_sellerBondFunded": seller_bond_funded,
            "_buyerBondFunded": state.funded,
            "_sellerBond": "0",
            "_buyerBond": "0",
            "_balance": state.deposit.to_string(),
            "_deposit": state.deposit.to_string(),
            "_finalizedOwed": state.finalized_owed.to_string(),
            "_feeAccrued": "0",
            "_ticksFinalized": "0",
            "_everDisputed": state.disputed,
        });
        let subscription = json!({
            "_fundedTime": state.funded_time.unwrap_or_default().to_string(),
            "_disputeTime": state.dispute_time.to_string(),
            "_dealFlags": "0",
            "_subWeeks": "0",
            "_weekIndex": "0",
            "_tokensPerWeek": "0",
            "_fundedTokens": "0",
            "_tokensPaid": "0",
            "_periodStart": "0",
            "_weekBaseTokens": "0",
            "_tokensFinal": state.tokens_final.to_string(),
            "_tokensPend": state.tokens_pending.to_string(),
            "_lastClaimTime": state.last_claim_time.to_string(),
        });
        for part in [lifecycle, subscription] {
            fields
                .as_object_mut()
                .expect("TokenContract fixture storage object")
                .extend(
                    part.as_object()
                        .expect("TokenContract fixture storage part")
                        .clone(),
                );
        }
        let root = tvm_types::read_single_root_boc(TOKENCONTRACT_TVC)
            .expect("read TokenContract fixture TVC");
        let mut state_init =
            StateInit::construct_from_cell(root).expect("parse TokenContract fixture StateInit");
        let contract = tvm_abi::Contract::load(TOKENCONTRACT_ABI.as_bytes())
            .expect("load TokenContract fixture ABI");
        let tokens = tvm_abi::token::Tokenizer::tokenize_all_params(contract.fields(), &fields)
            .expect("tokenize TokenContract fixture storage");
        state_init.data = Some(
            tvm_abi::TokenValue::pack_values_into_chain(&tokens, Vec::new(), contract.version())
                .expect("encode TokenContract fixture storage")
                .into_cell()
                .expect("build TokenContract fixture data cell"),
        );

        let account_id = address
            .strip_prefix("0:")
            .expect("TokenContract fixture has workchain 0");
        let mut account_bytes = [0u8; 32];
        for (index, byte) in account_bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&account_id[index * 2..index * 2 + 2], 16)
                .expect("hex TokenContract fixture account id");
        }
        let address = MsgAddressInt::with_standart(None, 0, account_bytes.into())
            .expect("TokenContract fixture address");
        let account = TvmAccount::active_by_init_code_hash(
            address,
            CurrencyCollection::from(
                u64::try_from(native_balance).expect("fixture native balance fits u64"),
            ),
            0,
            state_init,
            false,
        )
        .expect("activate TokenContract fixture account");
        let account_cell = account
            .serialize()
            .expect("serialize TokenContract fixture account");

        TokenContractAccountFixture {
            boc: base64::engine::general_purpose::STANDARD.encode(
                tvm_types::write_boc(&account_cell)
                    .expect("write TokenContract fixture account BOC"),
            ),
            code_hash: code_hash(TOKENCONTRACT_TVC).expect("TokenContract fixture code hash"),
            native_balance,
            ecc_balance,
            active: true,
        }
    }

    async fn read_request_body(socket: &mut tokio::net::TcpStream) -> Option<String> {
        let mut request = Vec::new();
        loop {
            let mut chunk = [0u8; 4096];
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            request.extend_from_slice(&chunk[..read]);
            let Some(headers_end) = request.windows(4).position(|window| window == b"\r\n\r\n")
            else {
                continue;
            };
            let headers_end = headers_end + 4;
            let headers = String::from_utf8_lossy(&request[..headers_end]);
            let content_length = headers.lines().find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(str::trim)
                    .and_then(|value| value.parse::<usize>().ok())
            })?;
            if request.len() < headers_end + content_length {
                continue;
            }
            return Some(
                String::from_utf8_lossy(&request[headers_end..headers_end + content_length])
                    .into_owned(),
            );
        }
    }

    async fn executable_filter_backend(
        states: &BTreeMap<String, Value>,
        balances: &BTreeMap<String, u128>,
    ) -> (RealChainBackend, ExecutableFilterServer) {
        let fixtures = states
            .iter()
            .map(|(address, state)| {
                let address = address.to_ascii_lowercase();
                let ecc = balances
                    .get(&address)
                    .copied()
                    .unwrap_or(crate::params::ACTIVE_CONTRACT_GAS_HEALTH_MIN_NANOVMSHELL + 1);
                let fixture = token_contract_account_fixture(
                    &address,
                    state,
                    crate::params::ACTIVE_CONTRACT_GAS_HEALTH_MIN_NANOVMSHELL + 1,
                    ecc,
                    57_500,
                    false,
                );
                (address.trim_start_matches("0:").to_string(), fixture)
            })
            .collect();
        executable_fixture_backend(fixtures).await
    }

    async fn executable_fixture_backend(
        fixtures: BTreeMap<String, TokenContractAccountFixture>,
    ) -> (RealChainBackend, ExecutableFilterServer) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind executable-filter endpoint");
        let endpoint = format!(
            "http://{}",
            listener
                .local_addr()
                .expect("executable-filter endpoint address")
        );
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let Some(body) = read_request_body(&mut socket).await else {
                    continue;
                };
                let body = body.to_ascii_lowercase();
                let info = fixtures
                    .iter()
                    .find(|(account_id, _)| body.contains(account_id.as_str()))
                    .map(|(account_id, fixture)| {
                        json!({
                            "address": account_id,
                            "acc_type_name": if fixture.active { "Active" } else { "Frozen" },
                            "boc": fixture.boc,
                            "code_hash": fixture.code_hash,
                            "balance": format!("0x{:x}", fixture.native_balance),
                            "balance_other": [{"currency": crate::params::SHELL_CURRENCY_ID, "value": format!("0x{:x}", fixture.ecc_balance)}],
                        })
                    })
                    .unwrap_or(Value::Null);
                let payload =
                    json!({"data": {"blockchain": {"account": {"info": info}}}}).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        let backend = RealChainBackend::connect_with_endpoint(manifest(), Some(&endpoint))
            .expect("backend against executable-filter endpoint");
        (backend, ExecutableFilterServer(task))
    }

    #[tokio::test]
    async fn claim_duplicate_with_queue_overflow_text_reads_same_contract_without_repost() {
        assert_claim_refusal_reads_back_without_repost("DUPLICATE_MESSAGE", 0, |_| {
            "queue overflow".to_string()
        })
        .await;
    }

    #[tokio::test]
    async fn claim_duplicate_with_embedded_wrong_producer_reads_same_contract_without_repost() {
        assert_claim_refusal_reads_back_without_repost("DUPLICATE_MESSAGE", 0, wrong_producer_text)
            .await;
    }

    #[tokio::test]
    async fn claim_replay_refusal_reads_same_contract_without_retry_or_redirect() {
        assert_claim_refusal_reads_back_without_repost("TVM_ERROR", 52, |_| {
            "queue overflow".to_string()
        })
        .await;
        assert_claim_refusal_reads_back_without_repost("TVM_ERROR", 52, wrong_producer_text).await;
    }

    fn wrong_producer_text(producer: &str) -> String {
        let refusal = json!({"error": {"code": "WRONG_PRODUCER", "data": {
            "producers": [producer]
        }}});
        format!("Block Producer returned non-success HTTP status 400 Bad Request: {refusal}")
    }

    async fn assert_claim_refusal_reads_back_without_repost(
        code: &'static str,
        exit_code: u64,
        message: impl FnOnce(&str) -> String,
    ) {
        let tc = Address::parse(&format!("0:{}", "1".repeat(64))).unwrap();
        let account = tc.bare().to_string();
        let account_response = |pending: u128| {
            let mut state = super::test_get_state(true, true, true, false, 10, 1, 0);
            state["tokensPending"] = json!(pending.to_string());
            let reserve = crate::params::ACTIVE_CONTRACT_GAS_HEALTH_MIN_NANOVMSHELL + 1;
            let fixture = token_contract_account_fixture(
                &tc.with_workchain(),
                &state,
                reserve,
                reserve,
                4,
                true,
            );
            json!({"data": {"blockchain": {"account": {"info": {
                "address": account, "acc_type_name": "Active", "boc": fixture.boc,
                "code_hash": fixture.code_hash,
                "balance": format!("0x{:x}", fixture.native_balance),
                "balance_other": [{"currency": crate::params::SHELL_CURRENCY_ID,
                    "value": format!("0x{:x}", fixture.ecc_balance)}],
            }}}}})
        };
        let before = account_response(TICK_SIZE);
        let after = account_response(2 * TICK_SIZE);
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let producer = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let producer_endpoint = format!("http://{}", producer.local_addr().unwrap());
        let message = message(&producer_endpoint);
        let producer_requests = requests.clone();
        let producer_account = account.clone();
        let _producer = ExecutableFilterServer(tokio::spawn(async move {
            while let Ok((mut socket, _)) = producer.accept().await {
                let post: Value =
                    serde_json::from_str(&read_request_body(&mut socket).await.unwrap()).unwrap();
                assert_eq!(post[0]["account_id"], producer_account);
                producer_requests.lock().unwrap().push("producer claim");
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                    .await
                    .unwrap();
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let _server = ExecutableFilterServer(tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let request: Value =
                    serde_json::from_str(&read_request_body(&mut socket).await.unwrap()).unwrap();
                let (status, response) = if let Some(post) = request.get(0) {
                    assert_eq!(post["account_id"], account);
                    let mut seen = seen.lock().unwrap();
                    let repeated = seen.contains(&"claim");
                    seen.push("claim");
                    if repeated {
                        ("200 OK", json!({"result": {"exit_code": 0}}))
                    } else {
                        (
                            "400 Bad Request",
                            json!({"error": {
                                "code": code, "message": message,
                                "data": {"exit_code": exit_code, "message_hash": "example-message-hash"}
                            }}),
                        )
                    }
                } else if request["query"].as_str().unwrap().contains("gen_utime") {
                    let now = super::now_secs_at(std::time::SystemTime::now()).unwrap();
                    (
                        "200 OK",
                        json!({"data": {"blockchain": {"blocks": {
                            "edges": [{"node": {"gen_utime": now}}]
                        }}}}),
                    )
                } else {
                    assert!(request.to_string().contains(&account));
                    let mut seen = seen.lock().unwrap();
                    let state = if seen.contains(&"claim") {
                        &after
                    } else {
                        &before
                    };
                    seen.push("getState");
                    ("200 OK", state.clone())
                };
                let body = response.to_string();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        }));
        let backend = RealChainBackend::connect_with_endpoint(manifest(), Some(&endpoint)).unwrap();
        let result =
            super::submit_claim_confirmed(&backend, &tc, &KeyPair::generate(), 2 * TICK_SIZE).await;
        assert_eq!(
            *requests.lock().unwrap(),
            ["getState", "claim", "getState"],
            "{result:?}"
        );
        if code == "TVM_ERROR" {
            assert!(matches!(
                result,
                Err(crate::ChainError::ClaimReplayRecovery { observed: Some(observed), read_failure: None, .. })
                    if observed == 2 * TICK_SIZE
            ));
        } else {
            result.expect("readback on the same contract confirms the submitted cumulative claim");
        }
    }

    async fn gas_2196_backend(
        max_ticks: u128,
        ecc: u128,
        note_ecc: u128,
        bond: bool,
    ) -> (RealBuyerBackend, Address, ExecutableFilterServer) {
        let tc = Address::parse(&format!("0:{}", "6".repeat(64))).unwrap();
        let note = Address::parse(&format!("0:{}", "7".repeat(64))).unwrap();
        let fixtures = [(&tc, ecc), (&note, note_ecc)]
            .into_iter()
            .map(|(address, balance)| {
                (
                    address.bare().to_string(),
                    token_contract_account_fixture(
                        &address.with_workchain(),
                        &fresh_tc_state(),
                        112_879_119_000,
                        balance,
                        max_ticks,
                        bond,
                    ),
                )
            })
            .collect();
        let (chain, server) = executable_fixture_backend(fixtures).await;
        let buyer = RealBuyerBackend::new(
            chain,
            note,
            KeyPair::generate(),
            "0".repeat(64),
            TICK_SIZE,
            crate::params::SHELL_UNIT,
            2,
            0,
        );
        (buyer, tc, server)
    }

    #[tokio::test]
    async fn gas_2196_large_buy_uses_ecc_not_native_on_all_production_seams() {
        let (buyer, tc, _server) = gas_2196_backend(57_500, 862_850_000_000, 0, false).await;
        let ask = parsed_ask(15, &tc.with_workchain(), crate::params::SHELL_UNIT, 57_500);
        let book = executable_filter_snapshot(std::slice::from_ref(&ask));
        assert_eq!(
            buyer
                .chain
                .executable_resting_asks(&book)
                .await
                .unwrap()
                .len(),
            1
        );
        for requested in [875, 57_500] {
            assert_eq!(
                buyer
                    .chain
                    .submit_safe_model_buy_ask(&book, requested, crate::params::SHELL_UNIT)
                    .await
                    .unwrap()
                    .order_id,
                15
            );
            let (listed, reason) = buyer
                .chain
                .submit_safe_executable_book_asks(&book, requested, crate::params::SHELL_UNIT)
                .await
                .unwrap();
            assert!(reason.is_none(), "{reason:?}");
            assert_eq!(listed.len(), 1);
        }
        buyer
            .chain
            .require_matched_buy_reserve(&ask, 57_500)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn issue_2242_checks_the_matched_fill_on_every_buy_surface() {
        let ticks = 10;
        let price = 3 * crate::params::SHELL_UNIT;
        let required = crate::params::matched_buy_reserve_raw(ticks, false, false);
        for have in [0, required - 1, required, 350_000_000] {
            let (buyer, tc, _server) = gas_2196_backend(100, have, 0, false).await;
            let ask = parsed_ask(3235, &tc.with_workchain(), price, 100);
            let book = executable_filter_snapshot(std::slice::from_ref(&ask));
            let expected = have >= required;
            let selected = buyer
                .chain
                .submit_safe_model_buy_ask(&book, ticks, price)
                .await;
            let (listed, reason) = buyer
                .chain
                .submit_safe_executable_book_asks(&book, ticks, price)
                .await
                .unwrap();
            let quote = buyer
                .chain
                .quote_matched_buy(&book, Some(ticks), None)
                .await;
            let explicit = buyer.chain.require_matched_buy_reserve(&ask, ticks).await;
            if expected {
                assert_eq!(selected.unwrap().order_id, ask.order_id);
                assert_eq!(listed, vec![ask.clone()]);
                assert!(reason.is_none());
                let quote = quote.unwrap();
                assert_eq!(quote.filled_ticks, ticks);
                assert_eq!(quote.fills[0].order_id, ask.order_id);
                explicit.unwrap();
                assert_eq!(
                    buyer.chain.executable_resting_asks(&book).await.unwrap(),
                    vec![ask]
                );
            } else {
                assert!(listed.is_empty());
                for message in [
                    selected.unwrap_err().to_string(),
                    reason.unwrap(),
                    quote.unwrap_err().to_string(),
                    explicit.unwrap_err().to_string(),
                ] {
                    assert!(
                        message.contains("order ") && message.contains("10-tick fill"),
                        "{message}"
                    );
                    assert!(
                        message.contains(&format!("{required} raw ECC[2]")),
                        "{message}"
                    );
                    assert!(message.contains(&format!("{have} raw ECC[2]")), "{message}");
                }
            }
        }
    }

    #[tokio::test]
    async fn issue_2242_does_not_quote_around_a_blocked_raw_match() {
        let first = format!("0:{}", "6".repeat(64));
        let later = format!("0:{}", "7".repeat(64));
        let price = 3 * crate::params::SHELL_UNIT;
        let mut first_ask = parsed_ask(3235, &first, price, 100);
        let later_ask = parsed_ask(3236, &later, price, 100);
        let fixtures = [(&first, 0), (&later, 350_000_000)]
            .into_iter()
            .map(|(address, ecc)| {
                (
                    address.trim_start_matches("0:").to_string(),
                    token_contract_account_fixture(address, &fresh_tc_state(), 0, ecc, 100, false),
                )
            })
            .collect();
        let (chain, _server) = executable_fixture_backend(fixtures).await;
        let book = executable_filter_snapshot(&[first_ask.clone(), later_ask.clone()]);
        assert!(chain
            .submit_safe_model_buy_ask(&book, 10, price)
            .await
            .is_err());
        assert!(chain
            .quote_matched_buy(&book, Some(10), None)
            .await
            .is_err());
        let (listed, reason) = chain
            .submit_safe_executable_book_asks(&book, 10, price)
            .await
            .unwrap();
        assert!(listed.is_empty() && reason.unwrap().contains("order "));

        first_ask.flags = crate::market::flags::AON;
        let book = executable_filter_snapshot(&[first_ask, later_ask]);
        assert_eq!(
            chain
                .submit_safe_model_buy_ask(&book, 10, price)
                .await
                .unwrap()
                .order_id,
            3236
        );
        let (listed, _) = chain
            .submit_safe_executable_book_asks(&book, 10, price)
            .await
            .unwrap();
        assert_eq!(listed[0].order_id, 3236);
        let budget = crate::market::required_escrow_for_buy(10, price);
        let quote = chain
            .quote_matched_buy(&book, None, Some(budget))
            .await
            .unwrap();
        assert_eq!(quote.fills[0].order_id, 3236);
    }

    #[tokio::test]
    async fn issue_2242_budget_survives_expiry_during_the_reserve_read() {
        use super::{buy_deadline_now_secs, ChainError};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let first = format!("0:{}", "6".repeat(64));
        let later = format!("0:{}", "7".repeat(64));
        let price = 3 * crate::params::SHELL_UNIT;
        let dear_price = 4 * crate::params::SHELL_UNIT;
        let ticks = 10;
        let mut first_ask = parsed_ask(3235, &first, price, ticks);
        first_ask.flags = crate::market::flags::AON;
        let now = buy_deadline_now_secs().unwrap();
        first_ask.deadline = now + 60;
        let later_ask = parsed_ask(3236, &later, dear_price, ticks);
        let fixtures = [&first, &later]
            .into_iter()
            .map(|address| {
                (
                    address.trim_start_matches("0:").to_string(),
                    token_contract_account_fixture(
                        address,
                        &fresh_tc_state(),
                        0,
                        350_000_000,
                        100,
                        false,
                    ),
                )
            })
            .collect();
        let (chain, _server) = executable_fixture_backend(fixtures).await;
        let budget = crate::market::required_escrow_for_buy(ticks, price);
        let one = executable_filter_snapshot(std::slice::from_ref(&first_ask));
        for (budget, expected) in [(budget - 1, 0), (budget, ticks)] {
            let quote = chain
                .quote_matched_buy_with_clock(&one, None, Some(budget), || Ok(now))
                .await
                .unwrap();
            assert_eq!(quote.filled_ticks, expected);
            assert_eq!(quote.total_with_fee, if expected == 0 { 0 } else { budget });
        }

        let deadline = first_ask.deadline;
        let book = executable_filter_snapshot(&[first_ask, later_ask]);
        let samples = AtomicUsize::new(0);
        let error = chain
            .quote_matched_buy_with_clock(&book, None, Some(budget), || {
                Ok(if samples.fetch_add(1, Ordering::Relaxed) < 2 {
                    now
                } else {
                    deadline
                })
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ChainError>(),
            Some(ChainError::OrderUnavailable(_))
        ));
        assert_eq!(samples.load(Ordering::Relaxed), 3);
        // Control: the later offer is eligible at that same clock with a sufficient budget.
        let quote = chain
            .quote_matched_buy_with_clock(
                &book,
                None,
                Some(crate::market::required_escrow_for_buy(ticks, dear_price)),
                || Ok(deadline),
            )
            .await
            .unwrap();
        assert_eq!(quote.fills[0].order_id, 3236);
    }

    #[tokio::test]
    async fn issue_2242_subscription_cross_reserves_weekly_settlement() {
        let price = 3 * crate::params::SHELL_UNIT;
        let ticks = u128::from(crate::params::SUBSCRIPTION_WEEKS);
        let required = crate::params::matched_buy_reserve_raw(ticks, false, true);
        for have in [required - 1, required] {
            let (buyer, tc, _server) = gas_2196_backend(100, have, 0, false).await;
            let mut ask = parsed_ask(3235, &tc.with_workchain(), price, 100);
            ask.flags = crate::market::flags::SUBSCRIPTION | crate::market::flags::AON;
            ask.ticks = ticks;
            let book = executable_filter_snapshot(&[ask]);
            assert_eq!(
                buyer
                    .chain
                    .check_resting_buy_cross(&book.orders, ticks, price, true)
                    .await
                    .is_ok(),
                have >= required,
            );
            assert!(buyer
                .chain
                .check_resting_buy_cross(&book.orders, ticks, price, false)
                .await
                .is_ok());
        }
    }

    #[tokio::test]
    async fn issue_2220_exit_checks_the_buyer_note_and_permissionless_settle_uses_tc() {
        let charge = crate::params::DEAL_BURN_TERMINAL_RAW;
        for (tc_ecc, note_ecc, expected) in [
            (0, charge, true),
            (charge, 0, false),
            (charge - 1, charge - 1, false),
            (0, 0, false),
        ] {
            let (buyer, tc, _server) = gas_2196_backend(57_500, tc_ecc, note_ecc, false).await;
            for operation in [
                TcGasOperation::Stop(&buyer.note),
                TcGasOperation::Dispute(&buyer.note),
            ] {
                let result = buyer.require_tc_gas(&tc, operation).await;
                assert_eq!(
                    result.is_ok(),
                    expected,
                    "TC={tc_ecc} note={note_ecc}: {result:?}"
                );
                if let Err(error) = result {
                    assert!(error.to_string().contains("raw ECC[2]"), "{error}");
                }
            }
            assert_eq!(
                buyer
                    .require_tc_gas(&tc, TcGasOperation::CleanupUnopened(&buyer.note))
                    .await
                    .is_ok(),
                expected
            );
        }
        let charge = crate::params::DEAL_BURN_SETTLE_RAW;
        for have in [charge - 1, charge, charge + 1] {
            let (buyer, tc, _server) = gas_2196_backend(57_500, have, charge, false).await;
            assert_eq!(
                buyer
                    .require_tc_gas(&tc, TcGasOperation::SettleWeek)
                    .await
                    .is_ok(),
                have >= charge
            );
        }
    }

    #[tokio::test]
    async fn gas_2196_unreadable_inactive_and_invalid_terms_still_refuse() {
        let (buyer, tc, _server) = gas_2196_backend(0, 1_000_000_000_000, 0, false).await;
        let ask = parsed_ask(15, &tc.with_workchain(), crate::params::SHELL_UNIT, 2);
        assert!(buyer
            .chain
            .require_matched_buy_reserve(&ask, 2)
            .await
            .unwrap_err()
            .to_string()
            .contains("invalid getDeal"));
        let mut fixture = token_contract_account_fixture(
            &tc.with_workchain(),
            &fresh_tc_state(),
            1_000_000_000_000,
            1_000_000_000_000,
            57_500,
            false,
        );
        fixture.active = false;
        let (chain, _inactive_server) =
            executable_fixture_backend(BTreeMap::from([(tc.bare().to_string(), fixture)])).await;
        assert!(chain
            .require_tc_gas(&tc, TcGasOperation::SettleWeek)
            .await
            .unwrap_err()
            .to_string()
            .contains("not Active"));
        let missing = Address::parse(&format!("0:{}", "8".repeat(64))).unwrap();
        let ask = parsed_ask(15, &missing.with_workchain(), crate::params::SHELL_UNIT, 2);
        assert!(buyer
            .chain
            .require_matched_buy_reserve(&ask, 2)
            .await
            .is_err());
    }

    fn executable_filter_snapshot(
        orders: &[crate::market::OrderBookOrder],
    ) -> crate::market::OrderBookSnapshot {
        crate::market::OrderBookSnapshot {
            frame_model: "fixture--model--v1".to_string(),
            model_hash: "0".repeat(64),
            order_book: format!("0:{}", "a".repeat(64)),
            stats: None,
            orders: orders.to_vec(),
        }
    }

    #[test]
    fn order_parser_decodes_every_complete_get_order_abi_field() {
        let order = orderbook_order_from_getter(
            7,
            &json!({
                "note": "0:seller",
                "tokenContract": "0:tc",
                "price": "1000",
                "amount": "1024",
                "escrow": "2048",
                "deadline": "1712345678",
                "flags": "3",
                "ts": "1712000000",
                "isBuy": false
            }),
        )
        .expect("complete getOrder ABI fixture should decode")
        .expect("complete order should be present");
        assert_eq!(order.order_id, 7);
        assert_eq!(order.owner_note, "0:seller");
        assert_eq!(order.token_contract.as_deref(), Some("0:tc"));
        assert!(!order.is_buy);
        assert_eq!(order.price_per_tick, 1000);
        assert_eq!(order.ticks, 1024);
        assert_eq!(order.escrow, 2048);
        assert_eq!(order.deadline, 1_712_345_678);
        assert_eq!(order.flags, 3);
        assert_eq!(order.timestamp, 1_712_000_000);
    }

    #[test]
    fn order_parser_accepts_live_hex_numeric_getter_values() {
        let ask = resting_ask_from_order(
            8,
            &json!({
                "note": "0:seller",
                "tokenContract": "0:tc",
                "price": "0x2710",
                "amount": "0x400",
                "escrow": "0x0",
                "deadline": "0x0",
                "flags": "0x0",
                "ts": "0x0",
                "isBuy": false
            }),
        )
        .expect("live getter hex numeric fields should parse");
        assert_eq!(ask.price_per_tick, 10_000);
        assert_eq!(ask.ticks, 1024);
    }

    #[test]
    fn generic_order_parser_keeps_resting_buy_orders_for_orders_cli() {
        let order = orderbook_order_from_getter(
            11,
            &json!({
                "note": "0:buyer",
                "tokenContract": zero_address(),
                "price": "1000",
                "amount": "3",
                "escrow": "3075",
                "deadline": "0",
                "flags": "0",
                "ts": "0",
                "isBuy": true
            }),
        )
        .expect("valid getOrder ABI fields")
        .expect("resting buy order should parse");
        assert_eq!(order.owner_note, "0:buyer");
        assert!(order.token_contract.is_none());
        assert!(order.is_buy);
        assert!(!order.is_resting_ask());
        assert_eq!(order.escrow, 3075);
    }

    #[test]
    fn order_parser_rejects_each_missing_required_get_order_abi_field() {
        let valid = json!({
            "note": "0:seller",
            "tokenContract": "0:tc",
            "price": "1",
            "amount": "1",
            "escrow": "0",
            "deadline": "0",
            "flags": "0",
            "ts": "0",
            "isBuy": false
        });

        for field in [
            "isBuy",
            "note",
            "tokenContract",
            "amount",
            "price",
            "escrow",
            "deadline",
            "flags",
            "ts",
        ] {
            let mut malformed = valid.clone();
            malformed
                .as_object_mut()
                .expect("order fixture is an object")
                .remove(field);
            let error = orderbook_order_from_getter(382, &malformed)
                .expect_err("required getOrder ABI field must fail closed");
            assert!(error.to_string().contains(field), "{error:#}");
        }

        let mut legacy_timestamp_only = valid.clone();
        legacy_timestamp_only
            .as_object_mut()
            .expect("order fixture is an object")
            .remove("ts");
        legacy_timestamp_only["timestamp"] = json!(0);
        let error = orderbook_order_from_getter(382, &legacy_timestamp_only)
            .expect_err("legacy timestamp alias must not replace deployed ts field");
        assert!(error.to_string().contains("ts"), "{error:#}");

        let mut wide_flags = valid.clone();
        wide_flags["flags"] = json!("256");
        let error = orderbook_order_from_getter(382, &wide_flags)
            .expect_err("flags wider than uint8 must fail closed");
        assert!(
            error.to_string().contains("flags exceed uint8"),
            "{error:#}"
        );

        let mut wide_price = valid;
        wide_price["price"] =
            json!("115792089237316195423570985008687907853269984665640564039457584007913129639935");
        let error = orderbook_order_from_getter(382, &wide_price)
            .expect_err("uint256 price wider than downstream u128 must fail closed");
        assert!(
            error.to_string().contains("price exceeds downstream u128"),
            "{error:#}"
        );
    }

    #[test]
    fn order_parser_skips_buy_cancelled_and_zero_tc_orders() {
        assert!(resting_ask_from_order(
            1,
            &json!({
                "note": "0:buyer", "tokenContract": "0:tc", "price": "1", "amount": "1",
                "escrow": "1", "deadline": "0", "flags": "0", "ts": "0", "isBuy": true
            })
        )
        .is_none());
        assert!(orderbook_order_from_getter(
            2,
            &json!({
                "note": zero_address(), "tokenContract": zero_address(), "price": "0", "amount": "0",
                "escrow": "0", "deadline": "0", "flags": "0", "ts": "0", "isBuy": false
            })
        )
        .expect("complete empty getOrder sentinel should decode")
        .is_none());
        assert!(resting_ask_from_order(
            3,
            &json!({
                "note": "0:seller", "tokenContract": zero_address(), "price": "1", "amount": "1",
                "escrow": "0", "deadline": "0", "flags": "0", "ts": "0", "isBuy": false
            })
        )
        .is_none());
    }

    #[test]
    fn order_parser_skips_filled_zero_tick_order_and_rejects_ownerless_amount() {
        // a filled / consumed order lingers in the book as a real owner note with ZERO
        // remaining ticks until a `cancelInferenceOrder` sweeps it. It is not matchable, so the
        // parser SKIPS it (Ok(None)) instead of erroring -- otherwise a single filled order at a
        // low id would abort the whole book scan before it reaches the live orders behind it.
        let filled_zero_tick = json!({
            "note": "0:seller", "tokenContract": "0:tc", "price": "1", "amount": "0",
            "escrow": "0", "deadline": "0", "flags": "0", "ts": "0", "isBuy": false
        });
        assert!(
            orderbook_order_from_getter(382, &filled_zero_tick)
                .expect("a filled zero-tick order is skipped, not an error")
                .is_none(),
            "a filled (zero-tick) order must be skipped so the scan reaches the live orders"
        );

        // A non-zero amount with a zero owner note is genuinely malformed (ticks with no owner)
        // and stays fail-loud.
        let ownerless_amount = json!({
            "note": zero_address(), "tokenContract": "0:tc", "price": "1", "amount": "1",
            "escrow": "0", "deadline": "0", "flags": "0", "ts": "0", "isBuy": false
        });
        let error = orderbook_order_from_getter(382, &ownerless_amount)
            .expect_err("nonzero amount with zero owner note is malformed, not absent");
        assert!(error.to_string().contains("zero owner note"), "{error:#}");
    }

    #[test]
    fn fixed_id_parser_accepts_only_complete_all_zero_tombstone_as_absent() {
        let tombstone = json!({
            "note": zero_address(),
            "tokenContract": zero_address(),
            "price": "0",
            "amount": "0",
            "escrow": "0",
            "deadline": "0",
            "flags": "0",
            "ts": "0",
            "isBuy": false
        });
        assert!(expected_orderbook_order_from_getter(382, &tombstone)
            .expect("complete all-zero fixed-id tombstone")
            .is_none());

        let mut mutated = tombstone.clone();
        mutated["note"] = json!("0:buyer");
        let error = expected_orderbook_order_from_getter(382, &mutated)
            .expect_err("a nonempty zero-amount fixed-id row is contradictory");
        assert!(
            error.to_string().contains("non-canonical zero-amount"),
            "{error:#}"
        );

        for field in ["note", "tokenContract"] {
            for malformed in ["x", ":", "0x"] {
                let mut mutated = tombstone.clone();
                mutated[field] = json!(malformed);
                let error = expected_orderbook_order_from_getter(382, &mutated).expect_err(
                    "malformed nonempty fixed-id address must not be accepted as a zero tombstone",
                );
                assert!(
                    error.to_string().contains("non-canonical zero-amount"),
                    "{field}={malformed:?}: {error:#}"
                );
            }
        }

        let live = json!({
            "note": format!("0:{}", "1".repeat(64)),
            "tokenContract": zero_address(),
            "price": "1000",
            "amount": "4",
            "escrow": "6100",
            "deadline": "200",
            "flags": "96",
            "ts": "100",
            "isBuy": true
        });
        assert!(expected_orderbook_order_from_getter(383, &live)
            .expect("valid fixed-id row")
            .is_some());
        for field in ["note", "tokenContract"] {
            for malformed in ["x", ":", "0x"] {
                let mut mutated = live.clone();
                mutated[field] = json!(malformed);
                let error = expected_orderbook_order_from_getter(383, &mutated)
                    .expect_err("malformed nonempty live fixed-id address must fail closed");
                assert!(
                    error.to_string().contains("malformed"),
                    "{field}={malformed:?}: {error:#}"
                );
            }
        }
    }

    #[test]
    fn state_orders_match_what_the_per_id_walk_would_have_returned() {
        // The state read replaces the per-id walk, so it must produce the SAME rows. `_orders`
        // is the map `getOrder` reads and carries the same field names, so one body of JSON can
        // stand for both: keyed by id it is the storage map, listed by id it is the walk.

        // Ids arrive as map keys, and a JSON object carries no order. Feeding them back unsorted
        // would let two reads of one unchanged book disagree on row order -- and price/time
        // priority is decided downstream on exactly this list.
        let slot = |note: &str, tc: &str, price: &str, amount: &str| {
            json!({
                "note": note, "tokenContract": tc, "price": price, "amount": amount,
                "escrow": "0", "deadline": "0", "flags": "0", "ts": "0", "isBuy": false
            })
        };
        let storage = json!({
            "3": slot("0:seller", "0:tc3", "7", "9"),
            "1": slot("0:seller", "0:tc1", "1", "0"),
            "2": slot("0:other", "0:tc2", "5", "4"),
        });

        let from_state =
            orderbook_orders_from_storage(&json!({"_orders": storage.clone()}), "0:book").unwrap();

        // The walk visits 1..next_order_id in order and skips absent slots.
        let slots = storage.as_object().expect("_orders is a map");
        let walked: Vec<(u128, Value)> = (1u128..=3)
            .filter_map(|id| slots.get(&id.to_string()).map(|order| (id, order.clone())))
            .collect();
        let from_walk = collect_live_orders(walked);

        assert_eq!(
            from_state, from_walk,
            "state read and per-id walk must return the same rows"
        );
        // The filled id 1 is gone, the two live ones stay, and they stay in id order.
        assert_eq!(
            from_state
                .iter()
                .map(|order| order.order_id)
                .collect::<Vec<_>>(),
            vec![2, 3],
            "live rows, in id order: {from_state:?}"
        );
    }

    #[test]
    fn a_malformed_row_of_the_target_deal_is_refused_not_dropped() {
        // The uniqueness proof this feeds decides whether the seller may post. A row naming THIS
        // TokenContract that cannot be read must fail loud: dropped, it reads as "no resting
        // offer", and a second offer goes out for a deal that already has one.
        let tc = &format!("0:{}", "a".repeat(64));
        let other = &format!("0:{}", "b".repeat(64));
        let malformed = json!({
            "note": "0:seller", "tokenContract": tc, "price": "not-a-number", "amount": "5",
            "escrow": "0", "deadline": "0", "flags": "0", "ts": "0", "isBuy": false
        });
        let error = resting_sell_for_tc(7, &malformed, tc, "0:book")
            .expect_err("a malformed row of the target deal must be an error")
            .to_string();
        assert!(error.contains("incomplete"), "{error}");

        // The same row belonging to ANOTHER deal is skipped: `amount`, `isBuy` and `tokenContract`
        // all read, so the row is PROVEN to be someone else's live SELL, and what its remaining
        // fields say cannot change this deal's answer.
        assert_eq!(
            resting_sell_for_tc(7, &malformed, other, "0:book").unwrap(),
            None
        );
    }

    /// The three fields the answer is proved with, each unreadable in turn. None of these rows can
    /// be shown to be someone else's, so none may be skipped -- whoever they belong to.
    #[test]
    fn a_row_that_cannot_be_classified_is_refused_whoever_it_belongs_to() {
        let tc = &format!("0:{}", "a".repeat(64));
        let other = &format!("0:{}", "b".repeat(64));
        let row = |amount: Value, is_buy: Value, token_contract: Value| {
            json!({
                "note": "0:seller", "tokenContract": token_contract, "price": "1",
                "amount": amount, "escrow": "0", "deadline": "0", "flags": "0", "ts": "0",
                "isBuy": is_buy
            })
        };
        // `amount` is read first and by nobody's leave: a slot whose ticks will not parse may be a
        // live SELL of this very deal, and there is nothing yet to attribute it elsewhere by.
        let unreadable = [
            (
                "amount",
                row(json!("not-a-number"), json!(false), json!(tc)),
            ),
            ("amount", row(Value::Null, json!(false), json!(other))),
            // `isBuy` decides whether the row is an offer at all. Unreadable, it decides nothing.
            ("isBuy", row(json!("5"), json!("yes"), json!(tc))),
            ("isBuy", row(json!("5"), Value::Null, json!(other))),
            // A live SELL that will not say whose it is cannot be ruled out as this deal's.
            ("tokenContract", row(json!("5"), json!(false), Value::Null)),
            ("tokenContract", row(json!("5"), json!(false), json!("   "))),
            (
                "tokenContract",
                row(json!("5"), json!(false), json!("0:zzz")),
            ),
        ];
        for (field, raw) in unreadable {
            let error = resting_sell_for_tc(9, &raw, tc, "0:book")
                .expect_err(&format!("an unreadable {field} must be refused: {raw}"))
                .to_string();
            assert!(
                error.contains(field) || error.contains("tokenContract"),
                "the refusal must name the field that could not be read: {error}"
            );
        }
    }

    #[test]
    fn a_spent_slot_of_the_target_deal_is_no_resting_offer_not_a_failure() {
        // `_removeFromBook` zeroes the row, and a filled order can linger at zero ticks. Neither
        // blocks a post, and the walk this replaces read them the same way.
        let tc = &format!("0:{}", "a".repeat(64));
        let spent = json!({
            "note": "0:seller", "tokenContract": tc, "price": "1", "amount": "0",
            "escrow": "0", "deadline": "0", "flags": "0", "ts": "0", "isBuy": false
        });
        assert_eq!(resting_sell_for_tc(3, &spent, tc, "0:book").unwrap(), None);
    }

    #[test]
    fn a_live_sell_of_the_target_deal_comes_back() {
        let tc = &format!("0:{}", "a".repeat(64));
        let live = json!({
            "note": "0:seller", "tokenContract": tc, "price": "7", "amount": "9",
            "escrow": "0", "deadline": "0", "flags": "0", "ts": "0", "isBuy": false
        });
        let order = resting_sell_for_tc(11, &live, tc, "0:book")
            .unwrap()
            .expect("the row");
        assert_eq!(order.order_id, 11);
        assert_eq!(order.ticks, 9);
    }

    #[test]
    fn storage_without_an_orders_map_is_refused_and_names_the_book() {
        // A book whose storage does not carry `_orders` is not an empty book: something is wrong
        // with the decode or the ABI, and answering "no asks" would be a lie a buyer acts on.
        let error = orderbook_orders_from_storage(&json!({"_nextOrderId": "1"}), "0:book")
            .unwrap_err()
            .to_string();
        assert!(error.contains("_orders"), "{error}");
        assert!(error.contains("0:book"), "{error}");
    }

    #[test]
    fn an_orders_key_that_is_not_an_id_is_refused_and_names_the_key() {
        let storage = json!({"_orders": {"not-an-id": json!({})}});
        let error = orderbook_orders_from_storage(&storage, "0:book")
            .unwrap_err()
            .to_string();
        assert!(error.contains("not-an-id"), "{error}");
    }

    #[test]
    fn storage_rows_come_back_sorted_by_id_whatever_order_the_map_had() {
        let slot = |price: &str| {
            json!({
                "note": "0:seller", "tokenContract": "0:tc", "price": price, "amount": "5",
                "escrow": "0", "deadline": "0", "flags": "0", "ts": "0", "isBuy": false
            })
        };
        let storage = json!({"_orders": {"10": slot("1"), "2": slot("2"), "7": slot("3")}});
        let rows = orderbook_orders_from_storage(&storage, "0:book").unwrap();
        assert_eq!(
            rows.iter().map(|order| order.order_id).collect::<Vec<_>>(),
            vec![2, 7, 10],
            "rows must come back in id order: {rows:?}"
        );
    }

    #[test]
    fn book_scan_skips_filled_and_unparseable_orders_and_keeps_live_ones() {
        // end to end at the scan layer: a book with a filled order at id 1 and an
        // unparseable/corrupt slot at id 2 must still surface the live order at id 3, in order,
        // rather than aborting on the first non-live id.
        let raw = vec![
            (
                1u128,
                json!({
                    "note": "0:seller", "tokenContract": "0:tc1", "price": "1", "amount": "0",
                    "escrow": "0", "deadline": "0", "flags": "0", "ts": "0", "isBuy": false
                }),
            ),
            (
                2u128,
                json!({
                    "note": zero_address(), "tokenContract": "0:tc2", "price": "1", "amount": "5",
                    "escrow": "0", "deadline": "0", "flags": "0", "ts": "0", "isBuy": false
                }),
            ),
            (
                3u128,
                json!({
                    "note": "0:seller", "tokenContract": "0:tc3", "price": "7", "amount": "9",
                    "escrow": "0", "deadline": "0", "flags": "0", "ts": "0", "isBuy": false
                }),
            ),
        ];
        let live = collect_live_orders(raw);
        assert_eq!(
            live.len(),
            1,
            "only the live order should survive: {live:?}"
        );
        assert_eq!(live[0].order_id, 3);
        assert_eq!(live[0].ticks, 9);
    }

    #[test]
    fn buyer_target_preflight_accepts_expected_best_ask() {
        let asks = vec![
            parsed_ask(1, "0:expected", 1000, 2),
            parsed_ask(2, "0:later", 1200, 10),
        ];
        assert_eq!(
            next_matching_ask(&asks, 1000, 2)
                .unwrap()
                .token_contract
                .as_deref(),
            Some("0:expected")
        );
        assert!(check_expected_buy_target(&asks, "0:expected", 1000, 2, NOW).is_ok());
    }

    #[test]
    fn buyer_target_preflight_accepts_expected_partial_fill() {
        let asks = vec![parsed_ask(1, "0:expected", 1000, 10)];
        assert!(check_expected_buy_target(&asks, "0:expected", 1000, 2, NOW).is_ok());
    }

    #[test]
    fn model_only_preflight_accepts_partial_fill_before_submit() {
        let asks = vec![parsed_ask(1, "0:best", 1000, 2)];
        assert!(check_model_buy_full_fill(&asks, 1000, 1, NOW).is_ok());
    }

    #[test]
    fn model_only_preflight_accepts_whole_best_ask() {
        let asks = vec![parsed_ask(1, "0:best", 1000, 1)];
        assert!(check_model_buy_full_fill(&asks, 1000, 1, NOW).is_ok());
    }

    #[test]
    fn model_only_preflight_reports_price_ceiling_below_best_ask() {
        // Prices as the book holds them: whole SHELL a tick, which is all it accepts.
        let asks = vec![parsed_ask(199, "0:best", 11 * crate::params::PRICE_STEP, 1)];
        let quote = crate::market::executable_quote(&asks, Some(1), None)
            .expect("the same book is quoteable without the buyer ceiling");
        assert!(quote.complete);

        let err =
            check_model_buy_full_fill(&asks, 10 * crate::params::PRICE_STEP, 1, NOW).unwrap_err();

        assert!(err.contains("best ask price 11"), "{err}");
        assert!(err.contains("above buyer max_price_per_tick 10"), "{err}");
        assert!(
            err.contains("Raise --max-price-per-tick to at least 11"),
            "{err}"
        );
    }

    /// At one price the future-deadline row wins even when an expired lower id appears first.
    /// Duplicating the stale row is the adversary and cannot displace or relabel the live identity.

    /// E2E-ORD-03, `tests/e2e/test-specification.md`.
    /// E2E-ROW: E2E-ORD-03/L0
    #[test]
    fn ord_03_live_same_price_ask_wins_over_expired_head() {
        let as_of = super::now_secs().expect("system clock");
        let mut expired = parsed_ask(301, "0:expired", 100, 4);
        expired.deadline = as_of;
        let mut duplicate_expired = expired.clone();
        duplicate_expired.order_id = 302;
        let mut live = parsed_ask(303, "0:live", 100, 4);
        live.deadline = as_of.checked_add(3_600).expect("test clock headroom");

        let selected =
            selected_model_buy_ask(&[expired, duplicate_expired, live.clone()], 100, 4, as_of);
        assert!(
            selected.as_ref().is_ok_and(|ask| {
                ask.order_id == live.order_id
                    && ask.token_contract == live.token_contract
                    && ask.deadline == live.deadline
            }),
            "E2E-ORD-03 missing capability: same-price selection did not choose the live order identity"
        );
    }

    /// Once the shared deal contract is already used, two stale duplicate rows coalesce to no
    /// executable liquidity. A later live row is an adversary: raw price-time blocking means it
    /// cannot make a quote against the stale identity appear fillable.

    /// E2E-ORD-13, `tests/e2e/test-specification.md`.
    /// E2E-ROW: E2E-ORD-13/L0
    #[tokio::test]
    async fn ord_13_stale_duplicate_token_contract_quotes_no_liquidity() {
        let stale = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let live = "0:2222000000000000000000000000000000000000000000000000000000000000";
        let stale_rows = vec![
            parsed_ask(1_301, stale, 100, 4),
            parsed_ask(1_302, stale, 100, 4),
        ];
        let states = BTreeMap::from([
            (stale.to_string(), used_tc_state()),
            (live.to_string(), fresh_tc_state()),
        ]);
        let (chain, _server) = executable_filter_backend(&states, &BTreeMap::new()).await;
        let stale_snapshot = executable_filter_snapshot(&stale_rows);
        let stale_executable = chain
            .executable_resting_asks(&stale_snapshot)
            .await
            .expect("equivalent stale duplicates");
        let stale_quote = crate::market::executable_quote(&stale_executable, Some(4), None)
            .expect("empty executable depth is a no-liquidity quote");

        let mut adversarial_raw = stale_rows;
        adversarial_raw.push(parsed_ask(1_303, live, 101, 4));
        let adversarial_snapshot = executable_filter_snapshot(&adversarial_raw);
        let adversarial_executable = chain
            .executable_resting_asks(&adversarial_snapshot)
            .await
            .expect("used stale TC and fresh later TC");
        let (rows, reason) = submit_safe_executable_book_asks(
            &adversarial_raw,
            &adversarial_executable,
            101,
            4,
            ASK_OBSERVED_AT,
        )
        .expect("stale blocker produces no executable rows");

        assert_eq!(stale_quote.filled_ticks, 0);
        assert!(!stale_quote.complete);
        assert!(
            rows.is_empty(),
            "later row escaped stale raw head: {rows:?}"
        );
        assert!(
            reason.is_some_and(|reason| reason.contains("non-executable order ")),
            "stale blocking identity must be named"
        );
    }

    // ----: an ask past its own deadline is never a candidate -------------------------------

    // Live by-fact reproduced below: SELL order 11 (956 ticks at 5 SHELL/tick) had a
    // deadline of 1785678525; the buyer selected it at 1785679304 -- 779 seconds later -- and sent
    // 10.25 SHELL of escrow that had nothing to cross with.

    const LAPSED_ORDER: u128 = 11;
    const LAPSED_TC: &str = "0:2222000000000000000000000000000000000000000000000000000000000000";
    const LAPSED_PRICE: u128 = 5_000_000_000;
    const LAPSED_DEADLINE: u64 = 1_785_678_525;

    fn lapsed_incident_ask() -> crate::market::OrderBookOrder {
        parsed_ask_with_deadline(LAPSED_ORDER, LAPSED_TC, LAPSED_PRICE, 956, LAPSED_DEADLINE)
    }

    #[test]
    fn model_only_selection_never_picks_an_ask_past_its_deadline() {
        let asks = vec![lapsed_incident_ask()];
        assert_eq!(NOW - LAPSED_DEADLINE, 779, "reproduce the live by-fact gap");

        let err = selected_model_buy_ask(&asks, LAPSED_PRICE, 2, NOW)
            .expect_err("an ask whose deadline has passed is not a candidate");

        assert!(err.contains("no matchable ask"), "{err}");
        assert!(!err.contains("expired"), "{err}");
        assert!(!err.contains(&LAPSED_DEADLINE.to_string()), "{err}");
    }

    #[test]
    fn model_only_selection_refuses_before_escrow_on_both_cross_checked_sides() {
        // Raw book and executable depth agree the row is live/funded: only its deadline removes it,
        // and it must be removed on BOTH sides so the cross-check cannot report a disagreement
        // instead of the real reason.
        let asks = vec![lapsed_incident_ask()];

        let err =
            selected_model_buy_ask_matching_executable_depth(&asks, &asks, LAPSED_PRICE, 2, NOW)
                .expect_err("no escrow may be sent against a lapsed counterparty");

        assert!(err.contains("no matchable ask"), "{err}");
        assert!(!err.contains("expired"), "{err}");
        assert!(
            !err.contains("executable quote selected"),
            "the lapsed ask must not survive on one side of the cross-check: {err}"
        );
    }

    #[test]
    fn model_only_selection_prefers_the_live_ask_over_a_lapsed_one_at_the_same_price() {
        let live_tc = "0:3333000000000000000000000000000000000000000000000000000000000000";
        let asks = vec![
            lapsed_incident_ask(),
            parsed_ask_with_deadline(12, live_tc, LAPSED_PRICE, 956, NOW + 1),
        ];

        let selected = selected_model_buy_ask(&asks, LAPSED_PRICE, 2, NOW)
            .expect("the still-live ask at the same price remains selectable");

        assert_eq!(selected.order_id, 12);
        assert_eq!(selected.token_contract.as_deref(), Some(live_tc));
    }

    #[test]
    fn model_only_selection_reports_only_no_liquidity_for_an_expired_only_book() {
        let asks = vec![lapsed_incident_ask()];

        let err = selected_model_buy_ask(&asks, LAPSED_PRICE, 2, NOW)
            .expect_err("a lapsed sole counterparty is a refusal");

        assert!(err.contains("no matchable ask"), "{err}");
        assert!(!err.contains("expired"), "{err}");
        assert!(!err.contains("Retry"), "{err}");
        assert!(!err.contains("clean/cancel"), "{err}");
    }

    #[test]
    fn model_only_selection_reads_the_clock_at_the_moment_of_the_call() {
        // The very same book: selectable while quoting, gone one second past the deadline. The
        // pre-submit re-check therefore catches an ask that lapses between quote and submit.
        let asks = vec![lapsed_incident_ask()];

        let quoted = selected_model_buy_ask(&asks, LAPSED_PRICE, 2, LAPSED_DEADLINE - 1)
            .expect("still live one second before its deadline");
        assert_eq!(quoted.order_id, LAPSED_ORDER);

        let err = selected_model_buy_ask(&asks, LAPSED_PRICE, 2, LAPSED_DEADLINE)
            .expect_err("at its deadline the ask leaves the candidate set");
        assert!(err.contains("no matchable ask"), "{err}");
        assert!(!err.contains("expired"), "{err}");
    }

    #[test]
    fn model_only_selection_keeps_a_zero_deadline_ask_the_matcher_still_accepts() {
        // `_isExpired` is `deadline != 0 && block.timestamp >= deadline`, so a zero deadline does
        // NOT expire. Such a row is unlikely (SELL ingress refuses to create one) but it is live to
        // the matcher, and the client must not refuse what the chain accepts.
        let asks = vec![parsed_ask_with_deadline(7, LAPSED_TC, LAPSED_PRICE, 956, 0)];

        let selected = selected_model_buy_ask(&asks, LAPSED_PRICE, 2, NOW)
            .expect("a zero-deadline ask is non-expiring, so it stays a candidate");

        assert_eq!(selected.order_id, 7);
        assert_eq!(selected.deadline, 0);
    }

    #[test]
    fn two_conflicting_expired_rows_do_not_block_the_live_ask() {
        // The contract drops both dead rows and matches the live ask, so the client must too.
        // Coalescing rejects duplicate rows for one TokenContract whose terms disagree; if that ran
        // before the expiry filter, this dead pair would refuse a buy the chain would have filled.
        let dead = "0:4444000000000000000000000000000000000000000000000000000000000000";
        let live = "0:5555000000000000000000000000000000000000000000000000000000000000";
        let asks = vec![
            parsed_ask_with_deadline(21, dead, 100, 1024, LAPSED_DEADLINE),
            parsed_ask_with_deadline(22, dead, 101, 2048, LAPSED_DEADLINE),
            parsed_ask_with_deadline(23, live, 200, 1024, NOW + 1),
        ];

        let selected = selected_model_buy_ask(&asks, 200, 2, NOW)
            .expect("a lapsed conflicting duplicate must not refuse a live buy");
        assert_eq!(selected.order_id, 23);
        assert_eq!(selected.token_contract.as_deref(), Some(live));

        // Same through the raw/executable cross-check, whose raw side used to coalesce first.
        let executable = vec![parsed_ask_with_deadline(23, live, 200, 1024, NOW + 1)];
        let crossed =
            selected_model_buy_ask_matching_executable_depth(&asks, &executable, 200, 2, NOW)
                .expect("the cross-check must reach the same live ask");
        assert_eq!(crossed.order_id, 23);

        // And on the explicit-TokenContract path.
        check_expected_buy_target(&asks, live, 200, 2, NOW)
            .expect("naming the live TokenContract must not trip over the dead pair");

        // Two conflicting rows that are still LIVE remain a hard refusal.
        let live_conflict = vec![
            parsed_ask_with_deadline(24, dead, 100, 1024, NOW + 1),
            parsed_ask_with_deadline(25, dead, 101, 2048, NOW + 1),
        ];
        let err = selected_model_buy_ask(&live_conflict, 200, 2, NOW)
            .expect_err("live conflicting duplicates still fail closed");
        assert!(err.contains("conflicting terms/state"), "{err}");
    }

    #[test]
    fn buyer_target_preflight_rejects_an_expected_ask_past_its_deadline() {
        let asks = vec![lapsed_incident_ask()];

        let err = check_expected_buy_target(&asks, LAPSED_TC, LAPSED_PRICE, 2, NOW)
            .expect_err("the named TokenContract's own ask has lapsed");

        assert!(
            err.contains("no resting ask for expected tokenContract"),
            "{err}"
        );
        assert!(err.contains("no matchable ask"), "{err}");
        assert!(!err.contains("expired"), "{err}");
    }

    #[test]
    fn model_only_preflight_accepts_equivalent_duplicate_active_tc_asks() {
        let asks = vec![
            parsed_ask(2, "0:DUP", 1000, 1),
            parsed_ask(1, "0:dup", 1000, 1),
        ];
        assert!(check_model_buy_full_fill(&asks, 1000, 1, NOW).is_ok());
        let selected =
            selected_model_buy_ask(&asks, 1000, 1, NOW).expect("selected representative ask");
        assert_eq!(selected.order_id, 1);
        assert_eq!(selected.token_contract.as_deref(), Some("0:dup"));
    }

    #[test]
    fn model_only_preflight_rejects_conflicting_duplicate_active_tc_asks() {
        let asks = vec![
            parsed_ask(1, "0:dup", 900, 1),
            parsed_ask(2, "0:DUP", 1000, 1),
        ];
        let err = check_model_buy_full_fill(&asks, 1000, 1, NOW).unwrap_err();
        assert!(err.contains("conflicting terms/state"), "{err}");
        assert!(err.contains("0:dup"), "{err}");
    }

    #[tokio::test]
    async fn executable_filter_skips_closed_duplicate_head() {
        let expired = "0:1300000000000000000000000000000000000000000000000000000000000000";
        let closed = "0:5701d680491b6ff787c18db8e3a2ecde799e039c595bee495d14c1a78cb4de57";
        let live = "0:7969d680491b6ff787c18db8e3a2ecde799e039c595bee495d14c1a78cb44704";
        let asks = vec![
            parsed_ask_with_deadline(13, expired, 99, 1024, LAPSED_ASK_DEADLINE),
            parsed_ask(14, closed, 100, 1024),
            parsed_ask(15, closed, 100, 1024),
            parsed_ask(19, live, 100, 1024),
        ];
        let mut states = BTreeMap::new();
        states.insert(expired.to_ascii_lowercase(), fresh_tc_state());
        states.insert(live.to_ascii_lowercase(), fresh_tc_state());

        let (chain, _server) = executable_filter_backend(&states, &BTreeMap::new()).await;
        let snapshot = executable_filter_snapshot(&asks);
        let executable = chain
            .executable_resting_asks(&snapshot)
            .await
            .expect("equivalent stale duplicates are safe to filter");
        assert_eq!(executable.len(), 1);
        assert_eq!(executable[0].order_id, 19);
        assert_eq!(executable[0].token_contract.as_deref(), Some(live));

        let q = crate::market::executable_quote(&executable, Some(1024), None)
            .expect("later live ask should remain executable despite stale head");
        assert!(q.complete);
        assert_eq!(q.filled_ticks, 1024);
        assert_eq!(q.fills.len(), 1);
        assert_eq!(q.fills[0].order_id, 19);
    }

    #[tokio::test]
    async fn executable_filter_keeps_live_prefix_before_stale_tail() {
        let live = "0:7969c6c6012dce3575c0547857ce83bf8001e3deedd7ea0425af3b13d5b24704";
        let stale = "0:5701d680491b6ff787c18db8e3a2ecde799e039c595bee495d14c1a78cb4de57";
        let after = "0:236cd482607c8ca4690d15cbd95b511f84a8e68bf7eb81cbc0dbe3362bd4c688";
        let starved = "0:3800000000000000000000000000000000000000000000000000000000000000";
        let asks = vec![
            parsed_ask(35, live, 100, 1024),
            parsed_ask(36, stale, 101, 1024),
            parsed_ask(37, after, 102, 1024),
            parsed_ask(38, starved, 103, 1024),
        ];
        let mut states = BTreeMap::new();
        states.insert(live.to_ascii_lowercase(), fresh_tc_state());
        states.insert(stale.to_ascii_lowercase(), used_tc_state());
        states.insert(after.to_ascii_lowercase(), fresh_tc_state());
        states.insert(starved.to_ascii_lowercase(), fresh_tc_state());
        let balances = BTreeMap::from([(
            starved.to_ascii_lowercase(),
            crate::params::matched_buy_reserve_raw(2, false, false) - 1,
        )]);

        let (chain, _server) = executable_filter_backend(&states, &balances).await;
        let snapshot = executable_filter_snapshot(&asks);
        let executable = chain
            .executable_resting_asks(&snapshot)
            .await
            .expect("live prefix before a stale tail remains executable");
        assert_eq!(executable.len(), 2);
        assert_eq!(executable[0].order_id, 35);
        assert_eq!(executable[0].token_contract.as_deref(), Some(live));
        assert_eq!(executable[1].order_id, 37);
        assert_eq!(executable[1].token_contract.as_deref(), Some(after));
    }

    #[tokio::test]
    async fn model_only_buy_preflight_rejects_live_ask_after_stale_head() {
        let closed = "0:5701d680491b6ff787c18db8e3a2ecde799e039c595bee495d14c1a78cb4de57";
        let live = "0:7969c6c6012dce3575c0547857ce83bf8001e3deedd7ea0425af3b13d5b24704";
        let asks = vec![
            parsed_ask(14, closed, 100, 1024),
            parsed_ask(15, closed, 100, 1024),
            parsed_ask(35, live, 100, 1024),
        ];
        let mut states = BTreeMap::new();
        states.insert(live.to_ascii_lowercase(), fresh_tc_state());
        let (chain, _server) = executable_filter_backend(&states, &BTreeMap::new()).await;
        let snapshot = executable_filter_snapshot(&asks);
        let executable = chain
            .executable_resting_asks(&snapshot)
            .await
            .expect("stale raw rows are skipped in executable depth");
        assert_eq!(executable.len(), 1);
        assert_eq!(executable[0].order_id, 35);
        let q = crate::market::executable_quote(&executable, Some(1024), None)
            .expect("later live ask should quote");
        assert!(q.complete);
        assert_eq!(q.fills.len(), 1);
        assert_eq!(q.fills[0].order_id, 35);

        let err =
            selected_model_buy_ask_matching_executable_depth(&asks, &executable, 100, 1024, NOW)
                .expect_err("raw head blocks later executable ask for submit");
        assert!(err.contains("raw order-book matcher would select"), "{err}");
        assert!(err.contains("order "), "{err}");
        assert!(err.contains("executable quote selected order "), "{err}");
        assert!(err.contains("Refusing to send escrow"), "{err}");
    }

    #[tokio::test]
    async fn executable_filter_skips_unreadable_raw_row_but_preflight_rejects_mismatch() {
        let unreadable = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let live = "0:2222000000000000000000000000000000000000000000000000000000000000";
        let raw_asks = vec![
            parsed_ask(10, unreadable, 100, 1024),
            parsed_ask(11, live, 100, 1024),
        ];
        let raw_depth_ticks: u128 = raw_asks.iter().map(|ask| ask.ticks).sum();
        assert_eq!(raw_asks.len(), 2);
        assert_eq!(raw_depth_ticks, 2048);

        let mut states = BTreeMap::new();
        states.insert(live.to_ascii_lowercase(), fresh_tc_state());
        let (chain, _server) = executable_filter_backend(&states, &BTreeMap::new()).await;
        let snapshot = executable_filter_snapshot(&raw_asks);
        let executable = chain
            .executable_resting_asks(&snapshot)
            .await
            .expect("unreadable raw rows are skipped in quote executable depth");
        assert_eq!(executable.len(), 1);
        assert_eq!(executable[0].order_id, 11);
        assert_eq!(executable[0].token_contract.as_deref(), Some(live));

        let quote = crate::market::executable_quote(&executable, Some(1024), None)
            .expect("quote still fills the later live ask");
        assert!(quote.complete);
        assert_eq!(quote.filled_ticks, 1024);
        assert_eq!(quote.fills.len(), 1);
        assert_eq!(quote.fills[0].order_id, 11);
        assert_eq!(quote.fills[0].token_contract, live);

        let err = selected_model_buy_ask_matching_executable_depth(
            &raw_asks,
            &executable,
            100,
            1024,
            NOW,
        )
        .expect_err("raw unreadable head blocks later executable ask for submit");
        assert!(err.contains("raw order-book matcher would select"), "{err}");
        assert!(err.contains("order "), "{err}");
        assert!(err.contains("executable quote selected order "), "{err}");
    }

    #[test]
    fn model_only_buy_preflight_rejects_skip_only_later_quote_selection() {
        let closed = "0:5701d680491b6ff787c18db8e3a2ecde799e039c595bee495d14c1a78cb4de57";
        let live = "0:7969c6c6012dce3575c0547857ce83bf8001e3deedd7ea0425af3b13d5b24704";
        let asks = vec![
            parsed_ask(14, closed, 100, 1024),
            parsed_ask(15, closed, 100, 1024),
            parsed_ask(35, live, 100, 1024),
        ];
        let skip_only_executable = vec![parsed_ask(35, live, 100, 1024)];

        let err = selected_model_buy_ask_matching_executable_depth(
            &asks,
            &skip_only_executable,
            100,
            1024,
            NOW,
        )
        .expect_err("model-only preflight must not follow skip-only executable depth");
        assert!(err.contains("raw order-book matcher would select"), "{err}");
        assert!(err.contains("order "), "{err}");
        assert!(err.contains("executable quote selected order "), "{err}");
    }

    #[tokio::test]
    async fn model_only_buy_preflight_accepts_when_raw_head_matches_quote() {
        let live = "0:7969c6c6012dce3575c0547857ce83bf8001e3deedd7ea0425af3b13d5b24704";
        let asks = vec![parsed_ask(35, live, 100, 1024)];
        let mut states = BTreeMap::new();
        states.insert(live.to_ascii_lowercase(), fresh_tc_state());
        let (chain, _server) = executable_filter_backend(&states, &BTreeMap::new()).await;
        let snapshot = executable_filter_snapshot(&asks);
        let executable = chain
            .executable_resting_asks(&snapshot)
            .await
            .expect("fresh ask remains executable");

        let selected =
            selected_model_buy_ask_matching_executable_depth(&asks, &executable, 100, 1024, NOW)
                .expect("raw matcher and executable quote select the same ask");
        assert_eq!(selected.order_id, 35);
        assert_eq!(selected.token_contract.as_deref(), Some(live));
    }

    #[test]
    fn executable_book_listing_returns_multiple_fresh_rows() {
        let first = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let second = "0:2222000000000000000000000000000000000000000000000000000000000000";
        let asks = vec![
            parsed_ask(11, first, 100, 10),
            parsed_ask(12, second, 101, 12),
        ];

        let (rows, reason) =
            submit_safe_executable_book_asks(&asks, &asks, 101, 8, ASK_OBSERVED_AT)
                .expect("listing is safe");

        assert!(reason.is_none(), "{reason:?}");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].token_contract.as_deref(), Some(first));
        assert_eq!(rows[1].token_contract.as_deref(), Some(second));
    }

    /// the operator-visible contradiction: `dexdo executable-book` listed SELL 11 -- 956 ticks,
    /// deadline `1785678525` -- as available depth 779 seconds after it lapsed. The on-chain matcher
    /// had already stopped accepting it.
    #[test]
    fn executable_book_listing_never_lists_a_lapsed_ask() {
        let lapsed = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let asks = vec![parsed_ask_with_deadline(
            11,
            lapsed,
            5_000_000_000,
            956,
            LAPSED_ASK_DEADLINE,
        )];

        let (rows, reason) =
            submit_safe_executable_book_asks(&asks, &asks, 5_000_000_000, 8, ASK_OBSERVED_AT)
                .expect("a lapsed ask is an empty book, not a duplicate-book error");

        assert!(rows.is_empty(), "{rows:?}");
        // The buyer-visible state carries no stale-row details or cleanup advice.
        let reason = reason.expect("an all-lapsed book carries a reason");
        assert!(reason.contains("no matchable ask"), "{reason}");
        assert!(!reason.contains("expired"), "{reason}");
        assert!(!reason.contains(&ASK_OBSERVED_AT.to_string()), "{reason}");
    }

    /// The same ask, the same book, one second earlier: the clock is what decides, and the row is
    /// listed right up to the deadline second the contract itself treats as expired.
    #[test]
    fn executable_book_listing_lists_the_same_ask_before_its_deadline() {
        let ask = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let asks = vec![parsed_ask_with_deadline(
            11,
            ask,
            5_000_000_000,
            956,
            LAPSED_ASK_DEADLINE,
        )];

        let (rows, reason) = submit_safe_executable_book_asks(
            &asks,
            &asks,
            5_000_000_000,
            8,
            LAPSED_ASK_DEADLINE - 1,
        )
        .expect("listing is safe");
        assert!(reason.is_none(), "{reason:?}");
        assert_eq!(rows.len(), 1);

        let (rows, _) =
            submit_safe_executable_book_asks(&asks, &asks, 5_000_000_000, 8, LAPSED_ASK_DEADLINE)
                .expect("listing is safe");
        assert!(
            rows.is_empty(),
            "the deadline second is already expired: {rows:?}"
        );
    }

    /// A lapsed row must not become a listing blocker. The on-chain matcher sweeps expired makers
    /// inline as it crosses, so the live ask queued behind a dead cheaper one is still reachable --
    /// hiding it would wedge the book on an order nobody can trade with.
    #[test]
    fn executable_book_listing_lists_the_live_ask_behind_a_lapsed_cheaper_one() {
        let lapsed = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let live = "0:2222000000000000000000000000000000000000000000000000000000000000";
        let raw_asks = vec![
            parsed_ask_with_deadline(11, lapsed, 100, 956, LAPSED_ASK_DEADLINE),
            parsed_ask(12, live, 101, 12),
        ];
        let executable_asks = vec![parsed_ask(12, live, 101, 12)];

        let (rows, reason) =
            submit_safe_executable_book_asks(&raw_asks, &executable_asks, 101, 8, ASK_OBSERVED_AT)
                .expect("listing is safe");

        assert!(reason.is_none(), "{reason:?}");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].token_contract.as_deref(), Some(live));
    }

    /// A SELL commits no collateral, so `PrivateNote` refuses `ttl == 0`: an ask with no deadline is
    /// malformed and is never listed as depth, however fresh its deal TokenContract looks.
    #[test]
    fn executable_book_listing_never_lists_an_ask_with_no_deadline() {
        let malformed = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let asks = vec![parsed_ask_with_deadline(11, malformed, 100, 956, 0)];

        let (rows, reason) =
            submit_safe_executable_book_asks(&asks, &asks, 101, 8, ASK_OBSERVED_AT)
                .expect("a malformed ask is an empty book, not an error");

        assert!(rows.is_empty(), "{rows:?}");
        assert!(reason.is_some());
    }

    #[test]
    fn executable_book_listing_hides_rows_after_stale_cheaper_blocker() {
        let stale = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let live = "0:2222000000000000000000000000000000000000000000000000000000000000";
        let raw_asks = vec![
            parsed_ask(11, stale, 100, 10),
            parsed_ask(12, live, 101, 12),
        ];
        let executable_asks = vec![parsed_ask(12, live, 101, 12)];

        let (rows, reason) =
            submit_safe_executable_book_asks(&raw_asks, &executable_asks, 101, 8, ASK_OBSERVED_AT)
                .expect("stale blocker is an empty executable book, not a duplicate-book error");

        assert!(rows.is_empty(), "{rows:?}");
        let reason = reason.expect("empty stale-blocked list carries reason");
        assert!(reason.contains("non-executable order "), "{reason}");
        assert!(reason.contains("Refusing to list"), "{reason}");
    }

    #[test]
    fn executable_book_listing_keeps_safe_prefix_before_stale_tail() {
        let first = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let stale = "0:2222000000000000000000000000000000000000000000000000000000000000";
        let hidden = "0:3333000000000000000000000000000000000000000000000000000000000000";
        let raw_asks = vec![
            parsed_ask(11, first, 100, 10),
            parsed_ask(12, stale, 101, 12),
            parsed_ask(13, hidden, 102, 12),
        ];
        let executable_asks = vec![
            parsed_ask(11, first, 100, 10),
            parsed_ask(13, hidden, 102, 12),
        ];

        let (rows, reason) =
            submit_safe_executable_book_asks(&raw_asks, &executable_asks, 102, 8, ASK_OBSERVED_AT)
                .expect("safe prefix can still be listed");

        assert!(reason.is_none(), "{reason:?}");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].token_contract.as_deref(), Some(first));
    }

    /// A cheaper ask too small for the request does NOT hide the larger asks behind it.

    /// `_match` skips an AON-size-incompatible maker and keeps walking
    /// (`contracts/airegistry/InferenceOrderBook.sol:1056`), so those rows are reachable and belong in
    /// the listing. This test used to assert the opposite -- that the short ask blocks everything
    /// behind it -- and that is what a live run hit: a two-tick ask at a lower price made a book with
    /// a five-tick ask read as "nothing to match with", and no ceiling brought it back.
    #[test]
    fn executable_book_listing_walks_past_an_ask_too_small_for_the_request() {
        let short_head = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let reachable = "0:2222000000000000000000000000000000000000000000000000000000000000";
        let asks = vec![
            parsed_ask(11, short_head, 100, 1),
            parsed_ask(12, reachable, 101, 8),
        ];

        let (rows, reason) =
            submit_safe_executable_book_asks(&asks, &asks, 101, 8, ASK_OBSERVED_AT)
                .expect("listing is safe");

        assert!(reason.is_none(), "{reason:?}");
        assert_eq!(
            rows.iter().map(|r| r.order_id).collect::<Vec<_>>(),
            vec![12],
            "the ask that carries the request must be listed, the short one must not: {rows:?}"
        );
    }

    /// Every crossing ask is short: nothing is listed, and the reason names the size, not the price.
    #[test]
    fn executable_book_listing_reports_capacity_when_no_ask_carries_the_request() {
        let short = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let asks = vec![parsed_ask(11, short, 100, 1)];

        let (rows, reason) =
            submit_safe_executable_book_asks(&asks, &asks, 101, 8, ASK_OBSERVED_AT)
                .expect("listing is safe");

        assert!(rows.is_empty(), "{rows:?}");
        let reason = reason.expect("empty list carries a reason");
        assert!(reason.contains("refusing multi-ask fill"), "{reason}");
        assert!(reason.contains("order "), "{reason}");
    }

    /// observed live on the 4.0.35 acceptance campaign: `dexdo executable-book` printed
    /// `none=true no_executable_ask=true` for `0:d462b6a4...` while `dexdo buyer`, on the same book at
    /// the same `--max-price-per-tick 1` seconds later, refused with `empty_model_book`.
    /// Two surfaces, one book, contradictory answers -- `no_executable_ask` reads as "raise your
    /// ceiling", which on a literally empty book is advice the operator cannot act on.

    /// The proof is AGREEMENT, not wording: for every state, the refusal the listing produces
    /// and the refusal the buy preflight produces are run through the one classifier and must land
    /// on the same class. A second classifier on either side is what created this defect, so a test
    /// that only checked one side's string would not have caught it.
    #[test]
    fn executable_book_and_buy_preflight_agree_on_the_refusal_class() {
        type RefusalCase = (
            &'static str,
            Vec<crate::market::OrderBookOrder>,
            Vec<crate::market::OrderBookOrder>,
            u128,
            &'static str,
        );

        let tc = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let other_tc = "0:2222000000000000000000000000000000000000000000000000000000000000";
        let ticks = 8;
        let cases: Vec<RefusalCase> = vec![
            (
                "book holds no resting ask at all",
                Vec::new(),
                Vec::new(),
                101,
                crate::params::EMPTY_MODEL_BOOK_CLASS,
            ),
            (
                "the only crossing ask is past its own deadline",
                vec![parsed_ask_with_deadline(
                    11,
                    tc,
                    100,
                    956,
                    LAPSED_ASK_DEADLINE,
                )],
                Vec::new(),
                101,
                crate::params::NO_EXECUTABLE_ASK_CLASS,
            ),
            (
                "the head ask crosses but is smaller than the request",
                vec![parsed_ask(11, tc, 100, 1)],
                vec![parsed_ask(11, tc, 100, 1)],
                101,
                crate::params::INSUFFICIENT_HEAD_ASK_CLASS,
            ),
            (
                "every resting ask is priced above the ceiling",
                vec![parsed_ask(11, tc, 200, 64)],
                vec![parsed_ask(11, tc, 200, 64)],
                101,
                crate::params::NO_EXECUTABLE_ASK_CLASS,
            ),
            (
                "rows rest and cross, none of them is executable",
                vec![parsed_ask(11, tc, 100, 64)],
                vec![parsed_ask(12, other_tc, 100, 64)],
                101,
                crate::params::NO_EXECUTABLE_ASK_CLASS,
            ),
        ];

        for (label, raw_asks, executable_asks, max_price_per_tick, expected_class) in cases {
            let preflight = selected_model_buy_ask_matching_executable_depth(
                &raw_asks,
                &executable_asks,
                max_price_per_tick,
                ticks,
                ASK_OBSERVED_AT,
            )
            .expect_err(&format!("{label}: this book must refuse the buy"));
            let (rows, listing) = submit_safe_executable_book_asks(
                &raw_asks,
                &executable_asks,
                max_price_per_tick,
                ticks,
                ASK_OBSERVED_AT,
            )
            .expect(label);

            assert!(rows.is_empty(), "{label}: {rows:?}");
            let listing =
                listing.unwrap_or_else(|| panic!("{label}: an empty listing carries a reason"));
            let listing_class = buy_refusal_class(&listing);
            let preflight_class = buy_refusal_class(&preflight);

            assert_eq!(
                listing_class, preflight_class,
                "{label}: executable-book says {listing_class} ({listing}) where the buy preflight \
                 says {preflight_class} ({preflight})"
            );
            assert_eq!(
                preflight_class, expected_class,
                "{label}: buy preflight named the wrong  state: {preflight}"
            );
            assert_eq!(
                listing_class, expected_class,
                "{label}: executable-book named the wrong  state: {listing}"
            );
        }
    }

    /// The empty-book class is about the RAW book, and the same phrase is produced against whichever
    /// ask set was searched: an empty EXECUTABLE set over a full raw book is "nothing here is
    /// usable", which stays the generic class. Harmonising the two surfaces must not widen
    /// `empty_model_book` onto that state on either of them.
    #[test]
    fn an_empty_executable_set_over_a_full_raw_book_is_not_an_empty_model_book() {
        let tc = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let raw_asks = vec![parsed_ask(11, tc, 100, 64)];

        let preflight = selected_model_buy_ask_matching_executable_depth(
            &raw_asks,
            &[],
            101,
            8,
            ASK_OBSERVED_AT,
        )
        .expect_err("an unreadable head is refused");
        let (_, listing) =
            submit_safe_executable_book_asks(&raw_asks, &[], 101, 8, ASK_OBSERVED_AT)
                .expect("stale blocker is an empty executable book, not an error");
        let listing = listing.expect("empty stale-blocked list carries a reason");

        assert_eq!(
            buy_refusal_class(&preflight),
            crate::params::NO_EXECUTABLE_ASK_CLASS,
            "{preflight}"
        );
        assert_eq!(
            buy_refusal_class(&listing),
            crate::params::NO_EXECUTABLE_ASK_CLASS,
            "{listing}"
        );
    }

    /// A lapsed row priced above the ceiling is still absent liquidity. Neither surface exposes it
    /// as a distinct buyer state.
    #[test]
    fn a_lapsed_ask_above_the_ceiling_is_an_empty_book_on_both_surfaces() {
        let tc = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let raw_asks = vec![parsed_ask_with_deadline(
            11,
            tc,
            5_000_000_000,
            956,
            LAPSED_ASK_DEADLINE,
        )];

        let preflight = selected_model_buy_ask_matching_executable_depth(
            &raw_asks,
            &[],
            101,
            8,
            ASK_OBSERVED_AT,
        )
        .expect_err("a book of lapsed rows refuses the buy");
        let (_, listing) =
            submit_safe_executable_book_asks(&raw_asks, &[], 101, 8, ASK_OBSERVED_AT)
                .expect("a lapsed ask is an empty book, not an error");
        let listing = listing.expect("an all-lapsed book carries a reason");

        assert_eq!(
            buy_refusal_class(&listing),
            buy_refusal_class(&preflight),
            "listing {listing} / preflight {preflight}"
        );
        assert_eq!(
            buy_refusal_class(&listing),
            crate::params::NO_EXECUTABLE_ASK_CLASS,
            "{listing}"
        );
    }

    #[test]
    fn model_only_buy_preflight_preserves_conflicting_duplicate_fail_closed() {
        let dup = "0:5701d680491b6ff787c18db8e3a2ecde799e039c595bee495d14c1a78cb4de57";
        let asks = vec![
            parsed_ask(14, dup, 100, 1024),
            parsed_ask(15, dup, 101, 1024),
        ];
        let err = selected_model_buy_ask_matching_executable_depth(&asks, &[], 101, 1024, NOW)
            .expect_err("conflicting duplicates fail before executable-depth fallback");
        assert!(err.contains("conflicting terms/state"), "{err}");
        assert!(err.contains("order_ids [14,15]"), "{err}");
    }

    #[tokio::test]
    async fn executable_filter_skips_used_duplicate_head() {
        let used = "0:1111000000000000000000000000000000000000000000000000000000000000";
        let live = "0:2222000000000000000000000000000000000000000000000000000000000000";
        let asks = vec![
            parsed_ask(1, used, 100, 1024),
            parsed_ask(2, used, 100, 1024),
            parsed_ask(3, live, 101, 1024),
        ];
        let mut states = BTreeMap::new();
        states.insert(used.to_ascii_lowercase(), used_tc_state());
        states.insert(live.to_ascii_lowercase(), fresh_tc_state());

        let (chain, _server) = executable_filter_backend(&states, &BTreeMap::new()).await;
        let snapshot = executable_filter_snapshot(&asks);
        let executable = chain
            .executable_resting_asks(&snapshot)
            .await
            .expect("used duplicate rows are non-executable depth");
        assert_eq!(executable.len(), 1);
        assert_eq!(executable[0].order_id, 3);
        assert_eq!(executable[0].token_contract.as_deref(), Some(live));
    }

    #[tokio::test]
    async fn executable_filter_rejects_conflicting_duplicate_before_state_skip() {
        let closed = "0:5701d680491b6ff787c18db8e3a2ecde799e039c595bee495d14c1a78cb4de57";
        let live = "0:7969d680491b6ff787c18db8e3a2ecde799e039c595bee495d14c1a78cb44704";
        let asks = vec![
            parsed_ask(14, closed, 100, 1024),
            parsed_ask(15, closed, 101, 1024),
            parsed_ask(19, live, 100, 1024),
        ];
        let mut states = BTreeMap::new();
        states.insert(live.to_ascii_lowercase(), fresh_tc_state());

        let (chain, _server) = executable_filter_backend(&states, &BTreeMap::new()).await;
        let snapshot = executable_filter_snapshot(&asks);
        let err = chain
            .executable_resting_asks(&snapshot)
            .await
            .expect_err("conflicting duplicates must fail closed even if their TC is stale");
        let err = err.to_string();
        assert!(err.contains("conflicting terms/state"), "{err}");
        assert!(err.contains("order_ids [14,15]"), "{err}");
    }

    #[test]
    fn buyer_target_preflight_rejects_foreign_better_ask() {
        let asks = vec![
            parsed_ask(1, "0:foreign", 900, 10),
            parsed_ask(2, "0:expected", 1000, 10),
        ];
        let err = check_expected_buy_target(&asks, "0:expected", 1000, 2, NOW).unwrap_err();
        assert!(err.contains("would match order "), "{err}");
        assert!(
            err.contains("before expected tokenContract 0:expected"),
            "{err}"
        );
    }

    /// A cheaper foreign ask that cannot carry the request is not "matched before" the named one.

    /// The buy demands the whole volume from one seller, and the book skips a maker that cannot give
    /// it (`contracts/airegistry/InferenceOrderBook.sol:1056`), so the named ask IS the one this buy
    /// crosses. The former assertion -- reject because the cheaper ask comes first -- described a
    /// partial fill that an all-or-none buy never performs.
    #[test]
    fn buyer_target_preflight_accepts_expected_behind_an_ask_too_small_to_fill() {
        let asks = vec![
            parsed_ask(1, "0:foreign", 900, 1),
            parsed_ask(2, "0:expected", 1000, 10),
        ];
        check_expected_buy_target(&asks, "0:expected", 1000, 2, NOW)
            .expect("the short cheaper ask is skipped, so the named ask is the one crossed");
    }

    #[test]
    fn buyer_target_preflight_rejects_missing_expected_ask() {
        let asks = vec![parsed_ask(4, "0:foreign", 1000, 10)];
        let err = check_expected_buy_target(&asks, "0:expected", 1000, 2, NOW).unwrap_err();
        assert!(
            err.contains("no resting ask for expected tokenContract 0:expected"),
            "{err}"
        );
        assert!(err.contains("would match"), "{err}");
    }

    #[test]
    fn buyer_target_preflight_rejects_unmatchable_expected_ask() {
        let asks = vec![parsed_ask(5, "0:expected", 1000, 1)];
        let err = check_expected_buy_target(&asks, "0:expected", 1000, 2, NOW).unwrap_err();
        assert!(err.contains("refusing multi-ask fill"), "{err}");
        assert!(err.contains("has only 1 ticks"), "{err}");
    }

    #[test]
    fn buyer_target_preflight_accepts_equivalent_duplicate_active_tc_asks() {
        let asks = vec![
            parsed_ask(1, "0:expected", 1000, 2),
            parsed_ask(2, "0:EXPECTED", 1000, 2),
        ];
        assert!(check_expected_buy_target(&asks, "0:expected", 1000, 2, NOW).is_ok());
    }

    #[test]
    fn buyer_target_preflight_rejects_conflicting_duplicate_active_tc_asks() {
        let asks = vec![
            parsed_ask(1, "0:expected", 1000, 2),
            parsed_ask(2, "0:EXPECTED", 1000, 3),
        ];
        let err = check_expected_buy_target(&asks, "0:expected", 1000, 2, NOW).unwrap_err();
        assert!(err.contains("conflicting terms/state"), "{err}");
    }
}

/// wiring: the production selection seam, not a private helper.

/// The unit tests above prove the predicate; they inject `now` and so would stay green if the
/// production seam passed a cached value, passed zero, or dropped the clock read entirely. This
/// drives `RealChainBackend::submit_safe_model_buy_ask` -- the entry point the buyer's quote and its
/// pre-submit re-check both go through -- against the REAL system clock, and observes the refusal
/// before any chain I/O and therefore before any money-moving POST.
#[cfg(test)]
mod expired_ask_selection_wiring_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn manifest() -> std::path::PathBuf {
        crate::params::committed_manifest_for_tests()
    }

    /// An endpoint that answers nothing and counts every connection handed to it. Any chain read
    /// the backend attempts lands here, so a zero count is proof that none was attempted.
    async fn counting_endpoint() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind counting endpoint");
        let address = listener.local_addr().expect("counting endpoint address");
        let hits = Arc::new(AtomicUsize::new(0));
        let task_hits = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            while let Ok(Ok((socket, _))) =
                tokio::time::timeout(std::time::Duration::from_millis(500), listener.accept()).await
            {
                task_hits.fetch_add(1, Ordering::SeqCst);
                drop(socket);
            }
        });
        (format!("http://{address}"), hits, task)
    }

    fn snapshot_with(ask: OrderBookOrder) -> OrderBookSnapshot {
        OrderBookSnapshot {
            frame_model: "qwen--qwen3--32b".to_string(),
            model_hash: "0".repeat(64),
            order_book: format!("0:{}", "a".repeat(64)),
            stats: Some(OrderBookStats {
                next_order_id: 12,
                order_count: 1,
                executed_notional: 0,
                executed_ticks: 0,
            }),
            orders: vec![ask],
        }
    }

    fn ask_with_deadline(deadline: u64) -> OrderBookOrder {
        OrderBookOrder {
            order_id: 11,
            owner_note: format!("0:{}", "e".repeat(64)),
            token_contract: Some(format!("0:{}", "b".repeat(64))),
            is_buy: false,
            price_per_tick: 5_000_000_000,
            ticks: 956,
            escrow: 0,
            deadline,
            flags: 0,
            timestamp: 0,
        }
    }

    fn real_unix_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is after the unix epoch")
            .as_secs()
    }

    #[tokio::test]
    async fn production_selection_reports_no_liquidity_before_any_chain_read() {
        let (endpoint, hits, server) = counting_endpoint().await;
        let chain = RealChainBackend::connect_with_endpoint(manifest(), Some(&endpoint))
            .expect("backend against the counting endpoint");

        // Expired against the real clock by the same 779 seconds as the live incident. Nothing in
        // the snapshot says so: only a fresh clock read inside the production seam can tell.
        let snapshot = snapshot_with(ask_with_deadline(real_unix_now() - 779));

        let error = chain
            .submit_safe_model_buy_ask(&snapshot, 2, 5_000_000_000)
            .await
            .expect_err("an all-lapsed book has no liquidity");
        let rendered = format!("{error:#}");

        assert!(
            rendered.contains(crate::params::NO_EXECUTABLE_ASK_CLASS),
            "{rendered}"
        );
        assert!(!rendered.contains("expired"), "{rendered}");
        assert!(!rendered.contains("clean/cancel"), "{rendered}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "the refusal must precede every chain read, so no escrow path is ever entered: {rendered}"
        );

        server.abort();
    }

    /// An expired-only raw book is indistinguishable to the buyer from any other book with no live
    /// liquidity. Its internal stale rows and cleanup mechanics are not operator advice.
    #[tokio::test]
    async fn an_expired_only_book_has_no_special_refusal_or_retry_advice() {
        let (endpoint, _hits, server) = counting_endpoint().await;
        let chain = RealChainBackend::connect_with_endpoint(manifest(), Some(&endpoint))
            .expect("backend against the counting endpoint");
        let deadline = real_unix_now() - 779;

        let error = chain
            .submit_safe_model_buy_ask(
                &snapshot_with(ask_with_deadline(deadline)),
                2,
                5_000_000_000,
            )
            .await
            .expect_err("an all-lapsed book has no liquidity");
        let rendered = format!("{error:#}");

        assert!(
            rendered.contains(crate::params::NO_EXECUTABLE_ASK_CLASS),
            "the refusal must be ordinary no liquidity: {rendered}"
        );
        assert!(
            !rendered.contains("expired") && !rendered.contains(&deadline.to_string()),
            "stale-row details must not leak into the refusal: {rendered}"
        );
        assert!(
            !rendered.contains("Retry after") && !rendered.contains("clean/cancel"),
            "the refusal must not advise an ineffective retry or cleanup: {rendered}"
        );

        server.abort();

        // The adjacent control: a book whose only ask is LIVE but priced above the ceiling is an
        // ordinary no-match and must keep that class, so the new class cannot swallow the old one.
        // Taken at the selector, not the seam: a live ask is carried into a real chain read, which
        // the counting endpoint above cannot answer.
        let dear = OrderBookOrder {
            price_per_tick: 9_000_000_000,
            ..ask_with_deadline(real_unix_now() + 3_600)
        };
        let ceiling_reason = selected_model_buy_ask(&[dear], 5_000_000_000, 2, real_unix_now())
            .expect_err("an ask above the ceiling is still refused");
        assert!(!ceiling_reason.contains("expired"), "{ceiling_reason}");
        assert_eq!(
            buy_refusal_class(&ceiling_reason),
            crate::params::NO_EXECUTABLE_ASK_CLASS,
            "a price refusal must stay an ordinary no-match: {ceiling_reason}"
        );
    }

    /// the operator's next step differs in every state a buy can be refused in, and three of
    /// those states were sharing one name.

    /// `no_executable_ask` reads as "raise your ceiling". For a head ask that crosses but is too
    /// small that is the wrong step -- the price is already right and the step is fewer ticks -- and
    /// for an empty book there is nothing a ceiling can reach at all; only a seller posting changes
    /// it. Both are split out here, at the one place that holds BOTH the raw and the executable ask
    /// set, because that is what tells "there is nothing here" apart from "nothing here is usable"
    /// -- the state that keeps the generic name, and whose next step is neither of the other two.
    #[tokio::test]
    async fn the_buy_refusal_names_an_empty_book_and_an_undersized_head_apart_from_a_plain_no_match(
    ) {
        let (endpoint, hits, server) = counting_endpoint().await;
        let chain = RealChainBackend::connect_with_endpoint(manifest(), Some(&endpoint))
            .expect("backend against the counting endpoint");

        // The empty book is taken at the production seam: with no ask there is no TokenContract to
        // read, so the whole verdict is reached before any chain read -- and a zero count is what
        // proves the operator's answer did not depend on one.
        let live = ask_with_deadline(real_unix_now() + 3_600);
        let empty = OrderBookSnapshot {
            orders: Vec::new(),
            ..snapshot_with(live.clone())
        };
        let error = chain
            .submit_safe_model_buy_ask(&empty, 2, 5_000_000_000)
            .await
            .expect_err("a book with no ask in it cannot fill a buy");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains(crate::params::EMPTY_MODEL_BOOK_CLASS),
            "an empty book must be named as one: {rendered}"
        );
        assert!(
            !rendered.contains(crate::params::NO_EXECUTABLE_ASK_CLASS),
            "an empty book is not a book of unusable rows: {rendered}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "the refusal must precede every chain read: {rendered}"
        );
        server.abort();

        // The remaining states carry a live ask, which the seam would take into a real chain read
        // the counting endpoint cannot answer, so they are taken at the selector `submit_safe_model_buy_ask`
        // hands its verdict to -- the same place this file's existing price control is taken.
        let now = real_unix_now();
        let undersized = OrderBookOrder {
            ticks: 1,
            ..ask_with_deadline(now + 3_600)
        };
        let head_reason = selected_model_buy_ask_matching_executable_depth(
            std::slice::from_ref(&undersized),
            std::slice::from_ref(&undersized),
            5_000_000_000,
            2,
            now,
        )
        .expect_err("a head ask smaller than the request cannot fill it");
        assert_eq!(
            buy_refusal_class(&head_reason),
            crate::params::INSUFFICIENT_HEAD_ASK_CLASS,
            "a head ask short only on size is not a no-match: {head_reason}"
        );

        // The control the empty-book name must not swallow: the raw book is full and nothing in it
        // is executable. The rows ARE there, so waiting for a seller is the wrong advice.
        let unusable_reason = selected_model_buy_ask_matching_executable_depth(
            std::slice::from_ref(&live),
            &[],
            5_000_000_000,
            2,
            now,
        )
        .expect_err("a book whose rows are none of them executable cannot fill a buy");
        assert_eq!(
            buy_refusal_class(&unusable_reason),
            crate::params::NO_EXECUTABLE_ASK_CLASS,
            "an empty executable set over a full book is the generic no-match: {unusable_reason}"
        );

        // And the two states that already had names keep them, through the same selector.
        let dear = OrderBookOrder {
            price_per_tick: 9_000_000_000,
            ..ask_with_deadline(now + 3_600)
        };
        let ceiling_reason = selected_model_buy_ask_matching_executable_depth(
            std::slice::from_ref(&dear),
            std::slice::from_ref(&dear),
            5_000_000_000,
            2,
            now,
        )
        .expect_err("an ask above the ceiling is refused");
        assert_eq!(
            buy_refusal_class(&ceiling_reason),
            crate::params::NO_EXECUTABLE_ASK_CLASS,
            "a price refusal must stay an ordinary no-match: {ceiling_reason}"
        );

        let lapsed = ask_with_deadline(now - 779);
        let expired_reason = selected_model_buy_ask_matching_executable_depth(
            std::slice::from_ref(&lapsed),
            std::slice::from_ref(&lapsed),
            5_000_000_000,
            2,
            now,
        )
        .expect_err("an expired crossing ask is refused");
        assert_eq!(
            buy_refusal_class(&expired_reason),
            crate::params::NO_EXECUTABLE_ASK_CLASS,
            "an all-lapsed book is ordinary no liquidity: {expired_reason}"
        );
    }

    /// The clock that decides WHAT TO BUY must be sampled after the awaited chain reads.

    /// No behavioural test can reach this: offline, `executable_resting_asks` returns `Ok` only
    /// when it has nothing to read, so a live ask can never be held across a real await. Reusing
    /// the pre-read sample is therefore invisible to every other test in this file -- verified by
    /// mutation -- which is why the ordering is pinned here, in the one place it lives. Same
    /// technique as `every_real_buy_submit_has_a_finite_deadline_guard_before_the_money_write`.
    #[test]
    fn the_selection_clock_is_sampled_after_the_awaited_chain_reads() {
        let source = include_str!("backends.rs");
        // Every anchor is newline-and-indent prefixed so it matches a declaration or a statement,
        // never the copy of itself that this test carries as a string literal. Without that the
        // slice below starts inside this very module - which sits earlier in the file than the
        // function - and the test passes by matching its own literals in their written order.
        const ANCHOR: &str = "\n    async fn submit_safe_model_buy_ask_with_clock(";
        assert_eq!(
            source.matches(ANCHOR).count(),
            1,
            "the anchor must identify exactly one declaration"
        );
        let body = source
            .split_once(ANCHOR)
            .expect("submit_safe_model_buy_ask exists")
            .1;
        let body = body
            .split_once("\n    pub async fn ")
            .map_or(body, |(body, _)| body);

        let fetch = body
            .find("\n        let fetch_now = clock()?;")
            .expect("a fetch-time clock sample");
        let chain_read = body
            .find(".executable_resting_asks_for_fill(")
            .expect("the executable-depth chain read");
        let selection_clock = body
            .find("\n        let now = clock()?;")
            .expect("a selection-time clock sample");
        let selection = body
            .find("\n        let error = match selected_model_buy_ask_matching_executable_depth(")
            .expect("the final selection");

        assert!(
            fetch < chain_read,
            "the fetch filter must be chosen before the chain read it narrows"
        );
        assert!(
            chain_read < selection_clock,
            "the selection clock must be re-sampled AFTER the awaited chain reads, or an ask that \
             expires while the TC state and balance are read is still accepted"
        );
        assert!(
            selection_clock < selection,
            "the fresh sample must be the one selection receives"
        );
    }

    /// E2E-ROW: E2E-GUARD-11/L0

    /// No buy submit reaches a money write without a finite deadline guard ahead of it -- proven by
    /// DISPATCH, on the production entry point, not by re-testing the guard function.

    /// `validate_cli_buy_deadline` is already known-correct (`buy_deadline_policy_tests` above).
    /// That proves nothing about whether anything CALLS it, and a correct guard nothing calls is the
    /// failure mode this row exists for. So the observable here is not a return value but the
    /// counting endpoint: `place_buy_by_model` is the real `ChainBackend` method the CLI drives, and
    /// its guard sits ahead of every chain read, so a refused deadline must leave the socket
    /// untouched -- no money POST, and not even the preflight reads that precede one.

    /// The live control below is what makes the zero mean something: with a valid deadline the same
    /// call on the same backend does reach the endpoint. Without it, a zero count would be equally
    /// consistent with a harness that cannot reach a write at all.
    #[tokio::test]
    async fn every_real_buy_submit_has_a_finite_deadline_guard_before_the_money_write() {
        // The exact escrow this order requires. A surplus is refused by the headroom check,
        // which sits between the deadline guard and the chain reads -- with a wrong figure the
        // control below would never reach the network and would "prove" the guard by accident.
        const GUARD_11_ESCROW: u128 = 10_250_000_000;
        assert_eq!(
            GUARD_11_ESCROW,
            crate::market::required_escrow_for_buy(2, 5_000_000_000),
            "the control must be refusable only by the deadline guard, never by escrow headroom"
        );
        let now = buy_deadline_now_secs().expect("system clock");
        // GTC (the contract permits it, the strict CLI policy does not), the present instant, and the
        // past. Each is a deadline that is not a finite future time.
        for deadline in [0, now, now - 1] {
            let (endpoint, hits, server) = counting_endpoint().await;
            let chain = RealChainBackend::connect_with_endpoint(manifest(), Some(&endpoint))
                .expect("backend against the counting endpoint");
            let backend = RealBuyerBackend::new(
                chain,
                Address::parse(&format!("0:{}", "c".repeat(64))).expect("buyer note address"),
                KeyPair::generate(),
                "0".repeat(64),
                crate::params::TICK_SIZE,
                5_000_000_000,
                2,
                GUARD_11_ESCROW,
            );

            let error = backend
                .place_buy_by_model(
                    &LocalNote::generate(),
                    2,
                    5_000_000_000,
                    GUARD_11_ESCROW,
                    0,
                    deadline,
                )
                .await
                .expect_err("a buy submit must refuse a deadline that is not a finite future time");
            let rendered = format!("{error:#}");

            assert!(
                rendered.contains("deadline"),
                "the refusal must name the deadline policy it enforced: {rendered}"
            );
            assert_eq!(
                hits.load(Ordering::SeqCst),
                0,
                "deadline {deadline} was refused, so nothing may have reached the network -- not the \
                 money POST and not the preflight reads before it: {rendered}"
            );

            server.abort();
        }

        // The control. Same backend, same call, only the deadline is now a finite future time: the
        // call still fails (nothing answers behind the counting endpoint) but it fails LATER, having
        // reached the chain. That is what proves the zeros above are a fact about the guard.
        let (endpoint, hits, server) = counting_endpoint().await;
        let chain = RealChainBackend::connect_with_endpoint(manifest(), Some(&endpoint))
            .expect("backend against the counting endpoint");
        let backend = RealBuyerBackend::new(
            chain,
            Address::parse(&format!("0:{}", "c".repeat(64))).expect("buyer note address"),
            KeyPair::generate(),
            "0".repeat(64),
            crate::params::TICK_SIZE,
            5_000_000_000,
            2,
            GUARD_11_ESCROW,
        );
        let live = canonical_cli_buy_deadline("GUARD-11 control").expect("canonical BUY deadline");

        let error = backend
            .place_buy_by_model(
                &LocalNote::generate(),
                2,
                5_000_000_000,
                GUARD_11_ESCROW,
                0,
                live,
            )
            .await
            .expect_err("the counting endpoint serves no chain data");
        let rendered = format!("{error:#}");

        assert!(
            !rendered.contains("must be strictly later than current unix time")
                && !rendered.contains("requests GTC"),
            "a finite future deadline must not be refused by the deadline guard: {rendered}"
        );
        assert!(
            hits.load(Ordering::SeqCst) > 0,
            "the control must reach the chain, or the zero counts above prove nothing about the \
             guard: {rendered}"
        );

        server.abort();
    }

    /// A resume-only adapter has no operator-selected buy ceiling. That absence must remain data,
    /// not be replaced with a cheap synthetic order: even the legacy direct-buy entry point refuses
    /// before its first chain read, so it cannot reach a money POST.
    #[tokio::test]
    async fn resume_only_buyer_backend_cannot_place_a_fresh_direct_buy() {
        let (endpoint, hits, server) = counting_endpoint().await;
        let chain = RealChainBackend::connect_with_endpoint(manifest(), Some(&endpoint))
            .expect("backend against the counting endpoint");
        let backend = RealBuyerBackend::new_with_direct_buy_budget(
            chain,
            Address::parse(&format!("0:{}", "c".repeat(64))).expect("buyer note address"),
            KeyPair::generate(),
            "0".repeat(64),
            crate::params::TICK_SIZE,
            None,
        );

        let error = backend
            .place_buy(&format!("0:{}", "d".repeat(64)), &LocalNote::generate())
            .await
            .expect_err("a resume-only backend must refuse a fresh BUY");
        let rendered = format!("{error:#}");

        assert!(
            rendered.contains("without an explicit price"),
            "the refusal must identify the missing operator ceiling: {rendered}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "a missing price must be refused before any chain read or money POST"
        );

        server.abort();
    }

    /// E2E-ROW: E2E-GUARD-11/LS

    /// The set of buy-submit paths is CLOSED. The behavioural row above proves two paths refuse a
    /// bad deadline; it cannot prove that a third path was not added beside them.

    /// This is deliberately not another "guard precedes write" ordering test per method. Those exist
    /// (`buyer_withdrawn_preflight_precedes_every_place_inference_buy_write`) and they enumerate from
    /// a hard-coded list, which is exactly what rots: a new submit path leaves such a test green. So
    /// the enumeration here is DERIVED from the source, and the pinned set is what must match it.

    /// `legacy_giver.rs` also calls `place_inference_buy`; that module is
    /// `#[cfg(test)]` (`chain/mod.rs`), so it is not a production
    /// path and is excluded by scanning only the two files that hold production submits.
    #[test]
    fn the_set_of_production_buy_submit_paths_is_closed_and_each_is_guarded() {
        let backends = include_str!("backends.rs");

        // Anchors are ASSEMBLED, never written whole. This module sits EARLIER in the file than the
        // functions it pins, so a verbatim copy of a declaration here is found before the
        // declaration itself by any other source-scanning test in this file -- and one of them,
        // `model_only_buy_revalidates_chosen_escrow_before_submit`, searches for exactly such a
        // literal with no newline anchor. A pin that silently breaks its neighbours is the same
        // class of defect this row is about, so it is not committed in the proof of it.
        let decl = |name: &str, receiver: &str| {
            format!("\n    async fn {name}(\n        &self,\n        {receiver}")
        };
        let short_decl = |name: &str| format!("\n    async fn {name}(");
        let call = |name: &str| format!(".{name}(");

        // (enclosing production fn, the submit call it makes, the guard that must precede it)
        let in_file: [(String, String, String); 4] = [
            // RealDealBackend
            (
                decl("place_buy", "_token_contract: &TokenContract,"),
                call("place_inference_buy"),
                "canonical_cli_buy_deadline(\"deal buyer place_buy\")".to_string(),
            ),
            // RealBuyerBackend
            (
                decl("place_buy", "token_contract: &TokenContract,"),
                call("place_inference_buy"),
                "canonical_cli_buy_deadline(\"buyer place_buy\")".to_string(),
            ),
            (
                short_decl("place_buy_by_model"),
                call("place_inference_buy"),
                "validate_cli_buy_deadline(\"buyer place_buy_by_model\", deadline)".to_string(),
            ),
            (
                short_decl("place_buy_by_model_with_submit_identity"),
                call("place_inference_buy_with_submit_identity"),
                "canonical_cli_buy_deadline(\"durable buyer place_buy_by_model\")".to_string(),
            ),
        ];

        // Every submit site in this file must be one of the four pinned above. Counting is what
        // closes the set: a fifth site added anywhere makes this fail until it is declared.

        // Counted per LINE, on the trimmed start, and not with `matches()` on the whole text: this
        // file's test modules are interleaved with production code rather than gathered at the end,
        // so there is no prefix that is "the production part", and the same call name appears inside
        // those tests as a string literal. A line whose first token is the call is a call; a line
        // beginning `.find("` or `"` is a mention of one. Indentation is not assumed, so a submit
        // added inside a deeper block is still counted.
        let sites = backends
            .lines()
            .filter(|line| {
                let line = line.trim_start();
                line.starts_with(".place_inference_buy(")
                    || line.starts_with(".place_inference_buy_with_submit_identity(")
                    || line.starts_with(".place_inference_buy_with_identity_and_cursors(")
            })
            .count();
        assert_eq!(
            sites, 4,
            "buy-submit sites in backends.rs changed; every new one needs a finite deadline guard \
             ahead of it and a line in this pin"
        );

        for (method, submit, guard) in &in_file {
            assert_eq!(
                backends.matches(method.as_str()).count(),
                1,
                "the anchor must identify exactly one declaration: {method}"
            );
            let body = backends
                .split_once(method.as_str())
                .expect("anchored method")
                .1;
            let guard_at = body
                .find(guard.as_str())
                .unwrap_or_else(|| panic!("{method} must derive or validate a BUY deadline"));
            let write_at = body
                .find(submit.as_str())
                .unwrap_or_else(|| panic!("{method} must submit {submit}"));
            assert!(
                guard_at < write_at,
                "{method} must settle its finite BUY deadline before {submit}, or escrow moves \
                 against an order whose expiry nothing checked"
            );
        }

        // The fifth production path lives in the CLI crate, and its guard is NOT in the submitting
        // function: `submit_subscription_order` is handed an already-validated deadline. That link is
        // load-bearing and invisible from here, so it is pinned from the crate that owns it --
        // `crates/dexdo/src/cli/buyer.rs::guard_11_*`. What this file can assert is that no OTHER
        // entry into the money write exists in the low-level client than the three it exposes.
        let client = include_str!("client.rs");
        for submit in [
            "\n    pub async fn place_inference_buy(",
            "\n    pub async fn place_inference_buy_with_submit_identity(",
            "\n    pub async fn place_inference_buy_with_identity_and_cursors(",
        ] {
            assert_eq!(
                client.matches(submit).count(),
                1,
                "exactly one declaration of each money-write seam: {submit}"
            );
        }
        assert_eq!(
            client
                .matches("\n    pub async fn place_inference_buy")
                .count(),
            3,
            "a fourth placeInferenceBuy seam would be a buy-submit path with no guard pinned \
             anywhere; add it to this proof before adding it to the client"
        );
    }

    #[tokio::test]
    async fn production_selection_still_reaches_the_chain_for_a_live_ask() {
        // Anchors the assertion above: with the deadline in the future the same call does consult
        // the chain, so a zero hit count is a fact about the deadline gate and not about the
        // harness being unable to reach the endpoint.
        let (endpoint, hits, server) = counting_endpoint().await;
        let chain = RealChainBackend::connect_with_endpoint(manifest(), Some(&endpoint))
            .expect("backend against the counting endpoint");

        let snapshot = snapshot_with(ask_with_deadline(real_unix_now() + 3_600));

        let error = chain
            .submit_safe_model_buy_ask(&snapshot, 2, 5_000_000_000)
            .await
            .expect_err("the counting endpoint serves no chain data");
        let rendered = format!("{error:#}");

        assert!(
            !rendered.contains("expired at unix"),
            "a live ask must not be refused as lapsed: {rendered}"
        );
        assert!(
            hits.load(Ordering::SeqCst) > 0,
            "a live candidate is carried into the executable-depth chain read: {rendered}"
        );

        server.abort();
    }
}

/// wiring: the RENDER seam, not a private helper and not a test-only copy of one.

/// `is_resting_ask` is shape-only by design. Everything that calls an ask executable is supposed to
/// go through [`RealChainBackend::executable_resting_asks`], which is the single seam behind
/// `dexdo market`, `dexdo quote`, the executable half of `dexdo executable-book` and
/// `RealBuyerBackend::discover_offers`. Both of its gates -- the deadline and the TokenContract --
/// were only ever exercised through `executable_resting_asks_by_state`, a `#[cfg(test)]` function
/// that reimplements the loop WITHOUT the deadline filter and WITHOUT the gas-health read. Deleting
/// the production deadline gate leaves every one of those tests green, which is the "correct guard
/// that nothing calls" failure this repo keeps producing.

/// So these drive the real async method against a GraphQL endpoint that answers exactly what
/// the chain answers for a destroyed account, and observe WHICH TokenContracts the seam asked about.
/// That request log is what makes an empty result mean something: a build that rendered nothing at
/// all would read nothing at all, and would fail the live-ask assertion in both tests.
#[cfg(test)]
mod executable_render_gate_wiring_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn manifest() -> std::path::PathBuf {
        crate::params::committed_manifest_for_tests()
    }

    /// The TokenContract the v0.0.21 campaign found under the book's only "executable" ask. It was
    /// BOTH conditions at once: its order had been expired for ~6.8 hours and the contract itself no
    /// longer existed on chain (account info read `null`). It carries the expired ask below, because
    /// the expiry is the verdict that has to land first.
    const INCIDENT_TC: &str = "0:3172ac116b6a0094e2f3e7ef915bb3ecb20c79a82be8bc8ecf5c7b553bfab071";
    const LAPSED_BY_SECS: u64 = 24_480;

    fn tc(marker: char) -> String {
        format!("0:{}", marker.to_string().repeat(64))
    }

    /// The bare, workchain-stripped id an account read carries: both SDK account queries -- the
    /// getter's BOC fetch and the balance read -- inline it as `account_id: "<bare>"`.
    fn bare(address: &str) -> &str {
        address.trim_start_matches("0:")
    }

    /// An endpoint that answers every account read with a null `info` -- the shape the chain returns
    /// for an account that no longer exists -- and keeps every request body it was sent.

    /// `Ok(None)` from the getter is what `token_contract_non_executable_reason` turns into
    /// "not readable by getState", so on this endpoint every TokenContract is a destroyed one.
    async fn destroyed_account_endpoint(
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind account-read endpoint");
        let address = listener
            .local_addr()
            .expect("account-read endpoint address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let task_requests = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            while let Ok(Ok((mut socket, _))) =
                tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept()).await
            {
                let Some(body) = read_request_body(&mut socket).await else {
                    continue;
                };
                task_requests
                    .lock()
                    .expect("recorded account reads")
                    .push(body);
                let payload =
                    json!({"data": {"blockchain": {"account": {"info": null}}}}).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{address}"), requests, task)
    }

    async fn read_request_body(socket: &mut tokio::net::TcpStream) -> Option<String> {
        let mut request = Vec::new();
        loop {
            let mut chunk = [0u8; 4096];
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            request.extend_from_slice(&chunk[..read]);
            let Some(headers_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let headers_end = headers_end + 4;
            let headers = String::from_utf8_lossy(&request[..headers_end]);
            let content_length = headers.lines().find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(str::trim)
                    .and_then(|value| value.parse::<usize>().ok())
            })?;
            if request.len() < headers_end + content_length {
                continue;
            }
            return Some(
                String::from_utf8_lossy(&request[headers_end..headers_end + content_length])
                    .into_owned(),
            );
        }
    }

    fn real_unix_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is after the unix epoch")
            .as_secs()
    }

    fn ask(order_id: u128, token_contract: &str, deadline: u64) -> OrderBookOrder {
        OrderBookOrder {
            order_id,
            owner_note: format!("0:{}", "e".repeat(64)),
            token_contract: Some(token_contract.to_string()),
            is_buy: false,
            price_per_tick: 1_000_000_000,
            ticks: 4,
            escrow: 0,
            deadline,
            flags: 0,
            timestamp: 0,
        }
    }

    fn book(orders: Vec<OrderBookOrder>) -> OrderBookSnapshot {
        OrderBookSnapshot {
            frame_model: "qwen--qwen3--32b".to_string(),
            model_hash: "0".repeat(64),
            order_book: format!("0:{}", "a".repeat(64)),
            stats: Some(OrderBookStats {
                next_order_id: 12,
                order_count: orders.len() as u128,
                executed_notional: 0,
                executed_ticks: 0,
            }),
            orders,
        }
    }

    fn reads(requests: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
        requests.lock().expect("recorded account reads").clone()
    }

    /// The two conditions reported, on the seam that renders them, in one book.

    /// Nothing in the snapshot says either ask is unusable: both are well-formed resting SELLs with
    /// capacity, which is all `is_resting_ask` looks at. Only a clock read taken inside the call can
    /// retire the first, and only a chain read can retire the second -- so the request log separates
    /// the two verdicts instead of letting one empty result stand for both.
    #[tokio::test]
    async fn the_render_seam_retires_an_expired_ask_before_any_read_and_a_destroyed_tokencontract_after_one(
    ) {
        let (endpoint, requests, server) = destroyed_account_endpoint().await;
        let chain = RealChainBackend::connect_with_endpoint(manifest(), Some(&endpoint))
            .expect("backend against the account-read endpoint");
        let now = real_unix_now();
        let live_ask_tc = tc('b');

        let executable = chain
            .executable_resting_asks(&book(vec![
                ask(5, INCIDENT_TC, now - LAPSED_BY_SECS),
                ask(9, &live_ask_tc, now + 3_600),
            ]))
            .await
            .expect("the render seam answers a book of unusable asks");

        assert!(
            executable.is_empty(),
            "neither a lapsed ask nor a destroyed TokenContract may be rendered executable: {executable:?}"
        );
        let requests = reads(&requests);
        assert!(
            !requests
                .iter()
                .any(|body| body.contains(bare(INCIDENT_TC))),
            "the lapsed ask must be retired by the clock, before its TokenContract is ever read: {requests:?}"
        );
        assert!(
            requests.iter().any(|body| body.contains(bare(&live_ask_tc))),
            "a live ask must reach the TokenContract-liveness read -- without this the empty result \
             above is equally consistent with a seam that renders nothing at all: {requests:?}"
        );

        server.abort();
    }

    /// the half that was still live on `dev`: the lapsed row was compared to the live one.

    /// Expiry is lazy on chain, so a seller who relists after a deadline passes leaves the dead row
    /// in the book beside the fresh one. Coalescing ran first and refused the pair as "conflicting
    /// terms/state" -- their deadlines differ, so `equivalent_resting_ask` can never accept them --
    /// and that refusal is returned for the entire book, not for the pair. One dead row therefore
    /// hid every executable ask in the market from the buyer.
    #[tokio::test]
    async fn a_lapsed_row_does_not_take_down_the_view_of_the_live_ask_that_replaced_it() {
        let (endpoint, requests, server) = destroyed_account_endpoint().await;
        let chain = RealChainBackend::connect_with_endpoint(manifest(), Some(&endpoint))
            .expect("backend against the account-read endpoint");
        let now = real_unix_now();
        let reposted = tc('c');
        let mut relisted = ask(9, &reposted, now + 3_600);
        relisted.price_per_tick = 5_000_000_000;
        relisted.ticks = 956;

        let executable = chain
            .executable_resting_asks(&book(vec![
                ask(5, &reposted, now - LAPSED_BY_SECS),
                relisted,
            ]))
            .await
            .expect("a lapsed row may not refuse the whole book on behalf of the live row");

        assert!(
            executable.is_empty(),
            "the relisted ask's TokenContract reads null on this endpoint, so it is not executable \
             either -- the point is that the seam got as far as asking: {executable:?}"
        );
        assert!(
            reads(&requests)
                .iter()
                .any(|body| body.contains(bare(&reposted))),
            "the live relist must survive the lapsed duplicate and reach the TokenContract read"
        );

        server.abort();
    }
}

/// (pure, offline-testable): is a per-deal `TokenContract` already USED (not fresh/reusable)? A fresh
/// active TC is unfunded/unopened -- all `getState` flags false, all amounts 0 -> `None`. Any of
/// `opened`/`funded`/`disputed`/`probeAccepted`, or authoritative non-zero escrow/probe/claim/owed state,
/// means a prior deal used this `(sellerPubkey, nonce)` TC; resting a new ask reverts the seller's pre-stream
/// steps (`fundDeal`/`open`) with a raw `TVM_ERROR` (`ERR_ALREADY_OPEN` 321 and kin). Returns
/// `Some(reason)` (the offending flags/amounts) when used. A malformed getter is an error, never a fresh TC.
fn token_contract_used_reason(state: DealChainState) -> Option<String> {
    // moved the field list onto the state itself: the seller's expiry relist asks the same
    // question of the same getter, and two copies of "what counts as used" would have drifted.
    state.used_reason()
}

fn check_token_contract_history_fresh_for_new_money(
    token_contract: &str,
    receipts: &TokenContractSettlementReceipts,
    currently_active: bool,
) -> Result<(), String> {
    if receipts.has_prior_lifecycle() {
        return Err(format!(
            "TokenContract {} has immutable history before its latest ContractDeployed; the \
             seller nonce was reused for a second deal at one address. Refusing before any new \
             offer or buyer escrow; use a fresh nonce and TokenContract",
            display_token_contract(token_contract)
        ));
    }
    if currently_active
        && receipts.current_lifecycle().iter().any(|receipt| {
            matches!(
                receipt.event,
                TokenContractSettlementEvent::ContractDestroyed { .. }
            )
        })
    {
        return Err(format!(
            "TokenContract {} is active but its latest indexed lifecycle is already destroyed; \
             the current ContractDeployed boundary may not be indexed yet. Refusing before any \
             new offer or buyer escrow",
            display_token_contract(token_contract)
        ));
    }
    if !currently_active && !receipts.events.is_empty() {
        return Err(format!(
            "TokenContract {} is inactive but has immutable lifecycle history; the seller nonce \
             was already used. Refusing before any new offer or buyer escrow; use a fresh nonce \
             and TokenContract",
            display_token_contract(token_contract)
        ));
    }
    Ok(())
}

fn check_selected_token_contract_unused(
    token_contract: &str,
    state: Option<DealChainState>,
) -> Result<(), String> {
    let token_contract = display_token_contract(token_contract);
    if let Some(reason) = token_contract_non_executable_reason(state) {
        return Err(format!(
            "selected TokenContract {token_contract} is {reason}; refusing to move escrow"
        ));
    }
    Ok(())
}

fn token_contract_non_executable_reason(state: Option<DealChainState>) -> Option<String> {
    let Some(state) = state else {
        return Some("not readable by getState".to_string());
    };
    token_contract_used_reason(state)
        .map(|reason| format!("already used by chain state ({reason})"))
}

#[cfg(test)]
fn test_get_state(
    funded: bool,
    opened: bool,
    probe_accepted: bool,
    disputed: bool,
    deposit: u128,
    probe_tick: u128,
    finalized_owed: u128,
) -> Value {
    json!({
        "funded": funded,
        "opened": opened,
        "probeAccepted": probe_accepted,
        "disputed": disputed,
        "deposit": deposit.to_string(),
        "probeTick": probe_tick.to_string(),
        "finalizedOwed": finalized_owed.to_string(),
        "tokensFinal": "0",
        "tokensPending": "0",
        "probeTime": "0",
        "lastClaimTime": "0",
        "disputeTime": "0",
        "fundedTime": "0"
    })
}

/// (pure, offline-testable): the note's on-chain owner key (`getDetails().ephemeralPubkey` -- what the
/// `onlyOwnerPubkey(_ephemeralPubkey)` gate checks `msg.pubkey()` against) must equal the key the client signs
/// the owner-authenticated write (`placeInferenceBuy` / `postSellOffer`) with. If the note's `_ephemeralPubkey`
/// was rotated (`changeOwner`, `PrivateNote.sol:381`) or the pool records a different/orphaned owner, that gate
/// rejects the write PRE-accept (`ERR_INVALID_SENDER` 101, dex table -- `contracts/dex/modifiers/errors.sol`) ->
/// no tx commits -> the buyer silently 300s-times out in `read_match`.
/// Returns the actionable fail-closed reason, or `None` when they match. Both keys are normalized
/// (lower-case, strip `0x`) before comparing -- the getter returns `0x...` (possibly upper-case), `public_hex()`
/// has no prefix. This is the branch-3 (non-conforming/orphaned note) guard; the async
/// [`RealChainBackend::assert_note_owner_matches`] wraps it with the on-chain `getDetails` read.
pub(super) fn note_owner_mismatch_reason(
    role: &str,
    note: &Address,
    ephemeral_onchain: Option<&str>,
    signing_pubkey_hex: &str,
) -> Option<String> {
    let norm = |s: &str| s.to_ascii_lowercase().trim_start_matches("0x").to_string();
    let signing = norm(signing_pubkey_hex);
    let onchain = ephemeral_onchain.unwrap_or("<none>");
    if !signing.is_empty() && norm(onchain) == signing {
        return None;
    }
    Some(format!(
        "{role} aborted: --note-key pubkey 0x{signing} does not match note {}'s on-chain owner key \
         _ephemeralPubkey {onchain} (ownership rotated via changeOwner, or a stale/wrong/orphaned pool). The \
         note's onlyOwnerPubkey gate rejects msg.pubkey() pre-accept (ERR_INVALID_SENDER 101, dex table) -- the \
         write never commits (no order rests; the buyer then 300s-times out in read_match). Re-mint the note \
         against the current contracts (`mint_pn_pool`) and point DEXDO_PN_POOL at the fresh pool, or use the \
         correct --note-key.",
        display_dexdo_address(note)
    ))
}

// --- Shared helpers for the per-role CLI backends ---------------------------------------
// Free functions reused by `RealSellerBackend`/`RealBuyerBackend`. `RealDealBackend`
// (the in-process form of D2) is intentionally NOT touched (a 10/10 do-not-break) -- it has its own inline bodies; the small
// duplication of formulas here is the deliberate price of "leaving D2 as is".

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimHighWaterRead {
    Behind(u128),
    Equal,
    Ahead(u128),
}

/// Read the claim cursor without inventing a zero for absent/malformed state. A guessed cursor can make the
/// seller resubmit an old cumulative value or skip delivered tokens, so every reconciliation is fail-closed.
fn claim_high_water_read(
    tc: &str,
    state: Option<&Value>,
    attempted: u128,
) -> Result<ClaimHighWaterRead, ChainError> {
    let tc = display_token_contract(tc);
    let state = state.ok_or_else(|| {
        ChainError::Chain(format!(
            "TC {tc}: getState() returned no data while reconciling claimTokens({attempted})"
        ))
    })?;
    let raw = state
        .get("tokensPending")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ChainError::Chain(format!(
                "TC {tc}: getState().tokensPending is missing or not a string while reconciling \
                 claimTokens({attempted})"
            ))
        })?;
    let on_chain = raw.parse::<u128>().map_err(|error| {
        ChainError::Chain(format!(
            "TC {tc}: getState().tokensPending value {raw:?} is malformed while reconciling \
             claimTokens({attempted}): {error}"
        ))
    })?;
    Ok(match on_chain.cmp(&attempted) {
        std::cmp::Ordering::Less => ClaimHighWaterRead::Behind(on_chain),
        std::cmp::Ordering::Equal => ClaimHighWaterRead::Equal,
        std::cmp::Ordering::Greater => ClaimHighWaterRead::Ahead(on_chain),
    })
}

async fn submit_claim_confirmed_with<Read, ReadFuture, Submit, SubmitFuture, Pause, PauseFuture>(
    tc: &str,
    cumulative_tokens: u128,
    mut read: Read,
    mut submit: Submit,
    mut pause: Pause,
) -> Result<(), ChainError>
where
    Read: FnMut() -> ReadFuture,
    ReadFuture: std::future::Future<Output = Result<Option<Value>, ChainError>>,
    Submit: FnMut() -> SubmitFuture,
    SubmitFuture: std::future::Future<Output = Result<(), ChainError>>,
    Pause: FnMut() -> PauseFuture,
    PauseFuture: std::future::Future<Output = ()>,
{
    let tc = display_token_contract(tc);
    let before_submit = match claim_high_water_read(&tc, read().await?.as_ref(), cumulative_tokens)?
    {
        ClaimHighWaterRead::Equal => return Ok(()),
        ClaimHighWaterRead::Ahead(on_chain) => {
            return Err(ChainError::ClaimHighWaterResync {
                attempted: cumulative_tokens,
                on_chain,
            });
        }
        ClaimHighWaterRead::Behind(on_chain) => on_chain,
    };

    // A transport failure can mean only that the submit RESPONSE was lost. Reconcile by authoritative state
    // before deciding: equality proves the write landed, a higher value asks the driver to resynchronise, and
    // an unchanged lower value remains a fail-closed error.
    let submit_error = match submit().await {
        Ok(()) => None,
        Err(
            error @ (ChainError::Transport(_)
            | ChainError::AmbiguousSubmit(_)
            | ChainError::ClaimReplayRecovery { .. }),
        ) => Some(error),
        Err(error) => return Err(error),
    };
    let replay_refusal = match &submit_error {
        Some(ChainError::ClaimReplayRecovery { message, .. }) => Some(message),
        _ => None,
    };
    let confirmed_replay = |on_chain| {
        replay_refusal.map(|message| ChainError::ClaimReplayRecovery {
            message: message.clone(),
            observed: Some(on_chain),
            read_failure: None,
        })
    };
    let mut last_observed = None;
    let confirmation = ClaimConfirmationParams::canonical();
    for attempt in 0..confirmation.max_reads {
        let observed = read()
            .await
            .and_then(|state| claim_high_water_read(&tc, state.as_ref(), cumulative_tokens))
            .map_err(|read_error| {
                let Some(submit_error) = &submit_error else {
                    return read_error;
                };
                let message = format!(
                    "TC {tc}: claimTokens({cumulative_tokens}) readback failed after ambiguous submit \
                     ({submit_error}): {read_error}"
                );
                if replay_refusal.is_some() {
                    return ChainError::ClaimReplayRecovery {
                        message,
                        observed: Some(last_observed.unwrap_or(before_submit)),
                        read_failure: Some(Box::new(read_error)),
                    };
                }
                match read_error {
                    ChainError::Transport(_) => ChainError::Transport(message),
                    ChainError::Contract(_) => ChainError::Contract(message),
                    _ => ChainError::Chain(message),
                }
            })?;
        match observed {
            // Keep the replay context through the coherent seller snapshot, even after a
            // raw getter has proved that the cumulative claim is on-chain.
            ClaimHighWaterRead::Equal => {
                return confirmed_replay(cumulative_tokens).map_or(Ok(()), Err)
            }
            ClaimHighWaterRead::Ahead(on_chain) => {
                return Err(confirmed_replay(on_chain).unwrap_or(
                    ChainError::ClaimHighWaterResync {
                        attempted: cumulative_tokens,
                        on_chain,
                    },
                ));
            }
            ClaimHighWaterRead::Behind(on_chain) => {
                let previous = last_observed.unwrap_or(before_submit);
                if replay_refusal.is_some() && on_chain < previous {
                    return Err(ChainError::Chain(format!(
                        "TC {tc}: tokensPending regressed from {previous} to {on_chain} \
                         while reconciling a replay-refused claim"
                    )));
                }
                last_observed = Some(on_chain);
            }
        }
        if attempt + 1 < confirmation.max_reads {
            pause().await;
        }
    }

    let lost_response = submit_error
        .as_ref()
        .map(|error| format!(" after ambiguous submit ({error})"))
        .unwrap_or_default();
    let message = format!(
        "TC {tc}: claimTokens({cumulative_tokens}) was not confirmed within the readback \
         budget{lost_response}. Authoritative tokensPending remained below target at {}",
        last_observed.unwrap_or(0)
    );
    if replay_refusal.is_some() {
        return Err(ChainError::ClaimReplayRecovery {
            message,
            observed: last_observed,
            read_failure: None,
        });
    }
    Err(ChainError::AmbiguousSubmit(message))
}

/// Submit a cumulative consumption claim and confirm BY FACT that it landed.

/// A successful POST is not proof: the contract REJECTS an out-of-bounds claim (cap, rate, interval) rather
/// than trimming it, and treating a rejection as success would march the driver's local cursor past what the
/// chain actually owes -- silently forfeiting the difference. So this waits for `tokensPending` to reach the
/// asserted total. An exactly already-recorded total is a no-op; a higher one is returned as an explicit
/// resynchronisation, while a lower/malformed read never counts as success.
async fn submit_claim_confirmed(
    chain: &RealChainBackend,
    tc: &Address,
    seller_keys: &KeyPair,
    cumulative_tokens: u128,
) -> Result<(), ChainError> {
    submit_claim_confirmed_with(
        &tc.to_string(),
        cumulative_tokens,
        || async { chain.token_contract_state(tc).await.map_err(map_read_err) },
        || async {
            chain
                .claim_tokens(tc, seller_keys, cumulative_tokens)
                .await
                .map_err(map_claim_submit_err)
                .map(|_| ())
        },
        || tokio::time::sleep(ClaimConfirmationParams::canonical().poll_interval),
    )
    .await
}

#[cfg(test)]
mod claim_confirmation_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn state(tokens_pending: Value) -> Option<Value> {
        Some(json!({ "tokensPending": tokens_pending }))
    }

    async fn claim_post_response_error(
        posts_received: Arc<AtomicUsize>,
        status: &'static str,
        response_body: String,
    ) -> anyhow::Error {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind claim submit endpoint");
        let address = listener.local_addr().expect("claim submit address");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept claim POST");
            let mut request = [0u8; 8192];
            let read = socket.read(&mut request).await.expect("read claim POST");
            assert!(request[..read].starts_with(b"POST /v2/messages HTTP/1.1\r\n"));
            posts_received.fetch_add(1, Ordering::Relaxed);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                response_body.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write claim POST response");
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("claim submit client");
        let error = super::super::client::send_message_routed_checked(
            &client,
            &format!("http://{address}"),
            "signed-claim-boc",
            "0:11",
            "0:22",
            None,
            super::super::client::SubmitKind::Claim,
        )
        .await
        .expect_err("the scripted claim POST response must fail");
        server.await.expect("claim submit server");
        error
    }

    async fn reconcile_accepted_decode(
        reads: impl IntoIterator<Item = Option<Value>>,
    ) -> (Result<(), ChainError>, usize) {
        let reads = Arc::new(Mutex::new(VecDeque::from_iter(reads)));
        let last_read = Arc::new(Mutex::new(None));
        let posts = Arc::new(AtomicUsize::new(0));
        let result = submit_claim_confirmed_with(
            "0:tc",
            2_000_000,
            {
                let reads = Arc::clone(&reads);
                let last_read = Arc::clone(&last_read);
                move || {
                    let reads = Arc::clone(&reads);
                    let last_read = Arc::clone(&last_read);
                    async move {
                        let next = reads
                            .lock()
                            .expect("reads")
                            .pop_front()
                            .or_else(|| last_read.lock().expect("last read").clone())
                            .expect("at least one scripted state");
                        *last_read.lock().expect("last read") = Some(next.clone());
                        Ok(next)
                    }
                }
            },
            {
                let posts = Arc::clone(&posts);
                move || {
                    let posts = Arc::clone(&posts);
                    async move {
                        Err(map_claim_submit_err(
                            claim_post_response_error(posts, "200 OK", "not-json".into()).await,
                        ))
                    }
                }
            },
            || async {},
        )
        .await;
        (result, posts.load(Ordering::Relaxed))
    }

    #[test]
    fn claim_readback_distinguishes_equal_higher_and_lower() {
        assert_eq!(
            claim_high_water_read("0:tc", state(json!("2000000")).as_ref(), 2_000_000)
                .expect("equal"),
            ClaimHighWaterRead::Equal
        );
        assert_eq!(
            claim_high_water_read("0:tc", state(json!("3000000")).as_ref(), 2_000_000)
                .expect("higher"),
            ClaimHighWaterRead::Ahead(3_000_000)
        );
        assert_eq!(
            claim_high_water_read("0:tc", state(json!("1000000")).as_ref(), 2_000_000)
                .expect("lower"),
            ClaimHighWaterRead::Behind(1_000_000)
        );
    }

    #[test]
    fn claim_readback_rejects_missing_or_malformed_high_water() {
        for malformed in [
            None,
            Some(json!({})),
            state(json!(1_000_000)),
            state(json!("not-a-number")),
        ] {
            let error = claim_high_water_read("0:tc", malformed.as_ref(), 2_000_000)
                .expect_err("malformed claim state must fail closed");
            assert!(error.to_string().contains("tokensPending") || malformed.is_none());
        }
    }

    #[tokio::test]
    async fn lost_submit_response_is_confirmed_only_by_equal_onchain_value() {
        let reads = Arc::new(Mutex::new(VecDeque::from([
            state(json!("1000000")),
            state(json!("2000000")),
        ])));
        let submits = Arc::new(AtomicUsize::new(0));
        submit_claim_confirmed_with(
            "0:tc",
            2_000_000,
            {
                let reads = Arc::clone(&reads);
                move || {
                    let reads = Arc::clone(&reads);
                    async move {
                        Ok(reads
                            .lock()
                            .expect("reads")
                            .pop_front()
                            .expect("scripted state"))
                    }
                }
            },
            {
                let submits = Arc::clone(&submits);
                move || {
                    let submits = Arc::clone(&submits);
                    async move {
                        submits.fetch_add(1, Ordering::Relaxed);
                        Err(ChainError::Transport("submit response lost".to_string()))
                    }
                }
            },
            || async {},
        )
        .await
        .expect("equal readback proves the lost-response submit landed");
        assert_eq!(submits.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn accepted_post_decode_failure_uses_strict_authoritative_readback() {
        let (equal, posts) =
            reconcile_accepted_decode([state(json!("1000000")), state(json!("2000000"))]).await;
        equal.expect("exact readback proves the accepted POST landed");
        assert_eq!(posts, 1);

        let (ahead, posts) =
            reconcile_accepted_decode([state(json!("1000000")), state(json!("3000000"))]).await;
        assert!(matches!(
            ahead,
            Err(ChainError::ClaimHighWaterResync {
                attempted: 2_000_000,
                on_chain: 3_000_000
            })
        ));
        assert_eq!(posts, 1);

        let (behind, posts) =
            reconcile_accepted_decode([state(json!("1000000")), state(json!("1000000"))]).await;
        let behind = behind.expect_err("a lower cursor must fail closed");
        assert!(behind.to_string().contains("remained below"), "{behind}");
        assert_eq!(posts, 1);

        let (malformed, posts) =
            reconcile_accepted_decode([state(json!("1000000")), Some(json!({}))]).await;
        let malformed = malformed.expect_err("malformed state must fail closed");
        assert!(
            malformed.to_string().contains("tokensPending"),
            "{malformed}"
        );
        assert_eq!(posts, 1);
    }

    async fn reconcile_claim_refusal(
        code: &str,
        exit_code: u64,
        readback: Result<Option<Value>, &'static str>,
    ) -> (Result<(), ChainError>, usize) {
        let response = json!({"error": {
            "code": code,
            "message": "DUPLICATE_MESSAGE mentioned in the response text",
            "data": {
                "exit_code": exit_code,
                "current_time": 1794158795333u64,
                "message_hash": "example-message-hash"
            }
        }});
        let reads = std::cell::Cell::new(0);
        let posts = Arc::new(AtomicUsize::new(0));
        let result = submit_claim_confirmed_with(
            "0:tc",
            2 * TICK_SIZE,
            || async {
                reads.set(reads.get() + 1);
                if reads.get() == 1 {
                    Ok(state(json!(TICK_SIZE.to_string())))
                } else {
                    readback
                        .clone()
                        .map_err(|message| ChainError::Transport(message.into()))
                }
            },
            || async {
                Err(map_claim_submit_err(
                    claim_post_response_error(Arc::clone(&posts), "200 OK", response.to_string())
                        .await,
                ))
            },
            || async {},
        )
        .await;
        assert_eq!(posts.load(Ordering::Relaxed), 1);
        (result, reads.get())
    }

    #[tokio::test]
    async fn duplicate_claim_response_uses_authoritative_readback() {
        let target = 2 * TICK_SIZE;
        let (equal, reads) =
            reconcile_claim_refusal("DUPLICATE_MESSAGE", 0, Ok(state(json!(target.to_string()))))
                .await;
        equal.expect("equal readback confirms the duplicate claim");
        assert_eq!(reads, 2);

        let higher = target + TICK_SIZE;
        let (ahead, reads) =
            reconcile_claim_refusal("DUPLICATE_MESSAGE", 0, Ok(state(json!(higher.to_string()))))
                .await;
        assert!(
            matches!(ahead, Err(ChainError::ClaimHighWaterResync { attempted, on_chain })
            if attempted == target && on_chain == higher)
        );
        assert_eq!(reads, 2);

        let (behind, reads) = reconcile_claim_refusal(
            "DUPLICATE_MESSAGE",
            0,
            Ok(state(json!((target - 1).to_string()))),
        )
        .await;
        let message = behind.unwrap_err().to_string();
        assert!(message.contains("remained below") && message.contains("DUPLICATE_MESSAGE"));
        assert_eq!(reads, 1 + ClaimConfirmationParams::canonical().max_reads);

        for (readback, reason) in [
            (Ok(None), "getState() returned no data"),
            (
                Ok(state(json!("invalid"))),
                "tokensPending value \"invalid\" is malformed",
            ),
            (Err("read unavailable"), "read unavailable"),
        ] {
            let (result, reads) = reconcile_claim_refusal("DUPLICATE_MESSAGE", 0, readback).await;
            let message = result
                .expect_err("an inconclusive getter must not confirm the duplicate")
                .to_string();
            for detail in ["DUPLICATE_MESSAGE", "example-message-hash", reason] {
                assert!(message.contains(detail), "missing {detail:?} in {message}");
            }
            assert_eq!(reads, 2);
        }
    }

    #[tokio::test]
    async fn replay_refused_claim_uses_authoritative_readback() {
        for confirmed in [2 * TICK_SIZE, 3 * TICK_SIZE] {
            let (result, reads) =
                reconcile_claim_refusal("TVM_ERROR", 52, Ok(state(json!(confirmed.to_string()))))
                    .await;
            assert!(matches!(
                result,
                Err(ChainError::ClaimReplayRecovery { observed: Some(observed), read_failure: None, .. })
                    if observed == confirmed
            ));
            assert_eq!(reads, 2);
        }

        for (readback, expected_reads, detail) in [
            (
                Ok(state(json!(TICK_SIZE.to_string()))),
                1 + ClaimConfirmationParams::canonical().max_reads,
                "remained below",
            ),
            (Err("read unavailable"), 2, "read unavailable"),
            (Ok(state(json!("invalid"))), 2, "is malformed"),
        ] {
            let (result, reads) = reconcile_claim_refusal("TVM_ERROR", 52, readback).await;
            assert!(matches!(
                result,
                Err(ChainError::ClaimReplayRecovery { message, observed: Some(observed), .. })
                    if observed == TICK_SIZE && message.contains(detail) && message.contains("exit_code=52")
            ));
            assert_eq!(reads, expected_reads);
        }

        let (exhausted, reads) = reconcile_claim_refusal(
            "TVM_ERROR",
            52,
            Err(crate::CHAIN_READ_EXHAUSTED_MESSAGE_PREFIX),
        )
        .await;
        assert!(matches!(
            exhausted,
            Err(ChainError::ClaimReplayRecovery { read_failure: Some(error), .. })
                if matches!(*error, ChainError::Transport(ref reason)
                    if reason == crate::CHAIN_READ_EXHAUSTED_MESSAGE_PREFIX)
        ));
        assert_eq!(reads, 2);

        let (regressed, reads) = reconcile_claim_refusal(
            "TVM_ERROR",
            52,
            Ok(state(json!((TICK_SIZE - 1).to_string()))),
        )
        .await;
        assert!(
            matches!(regressed, Err(ChainError::Chain(message)) if message.contains("regressed"))
        );
        assert_eq!(reads, 2);

        let (other, reads) = reconcile_claim_refusal("INTERNAL_ERROR", 52, Ok(None)).await;
        assert!(matches!(other, Err(ChainError::Contract(_))));
        assert_eq!(reads, 1);
    }

    #[tokio::test]
    async fn ordinary_claim_refusal_does_not_trigger_duplicate_readback() {
        let (result, reads) = reconcile_claim_refusal(
            "TVM_ERROR",
            151,
            Ok(state(json!((2 * TICK_SIZE).to_string()))),
        )
        .await;
        assert!(matches!(result, Err(ChainError::Contract(_))));
        assert_eq!(reads, 1);
    }

    #[tokio::test]
    async fn claim_2262_only_recovers_confirmed_window_refusals() {
        for (code, is_window_refusal) in [("TVM_ERROR", true), ("INTERNAL_ERROR", false)] {
            let (result, reads) = reconcile_claim_refusal(code, 323, Ok(None)).await;
            assert_eq!(
                matches!(result, Err(ChainError::ClaimWindowRefused(_))),
                is_window_refusal,
                "{code}: {result:?}"
            );
            assert_eq!(reads, 1, "the seller will read the coherent deal state");
        }
        let error = crate::validate_onchain_submit_response(json!({
            "result": {"aborted": true, "compute": {"exit_code": 323}}
        }))
        .unwrap_err();
        assert!(matches!(
            map_claim_submit_err(anyhow::Error::new(error)),
            ChainError::ClaimWindowRefused(_)
        ));
    }

    #[tokio::test]
    async fn claim_2262_inconclusive_http_response_requires_readback() {
        let posts = Arc::new(AtomicUsize::new(0));
        let reads = std::cell::Cell::new(0);
        let target = 2 * TICK_SIZE;
        let result = submit_claim_confirmed_with(
            "0:tc",
            target,
            || async {
                reads.set(reads.get() + 1);
                let pending = if reads.get() == 1 { TICK_SIZE } else { target };
                Ok(state(json!(pending.to_string())))
            },
            || async {
                let error = claim_post_response_error(
                    Arc::clone(&posts),
                    "503 Service Unavailable",
                    "{}".into(),
                )
                .await;
                assert!(!super::super::client::is_transient_claim_submit_failure(
                    &error
                ));
                Err(map_claim_submit_err(error))
            },
            || async {},
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(posts.load(Ordering::Relaxed), 1);
        assert_eq!(reads.get(), 2);
    }

    #[tokio::test]
    async fn higher_onchain_value_requests_explicit_resync_without_submit() {
        let submits = Arc::new(AtomicUsize::new(0));
        let error = submit_claim_confirmed_with(
            "0:tc",
            2_000_000,
            || async { Ok(state(json!("3000000"))) },
            {
                let submits = Arc::clone(&submits);
                move || {
                    let submits = Arc::clone(&submits);
                    async move {
                        submits.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    }
                }
            },
            || async {},
        )
        .await
        .expect_err("higher chain cursor must request resync");
        assert!(matches!(
            error,
            ChainError::ClaimHighWaterResync {
                attempted: 2_000_000,
                on_chain: 3_000_000
            }
        ));
        assert_eq!(submits.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn lower_readback_never_confirms_a_claim() {
        let reads = Arc::new(AtomicUsize::new(0));
        let pauses = Arc::new(AtomicUsize::new(0));
        let error = submit_claim_confirmed_with(
            "0:tc",
            2_000_000,
            {
                let reads = Arc::clone(&reads);
                move || {
                    let reads = Arc::clone(&reads);
                    async move {
                        reads.fetch_add(1, Ordering::Relaxed);
                        Ok(state(json!("1000000")))
                    }
                }
            },
            || async { Ok(()) },
            {
                let pauses = Arc::clone(&pauses);
                move || {
                    let pauses = Arc::clone(&pauses);
                    async move {
                        pauses.fetch_add(1, Ordering::Relaxed);
                    }
                }
            },
        )
        .await
        .expect_err("lower state must fail closed");
        assert!(error.to_string().contains("remained below"), "{error}");

        let confirmation = ClaimConfirmationParams::canonical();
        assert_eq!(
            reads.load(Ordering::Relaxed),
            confirmation.max_reads + 1,
            "one pre-submit read is followed by the canonical confirmation reads"
        );
        assert_eq!(
            pauses.load(Ordering::Relaxed),
            confirmation.max_reads - 1,
            "the immediate first confirmation read leaves exactly N-1 poll waits"
        );
        assert_eq!(
            confirmation.poll_interval * u32::try_from(pauses.load(Ordering::Relaxed)).unwrap(),
            confirmation.max_elapsed()
        );
    }
}

fn finalize_post_confirmed(
    token_contract: &TokenContract,
    before_tokens_final: u128,
    state: Option<DealChainState>,
    token_contract_active: bool,
) -> Result<bool, ChainError> {
    let token_contract = display_token_contract(token_contract);
    match state {
        Some(state) if state.tokens_final < before_tokens_final => Err(ChainError::Chain(format!(
            "TC {token_contract}: tokensFinal regressed from {before_tokens_final} to {} after finalize",
            state.tokens_final
        ))),
        Some(state) if state.is_stopped() => Ok(true),
        Some(state) if state.disputed => Err(ChainError::Chain(format!(
            "TC {token_contract}: deal became disputed while reconciling finalize"
        ))),
        Some(state) => Ok(state.tokens_final > before_tokens_final),
        None if !token_contract_active => Ok(true),
        None => Err(ChainError::Chain(format!(
            "TC {token_contract}: getState() returned no data after finalize while the \
             TokenContract is still active"
        ))),
    }
}

/// Promote the due claim slot(s) permissionlessly and confirm at least one promotion landed.

/// `TokenContract` 4.0.31 judges the older and newest slots independently. The older slot may become
/// final while the newer slot is still inside its own window, so confirmation must observe a strict
/// `tokensFinal` increase from the pre-state -- never equality with the full `tokensPending` value.
async fn submit_finalize_confirmed(
    chain: &RealChainBackend,
    tc: &Address,
    token_contract: &TokenContract,
    before: DealChainState,
) -> Result<(), ChainError> {
    let submit_error = match chain.finalize_claims(tc).await.map_err(map_err) {
        Ok(_) => None,
        Err(error @ (ChainError::Transport(_) | ChainError::AmbiguousSubmit(_))) => Some(error),
        Err(error) => return Err(error),
    };
    let confirmation = ClaimConfirmationParams::canonical();
    let mut last_tokens_final = before.tokens_final;
    for attempt in 0..confirmation.max_reads {
        let state = chain
            .token_contract_deal_state(tc)
            .await
            .map_err(map_read_err)?;
        let active = if state.is_none() {
            chain
                .account_active_code_hash(tc, true)
                .await
                .map_err(map_read_err)?
                .0
        } else {
            true
        };
        if finalize_post_confirmed(token_contract, before.tokens_final, state, active)? {
            return Ok(());
        }
        last_tokens_final = state.map_or(last_tokens_final, |state| state.tokens_final);
        if attempt + 1 < confirmation.max_reads {
            tokio::time::sleep(confirmation.poll_interval).await;
        }
    }
    let lost_response = submit_error
        .map(|error| format!(" after ambiguous submit ({error})"))
        .unwrap_or_default();
    Err(ChainError::AmbiguousSubmit(format!(
        "TC {}: finalize did not advance tokensFinal past {}{lost_response}; \
         authoritative tokensFinal remained at {last_tokens_final}",
        display_token_contract(token_contract),
        before.tokens_final
    )))
}

#[cfg(test)]
mod finalize_confirmation_tests {
    use super::*;
    use crate::params::TICK_SIZE;

    fn state(tokens_final: u128, tokens_pending: u128) -> DealChainState {
        DealChainState {
            funded: true,
            opened: true,
            probe_accepted: true,
            disputed: false,
            deposit: 1,
            finalized_owed: 0,
            tokens_final,
            tokens_pending,
            probe_tick: 0,
            funded_time: Some(1),
            probe_time: 1,
            last_claim_time: 3,
            dispute_time: 0,
        }
    }

    #[test]
    fn older_slot_promotion_is_confirmed_without_waiting_for_full_pending() {
        let token_contract = "0:tc".to_string();
        let before = state(TICK_SIZE, 3 * TICK_SIZE);
        let after = state(2 * TICK_SIZE, 3 * TICK_SIZE);

        assert!(
            after.tokens_final < after.tokens_pending,
            "fixture must retain the newest slot inside its own window"
        );
        assert!(
            finalize_post_confirmed(&token_contract, before.tokens_final, Some(after), true)
                .expect("strict partial promotion")
        );
    }

    #[test]
    fn finalize_confirmation_rejects_no_transition_and_regression() {
        let token_contract = "0:tc".to_string();
        let before = state(TICK_SIZE, 3 * TICK_SIZE);

        assert!(
            !finalize_post_confirmed(&token_contract, before.tokens_final, Some(before), true)
                .expect("unchanged state is not confirmation")
        );

        let regressed = state(0, 3 * TICK_SIZE);
        let error =
            finalize_post_confirmed(&token_contract, before.tokens_final, Some(regressed), true)
                .expect_err("regression must fail closed");
        assert!(error.to_string().contains("regressed"), "{error}");
    }

    #[test]
    fn finalize_confirmation_accepts_only_proven_terminal_absence_or_stop() {
        let token_contract = "0:tc".to_string();
        let before = state(TICK_SIZE, 3 * TICK_SIZE);

        let active_error =
            finalize_post_confirmed(&token_contract, before.tokens_final, None, true)
                .expect_err("missing active getter must fail closed");
        assert!(active_error.to_string().contains("still active"));
        assert!(
            finalize_post_confirmed(&token_contract, before.tokens_final, None, false)
                .expect("inactive account proves a terminal race")
        );

        let mut stopped = before;
        stopped.opened = false;
        stopped.deposit = 0;
        assert!(
            finalize_post_confirmed(&token_contract, before.tokens_final, Some(stopped), true)
                .expect("strict stopped state proves a terminal race")
        );
    }
}

#[cfg(test)]
#[path = "backends_issue_2030_review_tests.rs"]
mod issue_2030_review_tests;

async fn wait_tc_bool(
    chain: &RealChainBackend,
    tc: &Address,
    key: &str,
    want: bool,
) -> Result<(), ChainError> {
    wait_tc_bool_with(tc, key, want, || async {
        chain
            .token_contract_deal_state(tc)
            .await
            .map_err(map_seller_deal_read_err)
    })
    .await
}

async fn wait_tc_bool_with<Read, ReadFuture>(
    tc: &Address,
    key: &str,
    want: bool,
    mut read: Read,
) -> Result<(), ChainError>
where
    Read: FnMut() -> ReadFuture + Send,
    ReadFuture: std::future::Future<Output = Result<Option<DealChainState>, ChainError>> + Send,
{
    let display_tc = display_token_contract(tc);
    let mut reads = 0;
    while reads < crate::params::TC_BOOL_CONFIRM_MAX_READS {
        let state = match read().await {
            Ok(state) => {
                reads += 1;
                state
            }
            // A failed read says nothing about the already submitted open. Keep the original
            // budget of authoritative reads before the caller can consider another submit.
            Err(ChainError::Transport(error)) if key == "opened" && want => {
                tracing::warn!(
                    token_contract = %display_tc,
                    %error,
                    "seller open readback failed; retaining submitted open"
                );
                tokio::time::sleep(crate::params::TC_BOOL_CONFIRM_POLL_INTERVAL).await;
                continue;
            }
            Err(error) => return Err(error),
        };
        if let Some(st) = state {
            let actual = match key {
                "funded" => st.funded,
                "opened" => st.opened,
                "probeAccepted" => st.probe_accepted,
                "disputed" => st.disputed,
                _ => {
                    return Err(ChainError::Chain(format!(
                        "TC {display_tc}: unsupported typed getState bool field {key}"
                    )));
                }
            };
            if actual == want {
                return Ok(());
            }
        }
        tokio::time::sleep(crate::params::TC_BOOL_CONFIRM_POLL_INTERVAL).await;
    }
    if key == "opened" && want {
        super::call_errors::unconfirmed(tc, TOKENCONTRACT_ABI, "open");
        return Err(ChainError::OpenUnconfirmed(tc.with_workchain()));
    }
    let message = format!("TC {display_tc}: field {key} != {want} within the allotted time");
    if key == "probeAccepted" && want {
        // The probe POST was accepted; delayed readback is not a permanent contract refusal.
        return Err(ChainError::AmbiguousSubmit(message));
    }
    Err(ChainError::Chain(message))
}

fn checked_shell(parts: &[u128], field: &str) -> Result<Shell, ChainError> {
    let total = parts.iter().try_fold(0u128, |sum, part| {
        sum.checked_add(*part).ok_or_else(|| {
            ChainError::Chain(format!("TokenContract {field} exceeds uint128 range"))
        })
    })?;
    total.try_into().map_err(|_| {
        ChainError::Chain(format!(
            "TokenContract {field} {total} exceeds CLI Shell range"
        ))
    })
}

fn snapshot_total(parts: &[u128]) -> Option<u128> {
    parts
        .iter()
        .try_fold(0u128, |sum, part| sum.checked_add(*part))
}

fn token_value_floor(tokens: u128, price_per_tick: u128, tick_size: u128) -> Option<u128> {
    if tick_size == 0 {
        return None;
    }
    let whole_ticks = tokens / tick_size;
    let remainder = tokens % tick_size;
    whole_ticks
        .checked_mul(price_per_tick)?
        .checked_add(remainder.checked_mul(price_per_tick)? / tick_size)
}

/// A snapshot of the locks/burned amounts for a TC -- the same reads as in `RealDealBackend::snapshot`.
async fn real_tc_snapshot(
    chain: &RealChainBackend,
    token_contract: &TokenContract,
) -> Option<StreamSnapshot> {
    let tc = Address::parse(token_contract).ok()?;
    let snapshot = chain.token_contract_deal_snapshot(&tc).await.ok()??;
    let state = snapshot.state;
    let (tick_size, price_per_tick, _) = chain.token_contract_deal_terms(&tc).await.ok()??;
    let pending_exposure = token_value_floor(state.contested_tokens(), price_per_tick, tick_size)?;
    Some(StreamSnapshot {
        seller_locked: snapshot.seller_bond.bond_held,
        buyer_locked: snapshot.buyer_locked().ok()?,
        buyer_lead: snapshot_total(&[state.probe_tick, pending_exposure])?,
        tokens_final: state.tokens_final,
        seller_received: state.finalized_owed,
        buyer_refunded: 0,
        burned: 0,
        closed: state.is_stopped(),
    })
}

fn terminal_settlement_from_event(
    event: &TokenContractSettlementEvent,
) -> Option<DealTerminalSettlement> {
    match event {
        TokenContractSettlementEvent::ProbeBurned {
            burned_probe,
            burned_bond,
            refund_to_buyer,
            ..
        } => Some(DealTerminalSettlement::ProbeBurned {
            burned_probe: *burned_probe,
            burned_bond: *burned_bond,
            refund_to_buyer: *refund_to_buyer,
        }),
        TokenContractSettlementEvent::StreamStopped {
            to_seller,
            refund_to_buyer,
            ..
        } => Some(DealTerminalSettlement::StreamStopped {
            to_seller: *to_seller,
            refund_to_buyer: *refund_to_buyer,
        }),
        TokenContractSettlementEvent::DisputeResolved {
            to_seller,
            refund_to_buyer,
            released,
        } => Some(DealTerminalSettlement::DisputeResolved {
            to_seller: *to_seller,
            refund_to_buyer: *refund_to_buyer,
            released: *released,
        }),
        TokenContractSettlementEvent::ContractDeployed { .. }
        | TokenContractSettlementEvent::StreamFunded { .. }
        | TokenContractSettlementEvent::SellerBondFunded { .. }
        | TokenContractSettlementEvent::BuyerBondFunded { .. }
        | TokenContractSettlementEvent::StreamOpened { .. }
        | TokenContractSettlementEvent::ProbeAccepted { .. }
        | TokenContractSettlementEvent::TickFinalized { .. }
        | TokenContractSettlementEvent::TicksClaimed { .. }
        | TokenContractSettlementEvent::StreamDisputed { .. }
        | TokenContractSettlementEvent::StreamReclaimed { .. }
        | TokenContractSettlementEvent::ShellWithdrawn { .. }
        | TokenContractSettlementEvent::ContractDestroyed { .. } => None,
    }
}

/// Select the one terminal emitted by the address's current lifecycle.

/// Lifecycle events before the terminal are expected. After it, only the matching account
/// destruction is possible; any second terminal or later activity is contradictory evidence.
fn exact_terminal_settlement(
    receipts: TokenContractSettlementReceipts,
) -> Result<Option<DealTerminalSettlement>, ChainError> {
    let mut terminal = None;
    let mut destroyed = false;
    for receipt in receipts.current_lifecycle() {
        if destroyed {
            return Err(ChainError::Chain(format!(
                "TokenContract emitted {:?} after ContractDestroyed; this lifecycle is contradictory",
                receipt.event
            )));
        }
        if matches!(
            receipt.event,
            TokenContractSettlementEvent::ContractDestroyed { .. }
        ) {
            destroyed = true;
            continue;
        }
        if let Some(observed) = terminal_settlement_from_event(&receipt.event) {
            if let Some(previous) = terminal {
                return Err(ChainError::Chain(format!(
                    "TokenContract emitted more than one terminal event: {previous:?}, then {observed:?}"
                )));
            }
            terminal = Some(observed);
        } else if let Some(previous) = &terminal {
            return Err(ChainError::Chain(format!(
                "TokenContract emitted {:?} after terminal {previous:?}; this lifecycle is contradictory",
                receipt.event
            )));
        }
    }
    if destroyed && terminal.is_none() {
        return Err(ChainError::Chain(
            "TokenContract emitted ContractDestroyed without a terminal settlement event"
                .to_string(),
        ));
    }
    Ok(terminal)
}

fn exact_buyer_stop_settlement(
    receipts: TokenContractSettlementReceipts,
) -> Result<Option<(u128, u128)>, ChainError> {
    match exact_terminal_settlement(receipts)? {
        Some(DealTerminalSettlement::StreamStopped {
            to_seller,
            refund_to_buyer,
        }) => Ok(Some((to_seller, refund_to_buyer))),
        Some(
            DealTerminalSettlement::ProbeBurned { .. }
            | DealTerminalSettlement::DisputeResolved { .. },
        )
        | None => Ok(None),
    }
}

/// Recognise a deal that terminated on an unaccepted probe, from its immutable receipts alone.

/// `ProbeBurned` settles the deal and destroys the account, so the getters that describe every other
/// terminal are already gone by the time anyone asks. The receipts are not: they outlive the account.

/// This proves terminality and nothing else -- deliberately not who submitted the STOP, since older
/// dispute-timeout paths can emit the same event. The common selector validates the complete
/// current lifecycle and refuses multiple or post-terminal events.
fn exact_probe_burn_settlement(
    receipts: TokenContractSettlementReceipts,
) -> Result<Option<(u128, u128, u128)>, ChainError> {
    match exact_terminal_settlement(receipts)? {
        Some(DealTerminalSettlement::ProbeBurned {
            burned_probe,
            burned_bond,
            refund_to_buyer,
        }) => Ok(Some((burned_probe, burned_bond, refund_to_buyer))),
        Some(
            DealTerminalSettlement::StreamStopped { .. }
            | DealTerminalSettlement::DisputeResolved { .. },
        )
        | None => Ok(None),
    }
}

/// Read one market's deal into a monitor [`DealView`] from the **authoritative on-chain getters** (issue,
/// real-chain reader). The operator's [`crate::MarketManifest`] supplies only the `TokenContract` ADDRESS to
/// read + the `model_hash` to integrity-check against; every accounting field comes from the CHAIN -- model from
/// `getModelName`, price from `getDeal().pricePerTick`, by-fact from `getState`/`getSellerBond`, counterparty from
/// `getBuyerPubkey`. The manifest is operator-supplied and is NOT trusted as chain truth: this **fails loud**
/// rather than rendering a stale/hand-edited manifest or hiding a broken/undeployed TC as empty data. Errors on:
/// a `token_contract` that does not parse; an undeployed/inactive TC (no `getState`); unreadable
/// `getModelName`/`getDeal`; or an on-chain `getModelHash` that does NOT match the manifest's `model_hash` (the
/// manifest points at a TC for a different model). The operator is the SELLER of their own market, so
/// `role = Seller`. The view feeds `print_tree_snapshot` + `deal_anomalies` like the mock path. (Refund/burn are
/// not live-readable -- `real_tc_snapshot` leaves them `0`.) The caller adds the `--market <path>` context.
pub async fn real_market_deal_view(
    chain: &RealChainBackend,
    manifest: &crate::MarketManifest,
) -> Result<DealView> {
    let tc = manifest.token_contract.as_str();
    let display_tc = display_token_contract(tc);
    let addr = Address::parse(tc)
        .map_err(|e| anyhow!("token_contract {display_tc}: invalid address: {e}"))?;
    // Fail loud: an undeployed / inactive TC is NOT a valid accounting row -- never render it as empty data.
    let snapshot = real_tc_snapshot(chain, &manifest.token_contract)
        .await
        .ok_or_else(|| {
            anyhow!(
                "TokenContract {display_tc} is not readable (undeployed/inactive/getState failed)"
            )
        })?;
    // Model: authoritative on-chain getModelName (NOT the manifest's frame_model).
    let model = chain
        .token_contract_model_name(&addr)
        .await?
        .ok_or_else(|| anyhow!("TokenContract {display_tc}: getModelName empty/unreadable"))?;
    // Integrity: the on-chain modelHash MUST match the manifest's -- else the manifest points at the wrong TC.
    let on_chain_hash = chain
        .token_contract_model_hash(&addr)
        .await?
        .ok_or_else(|| anyhow!("TokenContract {display_tc}: getModelHash empty/unreadable"))?;
    if on_chain_hash != manifest.model_hash {
        return Err(anyhow!(
            "TokenContract {display_tc}: on-chain modelHash {on_chain_hash} != manifest model_hash {} \
             (the manifest points at a TC for a different model)",
            manifest.model_hash
        ));
    }
    // Price: authoritative on-chain getDeal().pricePerTick (NOT the manifest's).
    let price = chain
        .token_contract_price_per_tick(&addr)
        .await?
        .ok_or_else(|| anyhow!("TokenContract {display_tc}: getDeal/pricePerTick unreadable"))?;
    // Counterparty: the matched buyer's anonymous pubkey (none before a match).
    let counterparty = chain
        .token_contract_buyer_pubkey(&addr)
        .await?
        .map(|pk| pk.iter().map(|b| format!("{b:02x}")).collect::<String>());
    Ok(DealView {
        token_contract: manifest.token_contract.clone(),
        role: DealRole::Seller,
        counterparty,
        // SHELL price fits u64 for any real market; saturate rather than silently wrap a bogus huge value.
        price_per_tick: price.min(Shell::MAX as u128) as Shell,
        model: Some(model),
        snapshot: Some(snapshot),
    })
}

/// The STOP outcome from the TC state BEFORE the call: on the probe -- `BurnBoth`, otherwise `AmicableSplit`.
/// Project the outcome of a buyer STOP from the pre-call state.

/// After probe acceptance a STOP settles BY FACT: the seller keeps the consumption he had
/// promoted, and the rest of the escrow returns. Before acceptance, the probe and its seller-bond
/// mirror burn while the remaining escrow and held buyer bond return.

/// The figures are a PROJECTION, not the settled amounts, and deliberately bound the buyer's expectation
/// from the optimistic side: on-chain `stop()` first runs `_promoteDue()`, which may promote a pending claim
/// whose window has just elapsed, and on a subscription `_chargeCurrentWeek()` bills the week in progress in
/// full (take-or-pay). Both move value from the refund to the seller. Reproducing that arithmetic here would
/// duplicate contract logic that has already drifted once. The sole R20-12 arithmetic is the
/// checked addition of the authoritative held buyer bond to the clean STOP refund; R20-10 owns the
/// authoritative terminal receipt.
#[cfg(test)]
fn settle_stop(snapshot: &DealChainSnapshot) -> Result<Settlement, ChainError> {
    if !snapshot.state.opened {
        return Err(ChainError::Chain(
            "TokenContract is not OPEN; refusing repeated STOP before money moves".to_string(),
        ));
    }
    snapshot
        .validate_cross_getter_invariants()
        .map_err(|reason| {
            ChainError::Chain(format!(
                "TokenContract STOP snapshot violates coherent accounting invariants: {reason}; \
                 refusing STOP before money moves"
            ))
        })?;
    let buyer_refund = snapshot
        .state
        .deposit
        .checked_add(snapshot.buyer_bond.bond_held)
        .ok_or_else(|| {
            ChainError::Chain(
                "TokenContract STOP projection overflows uint128 while adding held buyer bond; \
                 refusing STOP before money moves"
                    .to_string(),
            )
        })?;
    if !snapshot.state.probe_accepted {
        // Walking away from the TRIAL tick: it burns with a mirror tick of the bond. No week is
        // charged and no fee is taken on a tick nobody was paid for, so the rest of the escrow returns.
        let probe = Shell::try_from(snapshot.state.probe_tick).map_err(|_| {
            ChainError::Chain(format!(
                "probe STOP probe tick {} exceeds the client settlement range",
                snapshot.state.probe_tick
            ))
        })?;
        let bond = Shell::try_from(snapshot.seller_bond.bond_held).map_err(|_| {
            ChainError::Chain(format!(
                "probe STOP seller bond {} exceeds the client settlement range",
                snapshot.seller_bond.bond_held
            ))
        })?;
        let mut outcome = crate::settle::probe_burn(probe, bond);
        outcome.buyer_refund = buyer_refund;
        return Ok(Settlement::BurnBoth(outcome));
    }
    Ok(Settlement::AmicableSplit {
        to_seller_ticks: u64::try_from(snapshot.state.tokens_final / crate::params::TICK_SIZE)
            .unwrap_or(u64::MAX),
        to_buyer_refund: buyer_refund,
    })
}

#[derive(Debug, Clone, Default)]
enum ExplicitStopSlotState {
    #[default]
    Idle,
    Pending {
        submit_error: String,
    },
    Terminal(Settlement),
}

type ExplicitStopSlot = std::sync::Arc<tokio::sync::Mutex<ExplicitStopSlotState>>;

fn explicit_stop_slot(token_contract: &str) -> Result<ExplicitStopSlot, ChainError> {
    static SLOTS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, ExplicitStopSlot>>,
    > = std::sync::OnceLock::new();
    let slots = SLOTS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut slots = slots.lock().map_err(|_| {
        ChainError::Chain("explicit STOP serialization registry lock poisoned".to_string())
    })?;
    Ok(slots
        .entry(token_contract.trim().to_ascii_lowercase())
        .or_insert_with(|| {
            std::sync::Arc::new(tokio::sync::Mutex::new(ExplicitStopSlotState::Idle))
        })
        .clone())
}

fn pending_explicit_stop_error(token_contract: &str, submit_error: &str) -> ChainError {
    let token_contract = display_token_contract(token_contract);
    ChainError::AmbiguousSubmit(format!(
        "{submit_error}; exactly one explicit STOP POST was attempted for TokenContract \
         {token_contract}; no authoritative settlement receipt was observed, so every later caller \
         remains latched and the signed STOP BOC is not resubmitted"
    ))
}

#[cfg(test)]
fn buyer_stop_settlement_from_submitted_receipt(
    receipt: crate::market::SettlementActionReceipt,
    confirmed_ours: bool,
) -> Settlement {
    if confirmed_ours {
        Settlement::AuthoritativeReceipt(Box::new(receipt))
    } else {
        Settlement::BuyerStopTerminal(Box::new(BuyerStopTerminalReceipt::unknown_closer(receipt)))
    }
}

fn submitted_buyer_stop_fact(
    submitted_message_ids: Option<&[String]>,
    terminal_inbound_message_id: Option<&str>,
) -> BuyerStopTerminalFact {
    match (submitted_message_ids, terminal_inbound_message_id) {
        (Some(submitted), Some(terminal)) if submitted.iter().any(|id| id == terminal) => {
            BuyerStopTerminalFact::SubmittedStop
        }
        _ => BuyerStopTerminalFact::UnknownCloser,
    }
}

fn submitted_buyer_stop_fact_from_chain_evidence(
    submitted_message_ids: Option<&[String]>,
    terminal_call: Option<&super::client::TokenContractInboundCall>,
    buyer_note: &Address,
) -> BuyerStopTerminalFact {
    let terminal_inbound_message_id = terminal_call
        .filter(|call| call.is_buyer_stop_from(buyer_note))
        .map(|call| call.message_id.as_str());
    submitted_buyer_stop_fact(submitted_message_ids, terminal_inbound_message_id)
}

fn buyer_stop_terminal_from_submitted_receipt(
    receipt: crate::market::SettlementActionReceipt,
    fact: BuyerStopTerminalFact,
) -> Settlement {
    let mut terminal = BuyerStopTerminalReceipt::unknown_closer(receipt);
    terminal.fact = fact;
    Settlement::BuyerStopTerminal(Box::new(terminal))
}

async fn observed_buyer_terminal_settlement(
    chain: &RealChainBackend,
    buyer_note: &Address,
    tc: &Address,
    stop_submitted: bool,
) -> Result<Option<Settlement>, ChainError> {
    let Some(mut receipt) = chain
        .buyer_terminal_before_stop(buyer_note, tc)
        .await
        .map_err(map_err)?
    else {
        return Ok(None);
    };
    if stop_submitted {
        receipt.fact = BuyerStopTerminalFact::UnknownCloser;
        receipt.stop_submitted = true;
    }
    Ok(Some(Settlement::BuyerStopTerminal(Box::new(receipt))))
}

async fn submitted_buyer_stop_fact_on_chain(
    chain: &RealChainBackend,
    buyer_note: &Address,
    tc: &Address,
    submitted: &SubmittedBuyerStopReceipt,
) -> BuyerStopTerminalFact {
    let (submitted_message, terminal_call) = tokio::join!(
        chain.submitted_buyer_stop_out_message_ids(&submitted.client_message_id, buyer_note,),
        chain.token_contract_settlement_inbound_call(tc, &submitted.receipt.message_id),
    );
    let submitted_message_ids = match submitted_message {
        Ok(message_ids) => message_ids,
        Err(error) => {
            tracing::warn!(
                token_contract = %tc,
                client_message_id = %submitted.client_message_id,
                error = %format!("{error:#}"),
                "submitted STOP message could not be bound through its PrivateNote transaction"
            );
            None
        }
    };
    let terminal_call = match terminal_call {
        Ok(call) => {
            if !call.is_buyer_stop_from(buyer_note) {
                tracing::warn!(
                    token_contract = %tc,
                    settlement_message_id = %submitted.receipt.message_id,
                    terminal_inbound_message_id = %call.message_id,
                    terminal_function = %call.function,
                    terminal_source = %call.source,
                    "terminal transaction inbound call is not the buyer note's STOP"
                );
            }
            Some(call)
        }
        Err(error) => {
            tracing::warn!(
                token_contract = %tc,
                settlement_message_id = %submitted.receipt.message_id,
                error = %format!("{error:#}"),
                "terminal transaction inbound message could not be read"
            );
            None
        }
    };
    let terminal_inbound_message_id = terminal_call
        .as_ref()
        .filter(|call| call.is_buyer_stop_from(buyer_note))
        .map(|call| call.message_id.as_str());
    let fact = submitted_buyer_stop_fact_from_chain_evidence(
        submitted_message_ids.as_deref(),
        terminal_call.as_ref(),
        buyer_note,
    );
    if fact == BuyerStopTerminalFact::UnknownCloser {
        tracing::warn!(
            token_contract = %tc,
            submitted_stop_message_count = submitted_message_ids.as_ref().map_or(0, Vec::len),
            terminal_inbound_message_id = terminal_inbound_message_id.unwrap_or("<unavailable>"),
            "submitted STOP did not positively match the terminal transaction inbound message"
        );
    }
    fact
}

async fn explicit_buyer_stop_with<BeforeSubmit, BeforeSubmitFuture>(
    chain: &RealChainBackend,
    buyer_note: &Address,
    buyer_keys: &KeyPair,
    tc: &Address,
    before_submit: BeforeSubmit,
) -> Result<Settlement, ChainError>
where
    BeforeSubmit: FnOnce() -> BeforeSubmitFuture,
    BeforeSubmitFuture: std::future::Future<Output = Result<(), ChainError>>,
{
    let token_contract = tc.with_workchain();
    let slot = explicit_stop_slot(&token_contract)?;
    let mut slot = slot.lock().await;

    match slot.clone() {
        ExplicitStopSlotState::Terminal(settlement) => return Ok(settlement),
        ExplicitStopSlotState::Pending { submit_error } => {
            return Err(pending_explicit_stop_error(&token_contract, &submit_error));
        }
        ExplicitStopSlotState::Idle => {}
    }

    if let Some(settlement) =
        observed_buyer_terminal_settlement(chain, buyer_note, tc, false).await?
    {
        *slot = ExplicitStopSlotState::Terminal(settlement.clone());
        return Ok(settlement);
    }

    before_submit().await?;
    let submitted = match chain
        .stream_stop(buyer_note, buyer_keys, tc)
        .await
        .map_err(map_err)
    {
        Ok(receipt) => receipt,
        Err(ChainError::AmbiguousSubmit(error)) => {
            match observed_buyer_terminal_settlement(chain, buyer_note, tc, true).await {
                Ok(Some(settlement)) => {
                    *slot = ExplicitStopSlotState::Terminal(settlement.clone());
                    return Ok(settlement);
                }
                Ok(None) => {}
                Err(read_error) => tracing::warn!(
                    token_contract = %tc,
                    error = %read_error,
                    "ambiguous STOP terminal reconciliation read failed; keeping the no-resubmit latch"
                ),
            }
            *slot = ExplicitStopSlotState::Pending {
                submit_error: error.clone(),
            };
            return Err(pending_explicit_stop_error(&token_contract, &error));
        }
        Err(error) => {
            let stop_submitted = matches!(error, ChainError::MoneySubmitRejected(_));
            match observed_buyer_terminal_settlement(chain, buyer_note, tc, stop_submitted).await {
                Ok(Some(settlement)) => {
                    *slot = ExplicitStopSlotState::Terminal(settlement.clone());
                    return Ok(settlement);
                }
                Ok(None) => {}
                Err(read_error) => tracing::warn!(
                    token_contract = %tc,
                    error = %read_error,
                    original_error = %error,
                    "failed STOP terminal reconciliation read; preserving the original action error"
                ),
            }
            return Err(error);
        }
    };
    let fact = submitted_buyer_stop_fact_on_chain(chain, buyer_note, tc, &submitted).await;
    let settlement = if fact == BuyerStopTerminalFact::SubmittedStop {
        Settlement::AuthoritativeReceipt(Box::new(submitted.receipt))
    } else {
        buyer_stop_terminal_from_submitted_receipt(submitted.receipt, fact)
    };
    *slot = ExplicitStopSlotState::Terminal(settlement.clone());
    Ok(settlement)
}

impl RealChainBackend {
    /// Unconditional explicit buyer STOP shared by API, close and recover surfaces.

    /// The signed BOC is posted once under a process-wide TokenContract slot. Accepted or ambiguous
    /// outcomes are resolved only through fresh coherent reads; a pending slot never submits again.
    pub async fn explicit_buyer_stop(
        &self,
        buyer_note: &Address,
        buyer_keys: &KeyPair,
        tc: &Address,
    ) -> Result<Settlement, ChainError> {
        explicit_buyer_stop_with(self, buyer_note, buyer_keys, tc, || async { Ok(()) }).await
    }

    /// Read the owner-facing order-book facts used to reconcile one durable BUY submit.

    /// Keeping address validation and the event read here gives recovery surfaces that do not own
    /// the note key the exact same fail-closed path as [`RealBuyerBackend`].
    pub async fn buyer_order_facts_for_note(
        &self,
        order_book: &str,
        buyer_note: &str,
    ) -> Result<Vec<crate::market::BuyerOrderFact>, ChainError> {
        let order_book = Address::parse(order_book).map_err(|error| {
            ChainError::Chain(format!(
                "buyer order recovery has invalid InferenceOrderBook address {order_book}: {error}"
            ))
        })?;
        let buyer_note = Address::parse(buyer_note).map_err(|error| {
            ChainError::Chain(format!(
                "buyer order recovery has invalid buyer note address {buyer_note}: {error}"
            ))
        })?;
        self.inference_buyer_order_facts(&order_book, &buyer_note)
            .await
            .map_err(map_err)
    }
}

#[cfg(test)]
mod stop_settlement_tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn only_exact_stream_stopped_is_a_buyer_stop_settlement() {
        let buyer = "0:buyer".to_string();
        let classify = |event| {
            exact_buyer_stop_settlement(TokenContractSettlementReceipts {
                events: vec![TokenContractSettlementReceipt {
                    message_id: "receipt".to_string(),
                    created_at: 7,
                    cursor: "cursor".to_string(),
                    event,
                }],
            })
            .unwrap()
        };
        assert_eq!(
            classify(TokenContractSettlementEvent::ProbeBurned {
                buyer: buyer.clone(),
                burned_probe: 1,
                burned_bond: 1,
                refund_to_buyer: 2,
            }),
            None,
            "ProbeBurned records a pre-probe stop, not the authoritative StreamStopped buyer STOP settlement"
        );
        let stopped = classify(TokenContractSettlementEvent::StreamStopped {
            buyer: buyer.clone(),
            to_seller: 3,
            refund_to_buyer: 4,
        })
        .unwrap();
        assert_eq!(stopped, (3, 4));
    }

    #[test]
    fn issue_1948_buyer_stop_settlement_ignores_a_previous_address_lifecycle() {
        let buyer = "0:buyer".to_string();
        let receipt = |message_id: &str, event| TokenContractSettlementReceipt {
            message_id: message_id.to_string(),
            created_at: 7,
            cursor: format!("cursor-{message_id}"),
            event,
        };
        let mut receipts = TokenContractSettlementReceipts {
            events: vec![
                receipt(
                    "old-deploy",
                    TokenContractSettlementEvent::ContractDeployed {
                        token_contract: "0:tc".to_string(),
                    },
                ),
                receipt(
                    "old-stop",
                    TokenContractSettlementEvent::StreamStopped {
                        buyer: buyer.clone(),
                        to_seller: 3,
                        refund_to_buyer: 4,
                    },
                ),
                receipt(
                    "old-destroy",
                    TokenContractSettlementEvent::ContractDestroyed {
                        token_contract: "0:tc".to_string(),
                    },
                ),
                receipt(
                    "current-deploy",
                    TokenContractSettlementEvent::ContractDeployed {
                        token_contract: "0:tc".to_string(),
                    },
                ),
            ],
        };
        assert_eq!(exact_buyer_stop_settlement(receipts.clone()).unwrap(), None);

        receipts.events.push(receipt(
            "current-stop",
            TokenContractSettlementEvent::StreamStopped {
                buyer,
                to_seller: 5,
                refund_to_buyer: 6,
            },
        ));
        assert_eq!(exact_buyer_stop_settlement(receipts).unwrap(), Some((5, 6)));
    }

    /// the synthetic one-event baseline remains accepted.

    /// `exact_buyer_stop_settlement` skips `ProbeBurned` on purpose -- a dispute timeout emits the
    /// same event, so it cannot attribute a buyer STOP. Terminality is a weaker claim than
    /// attribution and the receipt does prove it, which is what the seller needs to stop treating a
    /// finished deal as an unexplained failure. Post-terminal activity and duplicate terminals are
    /// still refused rather than retired.
    #[test]
    fn a_lone_probe_burned_receipt_proves_a_terminal_burned_probe() {
        let receipt = |event| TokenContractSettlementReceipt {
            message_id: "receipt".to_string(),
            created_at: 7,
            cursor: "cursor".to_string(),
            event,
        };
        let probe_burned = || TokenContractSettlementEvent::ProbeBurned {
            buyer: "0:buyer".to_string(),
            burned_probe: 4_000_000_000,
            burned_bond: 4_000_000_000,
            refund_to_buyer: 4_200_000_000,
        };
        let classify = |events: Vec<TokenContractSettlementEvent>| {
            exact_probe_burn_settlement(TokenContractSettlementReceipts {
                events: events.into_iter().map(receipt).collect(),
            })
        };

        // The exact amounts of the 2026-08-04 incident, carried through unchanged.
        assert_eq!(
            classify(vec![probe_burned()]).unwrap(),
            Some((4_000_000_000, 4_000_000_000, 4_200_000_000))
        );
        assert_eq!(
            classify(Vec::new()).unwrap(),
            None,
            "a live deal is not terminal"
        );
        assert_eq!(
            classify(vec![TokenContractSettlementEvent::StreamStopped {
                buyer: "0:buyer".to_string(),
                to_seller: 3,
                refund_to_buyer: 4,
            }])
            .unwrap(),
            None,
            "an accepted probe settles as StreamStopped and is not this terminal"
        );

        let recycled = TokenContractSettlementReceipts {
            events: vec![
                receipt(probe_burned()),
                receipt(TokenContractSettlementEvent::ContractDestroyed {
                    token_contract: "0:tc".to_string(),
                }),
                receipt(TokenContractSettlementEvent::ContractDeployed {
                    token_contract: "0:tc".to_string(),
                }),
            ],
        };
        assert_eq!(
            exact_probe_burn_settlement(recycled).unwrap(),
            None,
            "a previous lifecycle's ProbeBurned is not the current deal's terminal"
        );
        for contradictory in [
            vec![probe_burned(), probe_burned()],
            vec![
                probe_burned(),
                TokenContractSettlementEvent::ProbeAccepted {
                    buyer: "0:buyer".to_string(),
                    to_seller: 1,
                    bond_returned: 1,
                },
            ],
            vec![
                probe_burned(),
                TokenContractSettlementEvent::TicksClaimed {
                    trusted: 1,
                    claimed: 1,
                },
            ],
        ] {
            assert!(
                classify(contradictory).is_err(),
                "a history that contradicts a burned probe fails closed"
            );
        }
    }

    /// the immutable reader returns the complete current lifecycle, not a synthetic
    /// one-event settlement. The production classifier must find the terminal inside that real
    /// history while still carrying its exact amounts.
    #[test]
    fn issue_1923_real_probe_burn_lifecycle_proves_the_terminal() {
        let receipt = |event| TokenContractSettlementReceipt {
            message_id: "receipt".to_string(),
            created_at: 7,
            cursor: "cursor".to_string(),
            event,
        };
        let token_contract = "0:tc".to_string();
        let buyer = "0:buyer".to_string();
        let receipts = TokenContractSettlementReceipts {
            events: vec![
                receipt(TokenContractSettlementEvent::ContractDeployed {
                    token_contract: token_contract.clone(),
                }),
                receipt(TokenContractSettlementEvent::StreamFunded {
                    buyer: buyer.clone(),
                    deposit: 8_200_000_000,
                }),
                receipt(TokenContractSettlementEvent::BuyerBondFunded {
                    amount: 4_000_000_000,
                }),
                receipt(TokenContractSettlementEvent::SellerBondFunded {
                    amount: 4_000_000_000,
                }),
                receipt(TokenContractSettlementEvent::StreamOpened {
                    buyer: buyer.clone(),
                    price_per_tick: 4_000_000_000,
                }),
                receipt(TokenContractSettlementEvent::ProbeBurned {
                    buyer,
                    burned_probe: 4_000_000_000,
                    burned_bond: 4_000_000_000,
                    refund_to_buyer: 4_200_000_000,
                }),
                receipt(TokenContractSettlementEvent::ContractDestroyed { token_contract }),
            ],
        };

        assert_eq!(
            exact_probe_burn_settlement(receipts).unwrap(),
            Some((4_000_000_000, 4_000_000_000, 4_200_000_000))
        );

        let disputed_lifecycle = TokenContractSettlementReceipts {
            events: vec![
                receipt(TokenContractSettlementEvent::ContractDeployed {
                    token_contract: "0:disputed".to_string(),
                }),
                receipt(TokenContractSettlementEvent::StreamFunded {
                    buyer: "0:buyer".to_string(),
                    deposit: 8_200_000_000,
                }),
                receipt(TokenContractSettlementEvent::StreamOpened {
                    buyer: "0:buyer".to_string(),
                    price_per_tick: 4_000_000_000,
                }),
                receipt(TokenContractSettlementEvent::ProbeAccepted {
                    buyer: "0:buyer".to_string(),
                    to_seller: 4_000_000_000,
                    bond_returned: 4_000_000_000,
                }),
                receipt(TokenContractSettlementEvent::StreamDisputed {
                    buyer: "0:buyer".to_string(),
                    at: 8,
                }),
                receipt(TokenContractSettlementEvent::ProbeBurned {
                    buyer: "0:buyer".to_string(),
                    burned_probe: 4_000_000_000,
                    burned_bond: 4_000_000_000,
                    refund_to_buyer: 4_200_000_000,
                }),
                receipt(TokenContractSettlementEvent::ContractDestroyed {
                    token_contract: "0:disputed".to_string(),
                }),
            ],
        };
        assert_eq!(
            exact_probe_burn_settlement(disputed_lifecycle).unwrap(),
            Some((4_000_000_000, 4_000_000_000, 4_200_000_000)),
            "a dispute transition before ProbeBurned changes attribution, not terminality"
        );
    }

    #[test]
    fn issue_1923_only_current_terminal_kinds_are_selected_from_their_lifecycle() {
        let receipt = |event| TokenContractSettlementReceipt {
            message_id: "receipt".to_string(),
            created_at: 7,
            cursor: "cursor".to_string(),
            event,
        };
        let classify = |event| {
            exact_terminal_settlement(TokenContractSettlementReceipts {
                events: vec![
                    receipt(TokenContractSettlementEvent::ContractDeployed {
                        token_contract: "0:tc".to_string(),
                    }),
                    receipt(event),
                    receipt(TokenContractSettlementEvent::ContractDestroyed {
                        token_contract: "0:tc".to_string(),
                    }),
                ],
            })
            .unwrap()
        };

        assert_eq!(
            classify(TokenContractSettlementEvent::StreamStopped {
                buyer: "0:buyer".to_string(),
                to_seller: 3,
                refund_to_buyer: 4,
            }),
            Some(DealTerminalSettlement::StreamStopped {
                to_seller: 3,
                refund_to_buyer: 4,
            })
        );
        assert_eq!(
            classify(TokenContractSettlementEvent::DisputeResolved {
                to_seller: 5,
                refund_to_buyer: 6,
                released: false,
            }),
            Some(DealTerminalSettlement::DisputeResolved {
                to_seller: 5,
                refund_to_buyer: 6,
                released: false,
            })
        );
        assert!(
            exact_terminal_settlement(TokenContractSettlementReceipts {
                events: vec![
                    receipt(TokenContractSettlementEvent::ContractDeployed {
                        token_contract: "0:tc".to_string(),
                    }),
                    receipt(TokenContractSettlementEvent::StreamReclaimed {
                        buyer: "0:buyer".to_string(),
                        refund_to_buyer: 7,
                    }),
                    receipt(TokenContractSettlementEvent::ContractDestroyed {
                        token_contract: "0:tc".to_string(),
                    }),
                ],
            })
            .is_err(),
            "the unused legacy StreamReclaimed ABI event must not prove a current terminal settlement"
        );
    }

    fn valid_stop_state() -> Value {
        json!({
            "funded": true,
            "opened": true,
            "probeAccepted": true,
            "disputed": false,
            "deposit": "3000000000",
            "probeTick": "0",
            "finalizedOwed": "2000000000",
            "tokensFinal": "2000000",
            "tokensPending": "3000000",
            "probeTime": "1",
            "lastClaimTime": "3",
            "disputeTime": "0",
            "fundedTime": "1"
        })
    }

    fn valid_stop_bond() -> Value {
        json!({
            "bondFunded": true,
            "bondHeld": "2000000000",
            "bondRequired": "2000000000"
        })
    }

    fn stop_snapshot(
        state: TcSettleState,
        is_subscription: bool,
        buyer_bond_held: u128,
        buyer_bond_required: u128,
    ) -> DealChainSnapshot {
        let sub_weeks = if is_subscription {
            SUBSCRIPTION_WEEKS
        } else {
            0
        };
        DealChainSnapshot {
            account_code_hash: "code".to_string(),
            account_boc_hash: "boc".to_string(),
            state: DealChainState {
                funded: true,
                opened: state.opened,
                probe_accepted: state.probe_accepted,
                disputed: false,
                deposit: state.deposit,
                finalized_owed: 0,
                tokens_final: state.tokens_final,
                tokens_pending: state.tokens_pending,
                probe_tick: state.probe_tick,
                funded_time: Some(1),
                probe_time: 1,
                last_claim_time: 3,
                dispute_time: 0,
            },
            subscription: DealSubscription {
                deal_flags: if is_subscription {
                    crate::market::flags::SUBSCRIPTION
                } else {
                    0
                },
                sub_weeks,
                week_index: 0,
                tokens_per_week: if is_subscription {
                    crate::params::TICK_SIZE
                } else {
                    2 * crate::params::TICK_SIZE
                },
                funded_tokens: if is_subscription {
                    4 * crate::params::TICK_SIZE
                } else {
                    2 * crate::params::TICK_SIZE
                },
                tokens_paid: 0,
                period_start: 1,
                week_base_tokens: 0,
            },
            seller_bond: DealSellerBond {
                bond_funded: true,
                bond_held: state.seller_bond,
                bond_required: state.seller_bond,
            },
            buyer_bond: crate::market::DealBuyerBond {
                bond_held: buyer_bond_held,
                bond_required: buyer_bond_required,
            },
        }
    }

    #[test]
    fn stop_getters_accept_complete_strict_shape() {
        assert_eq!(
            tc_stop_settle_state_from_json("0:tc", &valid_stop_state(), Some(&valid_stop_bond()))
                .unwrap(),
            TcSettleState {
                opened: true,
                probe_accepted: true,
                probe_tick: 0,
                tokens_final: 2_000_000,
                tokens_pending: 3_000_000,
                deposit: 3_000_000_000,
                seller_bond: 2_000_000_000,
            }
        );
    }

    /// Every field a settlement depends on must be present and well-formed, or the client refuses to send.
    /// A malformed read must never be silently defaulted to zero: that would understate what the seller is
    /// owed and move real money on a guess.
    #[test]
    fn stop_getters_fail_closed_on_missing_wrong_type_or_malformed_required_fields() {
        for field in ["tokensFinal", "tokensPending", "deposit", "probeTick"] {
            for (label, replacement) in [
                ("missing", None),
                ("wrong-type", Some(json!(1))),
                ("malformed", Some(json!("bad"))),
            ] {
                let mut state = valid_stop_state();
                match replacement {
                    Some(value) => state[field] = value,
                    None => {
                        state.as_object_mut().unwrap().remove(field);
                    }
                }
                let error =
                    tc_stop_settle_state_from_json("0:tc", &state, Some(&valid_stop_bond()))
                        .expect_err(label);
                let reason = error.to_string();
                assert!(reason.contains(field), "{label} {field}: {reason}");
                assert!(
                    reason.contains("refusing STOP before money moves"),
                    "{label} {field}: {reason}"
                );
            }
        }

        // `opened` is a bool and is equally required.
        let mut state = valid_stop_state();
        state.as_object_mut().unwrap().remove("opened");
        let error = tc_stop_settle_state_from_json("0:tc", &state, Some(&valid_stop_bond()))
            .expect_err("missing opened");
        assert!(error.to_string().contains("opened"));

        for (label, replacement) in [
            ("missing", None),
            ("wrong-type", Some(json!(2))),
            ("malformed", Some(json!("bad"))),
        ] {
            let mut bond = valid_stop_bond();
            match replacement {
                Some(value) => bond["bondHeld"] = value,
                None => {
                    bond.as_object_mut().unwrap().remove("bondHeld");
                }
            }
            let error = tc_stop_settle_state_from_json("0:tc", &valid_stop_state(), Some(&bond))
                .expect_err(label);
            let reason = error.to_string();
            assert!(reason.contains("bondHeld"), "{label}: {reason}");
            assert!(reason.contains("refusing STOP before money moves"));
        }

        let error = tc_stop_settle_state_from_json("0:tc", &valid_stop_state(), None)
            .expect_err("missing getSellerBond response");
        assert!(error
            .to_string()
            .contains("getSellerBond() returned no data"));
    }

    /// The claim pipeline cannot run backwards. A read where the newest claim is BELOW the promoted total is
    /// incoherent, and settling on it would credit or refund an amount neither side agreed to.
    #[test]
    fn stop_getters_reject_a_pipeline_that_runs_backwards() {
        let mut state = valid_stop_state();
        state["tokensPending"] = json!("1000000"); // below tokensFinal
        let error = tc_stop_settle_state_from_json("0:tc", &state, Some(&valid_stop_bond()))
            .expect_err("inverted pipeline");
        let reason = error.to_string();
        assert!(reason.contains("not monotonic"), "{reason}");
        assert!(reason.contains("before money moves"), "{reason}");
    }

    /// A STOP settles BY FACT: the promoted consumption is credited and the rest of the escrow returns.
    /// There is no probe and therefore no burn on this path at all.
    #[test]
    fn stop_settles_by_fact_and_never_burns() {
        let state =
            tc_stop_settle_state_from_json("0:tc", &valid_stop_state(), Some(&valid_stop_bond()))
                .unwrap();
        let snapshot = stop_snapshot(state, false, 0, 0);
        assert_eq!(
            settle_stop(&snapshot).unwrap(),
            Settlement::AmicableSplit {
                to_seller_ticks: 2,
                to_buyer_refund: 3_000_000_000,
            },
            "two promoted ticks are paid; the contested third is not"
        );
    }

    /// An exhausted deal (nothing claimed, nothing left) is still a valid STOP: it simply moves nothing.
    #[test]
    fn stop_on_an_empty_deal_moves_nothing() {
        let mut raw = valid_stop_state();
        raw["tokensFinal"] = json!("0");
        raw["tokensPending"] = json!("0");
        raw["deposit"] = json!("0");
        let state = tc_stop_settle_state_from_json("0:tc", &raw, Some(&valid_stop_bond())).unwrap();
        let snapshot = stop_snapshot(state, false, 0, 0);
        assert_eq!(
            settle_stop(&snapshot).unwrap(),
            Settlement::AmicableSplit {
                to_seller_ticks: 0,
                to_buyer_refund: 0,
            }
        );
    }

    /// A repeated STOP on a closed deal must be refused before it costs gas.
    #[test]
    fn stop_on_a_closed_deal_is_refused() {
        let mut raw = valid_stop_state();
        raw["opened"] = json!(false);
        let state = tc_stop_settle_state_from_json("0:tc", &raw, Some(&valid_stop_bond())).unwrap();
        let snapshot = stop_snapshot(state, false, 0, 0);
        let error = settle_stop(&snapshot).expect_err("closed deal");
        assert!(error.to_string().contains("not OPEN"));
    }

    /// The contested tail is exactly what a dispute puts at stake, and it never reads negative.
    #[test]
    fn contested_tail_is_the_unpromoted_remainder() {
        let state =
            tc_stop_settle_state_from_json("0:tc", &valid_stop_state(), Some(&valid_stop_bond()))
                .unwrap();
        assert_eq!(state.contested_tokens(), 1_000_000, "one tick contested");
        assert_eq!(state.trusted_ticks(), 2);
    }

    #[test]
    fn clean_stop_refunds_held_buyer_bond_pre_and_post_probe_only_for_subscriptions() {
        for probe_accepted in [false, true] {
            for (shape, is_subscription, held, required, expected_refund) in [
                ("ordinary", false, 0, 0, 3_000_000_000),
                (
                    "subscription",
                    true,
                    2_000_000_000,
                    2_000_000_000,
                    5_000_000_000,
                ),
            ] {
                let state = TcSettleState {
                    opened: true,
                    probe_accepted,
                    probe_tick: if probe_accepted { 0 } else { 1_000_000_000 },
                    tokens_final: 2 * crate::params::TICK_SIZE,
                    tokens_pending: 3 * crate::params::TICK_SIZE,
                    deposit: 3_000_000_000,
                    seller_bond: 2_000_000_000,
                };
                let snapshot = stop_snapshot(state, is_subscription, held, required);
                let settlement = settle_stop(&snapshot).unwrap();
                let refund = match settlement {
                    Settlement::BurnBoth(outcome) => {
                        assert!(!probe_accepted, "{shape} post-probe STOP must not burn");
                        outcome.buyer_refund
                    }
                    Settlement::AmicableSplit {
                        to_buyer_refund, ..
                    } => {
                        assert!(probe_accepted, "{shape} pre-probe STOP must burn");
                        to_buyer_refund
                    }
                    other => panic!("{shape} unexpected STOP projection: {other:?}"),
                };
                assert_eq!(
                    refund, expected_refund,
                    "{shape} probeAccepted={probe_accepted}"
                );
            }
        }
    }

    #[test]
    fn stop_rejects_invalid_buyer_bond_shapes_and_refund_overflow() {
        let state = TcSettleState {
            opened: true,
            probe_accepted: true,
            probe_tick: 0,
            tokens_final: 0,
            tokens_pending: 0,
            deposit: 1,
            seller_bond: 1,
        };
        // The shape 4.0.35 actually produces, and the reason this test changed: an ordinary funded
        // deal holds `2 * pricePerTick` and reports it as (held, 0), because getBuyerBond()'s
        // requirement is hard-zero off a subscription. Refusing this is what killed six live proofs.
        settle_stop(&stop_snapshot(state, false, 1, 0)).expect(
            "an ordinary deal holding a buyer bond is a settleable deal, not an incoherent read",
        );

        for (label, snapshot, expected) in [
            (
                "held above the deal's bond size",
                stop_snapshot(state, true, 2, 1),
                "exceeds the deal's bond size",
            ),
            (
                "subscription buyer bond does not match seller requirement",
                stop_snapshot(state, true, 0, 0),
                "is not the shape getBuyerBond() can report",
            ),
            (
                "ordinary deal reporting a non-zero requirement",
                stop_snapshot(state, false, 1, 1),
                "is not the shape getBuyerBond() can report",
            ),
        ] {
            let reason = settle_stop(&snapshot).expect_err(label).to_string();
            assert!(reason.contains(expected), "{label}: {reason}");
            assert!(
                reason.contains("refusing STOP before money moves"),
                "{label}: {reason}"
            );
        }

        let overflow = stop_snapshot(
            TcSettleState {
                deposit: u128::MAX,
                ..state
            },
            true,
            1,
            1,
        );
        let reason = settle_stop(&overflow)
            .expect_err("buyer refund overflow")
            .to_string();
        assert!(reason.contains("overflows uint128"), "{reason}");
    }

    #[test]
    fn live_snapshot_includes_held_buyer_bond_and_terminal_snapshot_clears_it() {
        let live = stop_snapshot(
            TcSettleState {
                opened: true,
                probe_accepted: true,
                probe_tick: 0,
                tokens_final: 0,
                tokens_pending: 0,
                deposit: 3_000_000_000,
                seller_bond: 2_000_000_000,
            },
            true,
            2_000_000_000,
            2_000_000_000,
        );
        assert_eq!(live.buyer_locked().unwrap(), 5_000_000_000);
        assert!(matches!(
            settle_stop(&live).unwrap(),
            Settlement::AmicableSplit {
                to_buyer_refund: 5_000_000_000,
                ..
            }
        ));

        let terminal = stop_snapshot(
            TcSettleState {
                opened: false,
                probe_accepted: true,
                probe_tick: 0,
                tokens_final: 0,
                tokens_pending: 0,
                deposit: 0,
                seller_bond: 0,
            },
            true,
            0,
            2_000_000_000,
        );
        assert_eq!(terminal.buyer_locked().unwrap(), 0);
    }

    #[test]
    fn settlement_reader_uses_only_the_coherent_deal_snapshot() {
        let source = include_str!("backends.rs");
        let start = source
            .find("async fn tc_settle_state(")
            .expect("strict settlement reader");
        let end = source[start..]
            .find("fn reqwest_error_is_transport(")
            .map(|offset| start + offset)
            .expect("function after strict STOP reader");
        let body = &source[start..end];

        assert_eq!(body.matches(".token_contract_deal_snapshot(").count(), 1);
        for forbidden in [
            ".token_contract_state(",
            ".token_contract_seller_bond(",
            ".token_contract_buyer_bond(",
        ] {
            assert!(
                !body.contains(forbidden),
                "STOP reader must not sample {forbidden} independently"
            );
        }
    }

    #[tokio::test]
    async fn independently_constructed_callers_share_one_tc_serialization_slot() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let first = explicit_stop_slot("0:ABCDEF").unwrap();
        let second = explicit_stop_slot(" 0:abcdef ").unwrap();
        assert!(
            Arc::ptr_eq(&first, &second),
            "normalized TokenContract identity must select one shared slot"
        );

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let run = |slot: ExplicitStopSlot| {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            tokio::spawn(async move {
                let _slot = slot.lock().await;
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                active.fetch_sub(1, Ordering::SeqCst);
            })
        };
        let one = run(first);
        let two = run(second);
        one.await.unwrap();
        two.await.unwrap();
        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "independent callers for one TC must never overlap explicit STOP work"
        );
    }

    #[test]
    fn pending_ambiguous_stop_remains_ambiguous_and_forbids_resubmit() {
        let error = pending_explicit_stop_error("0:pending", "HTTP 503 outcome ambiguous");
        let ChainError::AmbiguousSubmit(message) = error else {
            panic!("pending ambiguous STOP must retain ambiguous classification");
        };
        assert!(message.contains("exactly one explicit STOP POST"));
        assert!(message.contains("no authoritative settlement receipt was observed"));

        let source = include_str!("backends.rs");
        let start = source
            .find("async fn explicit_buyer_stop_with<")
            .expect("shared explicit STOP implementation");
        let end = source[start..]
            .find("impl RealChainBackend {")
            .map(|offset| start + offset)
            .expect("end of shared explicit STOP implementation");
        let shared = &source[start..end];
        let pending = shared
            .find("ExplicitStopSlotState::Pending {")
            .expect("pending explicit STOP branch");
        let idle = shared[pending..]
            .find("ExplicitStopSlotState::Idle")
            .map(|offset| pending + offset)
            .expect("idle explicit STOP branch");
        let pending_body = &shared[pending..idle];
        assert!(
            !pending_body.contains(".stream_stop("),
            "a caller that observes an ambiguous pending STOP must not resubmit"
        );
    }

    #[test]
    fn submitted_stop_with_exact_inbound_proof_keeps_its_authoritative_action() {
        let receipt = crate::SettlementActionReceipt {
            token_contract: "0:tc".to_string(),
            action: crate::SettlementAction::BuyerStop,
            message_id: "our-stop".to_string(),
            created_at: 82,
            event: crate::SettlementActionEvent::StreamStopped {
                buyer: "0:buyer".to_string(),
                to_seller: 10_u128.into(),
                refund_to_buyer: 90_u128.into(),
            },
            pre_bonds: crate::SettlementActionBondState {
                seller_bond_held: 20_u128.into(),
                seller_bond_required: 20_u128.into(),
                buyer_bond_held: 0_u128.into(),
                buyer_bond_required: 0_u128.into(),
            },
            post_state: None,
        };

        assert!(matches!(
            buyer_stop_settlement_from_submitted_receipt(receipt, true),
            Settlement::AuthoritativeReceipt(receipt) if receipt.message_id == "our-stop"
        ));
    }

    #[test]
    fn submitted_stop_without_inbound_proof_records_an_unknown_closer() {
        let receipt = crate::SettlementActionReceipt {
            token_contract: "0:tc".to_string(),
            action: crate::SettlementAction::BuyerStop,
            message_id: "racing-finalize".to_string(),
            created_at: 83,
            event: crate::SettlementActionEvent::StreamStopped {
                buyer: "0:buyer".to_string(),
                to_seller: 10_u128.into(),
                refund_to_buyer: 90_u128.into(),
            },
            pre_bonds: crate::SettlementActionBondState {
                seller_bond_held: 20_u128.into(),
                seller_bond_required: 20_u128.into(),
                buyer_bond_held: 0_u128.into(),
                buyer_bond_required: 0_u128.into(),
            },
            post_state: None,
        };

        let Settlement::BuyerStopTerminal(receipt) =
            buyer_stop_settlement_from_submitted_receipt(receipt, false)
        else {
            panic!("unattributed terminal must not be called our STOP");
        };
        assert_eq!(
            receipt.fact,
            crate::market::BuyerStopTerminalFact::UnknownCloser
        );
        assert!(receipt.stop_submitted);
        assert_eq!(receipt.message_id, "racing-finalize");
    }

    #[test]
    fn submitted_stop_fact_requires_an_exact_terminal_inbound_message_id_match() {
        let our_messages = vec![
            "unrelated-ensure-balance".to_string(),
            "our-stop".to_string(),
        ];
        assert_eq!(
            submitted_buyer_stop_fact(Some(&our_messages), Some("our-stop")),
            crate::market::BuyerStopTerminalFact::SubmittedStop
        );
        assert_eq!(
            submitted_buyer_stop_fact(Some(&our_messages), Some("racing-finalize")),
            crate::market::BuyerStopTerminalFact::UnknownCloser,
            "a submitted STOP whose internal message lost the terminal race must not be called ours"
        );
        assert_eq!(
            submitted_buyer_stop_fact(None, Some("terminal")),
            crate::market::BuyerStopTerminalFact::UnknownCloser
        );
        assert_eq!(
            submitted_buyer_stop_fact(Some(&our_messages), None),
            crate::market::BuyerStopTerminalFact::UnknownCloser
        );

        let records = [
            crate::market::BuyerStopTerminalFact::SubmittedStop.to_string(),
            crate::market::BuyerStopTerminalFact::AlreadyClosed.to_string(),
            crate::market::BuyerStopTerminalFact::UnknownCloser.to_string(),
        ];
        assert_eq!(
            records
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            3
        );
    }

    #[test]
    fn settlement_receipt_attribution_requires_complete_chain_evidence_or_is_unknown() {
        let buyer = Address::parse(&format!("0:{}", "44".repeat(32))).unwrap();
        let terminal_call = crate::chain::client::TokenContractInboundCall {
            message_id: "our-internal-stop".to_string(),
            source: buyer.with_workchain(),
            function: "stop".to_string(),
        };
        let response = |message: Value| {
            json!({
                "data": {
                    "blockchain": {
                        "message": message
                    }
                }
            })
        };
        let classify =
            |raw: Value, call: Option<&crate::chain::client::TokenContractInboundCall>| {
                let submitted = crate::chain::client::parse_submitted_buyer_stop_out_message_ids(
                    &raw,
                    "client-stream-stop",
                    &buyer.with_workchain(),
                )
                .ok()
                .flatten();
                submitted_buyer_stop_fact_from_chain_evidence(submitted.as_deref(), call, &buyer)
            };
        let exact = response(json!({
            "id": "client-stream-stop",
            "dst": buyer.with_workchain(),
            "dst_transaction": {
                "status": 3,
                "aborted": false,
                "out_msgs": ["unrelated", "our-internal-stop"]
            }
        }));
        assert_eq!(
            classify(exact.clone(), Some(&terminal_call)),
            BuyerStopTerminalFact::SubmittedStop
        );

        let mismatched = response(json!({
            "id": "client-stream-stop",
            "dst": buyer.with_workchain(),
            "dst_transaction": {
                "status": 3,
                "aborted": false,
                "out_msgs": ["different-internal-call"]
            }
        }));
        let absent = response(Value::Null);
        let unfinished = response(json!({
            "id": "client-stream-stop",
            "dst": buyer.with_workchain(),
            "dst_transaction": {
                "status": 1,
                "aborted": false,
                "out_msgs": ["our-internal-stop"]
            }
        }));
        let aborted = response(json!({
            "id": "client-stream-stop",
            "dst": buyer.with_workchain(),
            "dst_transaction": {
                "status": 3,
                "aborted": true,
                "out_msgs": ["our-internal-stop"]
            }
        }));
        for (case, raw) in [
            ("mismatched", mismatched),
            ("absent", absent),
            ("unfinished", unfinished),
            ("aborted", aborted),
        ] {
            assert_eq!(
                classify(raw, Some(&terminal_call)),
                BuyerStopTerminalFact::UnknownCloser,
                "{case} chain evidence must never name a likely closer"
            );
        }

        let wrong_source = crate::chain::client::TokenContractInboundCall {
            source: format!("0:{}", "55".repeat(32)),
            ..terminal_call.clone()
        };
        let wrong_function = crate::chain::client::TokenContractInboundCall {
            function: "finalize".to_string(),
            ..terminal_call.clone()
        };
        for (case, call) in [
            ("missing terminal call", None),
            ("foreign terminal source", Some(&wrong_source)),
            ("different terminal function", Some(&wrong_function)),
        ] {
            assert_eq!(
                classify(exact.clone(), call),
                BuyerStopTerminalFact::UnknownCloser,
                "{case} must remain unknown"
            );
        }
    }

    proptest! {
        /// However the pipeline stands, a STOP credits ONLY promoted consumption. The contested tail is never
        /// converted into seller revenue by this path -- that is the property which makes an inflated final
        /// claim worthless, and it must hold for every reachable state.
        #[test]
        fn stop_never_pays_for_the_contested_tail(
            trusted_ticks in 0u128..1_000,
            contested_ticks in 0u128..1_000,
            deposit in 0u128..u64::MAX as u128,
            buyer_bond in 1u128..u64::MAX as u128,
        ) {
            let state = TcSettleState {
                opened: true,
                probe_accepted: true,
                probe_tick: 0,
                tokens_final: trusted_ticks * crate::params::TICK_SIZE,
                tokens_pending: (trusted_ticks + contested_ticks) * crate::params::TICK_SIZE,
                deposit,
                seller_bond: buyer_bond,
            };
            let snapshot = stop_snapshot(state, true, buyer_bond, buyer_bond);
            match settle_stop(&snapshot).unwrap() {
                Settlement::AmicableSplit { to_seller_ticks, to_buyer_refund } => {
                    prop_assert_eq!(
                        u128::from(to_seller_ticks), trusted_ticks,
                        "only promoted ticks are credited"
                    );
                    prop_assert_eq!(to_buyer_refund, deposit + buyer_bond);
                }
                other => prop_assert!(false, "a STOP must settle by fact, got {:?}", other),
            }
        }

        /// A strict read either yields a coherent state or an error -- it must never panic or silently
        /// invent values, whatever the getter returns.
        #[test]
        fn strict_read_is_total_over_arbitrary_numeric_strings(
            final_raw in "[0-9]{1,20}",
            pending_raw in "[0-9]{1,20}",
            deposit_raw in "[0-9]{1,20}",
        ) {
            let raw = json!({
                "funded": true,
                "opened": true,
                "probeAccepted": true,
                "disputed": false,
                "deposit": deposit_raw,
                "probeTick": "0",
                "finalizedOwed": "0",
                "tokensFinal": final_raw,
                "tokensPending": pending_raw,
                "probeTime": "1",
                "lastClaimTime": "3",
                "disputeTime": "0",
                "fundedTime": "1"
            });
            match tc_stop_settle_state_from_json("0:tc", &raw, Some(&valid_stop_bond())) {
                Ok(state) => {
                    prop_assert!(
                        state.tokens_pending >= state.tokens_final,
                        "an accepted read is always a coherent pipeline"
                    );
                }
                Err(error) => {
                    let reason = error.to_string();
                    prop_assert!(
                        reason.contains("before money moves") || reason.contains("malformed"),
                        "a rejection must say why: {reason}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod checked_shell_tests {
    use super::*;

    #[test]
    fn checked_shell_rejects_conversion_and_addition_overflow() {
        assert_eq!(
            checked_shell(&[Shell::MAX as u128], "test").unwrap(),
            Shell::MAX
        );
        assert!(checked_shell(&[Shell::MAX as u128 + 1], "test").is_err());
        assert!(checked_shell(&[u128::MAX, 1], "test").is_err());
    }

    #[test]
    fn snapshot_total_preserves_uint128_and_rejects_addition_overflow() {
        let above_shell = Shell::MAX as u128 + 1;
        assert_eq!(snapshot_total(&[above_shell]), Some(above_shell));
        assert_eq!(snapshot_total(&[u128::MAX, 1]), None);
    }
}

/// A "wrong role" error: a counterparty's method was called on a per-role backend.
fn wrong_role(method: &str, want: &str) -> ChainError {
    ChainError::Chain(format!(
        "{method}: a `{want}` role action on a backend of a different role -- run `dexdo {want}`"
    ))
}

fn cleanup_unopened_confirmed(state: Option<DealChainState>) -> bool {
    state.is_none_or(|state| !state.funded)
}

async fn wait_cleanup_unopened_with<Read, ReadFuture, Pause, PauseFuture>(
    tc: &str,
    mut read: Read,
    mut pause: Pause,
) -> Result<(), ChainError>
where
    Read: FnMut() -> ReadFuture,
    ReadFuture: std::future::Future<Output = Result<Option<DealChainState>, ChainError>>,
    Pause: FnMut() -> PauseFuture,
    PauseFuture: std::future::Future<Output = ()>,
{
    for _ in 0..crate::params::CLEANUP_UNOPENED_CONFIRM_MAX_READS {
        let state = read().await?;
        if cleanup_unopened_confirmed(state) {
            return Ok(());
        }
        pause().await;
    }
    Err(ChainError::Chain(format!(
        "TC {}: cleanupUnopened outcome is bounded-ambiguous; state remained unchanged at funded=true through the observation window",
        display_token_contract(tc)
    )))
}

impl RealChainBackend {
    /// Bounded read-only confirmation for an already-submitted `streamCleanup`.
    pub async fn wait_cleanup_unopened(&self, tc: &Address) -> Result<(), ChainError> {
        wait_cleanup_unopened_with(
            &tc.to_string(),
            || async { self.token_contract_deal_state(tc).await.map_err(map_err) },
            || tokio::time::sleep(crate::params::CLEANUP_UNOPENED_CONFIRM_POLL_INTERVAL),
        )
        .await
    }

    /// Bounded read-only confirmation that a deal contract is GONE: its account no longer
    /// answers `getState`, which is what `selfdestruct` leaves behind and what
    /// `token_contract_deal_snapshot` already reports as "inactive/closed" everywhere else in this
    /// client.

    /// `wait_cleanup_unopened` above cannot serve this: its predicate is satisfied by
    /// `funded == false`, which an UNSOLD deal has from birth, so it would confirm a destruct that
    /// never happened. The absent account is the only fact that says the contract died.
    pub async fn wait_deal_destroyed(&self, tc: &Address) -> Result<(), ChainError> {
        for _ in 0..crate::params::DEAL_DESTROY_CONFIRM_MAX_READS {
            if self
                .token_contract_deal_state(tc)
                .await
                .map_err(map_err)?
                .is_none()
            {
                return Ok(());
            }
            tokio::time::sleep(crate::params::DEAL_DESTROY_CONFIRM_POLL_INTERVAL).await;
        }
        Err(ChainError::Chain(format!(
            "TC {}: still answers getState through the observation window, so the close did not \
             destroy it; no refund figure is claimed and nothing was sent a second time",
            display_token_contract(tc)
        )))
    }

    async fn raw_resting_sell_orders_for_tc(
        &self,
        order_book: &Address,
        token_contract: &Address,
    ) -> Result<Vec<OrderBookOrder>> {
        // One account read, then a filter -- not one chain call per id the book has ever issued.
        // This runs at seller startup, before the readiness probe, so the gateway waits on it:
        // measured on the chain, the walk it replaces cost 42 s on a book that had issued 467 ids
        // and was resting nothing, growing with the book's age and never falling.
        let display_book = display_dexdo_address(order_book);
        if self.inference_orderbook_stats(order_book).await?.is_none() {
            return Ok(Vec::new());
        }
        let wanted = token_contract.with_workchain();
        let mut orders = Vec::new();
        for (order_id, raw) in self.inference_orderbook_slots(order_book).await? {
            if let Some(order) = resting_sell_for_tc(order_id, &raw, &wanted, &display_book)? {
                orders.push(order);
            }
        }
        Ok(orders)
    }

    pub async fn inference_orderbook_snapshot(
        &self,
        order_book: &Address,
        frame_model: &str,
        model_hash: &str,
    ) -> Result<OrderBookSnapshot> {
        let Some(stats_value) = self.inference_orderbook_stats(order_book).await? else {
            return Ok(OrderBookSnapshot {
                frame_model: frame_model.to_string(),
                model_hash: model_hash.to_string(),
                order_book: order_book.with_workchain(),
                stats: None,
                orders: Vec::new(),
            });
        };
        let stats = orderbook_stats_from_getter(&stats_value);
        // The book keeps its live orders in `_orders`, and the whole account storage is ONE read.
        // Walking `getOrder(id)` from 1 to `nextOrderId` spends a chain call on every id the book
        // ever issued, including the deleted slots of cancelled, filled and expired orders, which
        // never come back. That cost grows with the book's age and never falls: measured on
        // On the test chain, a book that had issued 467 ids took 208s to read while resting nothing at all,
        // against 60s at 75 ids -- 0.38s per id ever issued.
        let orders = self.inference_orderbook_live_orders(order_book).await?;
        Ok(OrderBookSnapshot {
            frame_model: frame_model.to_string(),
            model_hash: model_hash.to_string(),
            order_book: order_book.with_workchain(),
            stats: Some(stats),
            orders,
        })
    }

    /// Every live order of a book, decoded from ONE account snapshot.

    /// The rows are the same rows `getOrder` returns: `_orders` is the map `getOrder` reads, and
    /// the field names come from the one ABI that declares both. What changes is the number of
    /// chain calls -- one, instead of one per id the book has ever issued.

    /// Fails loud when the storage does not decode. A silent fall back to the per-id walk would
    /// hide an ABI/storage mismatch behind minutes of chain reads, and the walk is exactly what
    /// this path exists to avoid.
    pub async fn inference_orderbook_live_orders(
        &self,
        order_book: &Address,
    ) -> Result<Vec<OrderBookOrder>> {
        let display_book = display_dexdo_address(order_book);
        let account = self
            .client()
            .get_account_retrying(order_book)
            .await?
            .ok_or_else(|| anyhow!("InferenceOrderBook {display_book} account is not found"))?;
        let boc = account.boc.as_deref().ok_or_else(|| {
            anyhow!("InferenceOrderBook {display_book} account carries no BOC to decode")
        })?;
        let fields =
            Self::decode_account_storage_fields(boc, INFERENCE_ORDERBOOK_ABI, "InferenceOrderBook")
                .map_err(|error| {
                    anyhow!("decode InferenceOrderBook {display_book} storage: {error:#}")
                })?;
        orderbook_orders_from_storage(&fields, &display_book)
    }

    /// The book's `_orders` slots, unparsed, from one account snapshot.

    /// For the caller that must decide for itself what an unparseable row means.
    pub async fn inference_orderbook_slots(
        &self,
        order_book: &Address,
    ) -> Result<Vec<(u128, Value)>> {
        let display_book = display_dexdo_address(order_book);
        let account = self
            .client()
            .get_account_retrying(order_book)
            .await?
            .ok_or_else(|| anyhow!("InferenceOrderBook {display_book} account is not found"))?;
        let boc = account.boc.as_deref().ok_or_else(|| {
            anyhow!("InferenceOrderBook {display_book} account carries no BOC to decode")
        })?;
        let fields =
            Self::decode_account_storage_fields(boc, INFERENCE_ORDERBOOK_ABI, "InferenceOrderBook")
                .map_err(|error| {
                    anyhow!("decode InferenceOrderBook {display_book} storage: {error:#}")
                })?;
        orderbook_slots_from_storage(&fields, &display_book)
    }

    /// Read book identity/activity/counters without walking historical order ids.
    pub async fn inference_orderbook_summary(
        &self,
        order_book: &Address,
        frame_model: &str,
        model_hash: &str,
    ) -> Result<OrderBookSnapshot> {
        let stats = self
            .inference_orderbook_stats(order_book)
            .await?
            .map(|stats| orderbook_stats_from_getter(&stats));
        Ok(OrderBookSnapshot {
            frame_model: frame_model.to_string(),
            model_hash: model_hash.to_string(),
            order_book: order_book.with_workchain(),
            stats,
            orders: Vec::new(),
        })
    }

    /// Read and parse exactly one order id without scanning earlier deleted ids.
    pub async fn inference_orderbook_parsed_order(
        &self,
        order_book: &Address,
        order_id: u128,
    ) -> Result<Option<OrderBookOrder>> {
        let Some(order) = self.inference_orderbook_order(order_book, order_id).await? else {
            return Err(anyhow!(
                "getOrder({order_id}) returned no fixed-id row; only an explicit all-zero \
                 tombstone proves absence"
            ));
        };
        expected_orderbook_order_from_getter(order_id, &order)
    }

    pub async fn inference_orderbook_snapshot_for_note(
        &self,
        note: &Address,
        frame_model: &str,
        model_hash: &str,
        tick_size: u128,
    ) -> Result<OrderBookSnapshot> {
        let order_book = self
            .inference_orderbook_address(note, model_hash, tick_size)
            .await?;
        self.inference_orderbook_snapshot(&order_book, frame_model, model_hash)
            .await
    }

    /// Keep new-money reserve checks separate from the charge for an existing deal's exit.
    async fn require_tc_gas(&self, tc: &Address, operation: TcGasOperation<'_>) -> Result<()> {
        let note_call = match operation {
            TcGasOperation::Stop(note) => Some((note, "streamStop")),
            TcGasOperation::Dispute(note) => Some((note, "streamDispute")),
            TcGasOperation::CleanupUnopened(note) => Some((note, "streamCleanup")),
            _ => None,
        };
        if let Some((note, call)) = note_call {
            return self
                .require_buyer_note_charge(note, call, crate::params::DEAL_BURN_TERMINAL_RAW)
                .await;
        }
        let have = self.active_deal_reserve_ecc(tc).await?;
        let (required, action) = match operation {
            TcGasOperation::SettleWeek => (crate::params::DEAL_BURN_SETTLE_RAW, "settleWeek"),
            TcGasOperation::Stop(_)
            | TcGasOperation::Dispute(_)
            | TcGasOperation::CleanupUnopened(_) => unreachable!(),
        };
        anyhow::ensure!(have >= required,
            "TokenContract {} ECC[2] reserve {have} raw nanoSHELL is below {required} raw nanoSHELL required for {action}; seller-side ECC[2] top-up is required",
            display_token_contract(tc));
        Ok(())
    }

    async fn require_matched_buy_reserve(
        &self,
        ask: &OrderBookOrder,
        fill_ticks: u128,
    ) -> Result<()> {
        let tc = Address::parse(
            ask.token_contract
                .as_deref()
                .context("SELL has no TokenContract")?,
        )?;
        let snapshot = self.matched_buy_reserve_snapshot(&tc).await?;
        let have = snapshot.ecc_balance;
        let (tick_size, price, max_ticks) = snapshot.terms;
        anyhow::ensure!(
            tick_size == TICK_SIZE
                && price > 0
                && fill_ticks >= crate::params::MIN_STREAM_BUY_TICKS
                && fill_ticks <= max_ticks,
            "{}: invalid getDeal terms for {fill_ticks}-tick fill; refusing BUY",
            describe_buy_ask(ask)
        );
        let required = crate::params::matched_buy_reserve_raw(
            fill_ticks,
            snapshot.seller_bond_funded,
            is_subscription_ask(ask),
        );
        anyhow::ensure!(
            have >= required,
            "{}: ECC[2] reserve {have} raw ECC[2] is below {required} raw ECC[2] required for the {fill_ticks}-tick fill",
            describe_buy_ask(ask)
        );
        Ok(())
    }

    async fn executable_resting_asks_for_fill(
        &self,
        snapshot: &OrderBookSnapshot,
        ticks: Option<u128>,
    ) -> Result<Vec<OrderBookOrder>> {
        // an ask past its own deadline is not executable, whatever its deal TokenContract says.
        // Expiry is lazy on chain (`expireOrder` is permissionless and nobody may ever call it), so a
        // lapsed row can sit in the raw book indefinitely; this is the view-facing gate that keeps it
        // out of `market` and out of the executable half of `executable-book`. The clock is read at the
        // moment of the call, never taken from the age of the snapshot.

        // and it is applied BEFORE coalescing, never after -- the order `coalesced_live_candidates`
        // already enforces on the buy side, which this seam had backwards. Coalescing first let a lapsed
        // row raise "conflicting terms/state" against the live row that reposted its TokenContract, and
        // that refusal is returned for the WHOLE book: one dead row hid every executable ask from
        // `market`, `quote`, `executable-book` and `discover_offers`. The chain's matcher sweeps lapsed
        // makers inline as it crosses (`_match`, `contracts/airegistry/InferenceOrderBook.sol:1016-1021`),
        // so the live row is the one a buy really reaches, and the duplicate check must be asked about
        // the rows that are still in play.
        let now = now_secs()?;
        let live: Vec<OrderBookOrder> = snapshot
            .orders
            .iter()
            .filter(|ask| ask.is_live_resting_ask_at(now))
            .cloned()
            .collect();
        let asks = coalesce_equivalent_resting_asks(&live).map_err(|e| {
            anyhow!(
                "InferenceOrderBook {} exposes unsafe duplicate active sell orders: {e}",
                display_dexdo_address(&snapshot.order_book)
            )
        })?;
        let mut executable = Vec::with_capacity(asks.len());
        for ask in asks {
            let Some(token_contract) = ask.token_contract.as_deref() else {
                continue;
            };
            let Ok(tc) = Address::parse(token_contract) else {
                continue;
            };
            let state = self.token_contract_deal_state(&tc).await?;
            let non_executable = token_contract_non_executable_reason(state);
            if non_executable.is_none() {
                let minimum = if ask.flags & crate::market::flags::AON != 0 {
                    ask.ticks
                } else if is_subscription_ask(&ask) {
                    u128::from(crate::params::SUBSCRIPTION_WEEKS)
                } else {
                    crate::params::MIN_STREAM_BUY_TICKS
                };
                let fill_ticks = ticks.unwrap_or(minimum).min(ask.ticks);
                match self.require_matched_buy_reserve(&ask, fill_ticks).await {
                    Ok(()) => executable.push(ask),
                    Err(error) => tracing::warn!(
                        order_id = %ask.order_id,
                        token_contract = %display_token_contract(&tc),
                        reason = %error,
                        "excluding sell order: ECC[2] reserve preflight failed"
                    ),
                }
            }
        }
        Ok(executable)
    }

    /// General depth includes asks executable at their smallest supported fill.
    pub async fn executable_resting_asks(
        &self,
        snapshot: &OrderBookSnapshot,
    ) -> Result<Vec<OrderBookOrder>> {
        self.executable_resting_asks_for_fill(snapshot, None).await
    }

    async fn explain_buy_reserve_refusal(
        &self,
        reason: String,
        raw_asks: &[OrderBookOrder],
        ticks: u128,
        max_price_per_tick: u128,
        now: u64,
    ) -> String {
        if let Ok(ask) = selected_model_buy_ask(raw_asks, max_price_per_tick, ticks, now) {
            if let Some(tc) = ask
                .token_contract
                .as_deref()
                .and_then(|tc| Address::parse(tc).ok())
            {
                // A used/unreadable row is not repaired by topping up its ECC pocket.
                if !matches!(self.token_contract_deal_state(&tc).await,
                    Ok(Some(state)) if token_contract_non_executable_reason(Some(state)).is_none())
                {
                    return reason;
                }
                if let Err(error) = self.require_matched_buy_reserve(&ask, ticks).await {
                    return format!("{reason}; {error}");
                }
            }
        }
        reason
    }

    pub async fn submit_safe_model_buy_ask(
        &self,
        snapshot: &OrderBookSnapshot,
        ticks: u128,
        max_price_per_tick: u128,
    ) -> Result<OrderBookOrder> {
        self.submit_safe_model_buy_ask_with_clock(
            snapshot,
            ticks,
            max_price_per_tick,
            buy_deadline_now_secs,
        )
        .await
    }

    async fn submit_safe_model_buy_ask_with_clock(
        &self,
        snapshot: &OrderBookSnapshot,
        ticks: u128,
        max_price_per_tick: u128,
        clock: impl Fn() -> Result<u64, ChainError>,
    ) -> Result<OrderBookOrder> {
        // two clock samples, because the chain reads below take real time.

        // The first decides only WHAT TO FETCH. An ask the matcher has already dropped is not
        // liquidity, so its deal state is not worth a chain read, and a book whose crossing asks
        // have all lapsed is refused before a single chain read -- therefore before any money-moving
        // POST. The unfiltered `raw_asks` still goes into the selection so expired rows can be
        // skipped consistently without being exposed as a separate buyer outcome.
        let fetch_now = clock()?;
        let raw_asks: Vec<OrderBookOrder> = snapshot.resting_asks().cloned().collect();
        let live_snapshot = OrderBookSnapshot {
            orders: live_selection_candidates(&raw_asks, fetch_now).0,
            ..snapshot.clone()
        };
        let executable_asks = self
            .executable_resting_asks_for_fill(&live_snapshot, Some(ticks))
            .await?;
        // The second decides WHAT TO BUY, and is taken after those awaited reads. Reusing
        // `fetch_now` here would accept an ask that expired while the TC state and balance were
        // being read -- the original incident through a narrower window.
        let now = clock()?;
        let error = match selected_model_buy_ask_matching_executable_depth(
            &raw_asks,
            &executable_asks,
            max_price_per_tick,
            ticks,
            now,
        ) {
            Ok(ask) => return Ok(ask),
            Err(error) => error,
        };
        let error = self
            .explain_buy_reserve_refusal(error, &raw_asks, ticks, max_price_per_tick, now)
            .await;
        Err(anyhow!(ChainError::OrderUnavailable(format!(
            "{}: no executable matching ask for InferenceOrderBook {} at max_price_per_tick {}, \
             requested ticks {}: {error}. IOB stats {}",
            buy_refusal_class(&error),
            display_dexdo_address(&snapshot.order_book),
            max_price_per_tick,
            ticks,
            orderbook_stats_for_error(snapshot)
        ))))
    }

    /// Quote a single ordinary fill, using the same matcher and reserve gate as BUY.
    pub async fn quote_matched_buy(
        &self,
        snapshot: &OrderBookSnapshot,
        ticks: Option<u128>,
        budget: Option<u128>,
    ) -> Result<crate::market::ExecutableQuote> {
        self.quote_matched_buy_with_clock(snapshot, ticks, budget, buy_deadline_now_secs)
            .await
    }

    async fn quote_matched_buy_with_clock(
        &self,
        snapshot: &OrderBookSnapshot,
        ticks: Option<u128>,
        budget: Option<u128>,
        clock: impl Fn() -> Result<u64, ChainError> + Sync,
    ) -> Result<crate::market::ExecutableQuote> {
        use crate::market::checked_required_escrow_for_buy;
        let raw: Vec<_> = snapshot.resting_asks().cloned().collect();
        let (live, _) = coalesced_live_candidates(&raw, clock()?).map_err(anyhow::Error::msg)?;
        let ticks = match (ticks, budget) {
            (Some(ticks), None) => Some(ticks),
            (None, Some(budget)) => live
                .iter()
                .filter(|ask| !is_subscription_ask(ask))
                .find_map(|ask| {
                    let unit = checked_required_escrow_for_buy(1, ask.price_per_tick)?;
                    let fill = ask.ticks.min(budget.checked_div(unit)?);
                    (fill >= crate::params::MIN_STREAM_BUY_TICKS && ask_matches_buy_size(ask, fill))
                        .then_some(fill)
                }),
            _ => anyhow::bail!("set exactly one of ticks or budget"),
        };
        if let Some(ticks) = ticks.filter(|ticks| *ticks >= crate::params::MIN_STREAM_BUY_TICKS) {
            let ordinary: Vec<_> = live
                .into_iter()
                .filter(|ask| !is_subscription_ask(ask))
                .collect();
            // This preflight reselects only from this snapshot. Bound the price by the
            // highest maker price in it whose exact fee-inclusive fill fits the budget.
            let ceiling = budget.map_or(u128::MAX, |budget| {
                ordinary
                    .iter()
                    .filter(|ask| {
                        checked_required_escrow_for_buy(ticks, ask.price_per_tick)
                            .is_some_and(|cost| cost <= budget)
                    })
                    .map(|ask| ask.price_per_tick)
                    .max()
                    .unwrap_or(0)
            });
            if next_matching_ask(&ordinary, ceiling, ticks).is_some() {
                let ask = self
                    .submit_safe_model_buy_ask_with_clock(snapshot, ticks, ceiling, &clock)
                    .await?;
                return crate::market::executable_quote(&[ask], Some(ticks), None)
                    .map_err(anyhow::Error::msg);
            }
        }
        Ok(crate::market::ExecutableQuote {
            filled_ticks: 0,
            total_with_fee: 0,
            complete: false,
            fills: Vec::new(),
        })
    }

    /// A resting-capable BUY may proceed with no cross, but cannot bypass a blocked current fill.
    pub(super) async fn check_resting_buy_cross(
        &self,
        orders: &[OrderBookOrder],
        ticks: u128,
        max_price_per_tick: u128,
        subscription: bool,
    ) -> Result<()> {
        let (mut asks, _) = coalesced_live_candidates(orders, buy_deadline_now_secs()?)
            .map_err(anyhow::Error::msg)?;
        asks.retain(|ask| is_subscription_ask(ask) == subscription);
        if let Some(ask) = next_matching_ask(&asks, max_price_per_tick, ticks) {
            let tc = Address::parse(
                ask.token_contract
                    .as_deref()
                    .context("SELL has no TokenContract")?,
            )?;
            let state = self.token_contract_deal_state(&tc).await?;
            if let Some(reason) = token_contract_non_executable_reason(state) {
                return Err(anyhow!(ChainError::OrderUnavailable(format!(
                    "{} cannot execute: {reason}",
                    describe_buy_ask(ask)
                ))));
            }
            self.require_matched_buy_reserve(ask, ticks).await?;
            anyhow::ensure!(
                ask.is_live_resting_ask_at(buy_deadline_now_secs()?),
                "{} expired during the BUY preflight",
                describe_buy_ask(ask)
            );
        }
        Ok(())
    }

    pub async fn submit_safe_executable_book_asks(
        &self,
        snapshot: &OrderBookSnapshot,
        ticks: u128,
        max_price_per_tick: u128,
    ) -> Result<(Vec<OrderBookOrder>, Option<String>)> {
        let raw_asks: Vec<OrderBookOrder> = snapshot.resting_asks().cloned().collect();
        let executable_asks = self
            .executable_resting_asks_for_fill(snapshot, Some(ticks))
            .await?;
        let now = now_secs()?;
        let (asks, reason) = submit_safe_executable_book_asks(
            &raw_asks,
            &executable_asks,
            max_price_per_tick,
            ticks,
            now,
        )
        .map_err(|e| {
            anyhow!(
                "InferenceOrderBook {} exposes unsafe executable-book depth: {e}",
                display_dexdo_address(&snapshot.order_book)
            )
        })?;
        let reason = match reason {
            Some(reason) => Some(
                self.explain_buy_reserve_refusal(reason, &raw_asks, ticks, max_price_per_tick, now)
                    .await,
            ),
            None => None,
        };
        Ok((asks, reason))
    }
}

#[async_trait]
impl ChainBackend for RealDealBackend {
    async fn observed_chain_timestamp(&self) -> Result<Option<u64>, ChainError> {
        self.chain
            .observed_chain_timestamp()
            .await
            .map(Some)
            .map_err(map_read_err)
    }

    async fn deal_purchase_terms(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<(u128, u128)>, ChainError> {
        self.chain
            .token_contract_purchase_terms(&parse_tc(token_contract)?)
            .await
            .map_err(map_err)
    }

    fn network(&self) -> &str {
        self.chain.network()
    }

    async fn discover_offers(&self) -> Result<Vec<crate::market::OfferListing>, ChainError> {
        // The adapter is configured for a SINGLE deal: book discovery (many offers,
        // B1) is a read of `InferenceOrderBook` via the low-level `RealChainBackend`
        // (getStats/getOrder), not the job of the single-deal wrapper. Here -- empty.
        Ok(Vec::new())
    }

    async fn post_offer(&self, offer: SellOffer, _note: &dyn Note) -> Result<(), ChainError> {
        // One seller call. PrivateNote.postSellOffer(flags, nonce, ttl) derives the canonical per-deal
        // TokenContract locally and hands it the baked InferenceOrderBook hash; the TC posts its own resting
        // ask (msg.sender == TC). No RootPN round-trip.

        // The ttl is MANDATORY -- an ask commits no collateral, so it must auto-expire. Requesting
        // the contract's maximum keeps the offer alive as long as the protocol permits.
        self.chain
            .post_sell_offer(
                &self.ctx.seller_note,
                &self.ctx.seller_keys,
                offer.flags,
                self.ctx.nonce,
                crate::params::MAX_SELL_TTL.as_secs(),
            )
            .await
            .map_err(map_err)?;
        Ok(())
    }

    async fn place_buy(
        &self,
        _token_contract: &TokenContract,
        _note: &dyn Note,
    ) -> Result<(), ChainError> {
        // the shared order book may contain valid asks from many sellers, each with its own canonical TC.
        // The IOB itself enforces `tokenContract == _tokenContractAddr(sellerPubkey, nonce)` at
        // `placeSellOffer`, so a client-side scan against this buyer's single expected TC is both redundant and
        // wrong for shared books.
        let deadline = canonical_cli_buy_deadline("deal buyer place_buy")?;
        self.chain
            .place_inference_buy(
                &self.ctx.buyer_note,
                &self.ctx.buyer_keys,
                &self.ctx.model_hash,
                self.ctx.price_per_tick,
                self.ctx.ticks,
                self.ctx.escrow,
                0,
                deadline,
            )
            .await
            .map_err(map_err)?;
        Ok(())
    }

    async fn read_match(&self, token_contract: &TokenContract) -> Result<Match, ChainError> {
        let tc = parse_tc(token_contract)?;
        for _ in 0..crate::params::MATCH_CONFIRM_MAX_READS {
            let state = self
                .chain
                .token_contract_deal_state(&tc)
                .await
                .map_err(map_err)?;
            if let Some(state) = state.filter(|state| state.funded) {
                let (_tick_size, price_per_tick, _max_ticks) = self
                    .chain
                    .token_contract_deal_terms(&tc)
                    .await
                    .map_err(map_err)?
                    .ok_or_else(|| {
                        ChainError::Chain(format!(
                            "TokenContract {} getDeal unavailable after match",
                            display_token_contract(token_contract)
                        ))
                    })?;
                let price_per_tick = checked_shell(&[price_per_tick], "pricePerTick")?;
                validate_seller_resume_state(token_contract, state, price_per_tick)?;
                return Ok(Match {
                    token_contract: token_contract.clone(),
                    buyer_pubkey: self.ctx.buyer_pubkey.clone(),
                    price_per_tick,
                });
            }
            tokio::time::sleep(crate::params::MATCH_CONFIRM_POLL_INTERVAL).await;
        }
        Err(ChainError::NoMatch(token_contract.clone()))
    }

    async fn open_stream(
        &self,
        token_contract: &TokenContract,
        enc_endpoint: Vec<u8>,
        _note: &dyn Note,
    ) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        // +: the note posts the exact `2P` seller bond from its spendable balance record
        // (`fundDeal`) -- no operator wallet.
        post_seller_bond_and_wait(
            &self.chain,
            &self.ctx.seller_note,
            &self.ctx.seller_keys,
            self.ctx.nonce,
            token_contract,
            &tc,
        )
        .await?;
        // the enc endpoint (handover) is written to the TC. Wait for open() to apply (opened==true).
        self.chain
            .open_stream(&tc, &self.ctx.seller_keys, &enc_endpoint)
            .await
            .map_err(map_err)?;
        self.wait_state_bool(&tc, "opened", true).await
    }

    async fn read_handover(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<Vec<u8>>, ChainError> {
        let tc = parse_tc(token_contract)?;
        self.chain.read_handover(&tc).await.map_err(map_err)
    }

    async fn accept_probe(&self, token_contract: &TokenContract) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        self.chain
            .accept_probe(&tc, &self.ctx.seller_keys)
            .await
            .map_err(map_err)?;
        self.wait_state_bool(&tc, "probeAccepted", true).await
    }

    async fn claim_tokens(
        &self,
        token_contract: &TokenContract,
        _note: &dyn Note,
        cumulative_tokens: u128,
    ) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        submit_claim_confirmed(&self.chain, &tc, &self.ctx.seller_keys, cumulative_tokens).await
    }

    async fn finalize(&self, token_contract: &TokenContract) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        let before = self
            .chain
            .token_contract_deal_state(&tc)
            .await
            .map_err(map_seller_deal_read_err)?
            .ok_or_else(|| {
                ChainError::Chain(format!(
                    "TC {}: getState() returned no data",
                    display_token_contract(&tc)
                ))
            })?;
        if before.tokens_final >= before.tokens_pending {
            return Ok(()); // nothing pending to promote
        }
        submit_finalize_confirmed(&self.chain, &tc, token_contract, before).await
    }

    async fn settle_week(&self, token_contract: &TokenContract) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        let pre = required_subscription_week_index(
            token_contract,
            "before settleWeek",
            self.chain
                .token_contract_subscription(&tc)
                .await
                .map_err(map_read_err)?,
        )?;
        self.chain.settle_week(&tc).await.map_err(map_err)?;
        let confirmation = ClaimConfirmationParams::canonical();
        for _ in 0..confirmation.max_reads {
            let post = self
                .chain
                .token_contract_subscription(&tc)
                .await
                .map_err(map_read_err)?;
            let active = if post.is_none() {
                self.chain
                    .account_active_code_hash(&tc, true)
                    .await
                    .map_err(map_read_err)?
                    .0
            } else {
                true
            };
            if settle_week_post_confirmed(token_contract, pre, post, active)? {
                return Ok(());
            }
            tokio::time::sleep(confirmation.poll_interval).await;
        }
        Err(ChainError::AmbiguousSubmit(format!(
            "TC {}: settleWeek did not advance weekIndex past {pre}",
            display_token_contract(&tc)
        )))
    }

    async fn deal_snapshot(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<DealChainSnapshot>, ChainError> {
        let tc = parse_tc(token_contract)?;
        self.chain
            .token_contract_deal_snapshot(&tc)
            .await
            .map_err(map_seller_deal_read_err)
    }

    async fn deal_subscription(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<DealSubscription>, ChainError> {
        Ok(self
            .deal_snapshot(token_contract)
            .await?
            .map(|snapshot| snapshot.subscription))
    }

    async fn stop(
        &self,
        token_contract: &TokenContract,
        _note: &dyn Note,
    ) -> Result<Settlement, ChainError> {
        let tc = parse_tc(token_contract)?;
        explicit_buyer_stop_with(
            &self.chain,
            &self.ctx.buyer_note,
            &self.ctx.buyer_keys,
            &tc,
            || async { Ok(()) },
        )
        .await
    }

    async fn stop_if_heartbeat(
        &self,
        token_contract: &TokenContract,
        _note: &dyn Note,
        heartbeat: &crate::market::HeartbeatGuard,
    ) -> Result<Option<Settlement>, ChainError> {
        let tc = parse_tc(token_contract)?;
        if let Some(settlement) =
            observed_buyer_terminal_settlement(&self.chain, &self.ctx.buyer_note, &tc, false)
                .await?
        {
            return Ok(Some(settlement));
        }
        let mut heartbeat_unchanged = || heartbeat.unchanged();
        let submitted = match self
            .chain
            .stop_if_heartbeat(
                &self.ctx.buyer_note,
                &self.ctx.buyer_keys,
                &tc,
                &mut heartbeat_unchanged,
            )
            .await
            .map_err(map_err)
        {
            Ok(submitted) => submitted,
            Err(error) => {
                let stop_submitted = matches!(
                    error,
                    ChainError::AmbiguousSubmit(_) | ChainError::MoneySubmitRejected(_)
                );
                match observed_buyer_terminal_settlement(
                    &self.chain,
                    &self.ctx.buyer_note,
                    &tc,
                    stop_submitted,
                )
                .await
                {
                    Ok(Some(settlement)) => return Ok(Some(settlement)),
                    Ok(None) => {}
                    Err(read_error) => tracing::warn!(
                        token_contract = %tc,
                        error = %read_error,
                        original_error = %error,
                        "automatic STOP terminal reconciliation read failed; preserving the original action error"
                    ),
                }
                return Err(error);
            }
        };
        let Some(submitted) = submitted else {
            return Ok(None);
        };
        let fact =
            submitted_buyer_stop_fact_on_chain(&self.chain, &self.ctx.buyer_note, &tc, &submitted)
                .await;
        Ok(Some(if fact == BuyerStopTerminalFact::SubmittedStop {
            Settlement::AuthoritativeReceipt(Box::new(submitted.receipt))
        } else {
            buyer_stop_terminal_from_submitted_receipt(submitted.receipt, fact)
        }))
    }

    async fn dispute(
        &self,
        token_contract: &TokenContract,
        _note: &dyn Note,
    ) -> Result<Settlement, ChainError> {
        let tc = parse_tc(token_contract)?;
        let receipt = self
            .chain
            .stream_dispute(&self.ctx.buyer_note, &self.ctx.buyer_keys, &tc)
            .await
            .map_err(map_err)?;
        Ok(Settlement::AuthoritativeReceipt(Box::new(receipt)))
    }

    async fn release_dispute(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Settlement, ChainError> {
        let tc = parse_tc(token_contract)?;
        let receipt = self
            .chain
            .release_dispute(&tc, &self.ctx.seller_keys)
            .await
            .map_err(map_err)?;
        Ok(Settlement::AuthoritativeReceipt(Box::new(receipt)))
    }

    async fn cleanup_unopened(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Settlement, ChainError> {
        let tc = parse_tc(token_contract)?;
        let state = tc_settle_state(&self.chain, &tc).await.map_err(map_err)?;
        self.chain
            .stream_cleanup(&self.ctx.buyer_note, &self.ctx.buyer_keys, &tc)
            .await
            .map_err(map_err)?;
        self.chain.wait_cleanup_unopened(&tc).await?;
        // Nothing was delivered, so there is no fee and no penalty: the buyer's whole deposit
        // and the seller's whole bond go back.
        Ok(Settlement::SellerNoShow {
            to_buyer_refund: state.deposit,
            seller_bond_returned: state.seller_bond,
        })
    }

    async fn deal_state(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<DealChainState>, ChainError> {
        Ok(self
            .deal_snapshot(token_contract)
            .await?
            .map(|snapshot| snapshot.state))
    }

    async fn snapshot(&self, token_contract: &TokenContract) -> Option<StreamSnapshot> {
        real_tc_snapshot(&self.chain, token_contract).await
    }
}

/// The per-role CLI backend of the **SELLER**: the `ChainBackend` trait for the `dexdo seller` process. Unlike
/// [`RealDealBackend`] (both sides in-process, D2) it holds ONLY the seller's identity (note+keys +
/// `model_hash` from) and **reads the counterparty/state from the chain** -- the buyer's
/// pubkey is taken from on-chain `getBuyerPubkey` after the match (F1), not from arguments. The seller side is
/// **note-funded**: no operator wallet -- ECC[2] funds deploy gas and the note's balance record funds the
/// exact `2P` seller bond. It reuses [`RealChainBackend`] helpers -- it does not duplicate
/// submit/provisioning. Provisioning (note/keys) is NOT here: the backend only reads/signs.
pub struct RealSellerBackend {
    signing_note: Option<std::sync::Arc<dyn Note>>,
    chain: RealChainBackend,
    note: Address,
    keys: KeyPair,
    model_hash: String,
    /// Canonical model name (4.0.6): forwarded into `deployInferenceOrderBook(modelHash, modelName)`
    /// so the book verifies `sha256(modelName)==modelHash` (`ERR_BAD_MODEL_NAME`).
    model_name: String,
    /// Deal nonce for the per-deal `TokenContract`: the `_nonce` static the TC is deployed with and the
    /// nonce passed to the 4.0.26 `note.postSellOffer(flags, nonce)` call.
    nonce: u64,
    tick_size: u128,
    offer_post_started_at: std::sync::Mutex<Option<u64>>,
    offer_journal_dir: Option<std::path::PathBuf>,
    pending_offer: tokio::sync::Mutex<Option<super::client::SellerPlacement>>,
}

#[derive(Debug)]
pub(super) enum ReconciledSell {
    Existing,
    Vacant { previous: Option<String> },
}

impl RealSellerBackend {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: RealChainBackend,
        note: Address,
        keys: KeyPair,
        model_hash: String,
        model_name: String,
        nonce: u64,
        tick_size: u128,
    ) -> Self {
        Self::new_with_deal_gas_overhead(
            chain, note, keys, model_hash, model_name, nonce, tick_size, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_deal_gas_overhead(
        chain: RealChainBackend,
        note: Address,
        keys: KeyPair,
        model_hash: String,
        model_name: String,
        nonce: u64,
        tick_size: u128,
        _supplied_deal_gas_overhead_raw: Option<u128>,
    ) -> Self {
        Self {
            signing_note: None,
            chain,
            note,
            keys,
            model_hash,
            model_name,
            nonce,
            tick_size,
            offer_post_started_at: std::sync::Mutex::new(None),
            offer_journal_dir: None,
            pending_offer: tokio::sync::Mutex::new(None),
        }
    }

    pub fn with_signing_note(mut self, note: std::sync::Arc<dyn Note>) -> Self {
        self.signing_note = Some(note);
        self
    }

    /// The CLI uses its existing seller-watch directory for per-deal submission recovery.
    pub fn with_offer_journal_dir(mut self, directory: std::path::PathBuf) -> Self {
        self.offer_journal_dir = Some(directory);
        self
    }

    fn offer_journal_path(&self, tc: &Address) -> Option<std::path::PathBuf> {
        self.offer_journal_dir
            .as_ref()
            .map(|dir| dir.join(format!("{}.sell.json", tc.bare())))
    }

    async fn load_pending_offer(&self, tc: &Address, book: &Address) -> Result<(), ChainError> {
        let mut pending = self.pending_offer.lock().await;
        if pending.is_none() {
            if let Some(path) = self.offer_journal_path(tc) {
                *pending = super::client::SellerPlacement::load(&path).map_err(map_err)?;
            }
        }
        if let Some(post) = pending.as_ref() {
            post.validate(self.chain.network(), &self.note, tc, book)
                .map_err(map_err)?;
        }
        Ok(())
    }

    async fn recover_reserve_rejected_offer(
        &self,
        tc: &Address,
        book: &Address,
        flags: u8,
    ) -> Result<Option<String>, ChainError> {
        self.load_pending_offer(tc, book).await?;
        let pending = self.pending_offer.lock().await;
        let Some(post) = pending
            .as_ref()
            .filter(|post| post.tc_rejection().is_some())
        else {
            return Ok(None);
        };
        let recovery = async {
            let verified = self.chain.verified_seller_reserve_rejection(post, flags, self.nonce).await?;
            let state = self.chain.token_contract_deal_state(tc).await?
                .ok_or_else(|| anyhow::anyhow!("TokenContract state is missing"))?;
            if let Some(reason) = state.used_reason() {
                return Err(anyhow::anyhow!("TokenContract is already used: {reason}"));
            }
            if !self.chain.raw_resting_sell_orders_for_tc(book, tc).await?.is_empty() {
                return Err(anyhow::anyhow!("a resting SELL already exists"));
            }
            if self.chain.token_contract_offer(tc).await?.is_none_or(|latch| latch.offer_posted) {
                return Err(anyhow::anyhow!("TokenContract offer latch is not proven released"));
            }
            let reserve = self.chain.active_deal_reserve_ecc(tc).await?;
            let required = crate::params::DEAL_BURN_POST_FROM_NOTE_RAW;
            if reserve < required {
                return Err(anyhow::anyhow!(
                    "current_reserve_raw={reserve} required_operation_charge_raw={required}; \
                     replenish this TokenContract; the running seller will check again"
                ));
            }
            let path = self.offer_journal_path(tc)
                .ok_or_else(|| anyhow::anyhow!("reserve recovery requires a durable seller offer journal"))?;
            // Keep the old active journal until before_post atomically replaces it with the
            // successor. Cancellation before then just repeats these read-only checks.
            let archive = path.with_extension(format!("{}.rejected.json", post.message_id));
            verified.save(Some(&archive))?;
            eprintln!(
                "seller_offer_reserve_recovery token_contract={} historical_message_hash={} \
                 current_reserve_raw={reserve} required_operation_charge_raw={required} action=retry_original_sell",
                display_token_contract(tc), post.message_id,
            );
            Ok(Some(post.message_id.clone()))
        }.await;
        recovery.map_err(|error| {
            ChainError::AmbiguousSubmit(format!(
                "SELL reserve recovery refused for {}: {error:#}; historical_rejection={}; \
             original submission retained; no new SELL submitted",
                display_token_contract(tc),
                post.tc_rejection().unwrap_or_default(),
            ))
        })
    }

    pub(super) async fn reconcile_pending_offer(
        &self,
        tc: &Address,
        book: &Address,
    ) -> Result<ReconciledSell, ChainError> {
        self.load_pending_offer(tc, book).await?;
        let mut pending = self.pending_offer.lock().await;
        let Some(post) = pending.as_mut() else {
            return Ok(ReconciledSell::Vacant { previous: None });
        };
        let path = self.offer_journal_path(tc);
        let message_id = post.message_id.clone();
        let trace = tokio::time::timeout(OFFER_ACCEPTANCE_TIMEOUT, async {
            let result = self
                .chain
                .reconcile_seller_placement_with_expiry(post, path.as_deref(), true)
                .await;
            if let Err(error) = &result {
                self.chain
                    .ensure_seller_expiry_anchor(post, path.as_deref(), &self.keys)
                    .await
                    .with_context(|| format!("{error:#}"))?;
            }
            result
        })
        .await;
        // The closure below deliberately uses the immutable id: the execution cursor advances.
        let unresolved = |detail: String| {
            ChainError::AmbiguousSubmit(format!(
            "SELL submission {message_id} for TokenContract {} remains unresolved: {detail}; \
             preserving its journal; reconcile this exact message and its destination transactions before another SELL",
            display_token_contract(tc)
        ))
        };
        match trace {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(unresolved(format!("{error:#}"))),
            Err(_) => {
                let detail = post.tc_rejection().map_or_else(
                    || "execution read timed out".to_string(),
                    |rejection| format!("execution read timed out; {rejection}"),
                );
                return Err(unresolved(detail));
            }
        }
        let state = self
            .chain
            .token_contract_deal_state(tc)
            .await
            .map_err(|error| unresolved(format!("TokenContract.getState: {error:#}")))?
            .ok_or_else(|| unresolved("missing TokenContract.getState".into()))?;
        if state.funded {
            return Ok(ReconciledSell::Existing);
        }
        // The exact execution above is already checkpointed under the pending-offer lock.
        if !retry_seller_read("seller reconciled exact-TC SELL rows", || async {
            self.chain
                .raw_resting_sell_orders_for_tc(book, tc)
                .await
                .map_err(map_read_err)
        })
        .await?
        .is_empty()
        {
            return Ok(ReconciledSell::Existing);
        }
        if self
            .chain
            .token_contract_offer(tc)
            .await
            .map_err(map_err)?
            .is_none_or(|latch| latch.offer_posted)
        {
            return Err(unresolved(
                "execution reconciled, but the TokenContract offer latch is not released".into(),
            ));
        }
        tracing::info!(event = "seller_offer_submission_terminal", %message_id,
            token_contract = %display_token_contract(tc), result = ?post.terminal,
            "previous SELL execution reconciled; book empty and offer latch released");
        // Keep restart eligibility through later getters and BOC preparation. The next
        // before_post checkpoint replaces this record atomically.
        post.replacement_pending = true;
        post.save(path.as_deref()).map_err(map_err)?;
        Ok(ReconciledSell::Vacant {
            previous: Some(message_id),
        })
    }

    /// Assemble the seller backend and the seller's note from the `--note-key` seed. Directive: the
    /// seller has **no operator multisig** -- the note self-funds its seller side (RootModel/TC deploy pre-fund
    /// via ECC[2] `fundDeployShell`, exact `2P` seller bond via `fundDeal` from its balance record), so there is no
    /// wallet to derive. The note address `note_addr` is mint-specific (`depositIdentifier`), not derivable, so
    /// it is passed in. dexdo does NOT create keys and does NOT fund from
    /// the giver. `model_hash` -- from `frame_model`. Returns the backend + a
    /// `RealNote` for the gateway. All SDK types stay in the core -- the CLI passes strings.
    pub fn from_provisioned(
        manifest_path: &str,
        note_addr: &str,
        note_secret_hex: &str,
        frame_model: &str,
        nonce: u64,
    ) -> Result<(Self, RealNote)> {
        Self::from_provisioned_with_deal_gas_overhead(
            manifest_path,
            note_addr,
            note_secret_hex,
            frame_model,
            nonce,
            None,
        )
    }

    /// Assemble a seller backend using an optional measurement for the manifest-selected network.
    pub fn from_provisioned_with_deal_gas_overhead(
        manifest_path: &str,
        note_addr: &str,
        note_secret_hex: &str,
        frame_model: &str,
        nonce: u64,
        supplied_deal_gas_overhead_raw: Option<u128>,
    ) -> Result<(Self, RealNote)> {
        let chain = RealChainBackend::connect(manifest_path)?;
        crate::params::resolve_deal_gas_overhead_raw(
            chain.network(),
            supplied_deal_gas_overhead_raw,
        )
        .map_err(anyhow::Error::msg)?;
        // `--note-addr` is typed by an OPERATOR, who copies it out of their own `pn_pool.json`.
        // `note deploy` writes that file in the canonical `<dapp_id>::<account_id>` form, and the
        // SDK parser reads the dapp id as a workchain and refuses it. So the seller/buyer refused
        // the address of a note the client itself had just minted, and the operator was told their
        // note address was unsupported. `address.rs` states the rule this restores: use
        // `parse_chain_address` "wherever an address arrives from a person or a file".
        // Found by the live campaign on pipeline 7264.
        let note = crate::address::parse_chain_address(note_addr)
            .map_err(|e| anyhow!("--note-addr {note_addr}: {e}"))?
            .into_chain();
        let keys = KeyPair::from_secret_hex(note_secret_hex.trim())
            .map_err(|e| anyhow!("--note-key (SDK secret hex): {e:?}"))?;
        let rn = RealNote::from_secret_hex(note_secret_hex)
            .map_err(|e| anyhow!("--note-key invalid ed25519 seed: {e}"))?;
        let backend = Self::new_with_deal_gas_overhead(
            chain,
            note,
            keys,
            model_hash_for(frame_model),
            frame_model.to_string(),
            nonce,
            TICK_SIZE,
            supplied_deal_gas_overhead_raw,
        );
        Ok((backend, rn))
    }

    async fn read_openable_match_once(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<Match>, ChainError> {
        let tc = parse_tc(token_contract)?;
        let Some(state) = self
            .chain
            .token_contract_deal_state(&tc)
            .await
            .map_err(map_read_err)?
        else {
            return Ok(None);
        };
        if !state.funded {
            return Ok(None);
        }
        let price_per_tick = self
            .sell_offer_terms(token_contract)
            .await?
            .map(|(price, _ticks)| price)
            .ok_or_else(|| {
                ChainError::Chain(format!(
                    "TokenContract {} getDeal unavailable after match",
                    display_token_contract(token_contract)
                ))
            })?;
        validate_seller_resume_state(token_contract, state, price_per_tick)?;
        // F1: the buyer's pubkey is FROM THE CHAIN (`getBuyerPubkey`, ed25519),
        // not from arguments. Reconstruct the x25519 handover key from it.
        let ed = self
            .chain
            .token_contract_buyer_pubkey(&tc)
            .await
            .map_err(map_read_err)?
            .ok_or_else(|| {
                ChainError::Chain(format!(
                    "TC {}: funded, but buyerPubkey is empty",
                    display_token_contract(&tc)
                ))
            })?;
        let x = crate::note::x25519_pub_from_ed25519_pub(&ed).ok_or_else(|| {
            ChainError::Chain(format!(
                "TC {}: buyerPubkey is an invalid ed25519 point",
                display_token_contract(&tc)
            ))
        })?;
        Ok(Some(Match {
            token_contract: token_contract.clone(),
            buyer_pubkey: NotePubkey { x, ed },
            price_per_tick,
        }))
    }

    async fn post_offer_failure_evidence(&self, tc: &Address) -> (String, String) {
        let tc_state_evidence = match retry_seller_read("seller failure TC state", || async {
            self.chain.token_contract_state(tc).await.map_err(map_err)
        })
        .await
        {
            Ok(Some(_)) => format!(
                "TokenContract {} state evidence: Active/getState readable",
                display_token_contract(tc)
            ),
            Ok(None) => format!(
                "TokenContract {} state evidence: not Active or getState unreadable",
                display_token_contract(tc)
            ),
            Err(e) => format!(
                "TokenContract {} state evidence: getState error: {e}",
                display_token_contract(tc)
            ),
        };
        let seller_pubkey = json!(format!("0x{}", self.keys.public_hex()));
        let canonical_evidence = match retry_seller_read("seller failure RootModel", || async {
            self.chain
                .root_model_address_for(&seller_pubkey)
                .await
                .map_err(map_err)
        })
        .await
        {
            Ok(root_model) => match retry_seller_read("seller failure canonical TC", || async {
                self.chain
                    .resolve_token_contract(&root_model, &seller_pubkey, self.nonce)
                    .await
                    .map_err(map_err)
            })
            .await
            {
                Ok(expected) => format!(
                    "RootModel expected TokenContract for (sellerPubkey, nonce) is {} and offered token_contract is {}; match={}",
                    display_token_contract(&expected),
                    display_token_contract(tc),
                    expected.with_workchain().eq_ignore_ascii_case(&tc.with_workchain())
                ),
                Err(e) => format!(
                    "RootModel expected TokenContract for (sellerPubkey, nonce) could not be read from {}: {e}",
                    display_dexdo_address(&root_model)
                ),
            },
            Err(e) => format!(
                "RootModel address for sellerPubkey could not be read from SuperRoot: {e}"
            ),
        };
        (canonical_evidence, tc_state_evidence)
    }
}

#[async_trait]
impl ChainBackend for RealSellerBackend {
    async fn observed_chain_timestamp(&self) -> Result<Option<u64>, ChainError> {
        self.chain
            .observed_chain_timestamp()
            .await
            .map(Some)
            .map_err(map_read_err)
    }

    fn seller_signing_note(&self) -> Option<&std::sync::Arc<dyn Note>> {
        self.signing_note.as_ref()
    }

    fn network(&self) -> &str {
        self.chain.network()
    }

    async fn seller_nonce_is_retired(&self, nonce: u64) -> Result<bool, ChainError> {
        retry_seller_read("seller residual nonce history", || async {
            let seller_pubkey = json!(format!("0x{}", self.keys.public_hex()));
            let root_model = self
                .chain
                .root_model_address_for(&seller_pubkey)
                .await
                .map_err(map_err)?;
            let tc = self
                .chain
                .token_contract_deploy_address(&self.keys, &root_model, nonce)
                .await
                .map_err(map_err)?;
            self.chain
                .token_contract_is_retired(&tc)
                .await
                .map_err(map_err)
        })
        .await
    }

    /// the seller daemon publishes offers without `provision_market`'s note-current gate; enforce it here
    /// so a note orphaned by a contract redeploy (stale code_hash) fails closed with an actionable "re-mint"
    /// message instead of a raw `TVM_ERROR` from `postSellOffer`.
    async fn assert_note_current(&self) -> Result<(), ChainError> {
        let account = retry_seller_read("seller note code", || async {
            self.chain
                .get_system_account_retrying(&self.note)
                .await
                .map_err(|error| ChainError::Transport(format!("{error:#}")))
        })
        .await?;
        self.chain
            .assert_seller_note_account_current(&self.note, account.as_ref())
            .map_err(map_err)
    }
    /// `PrivateNote._hasWithdrawn=true` permanently blocks `postSellOffer`. Read it before seller writes
    /// so users get the fresh-note action instead of raw `ERR_INVALID_STATE` 151.
    async fn assert_note_can_post_sell_offer(&self) -> Result<(), ChainError> {
        let details = retry_seller_read("seller note post eligibility", || async {
            self.chain
                .private_note_details(&self.note)
                .await
                .map_err(|error| ChainError::Transport(format!("{error:#}")))
        })
        .await?;
        self.chain
            .assert_note_details_can_post_sell_offer(&self.note, details.as_ref())
            .map_err(map_err)
    }
    /// E2E-ADV-14: the note's record must cover this deal's exact `2P` mirror bond before the seller
    /// advertises or rests anything. Read-only, and it costs no write when it refuses.
    async fn assert_note_covers_seller_bond(
        &self,
        token_contract: &TokenContract,
    ) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        retry_seller_read("seller bond record cover", || async {
            assert_note_record_covers_seller_bond(&self.chain, &self.note, token_contract, &tc)
                .await
        })
        .await
    }
    /// the per-deal TC (sellerPubkey + nonce) is single-use; before resting an ask, fail closed if it is
    /// already USED (a prior deal opened/funded/disputed it or left residual), so the operator gets an
    /// actionable message instead of a raw `TVM_ERROR` (`ERR_ALREADY_OPEN` 321) from the pre-stream steps. A
    /// not-yet-active (undeployed) TC is not "used" -- let the deploy path handle it.
    async fn assert_token_contract_fresh(&self, tc: &TokenContract) -> Result<(), ChainError> {
        let addr = parse_tc(tc)?;
        let receipts = retry_seller_read("seller TokenContract immutable history", || async {
            self.chain
                .token_contract_settlement_receipts_if_present(&addr)
                .await
                .map_err(map_read_err)
        })
        .await?;
        let state = retry_seller_read("seller TokenContract freshness", || async {
            self.chain
                .token_contract_deal_state(&addr)
                .await
                .map_err(map_read_err)
        })
        .await?;
        let Some(receipts) = receipts else {
            return if state.is_none() {
                Ok(())
            } else {
                Err(ChainError::Chain(format!(
                    "deal TokenContract {} is active but its immutable GraphQL history is absent; \
                     refusing before postSellOffer",
                    display_token_contract(tc)
                )))
            };
        };
        check_token_contract_history_fresh_for_new_money(tc, &receipts, state.is_some())
            .map_err(ChainError::Chain)?;
        let Some(state) = state else {
            return Ok(());
        };
        if let Some(reason) = token_contract_used_reason(state) {
            return Err(ChainError::Chain(format!(
                "deal TokenContract {} is already USED ({reason}) -- a per-deal TC (sellerPubkey + nonce) is \
                 single-use, not reusable capacity. Use a fresh --nonce / fresh --market, or close the prior \
                 deal (`dexdo recover` as the buyer, then `dexdo destroy` as the seller) before re-offering ().",
                display_token_contract(tc)
            )));
        }
        Ok(())
    }
    async fn discover_offers(&self) -> Result<Vec<crate::market::OfferListing>, ChainError> {
        // Book discovery is the buyer's/monitor's job; the seller does not scan the listing.
        Ok(Vec::new())
    }

    async fn post_offer(&self, offer: SellOffer, _note: &dyn Note) -> Result<(), ChainError> {
        let tc = parse_tc(&offer.token_contract)?;
        self.assert_note_can_post_sell_offer().await?;
        self.assert_note_current().await?;
        // (symmetric branch-3 guard): fail closed if this note's on-chain owner key
        // (`getDetails().ephemeralPubkey`) is not the key we sign `postSellOffer` with -- otherwise
        // `onlyOwnerPubkey` reverts pre-accept (ERR_INVALID_SENDER 101) and the ask never rests (only an
        // opaque TVM_ERROR). Run it before the IOB deploy / offer write.
        retry_seller_read("seller note owner", || async {
            self.chain
                .assert_note_owner_matches("seller post_offer", &self.note, &self.keys)
                .await
                .map_err(map_read_err)
        })
        .await?;
        // An operate exception: if the per-model `InferenceOrderBook` is not yet deployed --
        // deploy it (model listing; the address is derived from `model_hash`). This is operate, NOT actor provisioning.
        let ob = retry_seller_read("seller order-book address", || async {
            self.chain
                .inference_orderbook_address(&self.note, &self.model_hash, self.tick_size)
                .await
                .map_err(map_read_err)
        })
        .await?;
        let recovered = tokio::time::timeout(
            OFFER_ACCEPTANCE_TIMEOUT,
            self.recover_reserve_rejected_offer(&tc, &ob, offer.flags),
        ).await.map_err(|_| ChainError::AmbiguousSubmit(format!(
            "SELL reserve recovery checks timed out for {}; original submission retained; no new SELL submitted",
            display_token_contract(&tc),
        )))??;
        let previous_id = match recovered {
            Some(message_id) => Some(message_id),
            None => match self.reconcile_pending_offer(&tc, &ob).await? {
                ReconciledSell::Existing => return Ok(()),
                ReconciledSell::Vacant { previous } => previous,
            },
        };
        if retry_seller_read("seller order-book state", || async {
            self.chain
                .inference_orderbook_stats(&ob)
                .await
                .map_err(map_read_err)
        })
        .await?
        .is_none()
        {
            self.chain
                .deploy_inference_orderbook(
                    &self.note,
                    &self.keys,
                    &self.model_hash,
                    &self.model_name,
                    self.tick_size,
                )
                .await
                .map_err(map_err)?;
        }
        let (price_per_tick, max_ticks) = self
            .sell_offer_terms(&offer.token_contract)
            .await?
            .ok_or_else(|| {
                ChainError::Chain(format!(
                    "TokenContract {} getDeal unavailable: run `dexdo provision` for a deployed per-deal TC \
                     or pass --market for the provisioned manifest",
                    display_token_contract(&offer.token_contract)
                ))
        })?;
        if offer.price_per_tick != price_per_tick || offer.max_ticks != max_ticks {
            eprintln!(
                "seller offer terms are bound to TokenContract.getDeal; ignoring drifted CLI values: \
                 token_contract={} requested_price_per_tick={} requested_max_ticks={} \
                 onchain_price_per_tick={} onchain_max_ticks={}",
                display_token_contract(&offer.token_contract),
                offer.price_per_tick,
                offer.max_ticks,
                price_per_tick,
                max_ticks
            );
        }
        *self.offer_post_started_at.lock().map_err(|_| {
            ChainError::Chain("seller offer submission marker lock poisoned".to_string())
        })? = Some(now_secs()?.saturating_sub(crate::params::SELLER_OFFER_EVENT_LOOKBACK_SECS));
        let path = self.offer_journal_path(&tc);
        let mut pending = self.pending_offer.lock().await;
        let since = now_secs()?.saturating_sub(crate::params::SELLER_OFFER_EVENT_LOOKBACK_SECS);
        if pending.as_ref().map(|post| post.message_id.as_str()) != previous_id.as_deref() {
            return Err(ChainError::AmbiguousSubmit(
                "SELL submission changed during preparation; reconcile it before retrying".into(),
            ));
        }
        let mut checkpointed = false;
        let mut previous = None;
        let submitted = tokio::time::timeout(POST_SELL_OFFER_SUBMIT_TIMEOUT, async {
            let mut before_post = |message_id, expire| {
                let post = super::client::SellerPlacement::new(
                    self.chain.network(),
                    &self.note,
                    &tc,
                    &ob,
                    message_id,
                    since,
                    Some(expire),
                );
                post.save(path.as_deref())?;
                previous = pending.replace(post);
                checkpointed = true;
                Ok(())
            };
            // The note derives the canonical TC and hands it the baked book hash; the TC posts
            // its own ask. Use the maximum contract TTL so our default does not shorten the offer.
            self.chain
                .post_sell_offer_with_identity(
                    &self.note,
                    &self.keys,
                    offer.flags,
                    self.nonce,
                    crate::params::MAX_SELL_TTL.as_secs(),
                    &mut before_post,
                )
                .await
        })
        .await;
        if let Ok(Err(error)) = &submitted {
            if checkpointed
                && error
                    .downcast_ref::<super::client::MoneySubmitError>()
                    .is_some_and(|error| error.clears_journal())
            {
                if let Some(post) = previous.as_ref() {
                    post.save(path.as_deref()).map_err(map_err)?;
                } else if let Some(path) = path.as_ref() {
                    std::fs::remove_file(path).map_err(|error| map_err(error.into()))?;
                }
                *pending = previous;
            }
        }
        drop(pending);
        match submitted {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(map_sell_offer_submit_err(e)),
            Err(_) => {
                super::call_errors::unconfirmed(&self.note, PRIVATENOTE_ABI, "postSellOffer");
                if checkpointed {
                    return Err(ChainError::AmbiguousSubmit(format!(
                        "SELL submission for TokenContract {} timed out; reconciling the signed message in the background",
                        display_token_contract(&tc),
                    )));
                }
                let (canonical_evidence, tc_state_evidence) =
                    self.post_offer_failure_evidence(&tc).await;
                return Err(ChainError::AmbiguousSubmit(
                    seller_post_sell_offer_timeout_message(
                        &ob,
                        &offer.token_contract,
                        &self.model_hash,
                        self.nonce,
                        &self.note,
                        POST_SELL_OFFER_SUBMIT_TIMEOUT,
                        &canonical_evidence,
                        &tc_state_evidence,
                    ),
                ));
            }
        }
        Ok(())
    }

    async fn has_pending_sell_offer(&self, tc: &TokenContract) -> Result<bool, ChainError> {
        let tc = parse_tc(tc)?;
        let pending = self.pending_offer.lock().await;
        let saved = match self.offer_journal_path(&tc) {
            Some(path) => super::client::SellerPlacement::load(&path).map_err(map_err)?,
            None => None,
        };
        Ok(pending
            .iter()
            .chain(saved.iter())
            .any(super::client::SellerPlacement::needs_recovery))
    }

    async fn confirm_offer_outcome(
        &self,
        tc: &TokenContract,
    ) -> Result<Option<SellOfferOutcome>, ChainError> {
        let ob = retry_seller_read("seller outcome order-book address", || async {
            self.chain
                .inference_orderbook_address(&self.note, &self.model_hash, self.tick_size)
                .await
                .map_err(map_read_err)
        })
        .await?;
        let tc_addr = parse_tc(tc)?;
        self.load_pending_offer(&tc_addr, &ob).await?;
        if self.pending_offer.lock().await.is_some() {
            let started = std::time::Instant::now();
            loop {
                if self.read_openable_match_once(tc).await?.is_some() {
                    return Ok(Some(SellOfferOutcome::Matched));
                }
                let orders = self.raw_resting_sell_orders_for_tc(tc).await?;
                if let [order] = orders.as_slice() {
                    return Ok(Some(SellOfferOutcome::Rested {
                        order_id: order.order_id,
                    }));
                }
                let mut pending = self.pending_offer.lock().await;
                let post = pending
                    .as_mut()
                    .expect("pending SELL retained through confirmation");
                let path = self.offer_journal_path(&tc_addr);
                let remaining = OFFER_ACCEPTANCE_TIMEOUT.saturating_sub(started.elapsed());
                let trace = tokio::time::timeout(
                    remaining,
                    self.chain.reconcile_seller_placement(post, path.as_deref()),
                )
                .await;
                if let Some(order_id) = post.accepted_order_id {
                    return Ok(Some(SellOfferOutcome::Rested { order_id }));
                }
                if post.terminal.is_some() || started.elapsed() >= OFFER_ACCEPTANCE_TIMEOUT {
                    super::call_errors::unconfirmed(&self.note, PRIVATENOTE_ABI, "postSellOffer");
                    return Err(ChainError::AmbiguousSubmit(format!(
                        "SELL submission {}: terminal={:?}; execution_read={trace:?}; \
                         preserving submission identity for recovery; no successor accepted yet",
                        post.message_id, post.terminal,
                    )));
                }
                drop(pending);
                tokio::time::sleep(crate::params::SELLER_OFFER_OUTCOME_POLL_INTERVAL).await;
            }
        }
        let since = self
            .offer_post_started_at
            .lock()
            .map_err(|_| {
                ChainError::Chain("seller offer submission marker lock poisoned".to_string())
            })?
            .ok_or_else(|| {
                ChainError::Chain("seller offer submission marker is missing".to_string())
            })?;
        let started = std::time::Instant::now();
        while started.elapsed() < OFFER_ACCEPTANCE_TIMEOUT {
            let events = retry_seller_read("seller offer outcome events", || async {
                self.chain
                    .seller_offer_events_since(&self.note, &ob, &tc_addr, since)
                    .await
                    .map_err(map_read_err)
            })
            .await?;
            let matched_state = retry_seller_read("seller immediate-match state", || async {
                self.read_openable_match_once(tc).await
            })
            .await?
            .is_some();
            match classify_seller_offer_outcome(events, matched_state) {
                Ok(Some(outcome)) => return Ok(Some(outcome)),
                Ok(None) => {}
                Err(ChainError::DuplicateSell(_)) => {
                    // confirm the refusal's reason on the deal itself instead of deriving it
                    // from the returned value.
                    let latch = retry_seller_read("seller TokenContract offer latch", || async {
                        self.chain
                            .token_contract_offer(&tc_addr)
                            .await
                            .map_err(map_err)
                    })
                    .await?;
                    return Err(duplicate_sell_from_offer_latch(&tc_addr, latch));
                }
                Err(other) => return Err(other),
            }
            tokio::time::sleep(crate::params::SELLER_OFFER_OUTCOME_POLL_INTERVAL).await;
        }
        super::call_errors::unconfirmed(&self.note, PRIVATENOTE_ABI, "postSellOffer");
        Err(ChainError::AmbiguousSubmit(format!(
            "seller postSellOffer outcome is not yet confirmed for TokenContract {}; no placement, match, or returned placement value was observed",
            display_token_contract(tc)
        )))
    }

    async fn sell_offer_terms(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<(Shell, u64)>, ChainError> {
        let tc = parse_tc(token_contract)?;
        let Some((tick_size, price_per_tick, max_ticks)) =
            retry_seller_read("seller TokenContract terms", || async {
                self.chain
                    .token_contract_deal_terms(&tc)
                    .await
                    .map_err(map_read_err)
            })
            .await?
        else {
            return Ok(None);
        };
        if tick_size != self.tick_size {
            return Err(ChainError::Chain(format!(
                "TokenContract {} tickSize {tick_size} != canonical {}",
                display_token_contract(token_contract),
                self.tick_size
            )));
        }
        let price = price_per_tick.try_into().map_err(|_| {
            ChainError::Chain(format!(
                "TokenContract {} pricePerTick {price_per_tick} exceeds CLI Shell range",
                display_token_contract(token_contract)
            ))
        })?;
        let ticks = max_ticks.try_into().map_err(|_| {
            ChainError::Chain(format!(
                "TokenContract {} maxTicks {max_ticks} exceeds CLI range",
                display_token_contract(token_contract)
            ))
        })?;
        Ok(Some((price, ticks)))
    }

    async fn raw_resting_sell_orders_for_tc(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Vec<OrderBookOrder>, ChainError> {
        let tc = parse_tc(token_contract)?;
        let order_book = retry_seller_read("seller raw order-book address", || async {
            self.chain
                .inference_orderbook_address(&self.note, &self.model_hash, self.tick_size)
                .await
                .map_err(map_read_err)
        })
        .await?;
        let orders = retry_seller_read("seller raw exact-TC SELL rows", || async {
            self.chain
                .raw_resting_sell_orders_for_tc(&order_book, &tc)
                .await
                .map_err(map_read_err)
        })
        .await?;
        if !orders.is_empty() {
            // Both fresh Rested confirmation and restart inspection pass here. Consume the
            // correlated execution while its receipts are available, before ordinary expiry
            // can make renewal depend on history that has since been pruned. A visible row
            // does not identify an unknown send; only the exact-message trace advances it.
            self.load_pending_offer(&tc, &order_book).await?;
            let mut pending = self.pending_offer.lock().await;
            if let Some(post) = pending.as_mut() {
                let path = self.offer_journal_path(&tc);
                let trace = tokio::time::timeout(
                    OFFER_ACCEPTANCE_TIMEOUT,
                    self.chain.reconcile_seller_placement(post, path.as_deref()),
                )
                .await;
                if !matches!(trace, Ok(Ok(()))) {
                    tracing::warn!(message_id = %post.message_id, ?trace,
                        "resting SELL execution remains unresolved; retaining its journal");
                }
            }
        }
        Ok(orders)
    }

    /// submit the permissionless `expireOrder(orderId)` for this seller's own expired ask.

    /// No pre-read guards it. `expireOrder` is `public`, idempotent and silent in both failure
    /// directions (`contracts/airegistry/InferenceOrderBook.sol:1679-1691`), so a pre-read could only
    /// go stale between the read and the submit -- the authority is the read-back the caller performs
    /// afterwards, not a check performed here. The submit is signed by a throwaway key because the
    /// book charges the work to the caller's own message and pays nobody for it.
    async fn expire_resting_sell_order(
        &self,
        token_contract: &TokenContract,
        order_id: u128,
    ) -> Result<(), ChainError> {
        let _ = parse_tc(token_contract)?;
        let order_book = retry_seller_read("seller expiry order-book address", || async {
            self.chain
                .inference_orderbook_address(&self.note, &self.model_hash, self.tick_size)
                .await
                .map_err(map_read_err)
        })
        .await?;
        self.chain
            .expire_inference_order(&order_book, order_id)
            .await
            .map_err(map_err)?;
        Ok(())
    }

    async fn token_contract_offer_latch(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<DealOfferLatch>, ChainError> {
        let tc = parse_tc(token_contract)?;
        retry_seller_read("seller TokenContract offer latch", || async {
            self.chain
                .token_contract_offer(&tc)
                .await
                .map_err(map_read_err)
        })
        .await
    }

    async fn cancel_resting_sell_order(
        &self,
        token_contract: &TokenContract,
        order_id: u128,
    ) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        let orders = self.raw_resting_sell_orders_for_tc(token_contract).await?;
        if !orders.iter().any(|order| order.order_id == order_id) {
            return Err(ChainError::Chain(format!(
                "resting SELL {order_id} is absent for TokenContract {}",
                display_token_contract(&tc)
            )));
        }
        self.chain
            .cancel_inference_order(&self.note, &self.keys, &self.model_hash, order_id)
            .await
            .map_err(map_err)?;
        Ok(())
    }

    async fn begin_resting_sell_cancel(
        &self,
        token_contract: &TokenContract,
        order_id: u128,
    ) -> Result<RestingSellCancelWatch, RestingSellCancelStartError> {
        let tc = parse_tc(token_contract).map_err(RestingSellCancelStartError::Preparation)?;
        let orders = self
            .raw_resting_sell_orders_for_tc(token_contract)
            .await
            .map_err(RestingSellCancelStartError::Preparation)?;
        if !orders.iter().any(|order| order.order_id == order_id) {
            return Err(RestingSellCancelStartError::Preparation(ChainError::Chain(
                format!(
                    "resting SELL {order_id} is absent for TokenContract {}",
                    display_token_contract(&tc)
                ),
            )));
        }
        let order_book = retry_seller_read("seller cancel order-book address", || async {
            self.chain
                .inference_orderbook_address(&self.note, &self.model_hash, self.tick_size)
                .await
                .map_err(map_err)
        })
        .await
        .map_err(RestingSellCancelStartError::Preparation)?;
        let order_book = order_book.with_workchain();
        let boundary = retry_seller_read("seller cancel event marker", || async {
            self.chain
                .fold_order_book_events(&order_book, super::BookEventFold::default())
                .await
                .map_err(map_err)
        })
        .await
        .map_err(RestingSellCancelStartError::Preparation)?;
        let event_marker = boundary.last_seen_id().map(str::to_owned).ok_or_else(|| {
            RestingSellCancelStartError::Preparation(ChainError::Chain(format!(
                "resting SELL {order_id} has no pre-submit InferenceOrderBook event marker; refusing \
                 an uncorrelated cancellation watch"
            )))
        })?;
        self.chain
            .cancel_inference_order(&self.note, &self.keys, &self.model_hash, order_id)
            .await
            .map_err(map_err)
            .map_err(RestingSellCancelStartError::Submit)?;
        Ok(RestingSellCancelWatch::from_event_marker(Some(
            event_marker,
        )))
    }

    async fn resting_sell_cancel_rejection_after(
        &self,
        token_contract: &TokenContract,
        order_id: u128,
        owner_note: &str,
        watch: &RestingSellCancelWatch,
    ) -> Result<Option<u8>, ChainError> {
        let _ = parse_tc(token_contract)?;
        let event_marker = watch.event_marker().ok_or_else(|| {
            ChainError::Chain(format!(
                "resting SELL {order_id} cancel watch has no exact pre-submit event marker"
            ))
        })?;
        let order_book = retry_seller_read("seller cancel status order-book address", || async {
            self.chain
                .inference_orderbook_address(&self.note, &self.model_hash, self.tick_size)
                .await
                .map_err(map_err)
        })
        .await?
        .with_workchain();
        let event_marker = event_marker.to_owned();
        let fold = retry_seller_read("seller cancel terminal event", || {
            let previous = super::BookEventFold::after_event_marker(Some(event_marker.clone()));
            async {
                self.chain
                    .fold_order_book_events(&order_book, previous)
                    .await
                    .map_err(map_err)
            }
        })
        .await?;
        Ok(fold.cancel_rejection_reason(order_id, owner_note))
    }

    async fn read_openable_match_now(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<Match>, ChainError> {
        retry_seller_read("seller existing-match preflight", || async {
            self.read_openable_match_once(token_contract).await
        })
        .await
    }

    async fn poll_seller_fills(
        &self,
        _note: &dyn Note,
        cursor: &mut MatchWatchCursor,
    ) -> Result<Vec<MatchedFill>, ChainError> {
        let order_book = self
            .chain
            .inference_orderbook_address(&self.note, &self.model_hash, self.tick_size)
            .await
            .map_err(map_read_err)?;
        self.chain
            .poll_inference_filled_tcs(&self.note, &order_book, false, cursor)
            .await
            .map_err(map_read_err)
    }

    async fn place_buy(&self, tc: &TokenContract, _note: &dyn Note) -> Result<(), ChainError> {
        let _ = tc;
        Err(wrong_role("place_buy", "buyer"))
    }

    async fn read_match(&self, token_contract: &TokenContract) -> Result<Match, ChainError> {
        self.read_openable_match_once(token_contract)
            .await?
            .ok_or_else(|| ChainError::NoMatch(token_contract.clone()))
    }

    async fn open_stream(
        &self,
        token_contract: &TokenContract,
        enc_endpoint: Vec<u8>,
        _note: &dyn Note,
    ) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        // +: the note posts the exact `2P` seller bond from its spendable balance record
        // (`fundDeal`) -- no operator wallet.
        post_seller_bond_and_wait(
            &self.chain,
            &self.note,
            &self.keys,
            self.nonce,
            token_contract,
            &tc,
        )
        .await?;
        self.chain
            .open_stream(&tc, &self.keys, &enc_endpoint)
            .await
            .map_err(|error| {
                if super::client::is_producer_open_failure(&error) {
                    // Only open retries this decoded producer failure after re-reading the TC.
                    // The generic transport classifier and non-idempotent money writes stay intact.
                    ChainError::Transport(format!("{error:#}"))
                } else {
                    map_err(error)
                }
            })?;
        wait_tc_bool_with(&tc, "opened", true, || async {
            self.chain
                .token_contract_deal_state(&tc)
                .await
                .map_err(map_read_err)
        })
        .await
    }

    async fn read_handover(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<Vec<u8>>, ChainError> {
        let tc = parse_tc(token_contract)?;
        self.chain.read_handover(&tc).await.map_err(map_err)
    }

    async fn accept_probe(&self, token_contract: &TokenContract) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        self.chain
            .accept_probe(&tc, &self.keys)
            .await
            .map_err(map_err)?;
        // Confirm by FACT: the contract refuses acceptance before PROBE_WINDOW, and reporting success on a
        // refused call would start the claim loop against a deal that still rejects every claim.
        wait_tc_bool(&self.chain, &tc, "probeAccepted", true).await
    }

    async fn claim_tokens(
        &self,
        token_contract: &TokenContract,
        _note: &dyn Note,
        cumulative_tokens: u128,
    ) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        submit_claim_confirmed(&self.chain, &tc, &self.keys, cumulative_tokens).await
    }

    async fn finalize(&self, token_contract: &TokenContract) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        let before = self
            .chain
            .token_contract_deal_state(&tc)
            .await
            .map_err(map_seller_deal_read_err)?
            .ok_or_else(|| {
                ChainError::Chain(format!(
                    "TC {}: getState() returned no data",
                    display_token_contract(&tc)
                ))
            })?;
        if before.tokens_final >= before.tokens_pending {
            return Ok(()); // nothing pending to promote
        }
        submit_finalize_confirmed(&self.chain, &tc, token_contract, before).await
    }

    async fn settle_week(&self, token_contract: &TokenContract) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        let pre = required_subscription_week_index(
            token_contract,
            "before settleWeek",
            self.chain
                .token_contract_subscription(&tc)
                .await
                .map_err(map_read_err)?,
        )?;
        self.chain.settle_week(&tc).await.map_err(map_err)?;
        let confirmation = ClaimConfirmationParams::canonical();
        for _ in 0..confirmation.max_reads {
            let post = self
                .chain
                .token_contract_subscription(&tc)
                .await
                .map_err(map_read_err)?;
            let active = if post.is_none() {
                self.chain
                    .account_active_code_hash(&tc, true)
                    .await
                    .map_err(map_read_err)?
                    .0
            } else {
                true
            };
            if settle_week_post_confirmed(token_contract, pre, post, active)? {
                return Ok(());
            }
            tokio::time::sleep(confirmation.poll_interval).await;
        }
        Err(ChainError::AmbiguousSubmit(format!(
            "TC {}: settleWeek did not advance weekIndex past {pre}",
            display_token_contract(&tc)
        )))
    }

    async fn seller_stop(&self, token_contract: &TokenContract) -> Result<Settlement, ChainError> {
        let tc = parse_tc(token_contract)?;
        let state = tc_settle_state(&self.chain, &tc).await.map_err(map_err)?;
        if !state.opened {
            return Err(ChainError::Chain(format!(
                "TC {} is not OPEN; refusing sellerStop before money moves",
                display_token_contract(&tc)
            )));
        }
        self.chain
            .seller_stop(&tc, &self.keys)
            .await
            .map(|receipt| Settlement::AuthoritativeReceipt(Box::new(receipt)))
            .map_err(map_err)
    }

    async fn deal_snapshot(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<DealChainSnapshot>, ChainError> {
        let tc = parse_tc(token_contract)?;
        self.chain
            .token_contract_deal_snapshot(&tc)
            .await
            .map_err(map_seller_deal_read_err)
    }

    async fn deal_subscription(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<DealSubscription>, ChainError> {
        Ok(self
            .deal_snapshot(token_contract)
            .await?
            .map(|snapshot| snapshot.subscription))
    }

    /// Per-deal claim bounds from the deal's own `getConfig()`, so a redeployed contract with different
    /// bounds cannot desync the seller's claim loop from what the chain will actually accept.
    async fn deal_claim_bounds(
        &self,
        token_contract: &TokenContract,
    ) -> Result<ClaimBounds, ChainError> {
        let tc = parse_tc(token_contract)?;
        let cfg = self
            .chain
            .token_contract_config(&tc)
            .await
            .map_err(map_read_err)?
            .ok_or_else(|| {
                ChainError::Chain(format!(
                    "TC {}: getConfig() returned no data for claim bounds",
                    display_token_contract(&tc)
                ))
            })?;
        let field = |name: &str| -> Result<u64, ChainError> {
            cfg[name]
                .as_str()
                .and_then(|x| x.parse::<u64>().ok())
                .ok_or_else(|| {
                    ChainError::Chain(format!(
                        "TC {}: getConfig().{name} is missing or malformed; refusing to guess the \
                         claim cadence",
                        display_token_contract(&tc)
                    ))
                })
        };
        Ok(ClaimBounds::from_config(
            field("minClaimInterval")?,
            field("minSecondsPerTick")?,
            field("disputeWindow")?,
        ))
    }

    async fn stop(
        &self,
        token_contract: &TokenContract,
        _note: &dyn Note,
    ) -> Result<Settlement, ChainError> {
        let _ = token_contract;
        Err(wrong_role("stop", "buyer"))
    }

    async fn buyer_stop_settlement(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<(u128, u128)>, ChainError> {
        let tc = parse_tc(token_contract)?;
        let receipts = self
            .chain
            .token_contract_settlement_receipts(&tc)
            .await
            .map_err(map_err)?;
        exact_buyer_stop_settlement(receipts)
    }

    async fn probe_burned_settlement(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<(u128, u128, u128)>, ChainError> {
        let tc = parse_tc(token_contract)?;
        let receipts = self
            .chain
            .token_contract_settlement_receipts(&tc)
            .await
            .map_err(map_err)?;
        exact_probe_burn_settlement(receipts)
    }

    async fn terminal_settlement(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<DealTerminalSettlement>, ChainError> {
        let tc = parse_tc(token_contract)?;
        let receipts = self
            .chain
            .token_contract_settlement_receipts(&tc)
            .await
            .map_err(map_read_err)?;
        exact_terminal_settlement(receipts)
    }

    async fn release_dispute(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Settlement, ChainError> {
        let tc = parse_tc(token_contract)?;
        let receipt = self
            .chain
            .release_dispute(&tc, &self.keys)
            .await
            .map_err(map_err)?;
        Ok(Settlement::AuthoritativeReceipt(Box::new(receipt)))
    }

    async fn deal_state(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<DealChainState>, ChainError> {
        Ok(self
            .deal_snapshot(token_contract)
            .await?
            .map(|snapshot| snapshot.state))
    }

    async fn snapshot(&self, token_contract: &TokenContract) -> Option<StreamSnapshot> {
        real_tc_snapshot(&self.chain, token_contract).await
    }
}

/// The per-role CLI backend of the **BUYER**: the `ChainBackend` trait for the `dexdo buyer` process. It holds
/// the buyer's identity and **reads
/// the book/state from the chain** (`discover_offers` scans `InferenceOrderBook`). Seller actions
/// (`post_offer`/`read_match`/`open_stream`/`accept_probe`/`claim_tokens`/`release_dispute`) are an explicit error;
/// permissionless claim promotion is `finalize`, not a seller advance operation.
pub struct RealBuyerBackend {
    chain: RealChainBackend,
    note: Address,
    keys: KeyPair,
    model_hash: String,
    tick_size: u128,
    direct_buy_budget: Option<DirectBuyBudget>,
    wait_for_seller: bool,
    pending_fill: std::sync::Mutex<Option<PendingBuyerFill>>,
}

#[derive(Debug, Clone, Copy)]
struct DirectBuyBudget {
    max_price_per_tick: u128,
    ticks: u128,
    escrow: u128,
}

#[derive(Debug, Clone)]
struct PendingBuyerFill {
    cursor: MatchWatchCursor,
    expected: Option<MatchedFill>,
}

const fn buyer_order_flags(wait_for_seller: bool) -> u8 {
    crate::market::flags::AON
        | if wait_for_seller {
            0
        } else {
            crate::market::flags::FOK
        }
}

impl RealBuyerBackend {
    fn set_pending_fill(&self, pending: Option<PendingBuyerFill>) -> Result<(), ChainError> {
        *self.pending_fill.lock().map_err(|_| {
            ChainError::Chain("buyer fill reconciliation state lock poisoned".to_string())
        })? = pending;
        Ok(())
    }

    fn take_pending_fill(&self) -> Result<Option<PendingBuyerFill>, ChainError> {
        Ok(self
            .pending_fill
            .lock()
            .map_err(|_| {
                ChainError::Chain("buyer fill reconciliation state lock poisoned".to_string())
            })?
            .take())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: RealChainBackend,
        note: Address,
        keys: KeyPair,
        model_hash: String,
        tick_size: u128,
        max_price_per_tick: u128,
        ticks: u128,
        escrow: u128,
    ) -> Self {
        Self::new_with_direct_buy_budget(
            chain,
            note,
            keys,
            model_hash,
            tick_size,
            Some(DirectBuyBudget {
                max_price_per_tick,
                ticks,
                escrow,
            }),
        )
    }

    fn new_with_direct_buy_budget(
        chain: RealChainBackend,
        note: Address,
        keys: KeyPair,
        model_hash: String,
        tick_size: u128,
        direct_buy_budget: Option<DirectBuyBudget>,
    ) -> Self {
        Self {
            chain,
            note,
            keys,
            model_hash,
            tick_size,
            direct_buy_budget,
            wait_for_seller: false,
            pending_fill: std::sync::Mutex::new(None),
        }
    }

    pub fn with_wait_for_seller(mut self, wait_for_seller: bool) -> Self {
        self.wait_for_seller = wait_for_seller;
        self
    }

    fn buy_flags(&self) -> u8 {
        buyer_order_flags(self.wait_for_seller)
    }

    /// The flags every BUY this backend places carries: the first buy and each renewal alike.
    pub fn buy_order_flags(&self) -> u8 {
        self.buy_flags()
    }

    /// Assemble the buyer backend + the buyer's note from an **already provisioned** actor: a minted
    /// `PrivateNote` (`note_addr` + owner key). The buyer needs no wallet (escrow is the note's balance record).
    /// `model_hash` is derived from `frame_model`. Returns the backend and a `RealNote` (handover decryption).
    #[allow(clippy::too_many_arguments)]
    pub fn from_provisioned(
        manifest_path: &str,
        note_addr: &str,
        note_secret_hex: &str,
        frame_model: &str,
        max_price_per_tick: u128,
        ticks: u128,
        escrow: u128,
    ) -> Result<(Self, RealNote)> {
        // Issue (track 1): reject an insufficient escrow BEFORE any network call -- otherwise the book
        // accepts the SHELL and orphans it (no match, no bid, no refund). Fail-fast instead of a silent loss.
        check_buy_deposit_headroom(escrow, ticks, max_price_per_tick)
            .map_err(|e| anyhow!("{e}"))?;
        Self::from_provisioned_with_direct_buy_budget(
            manifest_path,
            note_addr,
            note_secret_hex,
            frame_model,
            Some(DirectBuyBudget {
                max_price_per_tick,
                ticks,
                escrow,
            }),
        )
    }

    /// Build the same real buyer adapter for an invocation that may only adopt an existing deal.
    /// No synthetic purchase terms are installed: the legacy direct-buy entry point fails closed,
    /// while explicit-budget model-book methods remain available to callers that actually have one.
    pub fn from_provisioned_resume(
        manifest_path: &str,
        note_addr: &str,
        note_secret_hex: &str,
        frame_model: &str,
    ) -> Result<(Self, RealNote)> {
        Self::from_provisioned_with_direct_buy_budget(
            manifest_path,
            note_addr,
            note_secret_hex,
            frame_model,
            None,
        )
    }

    fn from_provisioned_with_direct_buy_budget(
        manifest_path: &str,
        note_addr: &str,
        note_secret_hex: &str,
        frame_model: &str,
        direct_buy_budget: Option<DirectBuyBudget>,
    ) -> Result<(Self, RealNote)> {
        let chain = RealChainBackend::connect(manifest_path)?;
        // `--note-addr` is typed by an OPERATOR, who copies it out of their own `pn_pool.json`.
        // `note deploy` writes that file in the canonical `<dapp_id>::<account_id>` form, and the
        // SDK parser reads the dapp id as a workchain and refuses it. So the seller/buyer refused
        // the address of a note the client itself had just minted, and the operator was told their
        // note address was unsupported. `address.rs` states the rule this restores: use
        // `parse_chain_address` "wherever an address arrives from a person or a file".
        // Found by the live campaign on pipeline 7264.
        let note = crate::address::parse_chain_address(note_addr)
            .map_err(|e| anyhow!("--note-addr {note_addr}: {e}"))?
            .into_chain();
        let keys = KeyPair::from_secret_hex(note_secret_hex.trim())
            .map_err(|e| anyhow!("--note-key (SDK secret hex): {e:?}"))?;
        let rn = RealNote::from_secret_hex(note_secret_hex)
            .map_err(|e| anyhow!("--note-key invalid ed25519 seed: {e}"))?;
        let backend = Self::new_with_direct_buy_budget(
            chain,
            note,
            keys,
            model_hash_for(frame_model),
            TICK_SIZE,
            direct_buy_budget,
        );
        Ok((backend, rn))
    }

    async fn require_tc_gas(
        &self,
        tc: &Address,
        operation: TcGasOperation<'_>,
    ) -> Result<(), ChainError> {
        self.chain
            .require_tc_gas(tc, operation)
            .await
            .map_err(map_err)
    }

    async fn orderbook_snapshot(&self) -> Result<OrderBookSnapshot, ChainError> {
        self.chain
            .inference_orderbook_snapshot_for_note(
                &self.note,
                &self.model_hash,
                &self.model_hash,
                self.tick_size,
            )
            .await
            .map_err(map_err)
    }

    /// One complete model-buy read/preflight attempt. Retry ownership belongs to the CLI's
    /// `buyer_quote_selection` boundary; this backend seam must never add another retry loop.
    async fn model_buy_preflight_selection_once(
        &self,
        ticks: u128,
        max_price_per_tick: u128,
    ) -> Result<(String, Option<OrderBookOrder>), ChainError> {
        let snapshot = self.orderbook_snapshot().await?;
        if self.wait_for_seller {
            self.chain
                .check_resting_buy_cross(&snapshot.orders, ticks, max_price_per_tick, false)
                .await
                .map_err(map_err)?;
            return Ok((snapshot.order_book, None));
        }
        let selected = self
            .chain
            .submit_safe_model_buy_ask(&snapshot, ticks, max_price_per_tick)
            .await
            .map_err(map_err)?;
        Ok((snapshot.order_book, Some(selected)))
    }

    async fn assert_expected_buy_target(
        &self,
        tc: &Address,
        ticks: u128,
        max_price_per_tick: u128,
    ) -> Result<(String, OrderBookOrder), ChainError> {
        let snapshot = self.orderbook_snapshot().await?;
        let asks: Vec<OrderBookOrder> = snapshot.resting_asks().cloned().collect();
        let want = tc.with_workchain().to_ascii_lowercase();
        let now = buy_deadline_now_secs()?;
        let selected = check_expected_buy_target(&asks, &want, max_price_per_tick, ticks, now)
            .map_err(|e| {
                ChainError::OrderUnavailable(format!(
                    "buyer target preflight failed for InferenceOrderBook {}: {e}. IOB stats {}",
                    display_dexdo_address(&snapshot.order_book),
                    snapshot
                        .stats
                        .map(|s| format!("{s:?}"))
                        .unwrap_or_else(|| "<book not active>".to_string())
                ))
            })?;
        Ok((snapshot.order_book, selected))
    }

    async fn assert_selected_tc_unused(
        &self,
        token_contract: &str,
        order_book: &str,
    ) -> Result<(), ChainError> {
        let tc = parse_tc(&token_contract.to_string())?;
        let receipts = self
            .chain
            .token_contract_settlement_receipts(&tc)
            .await
            .map_err(map_err)?;
        let state = self
            .chain
            .token_contract_deal_state(&tc)
            .await
            .map_err(map_err)?;
        check_token_contract_history_fresh_for_new_money(
            token_contract,
            &receipts,
            state.is_some(),
        )
        .map_err(|e| {
            ChainError::OrderUnavailable(format!(
                "buyer selected-TC preflight failed for InferenceOrderBook {}: {e}",
                display_dexdo_address(order_book)
            ))
        })?;
        check_selected_token_contract_unused(token_contract, state).map_err(|e| {
            ChainError::OrderUnavailable(format!(
                "buyer selected-TC preflight failed for InferenceOrderBook {}: {e}",
                display_dexdo_address(order_book)
            ))
        })
    }
}

#[async_trait]
impl ChainBackend for RealBuyerBackend {
    async fn deal_purchase_terms(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<(u128, u128)>, ChainError> {
        self.chain
            .token_contract_purchase_terms(&parse_tc(token_contract)?)
            .await
            .map_err(map_err)
    }

    fn network(&self) -> &str {
        self.chain.network()
    }

    async fn deal_snapshot(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<DealChainSnapshot>, ChainError> {
        let tc = parse_tc(token_contract)?;
        self.chain
            .token_contract_deal_snapshot(&tc)
            .await
            .map_err(map_read_err)
    }

    fn model_buy_order_book_identity(&self) -> Option<String> {
        RealChainBackend::canonical_inference_orderbook_address(&self.model_hash)
            .ok()
            .map(|address| address.with_workchain())
    }

    async fn discover_offers(&self) -> Result<Vec<crate::market::OfferListing>, ChainError> {
        // Reading the per-model book from the chain: the address is derived from `model_hash`,
        // each offer carries its own `tokenContract`. The book is not active -> no offers.
        let snapshot = self.orderbook_snapshot().await?;
        let asks = self
            .chain
            .executable_resting_asks(&snapshot)
            .await
            .map_err(map_err)?;
        Ok(asks
            .iter()
            .map(|ask| crate::market::OfferListing {
                seller_id: ask.owner_note.clone(),
                token_contract: ask.token_contract.clone().unwrap_or_default(),
                price_per_tick: ask.price_per_tick.min(Shell::MAX as u128) as Shell,
                max_ticks: ask.ticks.min(u64::MAX as u128) as u64,
            })
            .collect())
    }

    async fn post_offer(&self, offer: SellOffer, _note: &dyn Note) -> Result<(), ChainError> {
        Err(wrong_role("post_offer", "seller")).map_err(|e| {
            ChainError::Chain(format!(
                "{e} (TC {})",
                display_token_contract(&offer.token_contract)
            ))
        })
    }

    async fn place_buy(
        &self,
        token_contract: &TokenContract,
        _note: &dyn Note,
    ) -> Result<(), ChainError> {
        let budget = self.direct_buy_budget.ok_or_else(|| {
            ChainError::Chain(
                "resume-only buyer backend cannot place a fresh BUY without an explicit price"
                    .to_string(),
            )
        })?;
        let expected = parse_tc(token_contract)?;
        // (branch-3 guard): fail closed if this note's on-chain owner key (`getDetails().ephemeralPubkey`)
        // is not the `--note-key` we sign `placeInferenceBuy` with -- otherwise `onlyOwnerPubkey` reverts
        // pre-accept (ERR_INVALID_SENDER 101) and the buyer silently 300s-times out in `read_match`.
        self.chain
            .assert_note_owner_matches("buyer place_buy", &self.note, &self.keys)
            .await
            .map_err(map_err)?;
        self.chain
            .assert_note_can_place_inference_buy(&self.note)
            .await
            .map_err(map_err)?;
        // `placeInferenceBuy` is model-book-wide and cannot name a target TC. Fail before moving escrow
        // unless the book's price->time matcher would fund the TC from this market manifest.
        let (order_book, selected) = self
            .assert_expected_buy_target(&expected, budget.ticks, budget.max_price_per_tick)
            .await?;
        let expected_tc = expected.with_workchain();
        self.assert_selected_tc_unused(&expected_tc, &order_book)
            .await?;
        self.chain
            .require_matched_buy_reserve(&selected, budget.ticks)
            .await
            .map_err(map_err)?;
        if selected.deadline != 0 && selected.deadline <= buy_deadline_now_secs()? {
            return Err(ChainError::OrderUnavailable(format!(
                "{} expired during the BUY preflight",
                describe_buy_ask(&selected)
            )));
        }
        let deadline = canonical_cli_buy_deadline("buyer place_buy")?;
        // A limit buy by `model_hash`; the book matches the preflighted ask and funds the seller's TC
        // (`fundFromOrderBook`).
        self.chain
            .place_inference_buy(
                &self.note,
                &self.keys,
                &self.model_hash,
                budget.max_price_per_tick,
                budget.ticks,
                budget.escrow,
                self.buy_flags(),
                deadline,
            )
            .await
            .map_err(map_err)?;
        Ok(())
    }

    async fn assert_model_buy_matches_executable_quote(
        &self,
        ticks: u128,
        max_price_per_tick: u128,
    ) -> Result<(), ChainError> {
        self.model_buy_preflight_selection_once(ticks, max_price_per_tick)
            .await
            .map(|_| ())
    }

    async fn submit_safe_model_buy_quote_order(
        &self,
        ticks: u128,
        max_price_per_tick: u128,
    ) -> Result<Option<OrderBookOrder>, ChainError> {
        self.model_buy_preflight_selection_once(ticks, max_price_per_tick)
            .await
            .map(|(_, selected)| selected)
    }

    async fn assert_explicit_buy_matches_executable_quote(
        &self,
        token_contract: &TokenContract,
        ticks: u128,
        max_price_per_tick: u128,
    ) -> Result<(), ChainError> {
        let expected = parse_tc(token_contract)?;
        self.chain
            .assert_note_owner_matches(
                "buyer explicit-token quote preflight",
                &self.note,
                &self.keys,
            )
            .await
            .map_err(map_err)?;
        let (order_book, selected) = self
            .assert_expected_buy_target(&expected, ticks, max_price_per_tick)
            .await?;
        let expected_tc = expected.with_workchain();
        self.assert_selected_tc_unused(&expected_tc, &order_book)
            .await?;
        self.chain
            .require_matched_buy_reserve(&selected, ticks)
            .await
            .map_err(map_err)
    }

    async fn submit_safe_explicit_buy_quote_order(
        &self,
        token_contract: &TokenContract,
        ticks: u128,
        max_price_per_tick: u128,
    ) -> Result<Option<OrderBookOrder>, ChainError> {
        let expected = parse_tc(token_contract)?;
        self.chain
            .assert_note_owner_matches(
                "buyer explicit-token quote preflight",
                &self.note,
                &self.keys,
            )
            .await
            .map_err(map_err)?;
        let snapshot = self.orderbook_snapshot().await?;
        let asks: Vec<OrderBookOrder> = snapshot.resting_asks().cloned().collect();
        let expected_tc = expected.with_workchain();
        let want = expected_tc.to_ascii_lowercase();
        let now = buy_deadline_now_secs()?;
        check_expected_buy_target(&asks, &want, max_price_per_tick, ticks, now).map_err(|e| {
            ChainError::Chain(format!(
                "buyer target preflight failed for InferenceOrderBook {}: {e}. IOB stats {}",
                display_dexdo_address(&snapshot.order_book),
                orderbook_stats_for_error(&snapshot)
            ))
        })?;
        let selected = self
            .chain
            .submit_safe_model_buy_ask(&snapshot, ticks, max_price_per_tick)
            .await
            .map_err(map_err)?;
        if !selected
            .token_contract
            .as_deref()
            .is_some_and(|tc| tc.eq_ignore_ascii_case(&expected_tc))
        {
            return Err(ChainError::Chain(format!(
                "buyer target preflight failed for InferenceOrderBook {}: submit-safe executable quote selected {}, \
                 not expected tokenContract {}. IOB stats {}",
                display_dexdo_address(&snapshot.order_book),
                describe_buy_ask(&selected),
                display_token_contract(&expected_tc),
                orderbook_stats_for_error(&snapshot)
            )));
        }
        self.assert_selected_tc_unused(&expected_tc, &snapshot.order_book)
            .await?;
        Ok(Some(selected))
    }

    fn requires_submit_safe_single_ask_quote(&self) -> bool {
        true
    }

    fn allows_resting_model_buy(&self) -> bool {
        self.wait_for_seller
    }

    /// Model-only buy (no pre-known TC): the buyer derives the book from `--frame-model` and places a limit
    /// buy by `model_hash`, accepting whatever resting ask the book's price->time matcher fills. The matched
    /// per-deal `TokenContract` is learned afterwards from this note's own fill event
    /// ([`Self::wait_matched_token_contract`]) -- so the buyer needs only the model name, no seller hand-off.
    async fn place_buy_by_model(
        &self,
        _note: &dyn Note,
        ticks: u128,
        max_price_per_tick: u128,
        escrow: u128,
        _flags: u8,
        deadline: u64,
    ) -> Result<(), ChainError> {
        // The contract intentionally permits `deadline == 0` as GTC. The dexdo CLI is stricter: reject GTC,
        // present, and past deadlines before any money-moving POST.
        validate_cli_buy_deadline("buyer place_buy_by_model", deadline)?;
        check_buy_deposit_headroom(escrow, ticks, max_price_per_tick).map_err(ChainError::Chain)?;
        // Same owner-key guard as `place_buy`: the on-chain note owner must be the `--note-key` we sign
        // `placeInferenceBuy` with, else `onlyOwnerPubkey` reverts pre-accept (ERR_INVALID_SENDER 101).
        self.chain
            .assert_note_owner_matches("buyer place_buy_by_model", &self.note, &self.keys)
            .await
            .map_err(map_err)?;
        self.chain
            .assert_note_can_place_inference_buy(&self.note)
            .await
            .map_err(map_err)?;
        // This fresh pre-submit safety check is one attempt only. In particular it must not
        // multiply the CLI's bounded quote retry, and the money-moving call below is never retried.
        let (order_book, selected) = self
            .model_buy_preflight_selection_once(ticks, max_price_per_tick)
            .await?;
        let expected = if let Some(selected) = selected {
            let selected_tc = selected.token_contract.as_deref().ok_or_else(|| {
                ChainError::Chain(format!(
                    "buyer model-only preflight failed for InferenceOrderBook {}: selected order #{} has no TokenContract",
                    display_dexdo_address(&order_book), selected.order_id
                ))
            })?;
            self.assert_selected_tc_unused(selected_tc, &order_book)
                .await?;
            Some(MatchedFill {
                order_id: selected.order_id,
                token_contract: parse_tc(&selected_tc.to_string())?.with_workchain(),
                ticks,
                price_per_tick: selected.price_per_tick,
            })
        } else {
            None
        };
        let ob = Address::parse(&order_book).map_err(|e| {
            ChainError::Chain(format!(
                "buyer model-only preflight returned invalid InferenceOrderBook {}: {e}",
                display_dexdo_address(&order_book)
            ))
        })?;
        // Prime the durable cursor immediately before the one money-moving submit. This consumes every
        // already-visible fill, including stale fills created in the same wall-clock second.
        let mut cursor = MatchWatchCursor::new(0);
        self.chain
            .poll_inference_filled_tcs(&self.note, &ob, true, &mut cursor)
            .await
            .map_err(map_err)?;
        self.set_pending_fill(Some(PendingBuyerFill { cursor, expected }))?;
        // The order the buyer chose after seeing the book -- NOT the backend's construction-time defaults.
        let submit = self
            .chain
            .place_inference_buy(
                &self.note,
                &self.keys,
                &self.model_hash,
                max_price_per_tick,
                ticks,
                escrow,
                self.buy_flags(),
                deadline,
            )
            .await
            .map_err(map_err);
        if submit.is_err() {
            self.set_pending_fill(None)?;
        }
        submit?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn place_buy_by_model_with_submit_identity(
        &self,
        _note: &dyn Note,
        quoted_order: Option<&OrderBookOrder>,
        ticks: u128,
        max_price_per_tick: u128,
        escrow: u128,
        cursor: &mut MatchWatchCursor,
        before_post: &mut (dyn FnMut(String, MatchWatchCursor, u128) -> Result<(), ChainError>
                  + Send),
    ) -> Result<(), ChainError> {
        check_buy_deposit_headroom(escrow, ticks, max_price_per_tick).map_err(ChainError::Chain)?;
        self.chain
            .assert_note_owner_matches("buyer place_buy_by_model", &self.note, &self.keys)
            .await
            .map_err(map_err)?;
        self.chain
            .assert_note_can_place_inference_buy(&self.note)
            .await
            .map_err(map_err)?;
        let (order_book, selected) = self
            .model_buy_preflight_selection_once(ticks, max_price_per_tick)
            .await?;
        let expected = if let Some(selected) = selected {
            crate::market::ensure_pre_submit_quote_unchanged(quoted_order, &selected)?;
            let selected_tc = selected.token_contract.as_deref().ok_or_else(|| {
                ChainError::Chain(format!(
                    "buyer model-only preflight failed for InferenceOrderBook {}: selected order #{} has no TokenContract",
                    display_dexdo_address(&order_book),
                    selected.order_id
                ))
            })?;
            self.assert_selected_tc_unused(selected_tc, &order_book)
                .await?;
            Some(MatchedFill {
                order_id: selected.order_id,
                token_contract: parse_tc(&selected_tc.to_string())?.with_workchain(),
                ticks,
                price_per_tick: selected.price_per_tick,
            })
        } else {
            if quoted_order.is_some() {
                return Err(ChainError::Chain(
                    "buyer wait-for-seller preflight unexpectedly received a quoted ask"
                        .to_string(),
                ));
            }
            None
        };
        let expected_for_callback = expected.clone();
        let order_book = Address::parse(&order_book).map_err(|error| {
            ChainError::Chain(format!(
                "buyer model-only preflight returned invalid InferenceOrderBook {}: {error}",
                display_dexdo_address(&order_book)
            ))
        })?;
        self.set_pending_fill(Some(PendingBuyerFill {
            cursor: MatchWatchCursor::default(),
            expected,
        }))?;
        let mut callback =
            |identity: String, final_cursor: MatchWatchCursor, note_shell_balance: u128| {
                self.set_pending_fill(Some(PendingBuyerFill {
                    cursor: final_cursor.clone(),
                    expected: expected_for_callback.clone(),
                }))?;
                before_post(identity, final_cursor, note_shell_balance).map_err(anyhow::Error::new)
            };
        let deadline = canonical_cli_buy_deadline("durable buyer place_buy_by_model")?;
        let result = self
            .chain
            .place_inference_buy_with_submit_identity(
                &self.note,
                &self.keys,
                &order_book,
                &self.model_hash,
                max_price_per_tick,
                ticks,
                escrow,
                self.buy_flags(),
                deadline,
                cursor,
                &mut callback,
            )
            .await
            .map_err(map_err);
        if result
            .as_ref()
            .is_err_and(|error| !matches!(error, ChainError::AmbiguousSubmit(_)))
        {
            self.set_pending_fill(None)?;
        }
        result.map(|_| ())
    }

    async fn poll_matched_model_buys_for_order_book(
        &self,
        order_book: &str,
        cursor: &mut MatchWatchCursor,
    ) -> Result<Vec<MatchedFill>, ChainError> {
        let order_book = Address::parse(order_book).map_err(|error| {
            ChainError::Chain(format!(
                "buyer recovery has invalid InferenceOrderBook address {}: {error}",
                display_dexdo_address(order_book)
            ))
        })?;
        self.chain
            .poll_inference_filled_tcs(&self.note, &order_book, true, cursor)
            .await
            .map_err(map_err)
    }

    async fn poll_attributed_model_buys_for_order_book(
        &self,
        order_book: &str,
        cursor: &mut MatchWatchCursor,
    ) -> Result<Vec<(u128, MatchedFill)>, ChainError> {
        let order_book = Address::parse(order_book).map_err(|error| {
            ChainError::Chain(format!(
                "subscription recovery has invalid InferenceOrderBook address {}: {error}",
                display_dexdo_address(order_book)
            ))
        })?;
        self.chain
            .poll_inference_attributed_fills(&self.note, &order_book, cursor)
            .await
            .map_err(map_err)
    }

    async fn accept_probe(&self, token_contract: &TokenContract) -> Result<(), ChainError> {
        // `acceptProbe` is `onlyOwnerPubkey(_sellerPubkey)`.
        let _ = token_contract;
        Err(wrong_role("accept_probe", "seller"))
    }

    async fn claim_tokens(
        &self,
        token_contract: &TokenContract,
        _note: &dyn Note,
        _cumulative_tokens: u128,
    ) -> Result<(), ChainError> {
        // `claimTokens` is `onlyOwnerPubkey(_sellerPubkey)` -- a buyer cannot assert consumption.
        let _ = token_contract;
        Err(wrong_role("claim_tokens", "seller"))
    }

    /// `settleWeek()` is permissionless -- unlike `claimTokens`/`acceptProbe` above it carries no
    /// `onlyOwnerPubkey` gate, so the buyer books his own crossed subscription boundary. Without this
    /// the buyer inherited the `ChainBackend::settle_week` default ("not supported") and a real subscription
    /// could never advance a week: the on-chain weekly quota stayed frozen at whatever the seller happened to
    /// have booked. Fail-closed exactly like the other two real `settleWeek` paths -- the pre-read must
    /// succeed BEFORE any gas check or write, and the write is confirmed by a strict post-read of
    /// `weekIndex`. Gas uses the buyer's own read-only health check: a buyer never tops the TC up.
    async fn settle_week(&self, token_contract: &TokenContract) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        let pre = required_subscription_week_index(
            token_contract,
            "before settleWeek",
            self.chain
                .token_contract_subscription(&tc)
                .await
                .map_err(map_err)?,
        )?;
        self.require_tc_gas(&tc, TcGasOperation::SettleWeek).await?;
        self.chain.settle_week(&tc).await.map_err(map_err)?;
        let confirmation = ClaimConfirmationParams::canonical();
        for _ in 0..confirmation.max_reads {
            let post = self
                .chain
                .token_contract_subscription(&tc)
                .await
                .map_err(map_err)?;
            let active = if post.is_none() {
                self.chain
                    .account_active_code_hash(&tc, true)
                    .await
                    .map_err(map_err)?
                    .0
            } else {
                true
            };
            if settle_week_post_confirmed(token_contract, pre, post, active)? {
                return Ok(());
            }
            tokio::time::sleep(confirmation.poll_interval).await;
        }
        Err(ChainError::Chain(format!(
            "TC {}: settleWeek did not advance weekIndex past {pre}",
            display_token_contract(&tc)
        )))
    }

    async fn subscription_placements_since(
        &self,
        order_book: &str,
        buyer_note: &str,
        order_id_floor: u128,
        max_price_per_tick: u128,
        ticks: u128,
    ) -> Result<Vec<crate::market::InferenceSubscriptionPlacement>, ChainError> {
        let order_book = Address::parse(order_book).map_err(|error| {
            ChainError::Chain(format!(
                "subscription recovery has invalid InferenceOrderBook address {}: {error}",
                display_dexdo_address(order_book)
            ))
        })?;
        let buyer_note = Address::parse(buyer_note).map_err(|error| {
            ChainError::Chain(format!(
                "subscription recovery has invalid buyer note address {}: {error}",
                display_dexdo_address(buyer_note)
            ))
        })?;
        self.chain
            .inference_subscription_placements_since(
                &order_book,
                &buyer_note,
                order_id_floor,
                max_price_per_tick,
                ticks,
            )
            .await
            .map_err(map_err)
    }

    async fn buyer_order_facts_for_note(
        &self,
        order_book: &str,
        buyer_note: &str,
    ) -> Result<Vec<crate::market::BuyerOrderFact>, ChainError> {
        self.chain
            .buyer_order_facts_for_note(order_book, buyer_note)
            .await
    }

    async fn buyer_order_is_active_for_owner(
        &self,
        order_book: &str,
        order_id: u128,
        buyer_note: &str,
    ) -> Result<bool, ChainError> {
        let order_book = Address::parse(order_book).map_err(|error| {
            ChainError::Chain(format!(
                "buyer order recovery has invalid InferenceOrderBook address {order_book}: {error}"
            ))
        })?;
        self.chain
            .inference_buyer_order_is_active_for_owner(&order_book, order_id, buyer_note)
            .await
            .map_err(map_err)
    }

    async fn cancel_buyer_order(&self, order_id: u128) -> Result<(), ChainError> {
        self.chain
            .cancel_inference_order(&self.note, &self.keys, &self.model_hash, order_id)
            .await
            .map(|_| ())
            .map_err(map_err)
    }

    /// Learn the matched per-deal `TokenContract` from THIS note's owner-facing `InferenceFilledConfirmed`
    /// ext-out: derive the per-model book from `model_hash`, then read the note's own
    /// fill event for this book's BUY side. No shared-book index.
    async fn wait_matched_token_contract(
        &self,
        since_unix: i64,
        timeout: std::time::Duration,
    ) -> Result<Option<MatchedFill>, ChainError> {
        let ob = self
            .chain
            .inference_orderbook_address(&self.note, &self.model_hash, self.tick_size)
            .await
            .map_err(map_err)?;
        let pending = self.take_pending_fill()?;
        let mut cursor = pending
            .as_ref()
            .map(|pending| pending.cursor.clone())
            .unwrap_or_else(|| MatchWatchCursor::new(since_unix));
        let fill = self
            .chain
            .wait_inference_filled_tc(
                &self.note,
                &ob,
                since_unix,
                timeout,
                &mut cursor,
                pending
                    .as_ref()
                    .and_then(|pending| pending.expected.as_ref()),
            )
            .await
            .map_err(map_err)?;
        Ok(Some(fill))
    }

    async fn assert_model_only_resume_target(
        &self,
        token_contract: &TokenContract,
    ) -> Result<(), ChainError> {
        let tc = parse_tc(token_contract)?;
        let snapshot = self.orderbook_snapshot().await?;
        let state = self
            .chain
            .token_contract_deal_state(&tc)
            .await
            .map_err(map_err)?;
        let model_name = self
            .chain
            .token_contract_model_name(&tc)
            .await
            .map_err(map_err)?;
        let model_hash = self
            .chain
            .token_contract_model_hash(&tc)
            .await
            .map_err(map_err)?;
        let buyer_note = self
            .chain
            .token_contract_buyer_note(&tc)
            .await
            .map_err(map_err)?
            .map(|a| a.with_workchain());
        let buyer_pubkey = self
            .chain
            .token_contract_buyer_pubkey(&tc)
            .await
            .map_err(map_err)?;
        let active_order_book = snapshot.active().then_some(snapshot.order_book.as_str());
        let expected_buyer_pubkey = keypair_ed_pubkey(&self.keys).map_err(map_err)?;
        validate_model_only_resume_facts(
            token_contract,
            ModelOnlyResumeFacts {
                state,
                model_name: model_name.as_deref(),
                model_hash: model_hash.as_deref(),
                buyer_note: buyer_note.as_deref(),
                buyer_pubkey: buyer_pubkey.as_ref(),
                order_book: active_order_book,
            },
            &self.model_hash,
            &self.note.with_workchain(),
            &expected_buyer_pubkey,
            now_secs()?,
        )
    }

    async fn read_match(&self, token_contract: &TokenContract) -> Result<Match, ChainError> {
        let _ = token_contract;
        Err(wrong_role("read_match", "seller"))
    }

    async fn open_stream(
        &self,
        token_contract: &TokenContract,
        _enc_endpoint: Vec<u8>,
        _note: &dyn Note,
    ) -> Result<(), ChainError> {
        let _ = token_contract;
        Err(wrong_role("open_stream", "seller"))
    }

    async fn read_handover(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<Vec<u8>>, ChainError> {
        let tc = parse_tc(token_contract)?;
        self.chain.read_handover(&tc).await.map_err(map_err)
    }

    async fn stop(
        &self,
        token_contract: &TokenContract,
        _note: &dyn Note,
    ) -> Result<Settlement, ChainError> {
        let tc = parse_tc(token_contract)?;
        explicit_buyer_stop_with(&self.chain, &self.note, &self.keys, &tc, || {
            self.require_tc_gas(&tc, TcGasOperation::Stop(&self.note))
        })
        .await
    }

    async fn stop_if_heartbeat(
        &self,
        token_contract: &TokenContract,
        _note: &dyn Note,
        heartbeat: &crate::market::HeartbeatGuard,
    ) -> Result<Option<Settlement>, ChainError> {
        let tc = parse_tc(token_contract)?;
        if let Some(settlement) =
            observed_buyer_terminal_settlement(&self.chain, &self.note, &tc, false).await?
        {
            return Ok(Some(settlement));
        }
        self.require_tc_gas(&tc, TcGasOperation::Stop(&self.note))
            .await?;
        let mut heartbeat_unchanged = || heartbeat.unchanged();
        let submitted = match self
            .chain
            .stop_if_heartbeat(&self.note, &self.keys, &tc, &mut heartbeat_unchanged)
            .await
            .map_err(map_err)
        {
            Ok(submitted) => submitted,
            Err(error) => {
                let stop_submitted = matches!(
                    error,
                    ChainError::AmbiguousSubmit(_) | ChainError::MoneySubmitRejected(_)
                );
                match observed_buyer_terminal_settlement(
                    &self.chain,
                    &self.note,
                    &tc,
                    stop_submitted,
                )
                .await
                {
                    Ok(Some(settlement)) => return Ok(Some(settlement)),
                    Ok(None) => {}
                    Err(read_error) => tracing::warn!(
                        token_contract = %tc,
                        error = %read_error,
                        original_error = %error,
                        "automatic STOP terminal reconciliation read failed; preserving the original action error"
                    ),
                }
                return Err(error);
            }
        };
        let Some(submitted) = submitted else {
            return Ok(None);
        };
        let fact =
            submitted_buyer_stop_fact_on_chain(&self.chain, &self.note, &tc, &submitted).await;
        Ok(Some(if fact == BuyerStopTerminalFact::SubmittedStop {
            Settlement::AuthoritativeReceipt(Box::new(submitted.receipt))
        } else {
            buyer_stop_terminal_from_submitted_receipt(submitted.receipt, fact)
        }))
    }

    async fn dispute(
        &self,
        token_contract: &TokenContract,
        _note: &dyn Note,
    ) -> Result<Settlement, ChainError> {
        let tc = parse_tc(token_contract)?;
        self.require_tc_gas(&tc, TcGasOperation::Dispute(&self.note))
            .await?;
        let receipt = self
            .chain
            .stream_dispute(&self.note, &self.keys, &tc)
            .await
            .map_err(map_err)?;
        Ok(Settlement::AuthoritativeReceipt(Box::new(receipt)))
    }

    async fn release_dispute(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Settlement, ChainError> {
        let _ = token_contract;
        Err(wrong_role("release_dispute", "seller"))
    }

    async fn cleanup_unopened(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Settlement, ChainError> {
        let tc = parse_tc(token_contract)?;
        let state = tc_settle_state(&self.chain, &tc).await.map_err(map_err)?;
        self.require_tc_gas(&tc, TcGasOperation::CleanupUnopened(&self.note))
            .await?;
        self.chain
            .stream_cleanup(&self.note, &self.keys, &tc)
            .await
            .map_err(map_err)?;
        for _ in 0..crate::params::CLEANUP_UNOPENED_CONFIRM_MAX_READS {
            match self
                .chain
                .token_contract_deal_state(&tc)
                .await
                .map_err(map_err)?
            {
                None => {
                    return Ok(Settlement::SellerNoShow {
                        to_buyer_refund: state.deposit,
                        seller_bond_returned: state.seller_bond,
                    });
                }
                Some(st) if !st.funded => {
                    return Ok(Settlement::SellerNoShow {
                        to_buyer_refund: state.deposit,
                        seller_bond_returned: state.seller_bond,
                    });
                }
                Some(_) => {
                    tokio::time::sleep(crate::params::CLEANUP_UNOPENED_CONFIRM_POLL_INTERVAL).await
                }
            }
        }
        Err(ChainError::Chain(format!(
            "TC {}: cleanupUnopened did not clear funded state within the allotted time",
            display_token_contract(&tc)
        )))
    }

    async fn deal_state(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<DealChainState>, ChainError> {
        Ok(self
            .deal_snapshot(token_contract)
            .await?
            .map(|snapshot| snapshot.state))
    }

    /// The one reader that still answers about a deal that is GONE.

    /// Every terminal `stop()` branch ends in `_payOwedAndDie()`, so a closed deal is a destroyed
    /// account and `getState` -- which is what `deal_state` above is -- has nothing left to say. The
    /// deal's own ext-out receipts are immutable and outlive it, so a buyer asking "what happened to
    /// my deal" can be told what it settled for instead of that the address is not active. The
    /// seller and deal adapters already read exactly this; the buyer, the side that actually asks
    /// the question on `--resume`, was the one left on the trait default.
    async fn buyer_stop_settlement(
        &self,
        token_contract: &TokenContract,
    ) -> Result<Option<(u128, u128)>, ChainError> {
        let tc = parse_tc(token_contract)?;
        let receipts = self
            .chain
            .token_contract_settlement_receipts(&tc)
            .await
            .map_err(map_err)?;
        exact_buyer_stop_settlement(receipts)
    }

    async fn snapshot(&self, token_contract: &TokenContract) -> Option<StreamSnapshot> {
        real_tc_snapshot(&self.chain, token_contract).await
    }
}

#[cfg(test)]
mod cleanup_observer_tests {
    use super::*;

    #[tokio::test]
    async fn delayed_cleanup_visibility_accepts_absent_or_unfunded_after_present_read() {
        let decoded =
            |value: Value| DealChainState::decode_getter(&value).expect("exact test state");
        let terminals: [Option<DealChainState>; 2] = [
            None,
            Some(decoded(test_get_state(false, false, false, false, 0, 0, 0))),
        ];
        for terminal in terminals {
            let mut reads: std::array::IntoIter<Option<DealChainState>, 2> = [
                Some(decoded(test_get_state(true, false, false, false, 10, 0, 0))),
                terminal,
            ]
            .into_iter();
            let outcome = wait_cleanup_unopened_with(
                "test-tc",
                || std::future::ready(Ok(reads.next().expect("observer read"))),
                || std::future::ready(()),
            )
            .await;
            assert!(outcome.is_ok(), "terminal cleanup state must succeed");
        }
    }

    #[tokio::test]
    async fn bounded_still_funded_window_is_ambiguous_instead_of_success_or_hang() {
        let state =
            DealChainState::decode_getter(&test_get_state(true, false, false, false, 10, 0, 0))
                .expect("exact test state");
        let mut reads = std::iter::repeat_n(Some(state), 40);
        let outcome = wait_cleanup_unopened_with(
            "test-tc",
            || std::future::ready(Ok(reads.next().expect("observer read"))),
            || std::future::ready(()),
        )
        .await;
        let error = outcome.expect_err("40 funded reads must not report cleanup success");
        assert!(
            error.to_string().contains("bounded-ambiguous"),
            "observer must return the explicit bounded-ambiguous outcome: {error}"
        );
    }
}

#[cfg(test)]
mod note_tests {
    use super::*;
    use crate::note::verify;

    /// Offline (no chain/keys): the SDK `KeyPair` (ed25519) signature is verified by dexdo `verify`
    /// and the x25519 handover round-trips.
    #[test]
    fn real_note_sign_verifies_and_handover_roundtrips() {
        let note = RealNote::generate();
        let msg = b"stream-session-challenge";
        let sig = note.sign(msg);
        assert!(
            verify(&note.pubkey(), msg, &sig),
            "the SDK KeyPair ed25519 signature is verified by dexdo-verify"
        );

        let buyer = RealNote::generate();
        let ct = note.encrypt_to(&buyer.pubkey(), b"https://gw:443|fingerprint");
        assert_eq!(buyer.decrypt(&ct).unwrap(), b"https://gw:443|fingerprint");
    }
}

#[cfg(test)]
mod codecell_tests {
    use super::*;

    /// Offline (no network): extracting the code-cell from the embedded `.tvc` works -- `InferenceOrderBook`
    /// yields a non-empty base64-BOC (the `code` argument for deploying the book) and a stable 32-byte
    /// code-hash; `PrivateNote.tvc` also parses. Meaning a book deploy will not hit the chain codec.
    #[test]
    fn tvc_code_cell_extraction() {
        let ob_code = RealChainBackend::inference_orderbook_code_b64().expect("OB code b64");
        assert!(!ob_code.is_empty(), "OB code-cell base64 is non-empty");
        let ob_hash = code_hash(INFERENCE_ORDERBOOK_TVC).expect("OB code hash");
        assert_eq!(ob_hash.len(), 64, "code-hash -- 32 bytes in hex");
        let pn_hash = code_hash(PRIVATENOTE_TVC).expect("PN code hash");
        assert_eq!(pn_hash.len(), 64);
        println!("InferenceOrderBook code_hash = {ob_hash}");
        println!("PrivateNote        code_hash = {pn_hash}");
    }

    /// pure regression: stale binary pins fail loud with actionable text, while matching pins pass.
    #[test]
    fn doctor_code_hash_compare_flags_stale_binary() {
        let ok = code_hash_check(
            "TokenContract code hash",
            None,
            ROOTMODEL_PINNED_TC_CODE_HASH,
            Some(ROOTMODEL_PINNED_TC_CODE_HASH),
        );
        assert_eq!(ok.status, ChainDoctorStatus::Pass);

        let stale = code_hash_check(
            "TokenContract code hash",
            None,
            ROOTMODEL_PINNED_TC_CODE_HASH,
            Some("0000000000000000000000000000000000000000000000000000000000000001"),
        );
        assert_eq!(stale.status, ChainDoctorStatus::Fail);
        assert!(stale.message.contains("does not pin"), "{}", stale.message);
        // The needle moved with the message it holds. It used to be
        // `rebuild from dev HEAD` -- advice that cannot help, because the pin is a literal in
        // `GENERATION_PINS` and rebuilding the same source carries the same number over. Measured
        // on mainnet's 4.0.36 redeploy: a build from dev HEAD with the right artifacts was told it
        // was stale, and the rebuild changed nothing. Asserted as a PAIR so the wrong advice cannot
        // come back: the refusal must name the repin, and must not name the rebuild.
        // Two assertions and not one `&&`: a conjunction that fails cannot say which half broke,
        // and the sibling test asserting the same pair splits them for exactly that reason.
        assert!(
            stale.message.contains("built for this chain's generation"),
            "the refusal must name the action: {}",
            stale.message
        );
        assert!(
            !stale.message.contains("rebuild from dev HEAD"),
            "the refusal must not send the operator to rebuild, which carries the same pin over: {}",
            stale.message
        );
    }

    /// pure regression: manifest freshness is a fail-closed active-account check.
    #[test]
    fn doctor_manifest_active_check_fails_stale_manifest() {
        let addr =
            Address::parse("0:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
                .expect("addr");
        let fresh = active_check("market TokenContract state", &addr, true);
        assert_eq!(fresh.status, ChainDoctorStatus::Pass);
        let stale = active_check("market TokenContract state", &addr, false);
        assert_eq!(stale.status, ChainDoctorStatus::Fail);
        assert!(stale.message.contains("inactive"), "{}", stale.message);
    }

    /// regression: the deploy-send 404 tolerance is SPECIFIC to the BK `/v2/account` lookup (a
    /// funded-uninit deploy target), NOT a blanket "contains 404". A 404 from any other URL/cause, or
    /// any non-404 error, must classify as NOT-uninit so it propagates as a real error -- and so the
    /// self-dapp fallback can only ever flip routing for the funded-uninit deploy case.
    #[test]
    fn uninit_account_404_is_specific() {
        // The exact reqwest error `fetch_dapp_id` produces on a funded-uninit deploy target -> uninit.
        assert!(is_uninit_account_404(
            "HTTP status client error (404 Not Found) for url \
             (https://net-a.example/v2/account?account_id=6606&dapp_id=6606)"
        ));
        // A 404 from a DIFFERENT endpoint is NOT the uninit-account case -> must propagate.
        assert!(!is_uninit_account_404(
            "HTTP status client error (404 Not Found) for url (https://net-a.example/v2/messages)"
        ));
        // A non-404 error on `/v2/account` (transport/5xx) is NOT uninit -> must propagate.
        assert!(!is_uninit_account_404(
            "HTTP status server error (502 Bad Gateway) for url \
             (https://net-a.example/v2/account?account_id=x&dapp_id=x)"
        ));
        assert!(!is_uninit_account_404(
            "transport error: connection refused"
        ));
        assert!(!is_uninit_account_404(""));
    }

    /// (offline): the `RealNote` x25519 handover is derived from its ed25519 -- the seller **reconstructs
    /// the buyer's pubkey from on-chain `getBuyerPubkey` (ed25519)**, no separate x25519 channel is needed.
    /// This removes the per-role blocker: the seller encrypts the handover to the pubkey recovered from the chain.
    #[test]
    fn realnote_x25519_handover_derives_from_ed25519() {
        use crate::note::{verify, x25519_pub_from_ed25519_pub, NotePubkey};
        // F2: pin the SDK-seed INVARIANT -- `from_keypair` slices
        // `secret_hex()[..32]`, assuming it is the ed25519 seed. If the SDK changes the secret format,
        // the handover derivation from ed will become silently incorrect. So we check explicitly that
        // `SigningKey::from_bytes(seed).verifying_key() == public_hex()` BEFORE building the note --
        // the invariant must survive any refactor of the test.
        let keypair = KeyPair::generate();
        let seed_bytes =
            decode_hex(keypair.secret_hex().trim_start_matches("0x")).expect("secret hex");
        assert!(seed_bytes.len() >= 32, "SDK ed25519 secret >= 32 bytes");
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&seed_bytes[..32]);
        let sdk_pub =
            decode_hex(keypair.public_hex().trim_start_matches("0x")).expect("public hex");
        assert_eq!(
            ed25519_dalek::SigningKey::from_bytes(&seed)
                .verifying_key()
                .to_bytes()[..],
            sdk_pub[..],
            "SDK invariant: secret_hex()[..32] is the ed25519 seed (its verifying_key == public_hex())"
        );

        let note = RealNote::from_keypair(keypair).expect("real note from valid SDK keypair");
        let pk = note.pubkey();
        // The handover's x25519 == Montgomery(ed25519) -> reconstructible from on-chain ed25519.
        assert_eq!(
            x25519_pub_from_ed25519_pub(&pk.ed),
            Some(pk.x),
            "x25519 is derived from the note's ed25519"
        );
        // Round-trip through the pubkey RECONSTRUCTED from ed (the seller's path from getBuyerPubkey):
        let recon_x = x25519_pub_from_ed25519_pub(&pk.ed).unwrap();
        let seller = RealNote::generate();
        let ct = seller.encrypt_to(
            &NotePubkey {
                x: recon_x,
                ed: pk.ed,
            },
            b"endpoint|fp",
        );
        assert_eq!(
            note.decrypt(&ct).unwrap(),
            b"endpoint|fp",
            "round-trip through the x25519 reconstructed from ed25519"
        );
        // The challenge on the same ed25519 note key -- the signature verifies.
        let sig = note.sign(b"challenge");
        assert!(
            verify(&pk, b"challenge", &sig),
            "the note's ed25519 signature"
        );
    }

    /// Offline guard for step 2: the embedded `TokenContract.tvc` code-hash matches the
    /// `RootModel.TOKEN_CONTRACT_CODE_HASH` pin. Otherwise the TC deploy is useless -- RootModel rejects
    /// the deal registration (the derived address won't match `msg.sender`). Catches a desync between the
    /// embedded image and the RootModel deployed on the chain BEFORE any write.
    #[test]
    fn token_contract_code_hash_matches_rootmodel_pin() {
        let tc_hash = code_hash(TOKENCONTRACT_TVC).expect("TC code hash");
        println!("TokenContract code_hash = {tc_hash}");
        println!("RootModel pinned        = {ROOTMODEL_PINNED_TC_CODE_HASH}");
        assert_eq!(
            tc_hash, ROOTMODEL_PINNED_TC_CODE_HASH,
            "TokenContract.tvc code-hash must == RootModel.TOKEN_CONTRACT_CODE_HASH"
        );

        // RootModel.tvc code-hash == SuperRoot.ROOT_MODEL_CODE_HASH -- the hash SuperRoot's own
        // `_rootModelCode` carries, and therefore the code `deployRootModel` puts on chain. If this
        // tree's RootModel is not that one, every address derived from it here is wrong. (It used to
        // read "otherwise SuperRoot rejects registerRoot": there is no such entry any more -- SuperRoot
        // performs the deploy instead of verifying a self-deployed root's announcement.)
        let rm_hash = code_hash(ROOTMODEL_TVC).expect("RM code hash");
        println!("RootModel code_hash = {rm_hash}");
        println!("SuperRoot pinned    = {SUPERROOT_PINNED_RM_CODE_HASH}");
        assert_eq!(
            rm_hash, SUPERROOT_PINNED_RM_CODE_HASH,
            "RootModel.tvc code-hash must == SuperRoot.ROOT_MODEL_CODE_HASH"
        );
    }

    /// Regression for every generation pin `doctor` enforces.

    /// It replaces `private_note_code_hash_matches_deployed_pin`, which asserted
    /// `code_hash(PRIVATENOTE_TVC) == PRIVATENOTE_PINNED_CODE_HASH`. That was a FALSE GREEN: both sides
    /// move in the same vendoring commit, so it stayed green while the chain went to 4.0.33 and left
    /// both stale, and the CLI began refusing every newly minted note. The CLI deploys none of these
    /// contracts, so the vendored images are not evidence about the chain and no pin may be anchored
    /// to one.

    /// So the fixtures below stand in for what an account serves, are held separately from the
    /// constants under test, and are pushed through the real production check builders rather than
    /// compared to themselves. What that makes executable, offline, is the WIRING: every one of these
    /// checks reads its expectation from a pin, none of them hashes a vendored image, and a single
    /// disagreeing pin fails the whole report.

    /// What it deliberately does NOT claim is that the pins equal the chain. Nothing offline can
    /// establish that, and pretending otherwise is the same false green in a new costume: the
    /// fixtures here are the 4.0.33 generation this tree declares deployed, so they agree with the
    /// pins by construction. Only a live `dexdo doctor` against the chain settles whether the
    /// declared generation is the running one.

    /// The report-level assertions matter as much as the per-check ones: `chain_doctor_preflight`
    /// turns a single `Fail` into a `bail!` ahead of provision, seller, buyer, `note deploy` and
    /// `note withdraw`, so ONE pin left behind refuses even a valid current note before any note
    /// guard runs.
    #[test]
    fn doctor_compares_every_generation_pin_and_never_a_vendored_image() {
        // What each account serves comes from THE ROW UNDER TEST, and the loop runs every row.

        // These five values used to be hand-copied 64-hex literals of one generation. They stopped
        // being one chain's the moment the rollout staged: one chain went to 4.0.36 while the other
        // stayed on 4.0.35, so this test held one generation's row against another generation's fixture
        // and reported the disagreement as a stale build. The disagreement was real and it was
        // between two networks, which is not something this test is about.

        // Nothing is lost by reading them from the row, because the literals never carried an
        // independent fact -- the comment they replaced said so itself: "the fixtures here are the
        // generation this tree declares deployed, so they agree with the pins by construction".
        // They were the pins written down a third time, and a third copy is a third thing to
        // forget. What this test makes executable is the WIRING, and all of it survives: every check
        // still reads its expectation from a pin, none hashes a vendored image, one disagreeing pin
        // still fails the whole report, and an unreadable account still fails closed.

        // Whether a pin equals the CHAIN is settled live by `dexdo doctor`; whether it equals the
        // committed manifest is settled per manifest by
        // `crates/core/tests/generation_pins_match_the_deployed_manifest.rs`.

        // Running every row is the other half: the second generation's wiring was never exercised here at all.
        for pins in super::super::contracts_provision::GENERATION_PINS {
            let addr =
                |byte: &str| Address::parse(&format!("0:{}", byte.repeat(32))).expect("address");
            let (superroot, rootpn, rootoracle, book) =
                (addr("0c"), addr("10"), addr("15"), addr("bc"));
            let details = |code_hash: &str| json!({ "privateNoteCodeHash": code_hash });
            let report = |checks: Vec<_>| ChainDoctorReport {
                // The report names the chain the run is on; the row is keyed by generation now,
                // and a generation is not a chain.
                network: crate::params::current_network().to_string(),
                endpoint: "https://example.invalid".to_string(),
                manifest_generation: Some(pins.version.to_string()),
                chain_generation: Some(pins.version.to_string()),
                clock_skew_seconds: 0,
                versions: Vec::new(),
                checks,
            };
            // Every account check doctor runs, paired with what the live chain serves for it.
            let live_checks = || {
                vec![
                    superroot_generation_check(&superroot, pins.superroot, Some(pins.superroot)),
                    rootpn_generation_check(&rootpn, pins.rootpn, Some(pins.rootpn)),
                    rootoracle_generation_check(
                        &rootoracle,
                        pins.rootoracle,
                        Some(pins.rootoracle),
                    ),
                    inference_orderbook_generation_check(
                        &book,
                        pins.inference_orderbook
                            .expect("the row under test has a book pin"),
                        Some(
                            pins.inference_orderbook
                                .expect("the row under test has a book pin"),
                        ),
                    ),
                    private_note_pin_check(pins.private_note, &details(pins.private_note)),
                ]
            };

            // The live chain must satisfy all of them, or nothing can transact at all.
            for check in live_checks() {
                assert_eq!(
                    check.status,
                    ChainDoctorStatus::Pass,
                    "{} must accept the live chain: {}",
                    check.name,
                    check.message
                );
            }
            assert!(
                report(live_checks()).is_ok(),
                "doctor must pass against a live chain, else the preflight bails before every note guard"
            );

            // Any single pin left behind must fail the REPORT -- that is what aborts the preflight. Each
            // substitution below is a value the chain does NOT serve for that account.
            let elsewhere = "00000000000000000000000000000000000000000000000000000000000000ff";
            for index in 0..live_checks().len() {
                let mut checks = live_checks();
                checks[index] = match index {
                    0 => superroot_generation_check(&superroot, pins.superroot, Some(elsewhere)),
                    1 => rootpn_generation_check(&rootpn, pins.rootpn, Some(elsewhere)),
                    2 => rootoracle_generation_check(&rootoracle, pins.rootoracle, Some(elsewhere)),
                    3 => inference_orderbook_generation_check(
                        &book,
                        pins.inference_orderbook
                            .expect("the row under test has a book pin"),
                        Some(elsewhere),
                    ),
                    _ => private_note_pin_check(pins.private_note, &details(elsewhere)),
                };
                let name = checks[index].name.clone();
                let stale = report(checks);
                assert!(
                    !stale.is_ok(),
                    "{name} disagreeing with the chain must fail the doctor report"
                );
                assert!(
                    stale.fail_summary().contains("does not pin"),
                    "{name}: {}",
                    stale.fail_summary()
                );
            }

            // An unreadable or inactive account fails closed rather than silently passing.
            assert_eq!(
                superroot_generation_check(&superroot, pins.superroot, None).status,
                ChainDoctorStatus::Fail
            );
            assert_eq!(
                rootpn_generation_check(&rootpn, pins.rootpn, None).status,
                ChainDoctorStatus::Fail
            );
            assert_eq!(
                rootoracle_generation_check(&rootoracle, pins.rootoracle, None).status,
                ChainDoctorStatus::Fail
            );
            assert_eq!(
                inference_orderbook_generation_check(
                    &book,
                    pins.inference_orderbook
                        .expect("the row under test has a book pin"),
                    None,
                )
                .status,
                ChainDoctorStatus::Fail
            );
            assert_eq!(
                private_note_pin_check(pins.private_note, &json!({})).status,
                ChainDoctorStatus::Fail
            );

            // The same live value, through the guard that actually gates a seller note: a note minted by
            // the live RootPN is accepted, and anything else is refused with the re-mint instruction.
            let note = addr("ab");
            assert!(
                note_code_hash_current(pins.private_note, &note, Some(pins.private_note)).is_ok(),
                "a note minted by the live RootPN must be accepted"
            );
            let refused = note_code_hash_current(pins.private_note, &note, Some(elsewhere))
                .unwrap_err()
                .to_string();
            assert!(refused.contains("Re-mint"), "{refused}");
        }
    }

    /// the offline code_hash gate behind `assert_seller_note_current` (now also enforced
    /// on the seller-daemon offer-publish path via `RealSellerBackend::assert_note_current`). A note whose
    /// on-chain code_hash != the pinned current PrivateNote -- orphaned by a redeploy, e.g. the live `00028b50...`
    /// 4.0.8-era note probed for -- is rejected with an actionable "re-mint" message; the current pin passes.
    #[test]
    fn note_code_hash_current_rejects_stale_with_remint() {
        let note =
            Address::parse("0:988322d9cbffc133b491ef09885d3811ce03a54ef5ae8ac94019bddea4d3736e")
                .expect("parse note address");
        let err = note_code_hash_current(
            PRIVATENOTE_PINNED_CODE_HASH,
            &note,
            Some("00028b507121895f02de742cf6aa966af106e0e430f20a75b288f62aa068a8f6"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Re-mint"), "{err}");
        assert!(err.contains("code_hash"), "{err}");
        // A missing code_hash (uninit/none) is also rejected fail-closed.
        assert!(note_code_hash_current(PRIVATENOTE_PINNED_CODE_HASH, &note, None).is_err());
        // The current pinned hash passes.
        assert!(note_code_hash_current(
            PRIVATENOTE_PINNED_CODE_HASH,
            &note,
            Some(PRIVATENOTE_PINNED_CODE_HASH)
        )
        .is_ok());
    }

    /// the per-deal TC freshness gate behind `RealSellerBackend::assert_token_contract_fresh`.
    /// A fresh active-but-unfunded TC (all flags false, all amounts "0") is reusable -> `None`; a TC already used
    /// by a prior deal -- opened (the live 321 case) / funded / disputed / residual deposit/prepaid/frozen/finalized
    /// -- is rejected with the offending reason so the seller fails closed before `postSellOffer`.
    #[test]
    fn token_contract_used_reason_flags_used_states() {
        let decoded = |value: Value| DealChainState::decode_getter(&value).expect("exact state");
        let fresh = decoded(test_get_state(false, false, false, false, 0, 0, 0));
        assert_eq!(token_contract_used_reason(fresh), None);
        assert!(check_selected_token_contract_unused("0:fresh", Some(fresh)).is_ok());
        let unreadable = check_selected_token_contract_unused("0:missing", None)
            .expect_err("unreadable selected TC must fail closed");
        assert!(
            unreadable.contains("not readable by getState"),
            "{unreadable}"
        );
        // The live case: opened (+ funded + a held probe tick) -> used, reason names each.
        let opened = decoded(test_get_state(true, true, false, false, 0, 1_000, 0));
        let r = token_contract_used_reason(opened).expect("opened TC must be flagged used");
        assert!(r.contains("opened"), "{r}");
        assert!(r.contains("funded"), "{r}");
        assert!(r.contains("probeTick=1000"), "{r}");
        let selected = check_selected_token_contract_unused("0:used", Some(opened))
            .expect_err("used selected TC must fail closed");
        assert!(
            selected.contains("already used by chain state"),
            "{selected}"
        );
        assert!(selected.contains("funded"), "{selected}");
        // Residual deposit alone (a closed-but-not-destroyed deal) -> used.
        assert_eq!(
            token_contract_used_reason(decoded(test_get_state(
                false, false, false, false, 500, 0, 0
            )))
            .as_deref(),
            Some("deposit=500")
        );
        let mut malformed = test_get_state(false, false, false, false, 500, 0, 0);
        malformed["deposit"] = json!("0x1f4");
        assert!(check_selected_token_contract_unused(
            "0:residual",
            Some(decoded(test_get_state(
                false, false, false, false, 500, 0, 0
            )))
        )
        .expect_err("residual selected TC must fail closed")
        .contains("deposit=500"));
        assert!(
            DealChainState::decode_getter(&malformed).is_err(),
            "hex getter value must fail before selected-TC preflight"
        );
        // Disputed alone -> used.
        assert!(token_contract_used_reason(decoded(test_get_state(
            false, false, false, true, 0, 0, 0
        )))
        .unwrap()
        .contains("disputed"));

        let mut timestamp_only = fresh;
        timestamp_only.last_claim_time = 7;
        assert_eq!(
            token_contract_used_reason(timestamp_only).as_deref(),
            Some("lastClaimTime=7"),
            "a residual authoritative timestamp is evidence that the per-deal TC was used"
        );
    }

    #[test]
    fn issue_1948_immutable_history_rejects_a_redeployed_token_contract_before_new_money() {
        let event = |message_id: &str, event| TokenContractSettlementReceipt {
            message_id: message_id.to_string(),
            created_at: 1,
            cursor: format!("cursor-{message_id}"),
            event,
        };
        let deploy = || TokenContractSettlementEvent::ContractDeployed {
            token_contract: "0:tc".to_string(),
        };
        let destroy = || TokenContractSettlementEvent::ContractDestroyed {
            token_contract: "0:tc".to_string(),
        };

        let first_lifecycle = TokenContractSettlementReceipts {
            events: vec![event("current-deploy", deploy())],
        };
        check_token_contract_history_fresh_for_new_money("0:tc", &first_lifecycle, true)
            .expect("the first deployment is the one allowed lifecycle");
        assert!(
            check_token_contract_history_fresh_for_new_money("0:tc", &first_lifecycle, false)
                .expect_err("destroyed first lifecycle must make its nonce used")
                .contains("inactive but has immutable lifecycle history")
        );

        let redeployed = TokenContractSettlementReceipts {
            events: vec![
                event("old-deploy", deploy()),
                event("old-destroy", destroy()),
                event("current-deploy", deploy()),
            ],
        };
        let error = check_token_contract_history_fresh_for_new_money("0:tc", &redeployed, true)
            .expect_err("an address with a prior lifecycle must not receive new money");
        assert!(error.contains("seller nonce was reused"), "{error}");
        assert!(
            error.contains("before any new offer or buyer escrow"),
            "{error}"
        );

        let incomplete_old_history = TokenContractSettlementReceipts {
            events: vec![event("old-destroy", destroy())],
        };
        assert!(check_token_contract_history_fresh_for_new_money(
            "0:tc",
            &incomplete_old_history,
            false
        )
        .is_err());

        let deployment_index_lag = TokenContractSettlementReceipts {
            events: vec![
                event("old-deploy", deploy()),
                event("old-destroy", destroy()),
            ],
        };
        let error =
            check_token_contract_history_fresh_for_new_money("0:tc", &deployment_index_lag, true)
                .expect_err("active state must not outrun a missing current deployment boundary");
        assert!(
            error.contains("latest indexed lifecycle is already destroyed"),
            "{error}"
        );
    }

    /// resume regression: seller resume may skip `postSellOffer` for an openable funded
    /// pre-stream TC and for an active already-opened stream. Terminal, disputed, and underfunded states block.
    #[test]
    fn validate_seller_resume_state_rejects_used_stream_state() {
        let token_contract = "0:resume-state".to_string();
        let decoded = |value: Value| DealChainState::decode_getter(&value).expect("exact state");
        let pre_open = decoded(test_get_state(true, false, false, false, 10_000, 0, 0));
        assert!(validate_seller_resume_state(&token_contract, pre_open, 1000).is_ok());

        let reported_terminal = decoded(test_get_state(true, false, false, false, 0, 0, 0));
        for price_per_tick in [1, 2] {
            let r =
                validate_seller_resume_state(&token_contract, reported_terminal, price_per_tick)
                    .expect_err("terminal zero-deposit TC blocks resume")
                    .to_string();
            assert!(r.contains("deposit=0"), "{r}");
            assert!(
                r.contains(&format!("price_per_tick={price_per_tick}")),
                "{r}"
            );
            assert!(r.contains("cannot be opened"), "{r}");
        }

        let below_boundary = decoded(test_get_state(true, false, false, false, 1, 0, 0));
        assert!(
            validate_seller_resume_state(&token_contract, below_boundary, 2)
                .expect_err("deposit below price blocks resume")
                .to_string()
                .contains("deposit=1, price_per_tick=2")
        );
        assert!(validate_seller_resume_state(&token_contract, below_boundary, 1).is_ok());

        let opened = decoded(test_get_state(true, true, false, false, 0, 1_000, 0));
        assert!(validate_seller_resume_state(&token_contract, opened, 1000).is_ok());

        let stopped = decoded(test_get_state(true, false, true, false, 0, 0, 2_000));
        let r = validate_seller_resume_state(&token_contract, stopped, 1000)
            .expect_err("stopped state blocks resume")
            .to_string();
        assert!(r.contains("probeAccepted without opened"), "{r}");

        let disputed = decoded(test_get_state(true, true, false, true, 0, 1_000, 0));
        let r = validate_seller_resume_state(&token_contract, disputed, 1000)
            .expect_err("disputed state blocks resume")
            .to_string();
        assert!(r.contains("disputed"), "{r}");
    }

    #[test]
    fn outcome_confirmation_distinguishes_rested_matched_and_duplicate() {
        let rested = classify_seller_offer_outcome(
            SellerOfferEvents {
                placed_order_id: Some(835),
                ..Default::default()
            },
            false,
        )
        .expect("rested outcome");
        assert_eq!(rested, Some(SellOfferOutcome::Rested { order_id: 835 }));

        let matched = classify_seller_offer_outcome(SellerOfferEvents::default(), true)
            .expect("matched outcome");
        assert_eq!(matched, Some(SellOfferOutcome::Matched));

        let duplicate = classify_seller_offer_outcome(
            SellerOfferEvents {
                placement_value_returned: true,
                ..Default::default()
            },
            false,
        )
        .expect_err("returned placement value is a duplicate");
        assert_eq!(duplicate.to_string(), DUPLICATE_SELL_MESSAGE);
        assert!(!duplicate.to_string().contains("CHAIN_TRANSPORT"));
    }

    /// the duplicate-SELL verdict is a claim about the deal's offer latch, so it may only be
    /// made when `getOffer()` says the latch is set. Deriving it from the returned placement value
    /// alone is what let the client contradict its own book read ("nothing rests for this TC") with
    /// "this TokenContract already has a live resting SELL".
    #[test]
    fn duplicate_sell_is_only_claimed_when_get_offer_confirms_the_latch() {
        let tc =
            Address::parse("0:9aff5b8520caf32dbb91390134a946fc9c2896830d96b86cb0f1fbd2262dbe36")
                .expect("tc");

        let confirmed =
            duplicate_sell_from_offer_latch(&tc, Some(DealOfferLatch { offer_posted: true }));
        assert!(matches!(confirmed, ChainError::DuplicateSell(_)));
        assert_eq!(confirmed.to_string(), DUPLICATE_SELL_MESSAGE);

        let latch_clear = duplicate_sell_from_offer_latch(
            &tc,
            Some(DealOfferLatch {
                offer_posted: false,
            }),
        );
        assert!(
            !matches!(latch_clear, ChainError::DuplicateSell(_)),
            "an unset latch must not be reported as a live resting SELL: {latch_clear}"
        );
        let latch_clear = latch_clear.to_string();
        assert!(latch_clear.contains("offerPosted=false"), "{latch_clear}");
        assert!(
            !latch_clear.contains(DUPLICATE_SELL_MESSAGE),
            "{latch_clear}"
        );

        let unreadable = duplicate_sell_from_offer_latch(&tc, None);
        assert!(
            !matches!(unreadable, ChainError::DuplicateSell(_)),
            "an unreadable latch proves nothing about a live offer: {unreadable}"
        );
        assert!(unreadable.to_string().contains("unreadable"));
    }

    #[tokio::test]
    async fn transient_read_failure_retries_with_backoff() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let started = std::time::Instant::now();
        let outcome = retry_seller_read("test seller outcome", {
            let attempts = attempts.clone();
            move || {
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        Err(ChainError::Transport("timed out".to_string()))
                    } else {
                        Ok(Some(SellOfferOutcome::Rested { order_id: 7 }))
                    }
                }
            }
        })
        .await
        .expect("second read succeeds");
        assert_eq!(outcome, Some(SellOfferOutcome::Rested { order_id: 7 }));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(started.elapsed() >= SELLER_READ_BACKOFF[0]);
    }

    #[tokio::test]
    async fn empty_book_slow_read_does_not_report_duplicate_tc() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let result = retry_seller_read("empty order book", {
            let attempts = attempts.clone();
            move || {
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if attempt == 0 {
                        Err(ChainError::Transport("slow read timed out".to_string()))
                    } else {
                        Ok(SellerOfferEvents {
                            placed_order_id: Some(1),
                            ..Default::default()
                        })
                    }
                }
            }
        })
        .await
        .and_then(|events| classify_seller_offer_outcome(events, false));
        assert_eq!(
            result.unwrap(),
            Some(SellOfferOutcome::Rested { order_id: 1 })
        );
    }

    /// negative regression: a chain submit stall must not leave `dexdo seller` hanging forever or
    /// pretend a message hash exists. The operator gets exact TC/book context and the by-fact derivation state.
    #[test]
    fn seller_post_sell_offer_timeout_message_is_precise_and_hash_free() {
        let ob =
            Address::parse("0:6330b82c9d866f68e989d4f71c79e6f4757602c065933b7e63179b00acd9aa0e")
                .expect("ob");
        let note =
            Address::parse("0:c60ff3783e78ce3feba2236b35403639a2a434ba9f3c6c351813a87ab98c9331")
                .expect("note");
        let tc = "0:9aff5b8520caf32dbb91390134a946fc9c2896830d96b86cb0f1fbd2262dbe36";
        let msg = seller_post_sell_offer_timeout_message(
            &ob,
            tc,
            "0xe3cc0b0b5cdadfaee3d9b9adf50b489a09f2d7540cb9436ef15423fe27b91a09",
            1783558097,
            &note,
            std::time::Duration::from_secs(120),
            "RootModel expected TokenContract for (sellerPubkey, nonce) is 0:9aff5b8520caf32dbb91390134a946fc9c2896830d96b86cb0f1fbd2262dbe36 and offered token_contract is 0:9aff5b8520caf32dbb91390134a946fc9c2896830d96b86cb0f1fbd2262dbe36; match=true",
            "TokenContract 0:9aff5b8520caf32dbb91390134a946fc9c2896830d96b86cb0f1fbd2262dbe36 state evidence: Active/getState readable",
        );
        assert!(msg.contains("timed out after 120s"), "{msg}");
        assert!(
            msg.contains("no message_hash/tx_hash is available"),
            "{msg}"
        );
        assert!(msg.contains(tc), "{msg}");
        assert!(msg.contains("nonce=1783558097"), "{msg}");
        assert!(msg.contains("match=true"), "{msg}");
        assert!(msg.contains("Active/getState readable"), "{msg}");
        assert!(!msg.contains("seller offer did not rest"), "{msg}");
    }

    #[test]
    fn token_contract_abi_pins_buyer_bond_and_subscription_shape() {
        let abi: Value = serde_json::from_str(TOKENCONTRACT_ABI).expect("parse TokenContract ABI");
        let functions = abi["functions"]
            .as_array()
            .expect("TokenContract functions[]");
        let outputs = |name: &str| {
            functions
                .iter()
                .find(|function| function["name"] == name)
                .unwrap_or_else(|| panic!("TokenContract.{name} present"))["outputs"]
                .as_array()
                .unwrap_or_else(|| panic!("TokenContract.{name} outputs[]"))
                .iter()
                .map(|output| {
                    (
                        output["name"].as_str().unwrap_or(""),
                        output["type"].as_str().unwrap_or(""),
                    )
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(
            outputs("getBuyerBond"),
            vec![("bondHeld", "uint128"), ("bondRequired", "uint128"),]
        );
        assert_eq!(
            outputs("getSubscription"),
            vec![
                ("dealFlags", "uint8"),
                ("subWeeks", "uint8"),
                ("weekIndex", "uint8"),
                ("tokensPerWeek", "uint128"),
                ("fundedTokens", "uint128"),
                ("tokensPaid", "uint128"),
                ("periodStart", "uint64"),
                ("weekBaseTokens", "uint128"),
            ]
        );
    }

    /// the buyer/seller pre-write owner-key gate behind `assert_note_owner_matches`. A note
    /// whose on-chain `_ephemeralPubkey` equals the client's signing pubkey (case- and `0x`-insensitive -- the
    /// getter returns `0x...`, `public_hex()` has no prefix) passes; a rotated/orphaned note (different or absent
    /// `ephemeralPubkey`) is rejected fail-closed with an actionable re-mint message naming both keys and the
    /// pre-accept `ERR_INVALID_SENDER 101` cause -- instead of the opaque pre-accept revert + silent 300s
    /// `read_match` timeout. Pure/offline (no chain, no giver).
    #[test]
    fn note_owner_mismatch_reason_flags_rotated_note() {
        let note =
            Address::parse("0:988322d9cbffc133b491ef09885d3811ce03a54ef5ae8ac94019bddea4d3736e")
                .expect("parse note address");
        let signing = "10b129e8000000000000000000000000000000000000000000000000000006a9";
        // A healthy note: the match is case- and `0x`-insensitive (getter yields `0x...`, possibly upper-case).
        let onchain_match = "0x10B129E8000000000000000000000000000000000000000000000000000006A9";
        assert_eq!(
            note_owner_mismatch_reason("buyer place_buy", &note, Some(onchain_match), signing),
            None
        );
        // A rotated/wrong owner key -> rejected fail-closed, naming both keys + the pre-accept cause + remedy.
        let rotated = "0xdeadbeef00000000000000000000000000000000000000000000000000000000";
        let err = note_owner_mismatch_reason("buyer place_buy", &note, Some(rotated), signing)
            .expect("a rotated note must be flagged");
        assert!(err.contains("Re-mint"), "{err}");
        assert!(err.contains("ERR_INVALID_SENDER 101"), "{err}");
        assert!(err.contains("_ephemeralPubkey"), "{err}");
        assert!(err.contains(signing), "{err}");
        // An absent on-chain `ephemeralPubkey` (uninit/orphaned note) is rejected fail-closed too, by role.
        let none = note_owner_mismatch_reason("seller post_offer", &note, None, signing)
            .expect("an absent ephemeralPubkey must be flagged");
        assert!(none.contains("<none>"), "{none}");
        assert!(none.contains("seller post_offer"), "{none}");
    }

    /// Offline regression for ****, carried forward to contracts 4.0.36: the per-deal TC address is
    /// derived from its INIT-DATA (stateInit), NOT the RootModel `getTokenContractAddress` getter -- so
    /// `provision_market`'s idempotency check works on a fresh provision where the RootModel is still
    /// uninit (the getter would 404 and abort the whole provision). No network, no giver.

    /// **Property (a) had to change, because what it compared against no longer exists.** It used to
    /// assert the derived address was bit-for-bit `build_deploy(...).address` -- the address the
    /// EXTERNAL deploy this client sent would create. 4.0.36 refuses that deploy (the constructor
    /// requires `msg.sender` to be the canonical note), so there is no deploy message to compare
    /// with, and the constructor takes a sixth argument this client does not hold. Asserting against
    /// a message we must never send would have pinned a fiction.

    /// What replaces it is the property that actually matters and was never stated: the address is a
    /// function of the three statics and NOTHING else. Each static moves it, so a nonce really does
    /// separate two deals of the same seller; and deal TERMS cannot move it, which is why the
    /// constructor authenticates its sender instead of trusting the address to carry the terms.

    /// **(b)** is unchanged: it returns `Ok` against a RootModel address whose account does not exist
    /// on-chain, proving the getter (and any account query) is never called.
    #[tokio::test]
    async fn token_contract_deploy_address_is_init_data_derived_and_getter_free() {
        let manifest = crate::params::committed_manifest_for_tests();
        // `connect` is offline: it loads the manifest + builds client config -- no network call.
        let be = RealChainBackend::connect(manifest)
            .expect("offline connect (manifest load, no network)");
        let seller = KeyPair::generate();
        // (b) A RootModel address whose account does NOT exist on-chain -- the derivation must NOT query it.
        let never_deployed_rm =
            Address::parse("0:00000000000000000000000000000000000000000000000000000000deadbeef")
                .expect("rm addr");
        // NO seller-note binding here, and its absence is the assertion: `sellerNote` is a
        // CONSTRUCTOR argument, not a static, so it cannot enter the address. That is exactly why
        // the constructor has to authenticate its sender -- and the day someone adds the note to the
        // derivation, the signature stops matching this call and the compiler says so.
        let nonce = 68u64;
        let abi: Value = serde_json::from_str(TOKENCONTRACT_ABI).expect("parse TokenContract ABI");
        let constructor = abi["functions"]
            .as_array()
            .expect("TokenContract functions[]")
            .iter()
            .find(|f| f["name"] == "constructor")
            .expect("TokenContract constructor present");
        let inputs: Vec<(&str, &str)> = constructor["inputs"]
            .as_array()
            .expect("constructor inputs[]")
            .iter()
            .map(|i| {
                (
                    i["name"].as_str().unwrap_or(""),
                    i["type"].as_str().unwrap_or(""),
                )
            })
            .collect();
        // The 4.0.36 shape. `depositIdentifierHash` is the sixth argument and the reason this client
        // no longer encodes the constructor at all: the note passes its OWN deposit hash, which is
        // what makes the sender check mean anything, and a client-supplied one would let the caller
        // name the note the deal believes in. So this pin's job has changed -- it no longer guards a
        // message we build, it catches the ABI moving under the assumption that the NOTE builds it.
        assert_eq!(
            inputs,
            vec![
                ("modelName", "string"),
                ("modelHash", "uint256"),
                ("pricePerTick", "uint128"),
                ("maxTicks", "uint128"),
                ("sellerNote", "address"),
                ("depositIdentifierHash", "uint256"),
            ],
            "4.0.36 TokenContract constructor is 6-arg; the note supplies depositIdentifierHash"
        );

        // (b) getter-free / 404-proof: succeeds against a never-deployed RootModel (no account query).
        let derived = be
            .token_contract_deploy_address(&seller, &never_deployed_rm, nonce)
            .await
            .expect("Ok -- INIT-DATA derivation needs no RootModel account, no network, cannot 404");

        // Deterministic: the same three statics give the same address every time. A provision that
        // re-derives on a retry has to land on the account it landed on before, or the idempotent
        // skip would deploy a second deal beside the first.
        assert_eq!(
            derived.with_workchain(),
            be.token_contract_deploy_address(&seller, &never_deployed_rm, nonce)
                .await
                .expect("re-derive")
                .with_workchain(),
        );

        // (a) Each static moves the address, and all three are checked, because a static that
        // silently did NOT enter the derivation is the failure that puts two deals at one account.
        let other_nonce = be
            .token_contract_deploy_address(&seller, &never_deployed_rm, nonce + 1)
            .await
            .expect("other nonce");
        assert_ne!(
            derived.with_workchain(),
            other_nonce.with_workchain(),
            "nonce must separate two deals of the same seller under the same RootModel",
        );

        let other_rm =
            Address::parse("0:00000000000000000000000000000000000000000000000000000000feedface")
                .expect("other rm addr");
        assert_ne!(
            derived.with_workchain(),
            be.token_contract_deploy_address(&seller, &other_rm, nonce)
                .await
                .expect("other rm")
                .with_workchain(),
            "the RootModel static must enter the address -- it moved in 4.0.36 and took every deal \
             address with it",
        );

        let other_seller = KeyPair::generate();
        assert_ne!(
            derived.with_workchain(),
            be.token_contract_deploy_address(&other_seller, &never_deployed_rm, nonce)
                .await
                .expect("other seller")
                .with_workchain(),
            "two sellers must never derive one deal account",
        );
    }

    /// Offline selector-agreement guard. The seller posts its deal in ONE call:
    /// `PrivateNote.postSellOffer(flags, nonce, ttl)`. The note derives the canonical per-deal
    /// `TokenContract` locally and hands it the baked `InferenceOrderBook` hash via
    /// `TokenContract.postFromNote`; the TC posts the resting ask itself via
    /// `InferenceOrderBook.placeSellOffer(...)` (`msg.sender == TC`, so the book proves canonical-TC
    /// ownership without a caller-supplied `tokenContract`). No RootPN round-trip.

    /// `ttl` is the offer's mandatory lifetime: an ask commits no collateral at post time, so it
    /// must auto-expire. This guard pins the selector -- name + ordered input types, which is what the TVM
    /// function ID is derived from -- so the Rust client's `post_sell_offer` submit cannot silently drift from
    /// the deployed ABI, and asserts the superseded `confirmDeal` is gone.
    #[test]
    fn post_sell_offer_abi_selector_is_flags_nonce_ttl() {
        let abi: Value = serde_json::from_str(PRIVATENOTE_ABI).expect("parse PrivateNote ABI");
        let funcs = abi["functions"].as_array().expect("functions[]");
        let func = funcs
            .iter()
            .find(|f| f["name"] == "postSellOffer")
            .expect("postSellOffer present in the PrivateNote ABI");
        let inputs: Vec<(&str, &str)> = func["inputs"]
            .as_array()
            .expect("inputs[]")
            .iter()
            .map(|i| {
                (
                    i["name"].as_str().unwrap_or(""),
                    i["type"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            inputs,
            vec![("flags", "uint8"), ("nonce", "uint64"), ("ttl", "uint64")],
            "PrivateNote.postSellOffer takes (flags, nonce, ttl); the TC posts the offer itself"
        );
        assert!(
            funcs.iter().all(|f| f["name"] != "confirmDeal"),
            "confirmDeal must be gone from the 4.0.25 PrivateNote ABI (superseded by postSellOffer + TC.postFromNote)"
        );
    }

    #[test]
    fn post_sell_offer_client_emits_only_the_single_note_call() {
        let source = include_str!("client.rs");
        let start = source
            .find("pub async fn post_sell_offer(")
            .expect("post_sell_offer client helper present");
        let body = &source[start
            ..source[start..]
                .find("/// The buyer (note) places a limit buy")
                .map(|offset| start + offset)
                .expect("post_sell_offer helper boundary present")];

        assert_eq!(
            body.matches("self.submit(").count(),
            1,
            "one external submit"
        );
        assert!(
            body.contains("self.submit(\n            note,"),
            "target is the seller note"
        );
        assert!(
            body.contains("\"postSellOffer\""),
            "target method is postSellOffer"
        );
        assert!(
            body.contains("\"flags\": flags"),
            "flags argument is emitted"
        );
        assert!(
            body.contains("\"nonce\": nonce.to_string()"),
            "nonce argument is emitted"
        );
        assert!(
            body.contains("\"ttl\": ttl.to_string()"),
            "ttl argument is emitted in seconds"
        );
        for obsolete in [
            "\"modelHash\"",
            "\"pricePerTick\"",
            "\"maxTicks\"",
            "\"tokenContract\"",
            "confirmDeal",
            "placeSellOffer",
            "postFromNote",
        ] {
            assert!(
                !body.contains(obsolete),
                "seller client must not emit obsolete submission field or handshake: {obsolete}"
            );
        }
    }

    /// offline selector guard: the live 4.0.14 client path depends on the note-level
    /// `streamCleanup(address)` wrapper and `TokenContract.getState().fundedTime` timer field.
    #[test]
    fn never_opened_cleanup_abi_surface_is_present() {
        let note_abi: Value = serde_json::from_str(PRIVATENOTE_ABI).expect("parse PrivateNote ABI");
        let cleanup = note_abi["functions"]
            .as_array()
            .expect("PrivateNote functions[]")
            .iter()
            .find(|f| f["name"] == "streamCleanup")
            .expect("PrivateNote.streamCleanup present");
        let inputs: Vec<(&str, &str)> = cleanup["inputs"]
            .as_array()
            .expect("streamCleanup inputs[]")
            .iter()
            .map(|i| {
                (
                    i["name"].as_str().unwrap_or(""),
                    i["type"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            inputs,
            vec![("tokenContract", "address")],
            "PrivateNote.streamCleanup selector must stay tokenContract-only"
        );

        let tc_abi: Value =
            serde_json::from_str(TOKENCONTRACT_ABI).expect("parse TokenContract ABI");
        let cleanup = tc_abi["functions"]
            .as_array()
            .expect("TokenContract functions[]")
            .iter()
            .find(|f| f["name"] == "cleanupUnopened")
            .expect("TokenContract.cleanupUnopened present");
        assert!(
            cleanup["inputs"]
                .as_array()
                .expect("cleanupUnopened inputs[]")
                .is_empty(),
            "cleanupUnopened must have no caller-chosen payout argument"
        );
        let state = tc_abi["functions"]
            .as_array()
            .expect("TokenContract functions[]")
            .iter()
            .find(|f| f["name"] == "getState")
            .expect("TokenContract.getState present");
        let outputs: Vec<(&str, &str)> = state["outputs"]
            .as_array()
            .expect("getState outputs[]")
            .iter()
            .map(|o| {
                (
                    o["name"].as_str().unwrap_or(""),
                    o["type"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert!(
            outputs.contains(&("fundedTime", "uint64")),
            "getState must expose fundedTime for the MATCH_OPEN_TIMEOUT preflight"
        );
    }

    /// review regression: a model-only buyer chooses ticks/price after seeing the book. The real backend must
    /// re-run the escrow invariant on that final tuple immediately before the chain write.
    #[test]
    fn model_only_buy_revalidates_chosen_escrow_before_submit() {
        let source = include_str!("backends.rs");
        let model_only = source
            .find("async fn place_buy_by_model")
            .expect("model-only buy implementation present");
        let body = &source[model_only..];
        let check = body
            .find("check_buy_deposit_headroom(escrow, ticks, max_price_per_tick)")
            .expect("final chosen escrow is checked");
        let submit = body
            .find(".place_inference_buy(")
            .expect("model-only buy submits placeInferenceBuy");
        assert!(
            check < submit,
            "final chosen escrow/headroom must be validated before placeInferenceBuy"
        );
    }

    #[test]
    fn buyer_withdrawn_preflight_precedes_every_place_inference_buy_write() {
        let source = include_str!("backends.rs");
        let buyer_impl = source
            .find("impl ChainBackend for RealBuyerBackend")
            .expect("real buyer implementation present");
        let buyer = &source[buyer_impl..];

        for (method, submit) in [
            ("async fn place_buy(", ".place_inference_buy("),
            ("async fn place_buy_by_model(", ".place_inference_buy("),
            (
                "async fn place_buy_by_model_with_submit_identity(",
                ".place_inference_buy_with_submit_identity(",
            ),
        ] {
            let start = buyer.find(method).expect("buyer submit method present");
            let body = &buyer[start..];
            let guard = body
                .find(".assert_note_can_place_inference_buy(&self.note)")
                .expect("buyer withdrawn-state preflight present");
            let write = body.find(submit).expect("buyer money write present");
            assert!(
                guard < write,
                "{method} must reject a withdrawn note before {submit}"
            );
        }
    }

    #[test]
    fn model_buy_preflight_selection_once_performs_one_underlying_preflight() {
        let source = include_str!("backends.rs");
        let start = source
            .find("async fn model_buy_preflight_selection_once")
            .expect("model preflight seam present");
        let body = &source[start..];
        let end = body
            .find("async fn assert_expected_buy_target")
            .expect("next backend method present");
        let body = &body[..end];

        assert_eq!(body.matches("self.orderbook_snapshot().await").count(), 1);
        assert_eq!(body.matches(".submit_safe_model_buy_ask(").count(), 1);
        assert!(
            !body.contains("for ") && !body.contains("while "),
            "the one-shot backend seam must not contain an inner retry loop"
        );
    }

    #[test]
    fn ordinary_buyer_is_aon_fok_and_wait_for_seller_removes_only_fok() {
        assert_eq!(
            buyer_order_flags(false),
            crate::market::flags::AON | crate::market::flags::FOK
        );
        assert_eq!(buyer_order_flags(true), crate::market::flags::AON);
    }

    /// review regression: after duplicate-TC coalescing chooses one representative ask, the real buyer must
    /// read that TC's state and fail closed on funded/opened/disputed/residual states before moving escrow.
    #[test]
    fn buyer_checks_selected_tc_state_before_submit() {
        let source = include_str!("backends.rs");
        let buyer_impl = source
            .find("impl ChainBackend for RealBuyerBackend")
            .expect("real buyer impl present");
        let buyer = &source[buyer_impl..];

        let explicit = buyer
            .find("async fn place_buy(")
            .expect("explicit TC buy implementation present");
        let explicit_body = &buyer[explicit..];
        let explicit_guard = explicit_body
            .find("assert_selected_tc_unused")
            .expect("explicit TC buy checks selected TC state");
        let explicit_submit = explicit_body
            .find(".place_inference_buy(")
            .expect("explicit TC buy submits placeInferenceBuy");
        assert!(
            explicit_guard < explicit_submit,
            "explicit TC buy must check selected TC state before placeInferenceBuy"
        );

        let model_only = buyer
            .find("async fn place_buy_by_model")
            .expect("model-only buy implementation present");
        let model_body = &buyer[model_only..];
        let selected = model_body
            .find("model_buy_preflight_selection_once")
            .expect("model-only buy records a submit-safe selected representative ask");
        let model_guard = model_body
            .find("assert_selected_tc_unused")
            .expect("model-only buy checks selected TC state");
        let model_submit = model_body
            .find(".place_inference_buy(")
            .expect("model-only buy submits placeInferenceBuy");
        assert!(
            selected < model_guard && model_guard < model_submit,
            "model-only buy must check the selected representative TC state before placeInferenceBuy"
        );
    }

    /// review regression: seller offers must be bound to the deployed TC's `getDeal` terms, not interactive
    /// or stale CLI defaults, so advertised IOB terms cannot diverge from settlement config.
    #[test]
    fn real_seller_post_offer_uses_onchain_deal_terms() {
        let source = include_str!("backends.rs");
        let seller_impl = source
            .find("impl ChainBackend for RealSellerBackend")
            .expect("real seller impl present");
        let seller = &source[seller_impl..];
        let post_offer = seller
            .find("async fn post_offer(&self, offer: SellOffer")
            .expect("real seller post_offer present");
        let body = &seller[post_offer..];
        let withdrawn = body
            .find("assert_note_can_post_sell_offer")
            .expect("post_offer checks PrivateNote hasWithdrawn");
        let terms = body
            .find("sell_offer_terms(&offer.token_contract)")
            .expect("post_offer reads on-chain deal terms");
        let submit = body
            .find(".post_sell_offer")
            .expect("post_offer submits to the chain");
        let reconciled = body
            .find("reconcile_pending_offer(&tc, &ob)")
            .expect("pending SELL is reconciled before another write");
        assert!(
            reconciled < submit,
            "reconcile a pending SELL before submitting another"
        );
        assert!(
            withdrawn < submit,
            "PrivateNote.hasWithdrawn must be checked before postSellOffer"
        );
        assert!(
            terms < submit,
            "TokenContract.getDeal terms must be read before postSellOffer"
        );
        assert!(
            body.contains("seller offer terms are bound to TokenContract.getDeal"),
            "drifted CLI terms must be visibly ignored"
        );
    }

    #[test]
    fn real_seller_backends_forward_sell_offer_flags() {
        let source = include_str!("backends.rs");
        let deal_start = source
            .find("impl ChainBackend for RealDealBackend")
            .expect("real deal impl present");
        let seller_start = source
            .find("impl ChainBackend for RealSellerBackend")
            .expect("real seller impl present");
        let buyer_start = source
            .find("impl ChainBackend for RealBuyerBackend")
            .expect("real buyer impl present");

        for (label, backend) in [
            ("RealDealBackend", &source[deal_start..seller_start]),
            ("RealSellerBackend", &source[seller_start..buyer_start]),
        ] {
            let post = backend
                .find("async fn post_offer(&self, offer: SellOffer")
                .unwrap_or_else(|| panic!("{label} post_offer present"));
            let post = &backend[post..];
            let end = post[1..]
                .find("\n    async fn ")
                .map(|offset| offset + 1)
                .unwrap_or(post.len());
            let post = &post[..end];
            assert!(
                post.contains(".post_sell_offer"),
                "{label} must call the real PrivateNote post path"
            );
            assert!(
                post.contains("offer.flags,"),
                "{label} must pass the exact SellOffer flags argument to post_sell_offer"
            );
        }
    }

    /// live regression: the gateway-owned seller watcher calls `read_handover` while provisioning
    /// or restoring a match. Real seller backends must read the TC handover instead of failing as the buyer role.
    #[test]
    fn real_seller_backend_allows_handover_read_for_watcher_resume() {
        let source = include_str!("backends.rs");
        let seller_impl = source
            .find("impl ChainBackend for RealSellerBackend")
            .expect("real seller impl present");
        let seller = &source[seller_impl..];
        let read_handover = seller
            .find("async fn read_handover(")
            .expect("real seller read_handover present");
        let claim_tokens = seller[read_handover..]
            .find("async fn claim_tokens(")
            .map(|offset| read_handover + offset)
            .expect("next real seller method present");
        let body = &seller[read_handover..claim_tokens];

        assert!(
            body.contains("self.chain.read_handover(&tc).await.map_err(map_err)"),
            "real seller watcher must read existing TC handover for idempotent provisioning"
        );
        assert!(
            !body.contains("wrong_role(\"read_handover\""),
            "real seller read_handover must not fail as a buyer-only action"
        );
    }

    #[test]
    fn real_seller_backend_exposes_deal_state_for_policy_watcher() {
        let source = include_str!("backends.rs");
        let seller_impl = source
            .find("impl ChainBackend for RealSellerBackend")
            .expect("real seller impl present");
        let seller = &source[seller_impl..];
        let deal_state = seller
            .find("async fn deal_state(")
            .expect("real seller deal_state present");
        let snapshot = seller[deal_state..]
            .find("async fn snapshot(")
            .map(|offset| deal_state + offset)
            .expect("next real seller method present");
        let body = &seller[deal_state..snapshot];

        assert!(
            body.contains(".deal_snapshot(token_contract)"),
            "real seller policy watcher must project state from the coherent strict snapshot"
        );
    }

    /// the buyer adapter must answer for a deal that no longer exists.

    /// `buyer_stop_settlement` has a trait default that returns `Ok(None)` -- "no receipt" -- and a
    /// buyer left on it cannot tell a settled, self-destructed deal from a wrong address, which is
    /// the whole distinction `--resume` has to make. The default is silent, so nothing else fails
    /// when the override is missing: the refusal simply stops naming what happened. Pinned as source
    /// shape because the reader itself is a network call.
    #[test]
    fn real_buyer_adapter_reads_terminal_receipts_rather_than_the_silent_trait_default() {
        let source = include_str!("backends.rs");
        let buyer_start = source
            .find("impl ChainBackend for RealBuyerBackend")
            .expect("real buyer implementation");
        let buyer = &source[buyer_start..];
        let settlement = buyer
            .find("async fn buyer_stop_settlement(")
            .expect("the real buyer adapter must not be left on the Ok(None) trait default");
        let body = &buyer[settlement..];
        let receipts = body
            .find(".token_contract_settlement_receipts(")
            .expect("terminal facts come from the deal's immutable ext-out receipts");
        let exact = body
            .find("exact_buyer_stop_settlement(")
            .expect("only an exact buyer-owned StreamStopped counts as a buyer STOP receipt");
        assert!(
            receipts < exact,
            "the receipts are read before they are reduced to one buyer-owned settlement"
        );
    }

    #[test]
    fn real_open_paths_post_validated_seller_bond_before_open() {
        let source = include_str!("backends.rs");
        let deal_start = source
            .find("impl ChainBackend for RealDealBackend")
            .expect("real deal adapter");
        let seller_struct = source
            .find("pub struct RealSellerBackend")
            .expect("real seller adapter");
        let seller_start = source
            .find("impl ChainBackend for RealSellerBackend")
            .expect("real seller implementation");
        let buyer_struct = source
            .find("pub struct RealBuyerBackend")
            .expect("real buyer adapter");

        for (label, implementation) in [
            ("RealDealBackend", &source[deal_start..seller_struct]),
            ("RealSellerBackend", &source[seller_start..buyer_struct]),
        ] {
            let open = implementation
                .find("async fn open_stream(")
                .expect("open_stream implementation");
            let body = &implementation[open..];
            let bond = body
                .find("post_seller_bond_and_wait(")
                .expect("validated seller bond path");
            let submit = body
                .find(".open_stream(")
                .expect("TokenContract open submit");
            assert!(
                bond < submit,
                "{label} must post the validated exact 2P seller bond before open"
            );
        }
        let obsolete_field = ["probe", "shell"].join("_");
        let obsolete_flag = ["--probe", "shell"].join("-");
        assert!(!source.contains(&obsolete_field));
        assert!(!source.contains(&obsolete_flag));
    }

    #[test]
    fn real_stop_paths_never_substitute_local_projection_for_action_receipt() {
        let source = include_str!("backends.rs");
        let shared_start = source
            .find("async fn explicit_buyer_stop_with<")
            .expect("shared explicit STOP implementation");
        let shared_end = source[shared_start..]
            .find("impl RealChainBackend {")
            .map(|offset| shared_start + offset)
            .expect("end of shared explicit STOP implementation");
        let shared = &source[shared_start..shared_end];
        let gas = shared
            .find("before_submit().await?")
            .expect("caller-specific gas preflight");
        let submit = shared
            .find(".stream_stop(buyer_note, buyer_keys, tc)")
            .expect("one-shot explicit STOP submit");
        let receipt = shared
            .find("Settlement::AuthoritativeReceipt")
            .expect("authoritative STOP receipt");
        assert_eq!(shared.matches(".stream_stop(").count(), 1);
        assert!(
            gas < submit && submit < receipt,
            "shared explicit STOP must complete gas preflight before its only receipt-confirming POST"
        );
        assert!(!shared.contains("settle_stop("));
        assert!(!shared.contains("reconcile_explicit_stop("));

        let deal_start = source
            .find("impl ChainBackend for RealDealBackend")
            .expect("real deal adapter");
        let seller_struct = source
            .find("pub struct RealSellerBackend")
            .expect("real seller adapter");
        let buyer_start = source
            .find("impl ChainBackend for RealBuyerBackend")
            .expect("real buyer implementation");

        for (label, implementation) in [
            ("RealDealBackend", &source[deal_start..seller_struct]),
            ("RealBuyerBackend", &source[buyer_start..]),
        ] {
            let stop = implementation
                .find("async fn stop(")
                .expect("stop implementation");
            let body = &implementation[stop..];
            let dispute = body
                .find("async fn dispute(")
                .expect("method after stop implementation");
            let body = &body[..dispute];
            assert_eq!(
                body.matches("explicit_buyer_stop_with(").count(),
                1,
                "{label} must route through the shared explicit STOP transaction"
            );
            assert!(!body.contains("settle_stop("), "{label} projected STOP");
            assert!(
                body.contains(if label == "RealDealBackend" {
                    "|| async { Ok(()) }"
                } else {
                    "self.require_tc_gas(&tc, TcGasOperation::Stop(&self.note))"
                }),
                "{label} must supply its existing gas preflight to the shared transaction"
            );
            assert!(!body.contains(".stream_stop("));
        }
    }

    /// THE CLIENT MUST ACCEPT THE NOTE ADDRESS IT ITSELF WROTE DOWN.

    /// `--note-addr` is typed by an operator, who copies it out of their own `pn_pool.json`. That
    /// file is written by `note deploy` in the canonical `<dapp_id>::<account_id>` form. The SDK
    /// parser reads the dapp id as a workchain and refuses it, so the seller and the buyer both
    /// rejected the address of a note this very client had just minted:

    /// --note-addr 0000...0004::f44cda9a...c89da7: unsupported address workchain

    /// From the operator's chair that reads as "my note is not supported" -- about a note they paid
    /// 350 SHELL to mint. `address.rs` already carries the rule: `parse_chain_address` takes both
    /// forms and is for "wherever an address arrives from a person or a file".

    /// Found by the live campaign, pipeline 7264, on the first oborot that got a canonical
    /// pool this far. Held here rather than live because reaching `from_provisioned` costs a chain
    /// connection and a set of notes.
    #[test]
    fn a_provisioned_backend_takes_the_note_address_an_operator_copies_from_their_pool() {
        let source = include_str!("backends.rs");
        // Split so the needle does not match the line that carries it.
        let needle = concat!("Address::parse(", "note_addr)");
        let offenders: Vec<&str> = source
            .lines()
            .filter(|line| line.contains(needle))
            .collect();
        assert!(
            offenders.is_empty(),
            "the seller/buyer backend parses an operator's --note-addr with the SDK parser, which \
             refuses the canonical form `note deploy` writes. The operator is told the address of \
             their own freshly minted note is unsupported:\n{}\n\n\
             Use `crate::address::parse_chain_address(..).into_chain()`, which takes both forms.",
            offenders.join("\n")
        );

        // And the rule it restores, stated as behaviour rather than as a grep: the canonical form
        // resolves to the same account the legacy form names.
        let account = "f44cda9ae9a9ab6097a3dd004dba9e0d949e656ea26ffae90acb30faeac89da7";
        let dapp = "0000000000000000000000000000000000000000000000000000000000000004";
        let canonical = crate::address::parse_chain_address(&format!("{dapp}::{account}"))
            .expect("the canonical form a pool file carries must parse")
            .into_chain();
        let legacy = crate::address::parse_chain_address(&format!("0:{account}"))
            .expect("the legacy form must still parse")
            .into_chain();
        assert_eq!(
            canonical.with_workchain(),
            legacy.with_workchain(),
            "the two spellings name the same note and must resolve to the same account"
        );
    }

    #[test]
    fn automatic_policy_stop_uses_final_guard_while_explicit_stop_stays_unconditional() {
        let source = include_str!("backends.rs");
        let deal_start = source
            .find("impl ChainBackend for RealDealBackend")
            .expect("real deal adapter");
        let seller_struct = source
            .find("pub struct RealSellerBackend")
            .expect("real seller adapter");
        let buyer_start = source
            .find("impl ChainBackend for RealBuyerBackend")
            .expect("real buyer implementation");

        for (label, implementation) in [
            ("RealDealBackend", &source[deal_start..seller_struct]),
            ("RealBuyerBackend", &source[buyer_start..]),
        ] {
            let explicit_start = implementation
                .find("async fn stop(")
                .expect("explicit STOP implementation");
            let guarded_start = implementation[explicit_start..]
                .find("async fn stop_if_heartbeat(")
                .map(|offset| explicit_start + offset)
                .expect("automatic policy STOP implementation");
            let dispute_start = implementation[guarded_start..]
                .find("async fn dispute(")
                .map(|offset| guarded_start + offset)
                .expect("method after guarded STOP");
            let explicit = &implementation[explicit_start..guarded_start];
            let guarded = &implementation[guarded_start..dispute_start];

            assert_eq!(
                explicit.matches("explicit_buyer_stop_with(").count(),
                1,
                "{label} explicit STOP must enter the shared unconditional transaction"
            );
            assert!(
                !explicit.contains("stop_if_heartbeat("),
                "{label} explicit operator/user STOP must not be heartbeat-vetoed"
            );

            if label == "RealBuyerBackend" {
                assert!(guarded.contains("self.require_tc_gas("));
            }
            let heartbeat = guarded
                .find("let mut heartbeat_unchanged = || heartbeat.unchanged();")
                .expect("guard snapshot comparison callback");
            let submit = guarded
                .find(".stop_if_heartbeat(")
                .expect("final guarded money submit seam");
            let receipt = guarded
                .find("Settlement::AuthoritativeReceipt")
                .expect("guarded action receipt");
            assert_eq!(
                guarded.matches(".stop_if_heartbeat(").count(),
                1,
                "{label} automatic policy STOP must have exactly one submit seam"
            );
            assert!(
                heartbeat < submit && submit < receipt,
                "{label} must check the heartbeat before the receipt-confirming submit"
            );
            assert!(!guarded.contains("settle_stop("));
            assert!(!guarded.contains("wait_state_bool("));
            assert!(!guarded.contains("wait_tc_bool("));
        }
    }
}

// the a live chain tests drive the giver (test faucet), which is gated behind `test-giver`.
// Run with `-- --ignored`. These used to need the removed chain and test-giver features and were compiled out without it,
// so a default/the chain build build (and its test compile) contains no giver.
