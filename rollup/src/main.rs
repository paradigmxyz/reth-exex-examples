//! Example of a simple rollup that derives its state from the L1 chain by executing transactions,
//! processing deposits and storing all related data in an SQLite database.
//!
//! The rollup contract accepts blocks of transactions and deposits of ETH and is deployed on
//! Holesky at [ROLLUP_CONTRACT_ADDRESS], see <https://github.com/init4tech/zenith/blob/e0481e930947513166881a83e276b316c2f38502/src/Zenith.sol>.

use alloy_consensus::Transaction;
use alloy_genesis::Genesis;
use alloy_primitives::{address, Address, B256, U256};
use alloy_sol_types::{sol, EventTopic, SolCall, SolEventInterface};
use db::Database;
use execution::execute_block;
use futures_util::TryStreamExt;
use once_cell::sync::Lazy;
use reth::api::{BlockBody, NodeTypes};
use reth_chainspec::{ChainSpec, ChainSpecBuilder};
use reth_ethereum_primitives::{Block, EthPrimitives, TransactionSigned};
use reth_execution_types::Chain;
use reth_exex::{ExExContext, ExExEvent};
use reth_node_api::FullNodeComponents;
use reth_node_ethereum::EthereumNode;
use reth_primitives_traits::RecoveredBlock;
use reth_tracing::tracing::{error, info};
use rusqlite::Connection;
use std::sync::Arc;

mod db;
mod execution;

sol!(RollupContract, "rollup_abi.json");
use RollupContract::RollupContractEvents;

const DATABASE_PATH: &str = "rollup.db";
const ROLLUP_CONTRACT_ADDRESS: Address = address!("97C0E40c6B5bb5d4fa3e2AA1C6b8bC7EA5ECAe31");
const ROLLUP_SUBMITTER_ADDRESS: Address = address!("5b0517Dc94c413a5871536872605522E54C85a03");
const CHAIN_ID: u64 = 17001;
static CHAIN_SPEC: Lazy<Arc<ChainSpec>> = Lazy::new(|| {
    Arc::new(
        ChainSpecBuilder::default()
            .chain(CHAIN_ID.into())
            .genesis(Genesis::clique_genesis(CHAIN_ID, ROLLUP_SUBMITTER_ADDRESS))
            .shanghai_activated()
            .build(),
    )
});

struct Rollup<Node: FullNodeComponents> {
    ctx: ExExContext<Node>,
    db: Database,
}

