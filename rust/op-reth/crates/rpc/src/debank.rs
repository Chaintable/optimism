//! Debank trace types and helpers.
//!
//! Ported from reth-x. Provides types and functions for the `trace_debankBlock` RPC method.

use alloy_consensus::{BlockHeader, constants::KECCAK_EMPTY};
use alloy_genesis::Genesis;
use alloy_network::ReceiptResponse;
use alloy_primitives::{
    Address, B256 as H256, BlockHash, BlockNumber, Bytes, U256, address, hex, keccak256,
};
use alloy_rlp::{RlpDecodable, RlpEncodable};
use alloy_rpc_types_eth::Header;
use reth_db_api::models::{AccountBeforeTx, BlockNumberAddress};
use reth_primitives_traits::{Block, RecoveredBlock, StorageEntry, Transaction};
use reth_trie::EMPTY_ROOT_HASH;
use revm::{
    DatabaseRef,
    bytecode::{
        eip7702::{EIP7702_BYTECODE_LEN, EIP7702_MAGIC_BYTES, EIP7702_VERSION},
        opcode::OpCode,
    },
    database::BundleState,
    interpreter::InstructionResult,
    state::{AccountInfo, Bytecode},
};
use revm_inspectors::tracing::{
    CallTraceArena,
    types::{CallKind, CallLog, CallTraceNode, TraceMemberOrder},
};
use serde::{Deserialize, Serialize};
use sha1::Digest;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    str::FromStr,
};

// ─── Storage diff types ───────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, RlpDecodable, RlpEncodable, Default)]
pub struct BlockStorageDiff {
    pub hash: H256,
    pub parent_hash: H256,
    pub new_accounts: Vec<NewAccount>,
    pub deleted_accounts: Vec<H256>,
    pub storage_diffs: Vec<AccountStorageDiff>,
    pub new_codes: Vec<NewCode>,
}

#[derive(Debug, Clone, PartialEq, Eq, RlpDecodable, RlpEncodable)]
pub struct NewCode {
    pub code_hash: H256,
    pub code: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq, RlpDecodable, RlpEncodable)]
pub struct NewAccount {
    pub address: H256,
    pub balance: U256,
    pub nonce: u64,
    pub code_hash: H256,
}

#[derive(Debug, Clone, PartialEq, Eq, RlpDecodable, RlpEncodable)]
pub struct AccountStorageDiff {
    pub address: H256,
    pub diffs: Vec<IndexValuePair>,
}

#[derive(Debug, Clone, PartialEq, Eq, RlpDecodable, RlpEncodable)]
pub struct IndexValuePair {
    pub index: H256,
    pub value: U256,
}

// ─── Synthetic contract deployment & state diff helpers ───────────────────────

/// Kind discriminator encoded in the leading byte of synthetic system transaction IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SystemTxKind {
    Balance = 1,
    Contract = 2,
    NativeToken = 3,
}

/// Errors returned while constructing a [`BlockStorageDiff`] from block state changes.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum StateDiffError<E> {
    #[error(transparent)]
    Database(#[from] E),
    #[error("missing bytecode for non-empty code hash {code_hash} at {address}")]
    MissingBytecode { address: Address, code_hash: H256 },
}

/// A contract bytecode newly deployed or updated in state during a non-genesis block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemContractDeployment {
    pub address: Address,
    pub code: Bytes,
}

impl SystemContractDeployment {
    fn from_bytecode(address: Address, bytecode: &Bytecode) -> Option<Self> {
        let code = bytecode.original_bytes();
        if code.is_empty() || Self::is_eip7702_delegation(bytecode, &code) {
            return None;
        }
        Some(Self { address, code })
    }

    fn is_eip7702_delegation(bytecode: &Bytecode, raw_code: &[u8]) -> bool {
        bytecode.is_eip7702() ||
            (raw_code.len() == EIP7702_BYTECODE_LEN &&
                raw_code.starts_with(EIP7702_MAGIC_BYTES) &&
                raw_code[2] == EIP7702_VERSION)
    }
}

/// Block state diff together with non-EIP-7702 contract bytecodes deployed or updated in the block.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlockStateDiffOutput {
    pub state_diff: BlockStorageDiff,
    pub deployments: Vec<SystemContractDeployment>,
    pub storage_contracts: Vec<Address>,
}

const NATIVE_TOKEN_ADDRESS: Address = address!("0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");

impl BlockStorageDiff {
    fn resolve_new_code<DB: DatabaseRef>(
        address: Address,
        code_hash: H256,
        bundle: &BundleState,
        post_db: &DB,
        fetched_codes: &mut BTreeMap<H256, Bytecode>,
        new_codes: &mut Vec<NewCode>,
    ) -> Result<Bytecode, StateDiffError<DB::Error>> {
        if let Some(code) = fetched_codes.get(&code_hash) {
            return Ok(code.clone());
        }
        let code = match bundle.contracts.get(&code_hash) {
            Some(code) => code.clone(),
            None => post_db.code_by_hash_ref(code_hash)?,
        };
        let raw_code = code.original_bytes();
        if raw_code.is_empty() {
            return Err(StateDiffError::MissingBytecode { address, code_hash });
        }
        new_codes.push(NewCode { code_hash, code: raw_code });
        fetched_codes.insert(code_hash, code.clone());
        Ok(code)
    }

