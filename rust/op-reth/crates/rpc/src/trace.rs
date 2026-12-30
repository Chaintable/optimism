use crate::debank::{
    BlockFile, BlockStorageDiff, DebankBlock, DebankOutPut, DebankTransaction,
    SystemContractDeployment, build_debank_traces,
};
use alloy_consensus::{BlockHeader, transaction::TxHashRef};
use alloy_eips::{BlockId, Typed2718};
use alloy_rpc_types_eth::Header;
use async_trait::async_trait;
use jsonrpsee::{core::RpcResult, proc_macros::rpc};
use op_alloy_consensus::{OpReceipt, POST_EXEC_TX_TYPE_ID};
use op_alloy_rpc_types::OpTransactionReceipt;
use reth_chainspec::{ChainSpecProvider, EthChainSpec};
use reth_evm::{Evm, block::BlockExecutor};
use reth_primitives_traits::{BlockBody, BlockTy, RecoveredBlock};
use reth_revm::{database::StateProviderDatabase, db::State};
use reth_rpc_eth_api::{
    EthApiTypes, FromEthApiError, RpcNodeCore, RpcTypes,
    helpers::{EthBlocks, LoadReceipt, TraceExt},
};
use reth_rpc_eth_types::{EthApiError, cache::db::StateCacheDb};
use reth_storage_api::{BlockHashReader, ChangeSetReader, StateProvider, StorageChangeSetReader};
use revm::{
    bytecode::opcode::OpCode, context_interface::Block,
    database::states::bundle_state::BundleRetention,
};
use revm_inspectors::tracing::{OpcodeFilter, TracingInspector, TracingInspectorConfig};
use std::sync::Arc;

#[rpc(server, namespace = "trace")]
pub trait OpDebankTraceApi {
    #[method(name = "debankBlock")]
    async fn debank_block(&self, block_id: BlockId) -> RpcResult<DebankOutPut>;
}

#[derive(Debug)]
pub struct OpDebankTraceApiImpl<Eth> {
    eth: Eth,
}

impl<Eth> OpDebankTraceApiImpl<Eth> {
    pub const fn new(eth: Eth) -> Self {
        Self { eth }
    }
}

const fn get_deposit_nonce(receipt: &OpTransactionReceipt) -> Option<u64> {
    if let OpReceipt::Deposit(dep) = &receipt.inner.inner.receipt {
        dep.deposit_nonce
    } else {
        None
    }
}

const fn get_l1_fee(receipt: &OpTransactionReceipt) -> Option<u128> {
    receipt.l1_block_info.l1_fee
}

#[async_trait]
impl<Eth> OpDebankTraceApiServer for OpDebankTraceApiImpl<Eth>
where
    Eth: TraceExt + EthBlocks + LoadReceipt + 'static,
    Eth: RpcNodeCore,
    <Eth as EthApiTypes>::NetworkTypes: RpcTypes<Receipt = OpTransactionReceipt>,
    <Eth as RpcNodeCore>::Provider: ChainSpecProvider<ChainSpec: EthChainSpec>
        + BlockHashReader
        + ChangeSetReader
        + StorageChangeSetReader,
{
    async fn debank_block(&self, block_id: BlockId) -> RpcResult<DebankOutPut> {
        Ok(self.trace_debank_block_inner(block_id).await.map_err(Into::into)?)
    }
}