impl<Node> Rollup<Node>
where
    Node: FullNodeComponents<Types: NodeTypes<Primitives = EthPrimitives>>,
{
    fn new(ctx: ExExContext<Node>, connection: Connection) -> eyre::Result<Self> {
        let db = Database::new(connection)?;
        Ok(Self { ctx, db })
    }

    async fn start(mut self) -> eyre::Result<()> {
        // Process all new chain state notifications
        while let Some(notification) = self.ctx.notifications.try_next().await? {
            if let Some(reverted_chain) = notification.reverted_chain() {
                self.revert(&reverted_chain)?;
            }

            if let Some(committed_chain) = notification.committed_chain() {
                self.commit(&committed_chain).await?;
                self.ctx
                    .events
                    .send(ExExEvent::FinishedHeight(committed_chain.tip().num_hash()))?;
            }
        }

        Ok(())
    }

    /// Process a new chain commit.
    ///
    /// This function decodes all transactions to the rollup contract into events, executes the
    /// corresponding actions and inserts the results into the database.
    async fn commit(&mut self, chain: &Chain) -> eyre::Result<()> {
        let events = decode_chain_into_rollup_events(chain);

        for (_, tx, event) in events {
            match event {
                // A new block is submitted to the rollup contract.
                // The block is executed on top of existing rollup state and committed into the
                // database.
                RollupContractEvents::BlockSubmitted(RollupContract::BlockSubmitted {
                    header: header_hash,
                    blockDataHash,
                    ..
                }) => {
                    let Some(RollupContract::submitBlockCall { header, blockData, .. }) =
                        decode_submit_block_call(tx, header_hash)
                    else {
                        error!(
                            tx_hash = %tx.hash(),
                            "The transaction input is not the call that submitted the block"
                        );
                        continue;
                    };

                    match execute_block(
                        &mut self.db,
                        self.ctx.pool(),
                        tx,
                        &header,
                        blockData,
                        blockDataHash,
                    )
                    .await
                    {
                        Ok((block, bundle, _, _)) => {
                            self.db.insert_block_with_bundle(&block, bundle)?;
                            info!(
                                tx_hash = %tx.hash(),
                                chain_id = %header.rollupChainId,
                                sequence = %header.sequence,
                                transactions = block.body().transactions.len(),
                                "Block submitted, executed and inserted into database"
                            );
                        }
                        Err(err) => {
                            error!(
                                %err,
                                tx_hash = %tx.hash(),
                                chain_id = %header.rollupChainId,
                                sequence = %header.sequence,
                                "Failed to execute block"
                            );
                        }
                    }
                }
                // A deposit of ETH to the rollup contract. The deposit is added to the recipient's
                // balance and committed into the database.
                RollupContractEvents::Enter(RollupContract::Enter {
                    rollupChainId,
                    token,
                    rollupRecipient,
                    amount,
                }) => {
                    if rollupChainId != U256::from(CHAIN_ID) {
                        error!(tx_hash = %tx.hash(), "Invalid rollup chain ID");
                        continue;
                    }
                    if token != Address::ZERO {
                        error!(tx_hash = %tx.hash(), "Only ETH deposits are supported");
                        continue;
                    }

                    self.db.upsert_account(rollupRecipient, |account| {
                        let mut account = account.unwrap_or_default();
                        account.balance += amount;
                        Ok(account)
                    })?;

                    info!(
                        tx_hash = %tx.hash(),
                        %amount,
                        recipient = %rollupRecipient,
                        "Deposit",
                    );
                }
                _ => (),
            }
        }

        Ok(())
    }

    /// Process a chain revert.
    ///
    /// This function decodes all transactions to the rollup contract into events, reverts the
    /// corresponding actions and updates the database.
    fn revert(&mut self, chain: &Chain) -> eyre::Result<()> {
        let mut events = decode_chain_into_rollup_events(chain);
        // Reverse the order of events to start reverting from the tip
        events.reverse();

        for (_, tx, event) in events {
            match event {
                // The block is reverted from the database.
                RollupContractEvents::BlockSubmitted(RollupContract::BlockSubmitted {
                    header: header_hash,
                    ..
                }) => {
                    let Some(RollupContract::submitBlockCall { header, .. }) =
                        decode_submit_block_call(tx, header_hash)
                    else {
                        error!(
                            tx_hash = %tx.hash(),
                            "The transaction input is not the call that submitted the block"
                        );
                        continue;
                    };

                    // Blocks of other rollups and blocks that failed to execute were not stored.
                    // The contract accepts a sequence only once per chain ID, so a stored block
                    // with this sequence is the reverted one.
                    if header.rollupChainId != U256::from(CHAIN_ID)
                        || self.db.get_block(header.sequence)?.is_none()
                    {
                        info!(
                            tx_hash = %tx.hash(),
                            chain_id = %header.rollupChainId,
                            sequence = %header.sequence,
                            "Block was not stored, nothing to revert"
                        );
                        continue;
                    }

                    self.db.revert_tip_block(header.sequence)?;
                    info!(
                        tx_hash = %tx.hash(),
                        chain_id = %header.rollupChainId,
                        sequence = %header.sequence,
                        "Block reverted"
                    );
                }
                // The deposit is subtracted from the recipient's balance.
                RollupContractEvents::Enter(RollupContract::Enter {
                    rollupChainId,
                    token,
                    rollupRecipient,
                    amount,
                }) => {
                    if rollupChainId != U256::from(CHAIN_ID) {
                        error!(tx_hash = %tx.hash(), "Invalid rollup chain ID");
                        continue;
                    }
                    if token != Address::ZERO {
                        error!(tx_hash = %tx.hash(), "Only ETH deposits are supported");
                        continue;
                    }

                    self.db.upsert_account(rollupRecipient, |account| {
                        let mut account = account.ok_or(eyre::eyre!("account not found"))?;
                        account.balance -= amount;
                        Ok(account)
                    })?;

                    info!(
                        tx_hash = %tx.hash(),
                        %amount,
                        recipient = %rollupRecipient,
                        "Deposit reverted",
                    );
                }
                _ => (),
            }
        }

        Ok(())
    }
}