    /// Computes the block state diff and candidate direct contract deployments by combining the
    /// replayed [`BundleState`] with database changesets against `pre_db` and `post_db`.
    pub fn from_block_changes<PreDB, PostDB>(
        bundle: &BundleState,
        account_changesets: Vec<AccountBeforeTx>,
        storage_changesets: Vec<(BlockNumberAddress, StorageEntry)>,
        pre_db: PreDB,
        post_db: PostDB,
    ) -> Result<BlockStateDiffOutput, StateDiffError<PostDB::Error>>
    where
        PreDB: DatabaseRef<Error = PostDB::Error>,
        PostDB: DatabaseRef,
    {
        let mut new_accounts = Vec::new();
        let mut deleted_accounts = Vec::new();
        let mut storage_diffs = Vec::new();
        let mut new_codes = Vec::new();
        let mut deployments = Vec::new();
        let mut fetched_codes: BTreeMap<H256, Bytecode> = BTreeMap::new();
        let mut account_pre_state: BTreeMap<Address, Option<AccountInfo>> = BTreeMap::new();
        let mut changed_addresses = BTreeSet::new();

        for account in account_changesets {
            changed_addresses.insert(account.address);
            account_pre_state
                .entry(account.address)
                .or_insert_with(|| account.info.map(Into::into));
        }
        for &address in bundle.state.keys() {
            changed_addresses.insert(address);
        }

        let mut storage_pre_values: BTreeMap<Address, BTreeMap<H256, Option<U256>>> =
            BTreeMap::new();
        for (block_address, entry) in storage_changesets {
            let address = block_address.address();
            changed_addresses.insert(address);
            storage_pre_values
                .entry(address)
                .or_default()
                .entry(entry.key)
                .or_insert(Some(entry.value));
        }
        for (&address, account) in &bundle.state {
            if account.storage.is_empty() {
                continue;
            }
            let slots = storage_pre_values.entry(address).or_default();
            for key in account.storage.keys() {
                slots.entry(H256::from(key.to_be_bytes())).or_insert(None);
            }
        }

        let storage_contracts: Vec<Address> = storage_pre_values.keys().copied().collect();
        let mut storage_by_address: BTreeMap<Address, Vec<IndexValuePair>> = BTreeMap::new();
        for (address, slots) in storage_pre_values {
            let mut diffs = Vec::new();
            for (key, pre_hint) in slots {
                let slot = U256::from_be_bytes(key.0);
                let pre_value = match pre_hint {
                    Some(value) => value,
                    None => pre_db.storage_ref(address, slot)?,
                };
                let final_value = post_db.storage_ref(address, slot)?;
                if final_value != pre_value {
                    diffs.push(IndexValuePair { index: keccak256(key.0), value: final_value });
                }
            }
            if !diffs.is_empty() {
                storage_by_address.insert(address, diffs);
            }
        }

        for address in changed_addresses {
            let post_account = post_db.basic_ref(address)?;
            let pre_account = match account_pre_state.remove(&address) {
                Some(pre) => pre,
                None => pre_db.basic_ref(address)?,
            };
            let diffs = storage_by_address.remove(&address).unwrap_or_default();
            let has_storage_changes = !diffs.is_empty();

            if has_storage_changes {
                storage_diffs.push(AccountStorageDiff { address: keccak256(address.0), diffs });
            }

            let Some(info) = post_account else {
                if pre_account.is_some() {
                    deleted_accounts.push(keccak256(address.0));
                }
                continue;
            };

            let account_changed =
                pre_account.as_ref().map(|acc| (acc.balance, acc.nonce, acc.code_hash)) !=
                    Some((info.balance, info.nonce, info.code_hash));
            if !account_changed && !has_storage_changes {
                continue;
            }

            new_accounts.push(NewAccount {
                address: keccak256(address.0),
                balance: info.balance,
                nonce: info.nonce,
                code_hash: info.code_hash,
            });

            let pre_code_hash = pre_account.as_ref().map_or(KECCAK_EMPTY, |acc| acc.code_hash);
            if info.code_hash == KECCAK_EMPTY || info.code_hash == pre_code_hash {
                continue;
            }

            let bytecode = Self::resolve_new_code(
                address,
                info.code_hash,
                bundle,
                &post_db,
                &mut fetched_codes,
                &mut new_codes,
            )?;
            if let Some(deployment) = SystemContractDeployment::from_bytecode(address, &bytecode) {
                deployments.push(deployment);
            }
        }

        Ok(BlockStateDiffOutput {
            state_diff: Self {
                hash: H256::ZERO,
                parent_hash: EMPTY_ROOT_HASH,
                new_accounts,
                deleted_accounts,
                storage_diffs,
                new_codes,
            },
            deployments,
            storage_contracts,
        })
    }
}

impl From<&Genesis> for BlockStorageDiff {
    fn from(genesis: &Genesis) -> Self {
        let mut new_accounts = Vec::new();
        let mut new_codes = Vec::new();
        let mut seen_code_hashes = HashSet::new();
        let mut storage_diffs = Vec::new();

        for (address, account) in &genesis.alloc {
            let code_hash = account.code.as_ref().filter(|code| !code.is_empty()).map_or(
                KECCAK_EMPTY,
                |code| {
                    let code_hash = keccak256(code);
                    if seen_code_hashes.insert(code_hash) {
                        new_codes.push(NewCode { code_hash, code: code.clone() });
                    }
                    code_hash
                },
            );

            new_accounts.push(NewAccount {
                address: keccak256(address.0),
                balance: account.balance,
                nonce: account.nonce.unwrap_or_default(),
                code_hash,
            });

            if let Some(storage) = &account.storage {
                let mut diffs: Vec<IndexValuePair> = vec![];
                for (key, value) in storage {
                    diffs.push(IndexValuePair {
                        index: keccak256::<[u8; 32]>(key.0),
                        value: U256::from_be_bytes(value.0),
                    });
                }
                if !diffs.is_empty() {
                    storage_diffs.push(AccountStorageDiff { address: keccak256(address.0), diffs });
                }
            }
        }

        Self {
            hash: H256::ZERO,
            parent_hash: EMPTY_ROOT_HASH,
            new_accounts,
            deleted_accounts: vec![],
            storage_diffs,
            new_codes,
        }
    }
}

// ─── Validation hash ──────────────────────────────────────────────────────────

pub fn calc_validation_hash(ids: &[String]) -> i64 {
    let mut sha1_sum = U256::from(0);
    for each in ids {
        let mut hasher = sha1::Sha1::new();
        hasher.update(each.as_bytes());
        let hash_int = U256::from_str_radix(&hex::encode(hasher.finalize()), 16)
            .unwrap_or_else(|_| panic!("Failed to convert id {} to U256", each));
        sha1_sum += hash_int;
    }
    let sha1_sum_str = sha1_sum.to_string();
    let last_6_digits = if sha1_sum_str.len() >= 6 {
        &sha1_sum_str[sha1_sum_str.len().saturating_sub(6)..]
    } else {
        &sha1_sum_str
    };
    i64::from_str(last_6_digits).unwrap_or(0)
}

// ─── Block / Transaction types ───────────────────────────────────────────────

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[serde(default)]
pub struct DebankBlock {
    pub id: BlockHash,
    pub height: BlockNumber,
    pub parent_id: BlockHash,
    pub base_fee_per_gas: Option<u64>,
    pub miner: Address,
    pub gas_limit: u64,
    pub gas_used: u64,
    pub timestamp: u64,
    pub process_start_timestamp: u128,
}