impl<Eth> OpDebankTraceApiImpl<Eth>
where
    Eth: TraceExt + EthBlocks + LoadReceipt + 'static,
    Eth: RpcNodeCore,
    <Eth as EthApiTypes>::NetworkTypes: RpcTypes<Receipt = OpTransactionReceipt>,
    <Eth as RpcNodeCore>::Provider: ChainSpecProvider<ChainSpec: EthChainSpec>
        + BlockHashReader
        + ChangeSetReader
        + StorageChangeSetReader,
{
    async fn trace_debank_block_inner(
        &self,
        block_id: BlockId,
    ) -> Result<DebankOutPut, Eth::Error> {
        let eth = &self.eth;

        let block = eth.recovered_block(block_id).await?;
        let Some(block) = block else {
            return Err(EthApiError::HeaderNotFound(block_id).into());
        };
        let block_hash_id: BlockId = block.hash().into();

        let debank_block: DebankBlock = block.as_ref().into();
        let debank_header = build_rpc_header(&block);

        if block.number() == 0 {
            let chain_spec = reth_rpc_eth_api::RpcNodeCore::provider(eth).chain_spec();
            let genesis = chain_spec.genesis();
            let mut state_diff: BlockStorageDiff = genesis.into();
            state_diff.hash = block.state_root();
            let block_file = BlockFile::from_genesis(debank_block, genesis);
            let validation_hash = block_file.validation().validation_hash;
            return Ok(DebankOutPut {
                block_file,
                header: debank_header,
                state_diff: alloy_rlp::encode(state_diff).into(),
                validation_hash,
            });
        }

        let receipts: Option<Vec<OpTransactionReceipt>> = eth.block_receipts(block_hash_id).await?;
        let Some(receipts) = receipts else {
            return Err(EthApiError::HeaderNotFound(block_hash_id).into());
        };

        // The post-exec transaction is synthesized by the protocol and is not reported. The gas
        // refunds it carries are already part of the `gas_used` of the transactions they apply to.
        let mut debank_txs: Vec<DebankTransaction> =
            Vec::with_capacity(block.body().transactions().len());
        for (tx, receipt) in block.body().transactions().iter().zip(&receipts) {
            if tx.ty() == POST_EXEC_TX_TYPE_ID {
                continue;
            }
            let deposit_nonce = get_deposit_nonce(receipt);
            let l1_fee = get_l1_fee(receipt);
            debank_txs.push(DebankTransaction::from((receipt, tx, deposit_nonce, l1_fee)));
        }

        let parent_block = eth.recovered_block(block.parent_hash().into()).await?;
        let Some(parent_block) = parent_block else {
            return Err(EthApiError::HeaderNotFound(block.parent_hash().into()).into());
        };

        let mut block_file =
            BlockFile { block: debank_block, transactions: debank_txs, ..Default::default() };

        if parent_block.state_root() == block.state_root() {
            let state_diff = BlockStorageDiff {
                hash: block.state_root(),
                parent_hash: parent_block.state_root(),
                ..Default::default()
            };
            let validation_hash = block_file.validation().validation_hash;
            return Ok(DebankOutPut {
                block_file,
                header: debank_header,
                state_diff: alloy_rlp::encode(state_diff).into(),
                validation_hash,
            });
        }

        let block_state_root = block.state_root();
        let parent_state_root = parent_block.state_root();
        let mut traced = trace_all_block(eth, block).await?;

        for (trace, error_trace, event, error_event) in traced.trace_entries.drain(..) {
            block_file.traces.extend(trace);
            block_file.error_traces.extend(error_trace);
            block_file.events.extend(event);
            block_file.error_events.extend(error_event);
        }
        block_file.append_direct_deployments(&traced.deployments);
        traced.state_diff.hash = block_state_root;
        traced.state_diff.parent_hash = parent_state_root;
        block_file.storage_contracts = traced.storage_contracts;
        let validation_hash = block_file.validation().validation_hash;

        Ok(DebankOutPut {
            block_file,
            header: debank_header,
            state_diff: alloy_rlp::encode(traced.state_diff).into(),
            validation_hash,
        })
    }
}

fn build_rpc_header<B>(block: &RecoveredBlock<B>) -> Header
where
    B: reth_primitives_traits::Block,
{
    Header {
        inner: alloy_consensus::Header {
            parent_hash: block.header().parent_hash(),
            ommers_hash: block.header().ommers_hash(),
            beneficiary: block.header().beneficiary(),
            state_root: block.header().state_root(),
            transactions_root: block.header().transactions_root(),
            receipts_root: block.header().receipts_root(),
            logs_bloom: block.header().logs_bloom(),
            difficulty: block.header().difficulty(),
            number: block.header().number(),
            gas_limit: block.header().gas_limit(),
            gas_used: block.header().gas_used(),
            timestamp: block.header().timestamp(),
            extra_data: block.header().extra_data().clone(),
            mix_hash: block.header().mix_hash().unwrap_or_default(),
            nonce: block.header().nonce().unwrap_or_default(),
            base_fee_per_gas: block.header().base_fee_per_gas(),
            withdrawals_root: block.header().withdrawals_root(),
            blob_gas_used: block.header().blob_gas_used(),
            excess_blob_gas: block.header().excess_blob_gas(),
            parent_beacon_block_root: block.header().parent_beacon_block_root(),
            requests_hash: block.header().requests_hash(),
            block_access_list_hash: block.header().block_access_list_hash(),
            slot_number: None,
        },
        hash: block.hash(),
        total_difficulty: None,
        size: None,
    }
}

type TraceEntry = (
    Vec<crate::debank::DebankTrace>,
    Vec<crate::debank::DebankTrace>,
    Vec<crate::debank::DebankEvent>,
    Vec<crate::debank::DebankEvent>,
);