/// Decode chain of blocks into a flattened list of receipt logs, filter only transactions to the
/// Rollup contract [ROLLUP_CONTRACT_ADDRESS] and extract [RollupContractEvents].
fn decode_chain_into_rollup_events(
    chain: &Chain,
) -> Vec<(&RecoveredBlock<Block>, &TransactionSigned, RollupContractEvents)> {
    chain
        // Get all blocks and receipts
        .blocks_and_receipts()
        // Get all receipts
        .flat_map(|(block, receipts)| {
            block
                .body()
                .transactions_iter()
                .zip(receipts.iter())
                .map(move |(tx, receipt)| (block, tx, receipt))
        })
        // Get all logs from rollup contract
        .flat_map(|(block, tx, receipt)| {
            receipt
                .logs
                .iter()
                .filter(|log| log.address == ROLLUP_CONTRACT_ADDRESS)
                .map(move |log| (block, tx, log))
        })
        // Decode and filter rollup events
        .filter_map(|(block, tx, log)| {
            RollupContractEvents::decode_raw_log(log.topics(), &log.data.data)
                .ok()
                .map(|event| (block.as_ref(), tx, event))
        })
        .collect()
}

/// Decode the call that submitted the block with the given header hash to the rollup contract.
///
/// Returns `None` if the input of the transaction is not this call. This is the case if another
/// contract submitted the block and did not pass its own input on.
fn decode_submit_block_call(
    tx: &TransactionSigned,
    header_hash: B256,
) -> Option<RollupContract::submitBlockCall> {
    RollupContract::submitBlockCall::abi_decode(tx.input())
        .ok()
        .filter(|call| Zenith::BlockHeader::encode_topic(&call.header).0 == header_hash)
}