impl<B: Block> From<&RecoveredBlock<B>> for DebankBlock {
    fn from(block: &RecoveredBlock<B>) -> Self {
        Self {
            id: block.hash(),
            height: block.header().number(),
            parent_id: block.header().parent_hash(),
            base_fee_per_gas: block.header().base_fee_per_gas(),
            miner: block.header().beneficiary(),
            gas_limit: block.header().gas_limit(),
            gas_used: block.header().gas_used(),
            timestamp: block.header().timestamp(),
            process_start_timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[serde(default)]
pub struct DebankTransaction {
    pub id: String,
    #[serde(rename = "from_addr")]
    pub from: Address,
    #[serde(rename = "to_addr")]
    pub to: Address,
    pub gas_limit: u64,
    pub gas_price: u128,
    pub gas_used: u64,
    pub status: bool,
    #[serde(rename = "max_fee_per_gas")]
    pub gas_fee_cap: u128,
    #[serde(rename = "max_priority_fee_per_gas")]
    pub gas_tip_cap: u128,
    pub input: Bytes,
    pub nonce: u64,
    #[serde(rename = "idx")]
    pub transaction_index: u64,
    pub value: U256,
}

impl DebankTransaction {
    /// Formats a synthetic 32-byte hex transaction ID:
    /// `0x` + 2-hex kind + 22-hex block height + 40-hex lowercase address (66 chars total).
    pub fn system_tx_id(kind: SystemTxKind, block_number: BlockNumber, address: Address) -> String {
        format!("0x{:02x}{block_number:022x}{address:x}", kind as u8)
    }

    /// Builds a synthetic transaction for a direct state balance allocation or contract creation.
    pub const fn system_entry(
        tx_id: String,
        to: Address,
        input: Bytes,
        value: U256,
        transaction_index: u64,
    ) -> Self {
        Self {
            id: tx_id,
            from: Address::ZERO,
            to,
            gas_limit: 0,
            gas_price: 0,
            gas_used: 0,
            status: true,
            gas_fee_cap: 0,
            gas_tip_cap: 0,
            input,
            nonce: 0,
            transaction_index,
            value,
        }
    }
}

impl<R, T> From<(&R, &T, Option<u64>, Option<u128>)> for DebankTransaction
where
    R: ReceiptResponse,
    T: Transaction,
{
    fn from((receipt, tx, deposit_nonce, l1_fee): (&R, &T, Option<u64>, Option<u128>)) -> Self {
        let gas_price = match l1_fee {
            // A transaction that used no gas has no L1 fee to spread over its gas.
            Some(l1_fee) if receipt.gas_used() != 0 => {
                let effective_gas_price = U256::from(receipt.effective_gas_price());
                let gas_used = U256::from(receipt.gas_used());
                let l1_fee = U256::from(l1_fee);
                (l1_fee / gas_used) + effective_gas_price
            }
            _ => U256::from(receipt.effective_gas_price()),
        };
        Self {
            id: receipt.transaction_hash().to_string(),
            from: receipt.from(),
            to: receipt.to().unwrap_or_default(),
            gas_limit: tx.gas_limit(),
            gas_price: gas_price.to(),
            gas_used: receipt.gas_used(),
            status: receipt.status(),
            gas_fee_cap: tx.max_fee_per_gas(),
            gas_tip_cap: tx.max_priority_fee_per_gas().unwrap_or_default(),
            input: tx.input().clone(),
            nonce: if tx.nonce() == 0 { deposit_nonce.unwrap_or(0) } else { tx.nonce() },
            transaction_index: receipt.transaction_index().unwrap_or(0),
            value: tx.value(),
        }
    }
}

// ─── Event / Trace types ──────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct DebankEvent {
    pub id: String,
    pub contract_id: Address,
    pub selector: String,
    pub topics: Vec<String>,
    pub data: Bytes,
    pub parent_trace_id: String,
    pub pos_in_parent_trace: usize,
    pub idx: usize,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct DebankTrace {
    pub id: String,
    pub from_addr: Address,
    pub gas_limit: u64,
    pub input: Bytes,
    pub to_addr: Address,
    pub value: U256,
    pub gas_used: u64,
    pub output: Bytes,
    #[serde(rename = "type")]
    pub call_create_type: String,
    pub call_type: String,
    pub tx_id: String,
    pub parent_trace_id: String,
    pub pos_in_parent_trace: usize,
    pub self_storage_change: bool,
    pub storage_change: bool,
    pub subtraces: usize,
    pub trace_address: Vec<usize>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

impl DebankTrace {
    pub(crate) fn is_contract_creation(&self) -> bool {
        matches!(self.call_create_type.as_str(), "create" | "create2")
    }

    /// Builds a synthetic `call` trace for a genesis balance allocation.
    pub fn system_call(tx_id: String, to_addr: Address, value: U256) -> Self {
        let mut trace = Self {
            from_addr: Address::ZERO,
            to_addr,
            value,
            call_create_type: "call".to_string(),
            call_type: "call".to_string(),
            tx_id,
            ..Default::default()
        };
        trace.id = trace.debank_id();
        trace
    }

    /// Builds a synthetic `create` trace for a system or predeploy contract written to state.
    pub fn system_create(tx_id: String, to_addr: Address, code: Bytes) -> Self {
        let mut trace = Self {
            from_addr: Address::ZERO,
            input: code.clone(),
            to_addr,
            output: code,
            call_create_type: "create".to_string(),
            tx_id,
            ..Default::default()
        };
        trace.id = trace.debank_id();
        trace
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct BlockValidation {
    pub validation_hash: i64,
    pub is_fork: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[serde(default)]
pub struct BlockFile {
    pub block: DebankBlock,
    #[serde(rename = "txs")]
    pub transactions: Vec<DebankTransaction>,
    pub events: Vec<DebankEvent>,
    pub traces: Vec<DebankTrace>,
    pub error_events: Vec<DebankEvent>,
    pub error_traces: Vec<DebankTrace>,
    pub storage_contracts: Vec<Address>,
}

impl BlockFile {
    /// Builds the genesis (`block 0`) [`BlockFile`] from [`Genesis::alloc`].
    pub fn from_genesis(block: DebankBlock, genesis: &Genesis) -> Self {
        let mut block_file = Self { block, ..Default::default() };
        let mut tx_idx: u64 = 0;

        for (&addr, account) in &genesis.alloc {
            if account.storage.is_some() {
                block_file.storage_contracts.push(addr);
            }
            if account.balance > U256::ZERO {
                let tx_id = DebankTransaction::system_tx_id(SystemTxKind::Balance, 0, addr);
                block_file.transactions.push(DebankTransaction::system_entry(
                    tx_id.clone(),
                    addr,
                    Bytes::default(),
                    account.balance,
                    tx_idx,
                ));
                block_file.traces.push(DebankTrace::system_call(tx_id, addr, account.balance));
                tx_idx += 1;
            }
            if let Some(code) = account.code.as_ref().filter(|code| !code.is_empty()) {
                block_file.push_system_contract(SystemTxKind::Contract, addr, code.clone(), tx_idx);
                tx_idx += 1;
            }
        }

        block_file.push_system_contract(
            SystemTxKind::NativeToken,
            NATIVE_TOKEN_ADDRESS,
            Bytes::default(),
            tx_idx,
        );
        block_file
    }

    fn push_system_contract(
        &mut self,
        kind: SystemTxKind,
        address: Address,
        code: Bytes,
        tx_idx: u64,
    ) {
        let tx_id = DebankTransaction::system_tx_id(kind, self.block.height, address);
        self.transactions.push(DebankTransaction::system_entry(
            tx_id.clone(),
            address,
            code.clone(),
            U256::ZERO,
            tx_idx,
        ));
        self.traces.push(DebankTrace::system_create(tx_id, address, code));
    }

    /// Appends synthetic `0x02` transactions and `create` traces for contracts whose bytecode was
    /// created or updated directly in state without a successful EVM creation trace in the block.
    pub fn append_direct_deployments(&mut self, deployments: &[SystemContractDeployment]) {
        if deployments.is_empty() {
            return;
        }
        let mut seen_creations: HashSet<Address> = self
            .traces
            .iter()
            .filter(|trace| trace.is_contract_creation())
            .map(|trace| trace.to_addr)
            .collect();
        let mut next_tx_idx = self
            .transactions
            .last()
            .map_or(0, |tx| tx.transaction_index + 1)
            .max(self.transactions.len() as u64);

        for deployment in deployments {
            if !seen_creations.insert(deployment.address) {
                continue;
            }
            self.push_system_contract(
                SystemTxKind::Contract,
                deployment.address,
                deployment.code.clone(),
                next_tx_idx,
            );
            next_tx_idx += 1;
        }
    }

    pub fn validation(&self) -> BlockValidation {
        let mut ids = Vec::new();
        ids.push(self.block.id.to_string());
        for transaction in &self.transactions {
            ids.push(transaction.id.clone());
        }
        for event in &self.events {
            ids.push(event.id.clone());
        }
        for trace in &self.traces {
            ids.push(trace.id.clone());
        }
        BlockValidation { validation_hash: calc_validation_hash(&ids), is_fork: false }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct DebankOutPut {
    pub block_file: BlockFile,
    pub header: Header,
    pub state_diff: Bytes,
    pub validation_hash: i64,
}

// ─── ID helpers ───────────────────────────────────────────────────────────────

pub trait DebankID {
    fn debank_id(&self) -> String;

    fn calculate_id(args: Vec<&str>) -> String {
        use md5::Digest as _;
        let mut hasher = md5::Md5::new();
        for arg in args {
            hasher.update(arg.as_bytes());
        }
        let result = hasher.finalize();
        format!("{:x}", result)
    }
}

impl DebankID for DebankEvent {
    fn debank_id(&self) -> String {
        Self::calculate_id(vec![&self.parent_trace_id, &self.pos_in_parent_trace.to_string()])
    }
}

impl DebankID for DebankTrace {
    fn debank_id(&self) -> String {
        Self::calculate_id(vec![
            &self.tx_id,
            &self.parent_trace_id,
            &self.pos_in_parent_trace.to_string(),
        ])
    }
}

// ─── Error formatting ─────────────────────────────────────────────────────────

pub(crate) fn fmt_error_msg(res: InstructionResult) -> Option<String> {
    if res.is_ok() {
        return None;
    }
    let msg = match res {
        InstructionResult::Revert => "Reverted".to_string(),
        InstructionResult::OutOfGas |
        InstructionResult::PrecompileOOG |
        InstructionResult::MemoryOOG |
        InstructionResult::MemoryLimitOOG |
        InstructionResult::InvalidOperandOOG |
        InstructionResult::ReentrancySentryOOG => "Out of gas".to_string(),
        InstructionResult::OutOfFunds => "Insufficient balance for transfer".to_string(),
        InstructionResult::OpcodeNotFound | InstructionResult::InvalidFEOpcode => {
            "Bad instruction".to_string()
        }
        InstructionResult::StackOverflow => "Out of stack".to_string(),
        InstructionResult::InvalidJump => "Bad jump destination".to_string(),
        InstructionResult::PrecompileError => "Built-in failed".to_string(),
        status => format!("{status:?}"),
    };
    Some(msg)
}

// ─── From CallTraceNode ───────────────────────────────────────────────────────

impl From<&CallTraceNode> for DebankTrace {
    fn from(call_trace: &CallTraceNode) -> Self {
        let trace = &call_trace.trace;
        let call_create_type = match trace.kind {
            CallKind::Call |
            CallKind::StaticCall |
            CallKind::CallCode |
            CallKind::DelegateCall |
            CallKind::AuthCall => "call".to_string(),
            CallKind::Create => "create".to_string(),
            CallKind::Create2 => "create2".to_string(),
        };
        let call_type = if call_create_type == "call" {
            trace.kind.to_string().to_lowercase()
        } else {
            String::new()
        };
        let error = trace.status.and_then(fmt_error_msg);
        let mut debank_trace = Self {
            id: String::new(),
            from_addr: trace.caller,
            gas_limit: trace.gas_limit,
            input: trace.data.clone(),
            to_addr: trace.address,
            value: trace.value,
            gas_used: trace.gas_used,
            output: trace.output.clone(),
            call_create_type,
            call_type,
            subtraces: call_trace.children.len(),
            error: error.unwrap_or_default(),
            ..Default::default()
        };
        for op in &trace.steps {
            if op.op == OpCode::SSTORE {
                debank_trace.self_storage_change = true;
                debank_trace.storage_change = true;
                break;
            }
        }
        debank_trace
    }
}

impl From<&CallLog> for DebankEvent {
    fn from(log: &CallLog) -> Self {
        let selector = log.raw_log.topics().first().map(|h| h.to_string()).unwrap_or_default();
        let topics = if log.raw_log.topics().len() > 1 {
            log.raw_log.topics()[1..].iter().map(|h| h.to_string()).collect()
        } else {
            vec![]
        };
        Self { selector, topics, data: log.raw_log.data.clone(), ..Default::default() }
    }
}

// ─── Trace building ───────────────────────────────────────────────────────────

const PARENT_CALL_FAILED_ERROR: &str = "parent call failed";

enum DebankTraceOrLog {
    Trace(Box<DebankTraceNode>),
    Log(DebankEvent),
}

struct DebankTraceNode {
    trace: DebankTrace,
    children: Vec<DebankTraceOrLog>,
    success: bool,
}

#[allow(clippy::too_many_arguments)]
fn build_trace_node(
    tx_id: String,
    parent_trace_id: String,
    pos_in_parent_trace: usize,
    node: &CallTraceNode,
    nodes: &Vec<CallTraceNode>,
    parent_success: bool,
    trace_address: Vec<usize>,
    log_index: &mut usize,
) -> DebankTraceNode {
    let mut trace: DebankTrace = node.into();
    if !parent_success && trace.error.is_empty() {
        trace.error = PARENT_CALL_FAILED_ERROR.to_string();
    }
    let mut debank_node = DebankTraceNode {
        trace,
        children: Vec::new(),
        success: node.trace.success && parent_success,
    };
    debank_node.trace.trace_address = trace_address.clone();
    debank_node.trace.parent_trace_id = parent_trace_id;
    debank_node.trace.pos_in_parent_trace = pos_in_parent_trace;
    debank_node.trace.tx_id = tx_id.clone();
    debank_node.trace.id = debank_node.trace.debank_id();

    let id = debank_node.trace.id.clone();
    let contract_id = node.execution_address();

    for pos in &node.ordering {
        match &pos {
            TraceMemberOrder::Call(i) => {
                let child_node = &nodes[node.children[*i]];
                let mut trace_address = trace_address.clone();
                trace_address.push(*i);
                let child_trace = build_trace_node(
                    tx_id.clone(),
                    id.clone(),
                    debank_node.children.len(),
                    child_node,
                    nodes,
                    parent_success && debank_node.success,
                    trace_address,
                    log_index,
                );
                if child_trace.trace.storage_change && child_node.trace.success {
                    debank_node.trace.storage_change = true;
                }
                debank_node.children.push(DebankTraceOrLog::Trace(Box::new(child_trace)));
            }
            TraceMemberOrder::Log(i) => {
                let mut child_event: DebankEvent = (&node.logs[*i]).into();
                child_event.pos_in_parent_trace = debank_node.children.len();
                child_event.contract_id = contract_id;
                child_event.parent_trace_id = id.clone();
                child_event.id = child_event.debank_id();
                if debank_node.success {
                    child_event.idx = *log_index;
                    *log_index += 1;
                }
                debank_node.children.push(DebankTraceOrLog::Log(child_event));
            }
            _ => {}
        }
    }

    // selfdestructs are not recorded as individual call traces but are derived from
    // the call trace and are added as additional `TransactionTrace` objects
    if node.is_selfdestruct() {
        let mut selfdestruct_trace_address = trace_address;
        selfdestruct_trace_address.push(debank_node.trace.subtraces);
        debank_node.trace.subtraces += 1;
        let success = debank_node.success;
        let mut selfdestruct_trace = DebankTrace {
            from_addr: node.trace.selfdestruct_address.unwrap_or_default(),
            to_addr: node.trace.selfdestruct_refund_target.unwrap_or_default(),
            value: node.trace.selfdestruct_transferred_value.unwrap_or_default(),
            trace_address: selfdestruct_trace_address,
            parent_trace_id: id,
            pos_in_parent_trace: debank_node.children.len(),
            tx_id,
            call_create_type: "suicide".to_string(),
            ..Default::default()
        };
        if !success {
            selfdestruct_trace.error = PARENT_CALL_FAILED_ERROR.to_string();
        }
        selfdestruct_trace.id = selfdestruct_trace.debank_id();
        debank_node.children.push(DebankTraceOrLog::Trace(Box::new(DebankTraceNode {
            trace: selfdestruct_trace,
            children: vec![],
            success,
        })));
    }
    debank_node
}

fn finish_build_traces(
    node: &mut DebankTraceNode,
    traces: &mut Vec<DebankTrace>,
    error_traces: &mut Vec<DebankTrace>,
    events: &mut Vec<DebankEvent>,
    error_events: &mut Vec<DebankEvent>,
) {
    if node.success {
        traces.push(node.trace.clone());
    } else {
        error_traces.push(node.trace.clone());
    }

    for child in &mut node.children {
        match child {
            DebankTraceOrLog::Trace(trace) => {
                trace.trace.parent_trace_id = node.trace.id.clone();
                finish_build_traces(trace, traces, error_traces, events, error_events);
            }
            DebankTraceOrLog::Log(log) => {
                if node.success {
                    events.push(log.clone());
                } else {
                    error_events.push(log.clone());
                }
            }
        }
    }
}

pub fn build_debank_traces(
    tx_id: H256,
    traces: CallTraceArena,
    log_index: &std::cell::RefCell<usize>,
) -> (Vec<DebankTrace>, Vec<DebankTrace>, Vec<DebankEvent>, Vec<DebankEvent>) {
    let nodes = traces.into_nodes();
    if nodes.is_empty() {
        return (vec![], vec![], vec![], vec![]);
    }
    let mut top = build_trace_node(
        tx_id.to_string(),
        String::new(),
        0,
        &nodes[0],
        &nodes,
        true,
        vec![],
        &mut log_index.borrow_mut(),
    );
    let mut traces = vec![];
    let mut error_traces = vec![];
    let mut events = vec![];
    let mut error_events = vec![];
    finish_build_traces(&mut top, &mut traces, &mut error_traces, &mut events, &mut error_events);
    (traces, error_traces, events, error_events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_genesis::GenesisAccount;
    use reth_primitives_traits::Account;
    use revm::database::InMemoryDB;

    #[test]
    fn genesis_tx_ids_and_state_diff_use_canonical_bytes32_format() {
        let funded_contract = address!("0x0000000000000000000000000000000000000001");
        let empty_code_addr = address!("0x0000000000000000000000000000000000000002");
        let proxy_a = address!("0x4200000000000000000000000000000000000016");
        let proxy_b = address!("0x4200000000000000000000000000000000000015");
        let proxy_code = Bytes::from_static(&[0x60, 0x01, 0x60, 0x00, 0x55]);

        let mut alloc = BTreeMap::new();
        alloc.insert(
            funded_contract,
            GenesisAccount {
                balance: U256::from(100),
                code: Some(proxy_code.clone()),
                storage: Some(BTreeMap::from([(H256::repeat_byte(1), H256::repeat_byte(2))])),
                ..Default::default()
            },
        );
        alloc.insert(
            empty_code_addr,
            GenesisAccount { code: Some(Bytes::new()), ..Default::default() },
        );
        alloc.insert(
            proxy_a,
            GenesisAccount { code: Some(proxy_code.clone()), ..Default::default() },
        );
        alloc.insert(
            proxy_b,
            GenesisAccount { code: Some(proxy_code.clone()), ..Default::default() },
        );

        let genesis = Genesis { alloc, ..Default::default() };
        let block_file = BlockFile::from_genesis(DebankBlock::default(), &genesis);
        let txs = &block_file.transactions;
        let traces = &block_file.traces;

        assert_eq!(txs.len(), 5);
        assert_eq!(traces.len(), 5);
        assert_eq!(block_file.storage_contracts, vec![funded_contract]);
        assert_eq!(txs[0].id, "0x0100000000000000000000000000000000000000000000000000000000000001");
        assert_eq!(txs[1].id, "0x0200000000000000000000000000000000000000000000000000000000000001");
        assert_eq!(txs[2].id, "0x0200000000000000000000004200000000000000000000000000000000000015");
        assert_eq!(txs[3].id, "0x0200000000000000000000004200000000000000000000000000000000000016");
        assert_eq!(txs[4].id, "0x030000000000000000000000eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");

        for (index, (tx, trace)) in txs.iter().zip(traces).enumerate() {
            assert_eq!(tx.id.len(), 66);
            assert!(H256::from_str(&tx.id).is_ok());
            assert_eq!(tx.transaction_index, index as u64);
            assert_eq!(trace.tx_id, tx.id);
            assert_eq!(trace.id, DebankTrace::calculate_id(vec![&tx.id, "", "0"]));
        }
        assert_eq!(traces[0].call_create_type, "call");
        assert_eq!(traces[1].call_create_type, "create");
        assert_eq!(traces[1].input, proxy_code);
        assert_eq!(traces[1].output, proxy_code);

        let diff = BlockStorageDiff::from(&genesis);
        assert_eq!(diff.new_codes.len(), 1);
        assert_eq!(diff.new_codes[0].code_hash, keccak256(&proxy_code));
    }

    #[test]
    fn direct_state_contract_deployments_emit_height_encoded_create_traces() {
        let bedrock_height: u64 = 105_235_063;
        let proxy_a = address!("0x4200000000000000000000000000000000000015");
        let proxy_b = address!("0x4200000000000000000000000000000000000016");
        let impl_addr = address!("0xc0d3c0d3c0d3c0d3c0d3c0d3c0d3c0d3c0d30016");
        let proxy_code = Bytes::from_static(&[0x60, 0x80, 0x60, 0x40, 0x52]);
        let impl_code = Bytes::from_static(&[0x60, 0x80, 0x60, 0x40, 0x52, 0x00]);

        let pre_db = InMemoryDB::default();
        let mut post_db = InMemoryDB::default();
        for proxy_addr in [proxy_a, proxy_b] {
            post_db.insert_account_info(
                proxy_addr,
                AccountInfo {
                    nonce: 1,
                    code_hash: keccak256(&proxy_code),
                    code: Some(Bytecode::new_raw(proxy_code.clone())),
                    ..Default::default()
                },
            );
        }
        post_db.insert_account_info(
            impl_addr,
            AccountInfo {
                nonce: 1,
                code_hash: keccak256(&impl_code),
                code: Some(Bytecode::new_raw(impl_code.clone())),
                ..Default::default()
            },
        );

        let changesets = vec![
            AccountBeforeTx { address: impl_addr, info: None },
            AccountBeforeTx { address: proxy_b, info: None },
            AccountBeforeTx { address: proxy_a, info: None },
        ];
        let output = BlockStorageDiff::from_block_changes(
            &BundleState::default(),
            changesets,
            vec![],
            &pre_db,
            &post_db,
        )
        .unwrap();

        assert_eq!(output.state_diff.new_accounts.len(), 3);
        // Identical proxy bytecodes are deduplicated in state_diff.new_codes, while every deployed
        // contract address still receives its own synthetic create trace.
        assert_eq!(output.state_diff.new_codes.len(), 2);
        assert_eq!(output.deployments.len(), 3);
        assert_eq!(output.deployments[0].address, proxy_a);
        assert_eq!(output.deployments[1].address, proxy_b);
        assert_eq!(output.deployments[2].address, impl_addr);

        let mut block_file = BlockFile {
            block: DebankBlock { height: bedrock_height, ..Default::default() },
            transactions: vec![DebankTransaction {
                id: H256::repeat_byte(0x11).to_string(),
                transaction_index: 0,
                ..Default::default()
            }],
            ..Default::default()
        };
        block_file.append_direct_deployments(&output.deployments);
        // Calling append_direct_deployments again is a no-op once create traces exist.
        block_file.append_direct_deployments(&output.deployments);

        assert_eq!(block_file.transactions.len(), 4);
        assert_eq!(block_file.traces.len(), 3);
        assert_eq!(
            block_file.transactions[1].id,
            "0x02000000000000000645c2774200000000000000000000000000000000000015"
        );
        assert_eq!(block_file.transactions[1].transaction_index, 1);
        assert_eq!(
            block_file.transactions[2].id,
            "0x02000000000000000645c2774200000000000000000000000000000000000016"
        );
        assert_eq!(block_file.transactions[2].transaction_index, 2);
        assert_eq!(
            block_file.transactions[3].id,
            "0x02000000000000000645c277c0d3c0d3c0d3c0d3c0d3c0d3c0d3c0d3c0d30016"
        );
        assert_eq!(block_file.transactions[3].transaction_index, 3);
        assert_eq!(block_file.traces[2].call_create_type, "create");
        assert_eq!(block_file.traces[2].call_type, "");
        assert_eq!(block_file.traces[2].input, impl_code);
        assert_eq!(block_file.traces[2].output, impl_code);
    }

    #[test]
    fn bundle_only_code_overwrite_emits_state_diff_and_create_trace() {
        use revm::{
            Database, DatabaseCommit,
            database::{State, states::bundle_state::BundleRetention},
        };

        let canyon_height: u64 = 114_696_812;
        let create2_deployer = address!("0x13b0d85ccb8bf860b6b79af3029fca081ae9bef2");
        let v1_code = Bytes::from_static(&[0x60, 0x00, 0xfd]);
        let v2_code = Bytes::from_static(&[0x60, 0x80, 0x60, 0x40, 0x52, 0xf3]);
        let v1_hash = keccak256(&v1_code);
        let v2_hash = keccak256(&v2_code);

        let mut pre_db = InMemoryDB::default();
        let v1_info = AccountInfo {
            balance: U256::ZERO,
            nonce: 113,
            code_hash: v1_hash,
            code: Some(Bytecode::new_raw(v1_code)),
            ..Default::default()
        };
        pre_db.insert_account_info(create2_deployer, v1_info);

        // Mirror `ensure_create2_deployer` committing directly to a `State` with bundle updates.
        let mut exec_state =
            State::builder().with_database(pre_db.clone()).with_bundle_update().build();
        let mut updated_info = exec_state.basic(create2_deployer).unwrap().unwrap_or_default();
        let v2_bytecode = Bytecode::new_raw(v2_code.clone());
        updated_info.code_hash = v2_hash;
        updated_info.code = Some(v2_bytecode);
        let mut revm_acc: revm::state::Account = updated_info.clone().into();
        revm_acc.storage.insert(
            U256::from(1),
            revm::state::EvmStorageSlot::new_changed(U256::ZERO, U256::from(7), Default::default()),
        );
        revm_acc.mark_touch();
        exec_state.commit(revm::primitives::HashMap::from_iter([(create2_deployer, revm_acc)]));
        exec_state.merge_transitions(BundleRetention::PlainState);
        let bundle = exec_state.take_bundle();

        let mut post_db = InMemoryDB::default();
        post_db.insert_account_info(create2_deployer, updated_info);
        post_db.insert_account_storage(create2_deployer, U256::from(1), U256::from(7)).unwrap();

        let output =
            BlockStorageDiff::from_block_changes(&bundle, vec![], vec![], &pre_db, &post_db)
                .unwrap();

        assert_eq!(output.state_diff.new_accounts.len(), 1);
        assert_eq!(output.state_diff.new_accounts[0].address, keccak256(create2_deployer.0));
        assert_eq!(output.state_diff.new_accounts[0].nonce, 113);
        assert_eq!(output.state_diff.new_accounts[0].code_hash, v2_hash);
        assert_eq!(
            output.state_diff.new_codes,
            vec![NewCode { code_hash: v2_hash, code: v2_code.clone() }]
        );
        assert_eq!(output.state_diff.storage_diffs.len(), 1);
        assert_eq!(output.storage_contracts, vec![create2_deployer]);
        assert_eq!(output.deployments.len(), 1);

        let mut block_file = BlockFile {
            block: DebankBlock { height: canyon_height, ..Default::default() },
            traces: vec![DebankTrace {
                to_addr: create2_deployer,
                call_create_type: "call".to_string(),
                call_type: "call".to_string(),
                ..Default::default()
            }],
            error_traces: vec![DebankTrace {
                to_addr: create2_deployer,
                call_create_type: "create2".to_string(),
                error: "Reverted".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        block_file.append_direct_deployments(&output.deployments);

        assert_eq!(block_file.transactions.len(), 1);
        assert_eq!(
            block_file.transactions[0].id,
            "0x020000000000000006d6226c13b0d85ccb8bf860b6b79af3029fca081ae9bef2"
        );
        assert_eq!(block_file.traces.len(), 2);
        assert_eq!(block_file.traces[1].call_create_type, "create");
        assert_eq!(block_file.traces[1].output, v2_code);
    }

    #[test]
    fn evm_created_contracts_and_eip7702_delegations_do_not_emit_synthetic_creates() {
        let create_addr = address!("0x0000000000000000000000000000000000001001");
        let create2_addr = address!("0x0000000000000000000000000000000000001002");
        let eip7702_eoa = address!("0x0000000000000000000000000000000000001003");
        let raw_7702_eoa = address!("0x0000000000000000000000000000000000001004");
        let delegate_target = address!("0x000000000000000000000000000000000000beef");

        let runtime_code =
            Bytes::from_static(&[0x60, 0x2a, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);
        let eip7702_bytecode = Bytecode::new_eip7702(delegate_target);
        let raw_7702_bytes = eip7702_bytecode.original_bytes();

        let pre_db = InMemoryDB::default();
        let mut post_db = InMemoryDB::default();
        for addr in [create_addr, create2_addr] {
            post_db.insert_account_info(
                addr,
                AccountInfo {
                    nonce: 1,
                    code_hash: keccak256(&runtime_code),
                    code: Some(Bytecode::new_raw(runtime_code.clone())),
                    ..Default::default()
                },
            );
        }
        post_db.insert_account_info(
            eip7702_eoa,
            AccountInfo {
                nonce: 5,
                code_hash: eip7702_bytecode.hash_slow(),
                code: Some(eip7702_bytecode),
                ..Default::default()
            },
        );
        let legacy_7702 = Bytecode::new_legacy(raw_7702_bytes.clone());
        assert!(!legacy_7702.is_eip7702());
        post_db.insert_account_info(
            raw_7702_eoa,
            AccountInfo {
                nonce: 1,
                code_hash: keccak256(&raw_7702_bytes),
                code: Some(legacy_7702),
                ..Default::default()
            },
        );

        let changesets = [create_addr, create2_addr, eip7702_eoa, raw_7702_eoa]
            .into_iter()
            .map(|address| AccountBeforeTx {
                address,
                info: Some(Account { nonce: 0, balance: U256::ZERO, bytecode_hash: None }),
            })
            .collect();

        let output = BlockStorageDiff::from_block_changes(
            &BundleState::default(),
            changesets,
            vec![],
            &pre_db,
            &post_db,
        )
        .unwrap();

        // StateDiff still carries NewAccount and NewCode for both EVM contracts and EIP-7702 EOAs.
        assert_eq!(output.state_diff.new_accounts.len(), 4);
        assert_eq!(output.state_diff.new_codes.len(), 2);
        // EIP-7702 EOAs are filtered out of direct contract deployments immediately.
        assert_eq!(output.deployments.len(), 2);

        let mut block_file = BlockFile {
            block: DebankBlock { height: 153_963_812, ..Default::default() },
            traces: vec![
                DebankTrace {
                    to_addr: create_addr,
                    call_create_type: "create".to_string(),
                    ..Default::default()
                },
                DebankTrace {
                    to_addr: create2_addr,
                    call_create_type: "create2".to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        block_file.append_direct_deployments(&output.deployments);

        assert!(block_file.transactions.is_empty());
        assert_eq!(block_file.traces.len(), 2);
    }

    #[test]
    fn edge_cases_cover_delegation_clear_noop_touch_deletion_and_missing_code() {
        let cleared_eoa = address!("0x0000000000000000000000000000000000002001");
        let noop_addr = address!("0x0000000000000000000000000000000000002002");
        let deleted_addr = address!("0x0000000000000000000000000000000000002003");
        let transient_addr = address!("0x0000000000000000000000000000000000002004");
        let delegate_target = address!("0x000000000000000000000000000000000000beef");

        let eip7702_bytecode = Bytecode::new_eip7702(delegate_target);
        let eip7702_hash = eip7702_bytecode.hash_slow();
        let existing_code = Bytes::from_static(&[0x60, 0x00, 0x56]);
        let existing_hash = keccak256(&existing_code);

        let mut pre_db = InMemoryDB::default();
        pre_db.insert_account_info(
            cleared_eoa,
            AccountInfo {
                nonce: 2,
                code_hash: eip7702_hash,
                code: Some(eip7702_bytecode),
                ..Default::default()
            },
        );
        let noop_info = AccountInfo {
            balance: U256::from(50),
            nonce: 3,
            code_hash: existing_hash,
            code: Some(Bytecode::new_raw(existing_code)),
            ..Default::default()
        };
        pre_db.insert_account_info(noop_addr, noop_info.clone());
        pre_db.insert_account_storage(noop_addr, U256::from(9), U256::from(42)).unwrap();
        pre_db.insert_account_info(
            deleted_addr,
            AccountInfo { balance: U256::from(1), nonce: 1, ..Default::default() },
        );

        let mut post_db = InMemoryDB::default();
        post_db.insert_account_info(
            cleared_eoa,
            AccountInfo { nonce: 3, code_hash: KECCAK_EMPTY, code: None, ..Default::default() },
        );
        post_db.insert_account_info(noop_addr, noop_info);
        post_db.insert_account_storage(noop_addr, U256::from(9), U256::from(42)).unwrap();

        let changesets = vec![
            AccountBeforeTx {
                address: cleared_eoa,
                info: Some(Account {
                    nonce: 2,
                    balance: U256::ZERO,
                    bytecode_hash: Some(eip7702_hash),
                }),
            },
            AccountBeforeTx {
                address: noop_addr,
                info: Some(Account {
                    nonce: 3,
                    balance: U256::from(50),
                    bytecode_hash: Some(existing_hash),
                }),
            },
            AccountBeforeTx {
                address: deleted_addr,
                info: Some(Account { nonce: 1, balance: U256::from(1), bytecode_hash: None }),
            },
            AccountBeforeTx { address: transient_addr, info: None },
        ];
        let storage_changesets = vec![(
            BlockNumberAddress((10, noop_addr)),
            StorageEntry { key: H256::from(U256::from(9).to_be_bytes()), value: U256::from(42) },
        )];

        let output = BlockStorageDiff::from_block_changes(
            &BundleState::default(),
            changesets,
            storage_changesets,
            &pre_db,
            &post_db,
        )
        .unwrap();

        assert_eq!(output.state_diff.new_accounts.len(), 1);
        assert_eq!(output.state_diff.new_accounts[0].address, keccak256(cleared_eoa.0));
        assert_eq!(output.state_diff.new_accounts[0].code_hash, KECCAK_EMPTY);
        assert_eq!(output.state_diff.deleted_accounts, vec![keccak256(deleted_addr.0)]);
        assert!(output.state_diff.storage_diffs.is_empty());
        assert!(output.state_diff.new_codes.is_empty());
        assert!(output.deployments.is_empty());

        // Missing bytecode for a non-empty code hash fails explicitly rather than emitting empty
        // `NewCode`.
        struct EmptyCodeDb(InMemoryDB);
        impl DatabaseRef for EmptyCodeDb {
            type Error = core::convert::Infallible;

            fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
                self.0.basic_ref(address)
            }

            fn code_by_hash_ref(&self, _code_hash: H256) -> Result<Bytecode, Self::Error> {
                Ok(Bytecode::default())
            }

            fn storage_ref(&self, address: Address, index: U256) -> Result<U256, Self::Error> {
                self.0.storage_ref(address, index)
            }

            fn block_hash_ref(&self, number: u64) -> Result<H256, Self::Error> {
                self.0.block_hash_ref(number)
            }
        }

        let missing_addr = address!("0x0000000000000000000000000000000000002005");
        let missing_hash = H256::repeat_byte(0xaa);
        let mut corrupt_post = InMemoryDB::default();
        corrupt_post.insert_account_info(
            missing_addr,
            AccountInfo { nonce: 1, code_hash: missing_hash, code: None, ..Default::default() },
        );
        let err = BlockStorageDiff::from_block_changes(
            &BundleState::default(),
            vec![AccountBeforeTx { address: missing_addr, info: None }],
            vec![],
            &InMemoryDB::default(),
            EmptyCodeDb(corrupt_post),
        )
        .unwrap_err();
        assert_eq!(
            err,
            StateDiffError::MissingBytecode { address: missing_addr, code_hash: missing_hash }
        );
    }
}