#[derive(Debug)]
struct TracedBlockOutput {
    trace_entries: Vec<TraceEntry>,
    state_diff: BlockStorageDiff,
    deployments: Vec<SystemContractDeployment>,
    storage_contracts: Vec<alloy_primitives::Address>,
}

async fn trace_all_block<Eth>(
    eth: &Eth,
    block: Arc<RecoveredBlock<BlockTy<Eth::Primitives>>>,
) -> Result<TracedBlockOutput, Eth::Error>
where
    Eth: TraceExt + RpcNodeCore + 'static,
    Eth::Error: FromEthApiError,
    <Eth as RpcNodeCore>::Provider: BlockHashReader + ChangeSetReader + StorageChangeSetReader,
    reth_evm::BlockEnvFor<Eth::Evm>: Block,
{
    let block_hash = block.hash();
    let parent_hash = block.parent_hash();
    let (evm_env, _) = eth.evm_env_at(block_hash.into()).await?;

    eth.spawn_blocking_io_fut(move |this| async move {
        let block_number: u64 = evm_env.block_env.number().saturating_to();

        let exec_state = this.state_at_block_id(parent_hash.into()).await?;
        let mut db: StateCacheDb = State::builder()
            .with_database(StateProviderDatabase::new(exec_state.into_evm_state_provider()))
            .with_bundle_update()
            .build();

        let log_index_cell = std::cell::RefCell::new(0usize);

        let mut trace_cfg = TracingInspectorConfig::default_parity()
            .set_steps(true)
            .set_record_logs(true)
            .set_exclude_precompile_calls(false);
        trace_cfg.record_opcodes_filter = Some(OpcodeFilter::new().enabled(OpCode::SSTORE));

        // Replay through the block executor instead of a bare EVM. The executor applies the
        // block's pre-execution changes and the per-transaction changes on top of each EVM
        // result (post-exec gas refunds), and it does not run the synthetic post-exec
        // transaction through the EVM.
        let mut trace_entries: Vec<TraceEntry> =
            Vec::with_capacity(block.body().transactions().len());
        {
            let mut executor = this.inspected_block_executor(
                &block,
                &mut db,
                evm_env,
                TracingInspector::new(trace_cfg),
            )?;
            executor.evm_mut().enable_inspector();

            for tx in block.transactions_recovered() {
                let output = executor
                    .execute_transaction_without_commit(tx)
                    .map_err(Eth::Error::from_eth_err)?;
                let (_, inspector, _) = executor.evm_mut().components_mut();
                let inspector = core::mem::replace(inspector, TracingInspector::new(trace_cfg));
                // The post-exec transaction is not reported. The inspector never saw it, which
                // leaves only the empty root node of a fresh trace arena, and that node must not
                // become a trace.
                if tx.ty() != POST_EXEC_TX_TYPE_ID {
                    trace_entries.push(build_debank_traces(
                        *tx.tx_hash(),
                        inspector.into_traces(),
                        &log_index_cell,
                    ));
                }
                executor.commit_transaction(output);
            }
        }

        db.merge_transitions(BundleRetention::PlainState);
        let bundle = db.take_bundle();
        let post_state = this.state_at_block_id(block_hash.into()).await?;

        // Database changesets are indexed by canonical block number only; skip them when tracing a
        // non-canonical side-branch block by hash so another branch's changesets never leak in.
        let is_canonical =
            this.provider().block_hash(block_number).map_err(Eth::Error::from_eth_err)? ==
                Some(block_hash);
        let (account_changesets, storage_changesets) = if is_canonical {
            (
                this.provider()
                    .account_block_changeset(block_number)
                    .map_err(Eth::Error::from_eth_err)?,
                this.provider()
                    .storage_changeset(block_number)
                    .map_err(Eth::Error::from_eth_err)?,
            )
        } else {
            (Vec::new(), Vec::new())
        };

        let diff_output = BlockStorageDiff::from_block_changes(
            &bundle,
            account_changesets,
            storage_changesets,
            &db.database,
            StateProviderDatabase::new(post_state.into_evm_state_provider()),
        )
        .map_err(|err| {
            Eth::Error::from_eth_err(EthApiError::EvmCustom(format!(
                "failed to build state diff from changesets: {err}"
            )))
        })?;
        Ok(TracedBlockOutput {
            trace_entries,
            state_diff: diff_output.state_diff,
            deployments: diff_output.deployments,
            storage_contracts: diff_output.storage_contracts,
        })
    })
    .await
}