fn main() -> eyre::Result<()> {
    reth::cli::Cli::parse_args().run(|builder, _| async move {
        let handle = builder
            .node(EthereumNode::default())
            .install_exex("Rollup", move |ctx| async {
                let connection = Connection::open(DATABASE_PATH)?;

                Ok(Rollup::new(ctx, connection)?.start())
            })
            .launch_with_debug_capabilities()
            .await?;

        handle.wait_for_node_exit().await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::TxLegacy;
    use alloy_eips::eip7685::Requests;
    use alloy_primitives::{bytes, keccak256, Bytes, Log, TxKind};
    use alloy_rlp::EMPTY_LIST_CODE;
    use alloy_sol_types::{SolEvent, SolValue};
    use reth::api::Block as _;
    use reth_ethereum_primitives::{BlockBody, Receipt, Transaction, TxType};
    use reth_execution_types::ExecutionOutcome;
    use reth_exex_test_utils::test_exex_context;
    use reth_primitives_traits::Header;
    use reth_testing_utils::generators::{self, sign_tx_with_key_pair};
    use std::collections::BTreeMap;

    /// Data of a rollup block without transactions.
    const BLOCK_DATA: [u8; 1] = [EMPTY_LIST_CODE];
    const GAS_LIMIT: U256 = U256::from_limbs([30_000_000, 0, 0, 0]);

    /// Construct the input of a transaction that submits a rollup block without transactions, and
    /// the hash of the header.
    fn submit_block(chain_id: u64, sequence: u64, gas_limit: U256) -> (Bytes, B256) {
        let header = Zenith::BlockHeader {
            rollupChainId: U256::from(chain_id),
            sequence: U256::from(sequence),
            confirmBy: U256::ZERO,
            gasLimit: gas_limit,
            rewardAddress: ROLLUP_SUBMITTER_ADDRESS,
        };
        let header_hash = keccak256(header.abi_encode());
        let call = RollupContract::submitBlockCall {
            header,
            blockDataHash: keccak256(BLOCK_DATA),
            v: 0,
            r: B256::ZERO,
            s: B256::ZERO,
            blockData: BLOCK_DATA.into(),
        };
        (call.abi_encode().into(), header_hash)
    }

    /// Given the recipients and inputs of L1 transactions and the hashes of the headers that they
    /// submit, construct a chain with one block. Each transaction emits a
    /// [`RollupContract::BlockSubmitted`] event.
    fn construct_chain(transactions: Vec<(Address, (Bytes, B256))>) -> Chain {
        let key_pair = generators::generate_key(&mut generators::rng());
        let (transactions, receipts) = transactions
            .into_iter()
            .map(|(to, (input, header_hash))| {
                let to = TxKind::Call(to);
                let tx = Transaction::Legacy(TxLegacy { to, input, ..Default::default() });
                let event = RollupContract::BlockSubmitted {
                    sequencer: ROLLUP_SUBMITTER_ADDRESS,
                    header: header_hash,
                    blockDataHash: keccak256(BLOCK_DATA),
                };
                let receipt = Receipt {
                    tx_type: TxType::Legacy,
                    success: true,
                    cumulative_gas_used: 0,
                    logs: vec![Log {
                        address: ROLLUP_CONTRACT_ADDRESS,
                        data: event.encode_log_data(),
                    }],
                };
                (sign_tx_with_key_pair(key_pair, tx), receipt)
            })
            .unzip();
        let block = Block {
            header: Header::default(),
            body: BlockBody { transactions, ..Default::default() },
        }
        .seal_slow()
        .try_recover()
        .unwrap();
        let outcome =
            ExecutionOutcome::new(Default::default(), vec![receipts], 0, vec![Requests::default()]);
        Chain::new(vec![block], outcome, BTreeMap::new())
    }

    #[tokio::test]
    async fn reverts_only_stored_blocks() -> eyre::Result<()> {
        let (ctx, _handle) = test_exex_context().await?;
        let mut rollup = Rollup::new(ctx, Connection::open_in_memory()?)?;

        let stored =
            construct_chain(vec![(ROLLUP_CONTRACT_ADDRESS, submit_block(CHAIN_ID, 0, GAS_LIMIT))]);
        rollup.commit(&stored).await?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_some());

        let not_stored = construct_chain(vec![
            // The gas limit is too large, so the block can't be executed.
            (ROLLUP_CONTRACT_ADDRESS, submit_block(CHAIN_ID, 1, U256::MAX)),
            // The block belongs to another rollup.
            (ROLLUP_CONTRACT_ADDRESS, submit_block(CHAIN_ID + 1, 0, GAS_LIMIT)),
        ]);
        rollup.commit(&not_stored).await?;
        assert!(rollup.db.get_block(U256::from(1))?.is_none());
        rollup.revert(&not_stored)?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_some());

        rollup.revert(&stored)?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_none());

        Ok(())
    }

    #[tokio::test]
    async fn stores_block_forwarded_by_other_contract() -> eyre::Result<()> {
        let (ctx, _handle) = test_exex_context().await?;
        let mut rollup = Rollup::new(ctx, Connection::open_in_memory()?)?;

        // The other contract passes its input on to the rollup contract.
        let chain = construct_chain(vec![(
            Address::with_last_byte(1),
            submit_block(CHAIN_ID, 0, GAS_LIMIT),
        )]);
        rollup.commit(&chain).await?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_some());

        rollup.revert(&chain)?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_none());

        Ok(())
    }

    #[tokio::test]
    async fn skips_blocks_with_header_missing_in_input() -> eyre::Result<()> {
        let (ctx, _handle) = test_exex_context().await?;
        let mut rollup = Rollup::new(ctx, Connection::open_in_memory()?)?;

        let (input, header_hash) = submit_block(CHAIN_ID, 0, GAS_LIMIT);
        let enter = RollupContract::enter_0Call {
            rollupChainId: U256::from(CHAIN_ID),
            rollupRecipient: Address::ZERO,
            token: Address::with_last_byte(1),
            amount: U256::from(1),
        };
        let skipped = construct_chain(vec![
            (Address::with_last_byte(1), (bytes!("12345678"), header_hash)),
            // The other contract submitted a different header than the one in its input.
            (Address::with_last_byte(1), (input.clone(), B256::ZERO)),
            // The token contract submitted the block during the transfer.
            (ROLLUP_CONTRACT_ADDRESS, (enter.abi_encode().into(), header_hash)),
        ]);
        rollup.commit(&skipped).await?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_none());

        rollup
            .commit(&construct_chain(vec![(ROLLUP_CONTRACT_ADDRESS, (input, header_hash))]))
            .await?;
        rollup.revert(&skipped)?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_some());

        Ok(())
    }
}
