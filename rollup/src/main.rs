//! Example of a simple rollup that derives its state from the L1 chain by executing transactions,
//! processing deposits and storing all related data in an SQLite database in the node's data
//! directory. After a restart, it continues after the last L1 block that it processed.
//!
//! The rollup contract accepts blocks of transactions and deposits of ETH and is deployed on
//! Holesky at [ROLLUP_CONTRACT_ADDRESS], see <https://github.com/init4tech/zenith/blob/e0481e930947513166881a83e276b316c2f38502/src/Zenith.sol>.

use alloy_consensus::Transaction;
use alloy_eips::BlockNumHash;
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
use reth_exex::{ExExContext, ExExEvent, ExExHead};
use reth_node_api::FullNodeComponents;
use reth_node_ethereum::EthereumNode;
use reth_primitives_traits::RecoveredBlock;
use reth_provider::{BlockHashReader, ProviderError, StageCheckpointReader};
use reth_stages_types::StageId;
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
    fn new(mut ctx: ExExContext<Node>, connection: Connection) -> eyre::Result<Self> {
        let db = Database::new(connection)?;
        let l1_head = match db.get_l1_head()? {
            Some(l1_head) => l1_head,
            None => {
                // Start after the last L1 block that the node has executed. During a pipeline sync,
                // it is ahead of `ctx.head`. Store it, because the node can be killed before the
                // rollup has processed the next L1 blocks.
                let checkpoint = ctx.provider().get_stage_checkpoint(StageId::Execution)?;
                let number = checkpoint.unwrap_or_default().block_number;
                let hash = ctx
                    .provider()
                    .block_hash(number)?
                    .ok_or(ProviderError::HeaderNotFound(number.into()))?;
                let l1_head = BlockNumHash::new(number, hash);
                db.set_l1_head(l1_head)?;
                l1_head
            }
        };
        // If the node was killed before it persisted this L1 block, the stream first reverts it.
        ctx.set_notifications_with_head(ExExHead::new(l1_head));
        Ok(Self { ctx, db })
    }

    async fn start(mut self) -> eyre::Result<()> {
        // Process all new chain state notifications
        while let Some(notification) = self.ctx.notifications.try_next().await? {
            // A kill must not separate the changes of a notification from its last L1 block.
            self.db.begin_transaction()?;

            if let Some(reverted_chain) = notification.reverted_chain() {
                self.revert(&reverted_chain, notification.committed_chain().as_deref())?;
            }

            if let Some(committed_chain) = notification.committed_chain() {
                self.commit(&committed_chain).await?;
            }

            self.db.commit_transaction()?;

            if let Some(committed_chain) = notification.committed_chain() {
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
        let l1_head =
            self.db.get_l1_head()?.ok_or_else(|| eyre::eyre!("last L1 block not found"))?;
        // If L1 reorgs while reth reads the blocks that the rollup missed, the chain can contain
        // blocks of both branches.
        let connected = chain
            .blocks_iter()
            .zip(chain.blocks_iter().skip(1))
            .all(|(parent, block)| block.parent_hash == parent.hash());
        eyre::ensure!(
            connected
                && (chain.fork_block() == l1_head || chain.block_number(l1_head.hash).is_some()),
            "committed L1 blocks {:?} don't follow the last processed L1 block {l1_head:?}, restart the node to continue from it",
            chain.range()
        );

        // A node that falls behind syncs from the last L1 block that it persisted, so it commits
        // the later ones again without a revert. Skip the L1 blocks that are already processed.
        let events = decode_chain_into_rollup_events(chain)
            .into_iter()
            .filter(|(block, ..)| block.number > l1_head.number);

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
                            // The error can come from the database. If SQLite rolled back the
                            // transaction, the earlier changes of the notification are gone.
                            if !self.db.in_transaction() {
                                return Err(err);
                            }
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

        self.db.set_l1_head(chain.tip().num_hash())
    }

    /// Process a chain revert.
    ///
    /// This function decodes all transactions to the rollup contract into events, reverts the
    /// corresponding actions and updates the database. In a reorg, `new_chain` replaces the
    /// reverted chain.
    fn revert(&mut self, chain: &Chain, new_chain: Option<&Chain>) -> eyre::Result<()> {
        let l1_head =
            self.db.get_l1_head()?.ok_or_else(|| eyre::eyre!("last L1 block not found"))?;
        // If L1 reorgs while the rollup catches up, the rollup can already be on the new chain when
        // it gets the reorg.
        if new_chain.is_some_and(|new_chain| new_chain.block_number(l1_head.hash).is_some()) {
            return Ok(());
        }
        // If the node lost an L1 reorg, reth commits the replaced blocks again and then reverts the
        // blocks below them.
        eyre::ensure!(
            chain.block_number(l1_head.hash).is_some(),
            "reverted L1 blocks {:?} don't contain the last processed L1 block {l1_head:?}, restart the node to continue from it",
            chain.range()
        );

        let mut events = decode_chain_into_rollup_events(chain);
        // If the node got lost L1 blocks again in one notification and was killed before the rollup
        // stored it, reth reverts them all. Skip the L1 blocks that are not processed.
        events.retain(|(block, ..)| block.number <= l1_head.number);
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

                    // The rollup can have started after the L1 block of the deposit.
                    let Some(mut account) = self.db.get_account(rollupRecipient)? else {
                        info!(
                            tx_hash = %tx.hash(),
                            %amount,
                            recipient = %rollupRecipient,
                            "Deposit was not stored, nothing to revert"
                        );
                        continue;
                    };
                    account.balance -= amount;
                    self.db.upsert_account(rollupRecipient, |_| Ok(account))?;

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

        self.db.set_l1_head(chain.fork_block())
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
                // The last L1 block in the database is only valid for the chain of this node.
                let connection =
                    Connection::open(ctx.config.datadir().data_dir().join(DATABASE_PATH))?;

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
    use alloy_primitives::{bytes, keccak256, Bytes, Log, LogData, TxKind};
    use alloy_rlp::EMPTY_LIST_CODE;
    use alloy_sol_types::{SolEvent, SolValue};
    use reth::api::Block as _;
    use reth_ethereum_primitives::{BlockBody, Receipt, Transaction, TxType};
    use reth_execution_types::ExecutionOutcome;
    use reth_exex::{ExExNotification, ExExNotifications, Wal};
    use reth_exex_test_utils::{test_exex_context, PollOnce};
    use reth_primitives_traits::{BlockBody as _, Header};
    use reth_provider::{BlockWriter, DBProvider, DatabaseProviderFactory, StageCheckpointWriter};
    use reth_stages_types::StageCheckpoint;
    use reth_testing_utils::generators::{self, sign_tx_with_key_pair};
    use std::{collections::BTreeMap, pin::pin, thread, time::Duration};
    use tokio::sync::mpsc;

    /// Data of a rollup block without transactions.
    const BLOCK_DATA: [u8; 1] = [EMPTY_LIST_CODE];
    const GAS_LIMIT: U256 = U256::from_limbs([30_000_000, 0, 0, 0]);

    /// Construct the input of a transaction that submits a rollup block without transactions, and
    /// the event that the rollup contract emits.
    fn submit_block(chain_id: u64, sequence: u64, gas_limit: U256) -> (Bytes, LogData) {
        let header = Zenith::BlockHeader {
            rollupChainId: U256::from(chain_id),
            sequence: U256::from(sequence),
            confirmBy: U256::ZERO,
            gasLimit: gas_limit,
            rewardAddress: ROLLUP_SUBMITTER_ADDRESS,
        };
        let event = RollupContract::BlockSubmitted {
            sequencer: ROLLUP_SUBMITTER_ADDRESS,
            header: keccak256(header.abi_encode()),
            blockDataHash: keccak256(BLOCK_DATA),
        };
        let call = RollupContract::submitBlockCall {
            header,
            blockDataHash: keccak256(BLOCK_DATA),
            v: 0,
            r: B256::ZERO,
            s: B256::ZERO,
            blockData: BLOCK_DATA.into(),
        };
        (call.abi_encode().into(), event.encode_log_data())
    }

    /// Construct an L1 transaction that deposits ETH for the given recipient.
    fn deposit(recipient: Address, amount: u64) -> (Address, (Bytes, LogData)) {
        let event = RollupContract::Enter {
            rollupChainId: U256::from(CHAIN_ID),
            token: Address::ZERO,
            rollupRecipient: recipient,
            amount: U256::from(amount),
        };
        (ROLLUP_CONTRACT_ADDRESS, (Bytes::new(), event.encode_log_data()))
    }

    /// Given the recipients, inputs and events of L1 transactions, construct a chain with one block
    /// on top of the parent block.
    fn construct_chain(
        parent: BlockNumHash,
        transactions: Vec<(Address, (Bytes, LogData))>,
    ) -> Chain {
        let key_pair = generators::generate_key(&mut generators::rng());
        let (transactions, receipts) = transactions
            .into_iter()
            .map(|(to, (input, event))| {
                let to = TxKind::Call(to);
                let tx = Transaction::Legacy(TxLegacy { to, input, ..Default::default() });
                let receipt = Receipt {
                    tx_type: TxType::Legacy,
                    success: true,
                    cumulative_gas_used: 0,
                    logs: vec![Log { address: ROLLUP_CONTRACT_ADDRESS, data: event }],
                };
                (sign_tx_with_key_pair(key_pair, tx), receipt)
            })
            .unzip();
        let number = parent.number + 1;
        let body = BlockBody { transactions, ..Default::default() };
        let block = Block {
            header: Header {
                number,
                parent_hash: parent.hash,
                transactions_root: body.calculate_tx_root(),
                ..Default::default()
            },
            body,
        }
        .seal_slow()
        .try_recover()
        .unwrap();
        let outcome = ExecutionOutcome::new(
            Default::default(),
            vec![receipts],
            number,
            vec![Requests::default()],
        );
        Chain::new(vec![block], outcome, BTreeMap::new())
    }

    #[tokio::test]
    async fn reverts_only_stored_blocks() -> eyre::Result<()> {
        let (ctx, _handle) = test_exex_context().await?;
        let mut rollup = Rollup::new(ctx, Connection::open_in_memory()?)?;
        rollup.db.begin_transaction()?;

        let stored = construct_chain(
            rollup.ctx.head,
            vec![(ROLLUP_CONTRACT_ADDRESS, submit_block(CHAIN_ID, 0, GAS_LIMIT))],
        );
        rollup.commit(&stored).await?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_some());

        let not_stored = construct_chain(
            stored.tip().num_hash(),
            vec![
                // The gas limit is too large, so the block can't be executed.
                (ROLLUP_CONTRACT_ADDRESS, submit_block(CHAIN_ID, 1, U256::MAX)),
                // The block belongs to another rollup.
                (ROLLUP_CONTRACT_ADDRESS, submit_block(CHAIN_ID + 1, 0, GAS_LIMIT)),
            ],
        );
        rollup.commit(&not_stored).await?;
        assert!(rollup.db.get_block(U256::from(1))?.is_none());
        rollup.revert(&not_stored, None)?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_some());

        rollup.revert(&stored, None)?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_none());

        Ok(())
    }

    #[tokio::test]
    async fn stores_block_forwarded_by_other_contract() -> eyre::Result<()> {
        let (ctx, _handle) = test_exex_context().await?;
        let mut rollup = Rollup::new(ctx, Connection::open_in_memory()?)?;

        // The other contract passes its input on to the rollup contract.
        let chain = construct_chain(
            rollup.ctx.head,
            vec![(Address::with_last_byte(1), submit_block(CHAIN_ID, 0, GAS_LIMIT))],
        );
        rollup.commit(&chain).await?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_some());

        rollup.revert(&chain, None)?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_none());

        Ok(())
    }

    #[tokio::test]
    async fn skips_blocks_with_header_missing_in_input() -> eyre::Result<()> {
        let (ctx, _handle) = test_exex_context().await?;
        let mut rollup = Rollup::new(ctx, Connection::open_in_memory()?)?;

        let (input, event) = submit_block(CHAIN_ID, 0, GAS_LIMIT);
        let (_, other_event) = submit_block(CHAIN_ID, 1, GAS_LIMIT);
        let enter = RollupContract::enter_0Call {
            rollupChainId: U256::from(CHAIN_ID),
            rollupRecipient: Address::ZERO,
            token: Address::with_last_byte(1),
            amount: U256::from(1),
        };
        let transactions = vec![
            (Address::with_last_byte(1), (bytes!("12345678"), event.clone())),
            // The other contract submitted a different header than the one in its input.
            (Address::with_last_byte(1), (input.clone(), other_event)),
            // The token contract submitted the block during the transfer.
            (ROLLUP_CONTRACT_ADDRESS, (enter.abi_encode().into(), event.clone())),
        ];
        let skipped = construct_chain(rollup.ctx.head, transactions.clone());
        rollup.commit(&skipped).await?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_none());

        let stored = construct_chain(
            skipped.tip().num_hash(),
            vec![(ROLLUP_CONTRACT_ADDRESS, (input, event))],
        );
        rollup.commit(&stored).await?;
        let skipped = construct_chain(stored.tip().num_hash(), transactions);
        rollup.commit(&skipped).await?;
        rollup.revert(&skipped, None)?;
        assert!(rollup.db.get_block(U256::ZERO)?.is_some());

        Ok(())
    }

    #[tokio::test]
    async fn applies_l1_blocks_lost_by_the_node_once() -> eyre::Result<()> {
        let db_file = tempfile::NamedTempFile::new()?;
        let db = Database::new(Connection::open(&db_file)?)?;
        let recipient = Address::with_last_byte(1);
        let balance = |db: &Database| -> eyre::Result<_> {
            Ok(db.get_account(recipient)?.map(|account| account.balance))
        };

        let (ctx, handle) = test_exex_context().await?;
        let genesis = ctx.head;
        let chain = construct_chain(
            genesis,
            vec![
                deposit(recipient, 5),
                (ROLLUP_CONTRACT_ADDRESS, submit_block(CHAIN_ID, 0, GAS_LIMIT)),
            ],
        );
        let l1_head = chain.tip().num_hash();
        let notification = ExExNotification::ChainCommitted { new: Arc::new(chain) };

        let mut exex = Box::pin(Rollup::new(ctx, Connection::open(&db_file)?)?.start());
        handle.notifications_tx.send(notification.clone()).await?;
        exex.poll_once().await?;
        assert_eq!(db.get_l1_head()?, Some(l1_head));
        assert_eq!(balance(&db)?, Some(U256::from(5)));
        drop(exex);

        // The node was killed before it persisted the L1 block, so only its WAL contains the block.
        let (mut ctx, _handle) = test_exex_context().await?;
        let wal_directory = tempfile::tempdir()?;
        let wal = Wal::new(wal_directory.path())?;
        wal.commit(&notification)?;
        let (notifications_tx, notifications_rx) = mpsc::channel(1);
        ctx.notifications = ExExNotifications::new(
            genesis,
            ctx.provider().clone(),
            ctx.evm_config().clone(),
            notifications_rx,
            wal.handle(),
        );

        let mut exex = pin!(Rollup::new(ctx, Connection::open(&db_file)?)?.start());
        exex.poll_once().await?;
        assert_eq!(db.get_l1_head()?, Some(genesis));
        assert_eq!(balance(&db)?, Some(U256::ZERO));
        assert_eq!(db.get_block(U256::ZERO)?, None);

        // The node syncs the L1 block again.
        notifications_tx.send(notification).await?;
        exex.poll_once().await?;
        assert_eq!(db.get_l1_head()?, Some(l1_head));
        assert_eq!(balance(&db)?, Some(U256::from(5)));
        assert!(db.get_block(U256::ZERO)?.is_some());

        Ok(())
    }

    #[tokio::test]
    async fn continues_after_l1_block_of_first_start() -> eyre::Result<()> {
        let db_file = tempfile::NamedTempFile::new()?;
        let (ctx, _handle) = test_exex_context().await?;

        // The node was stopped during its first pipeline sync, so `ctx.head` is still the genesis.
        let chain = construct_chain(ctx.head, Vec::new());
        let l1_head = chain.tip().num_hash();
        let provider = ctx.provider().database_provider_rw()?;
        provider.insert_block(chain.tip())?;
        provider.save_stage_checkpoint(StageId::Execution, StageCheckpoint::new(l1_head.number))?;
        provider.commit()?;

        let rollup = Rollup::new(ctx, Connection::open(&db_file)?)?;
        assert_eq!(rollup.db.get_l1_head()?, Some(l1_head));

        // The last L1 block of the node is a different one at the next start.
        let (ctx, _handle) = test_exex_context().await?;
        let rollup = Rollup::new(ctx, Connection::open(&db_file)?)?;
        assert_eq!(rollup.db.get_l1_head()?, Some(l1_head));

        Ok(())
    }

    #[tokio::test]
    async fn stores_notifications_as_a_whole() -> eyre::Result<()> {
        let db_file = tempfile::NamedTempFile::new()?;
        let db = Database::new(Connection::open(&db_file)?)?;
        let recipient = Address::with_last_byte(1);

        let (ctx, handle) = test_exex_context().await?;
        let l1_head = ctx.head;
        let submit = (ROLLUP_CONTRACT_ADDRESS, submit_block(CHAIN_ID, 0, GAS_LIMIT));
        // The second submission of the same block stops the processing.
        let chain = construct_chain(l1_head, vec![deposit(recipient, 5), submit.clone(), submit]);

        let mut exex = Box::pin(Rollup::new(ctx, Connection::open(&db_file)?)?.start());
        handle.send_notification_chain_committed(chain).await?;
        assert_eq!(
            exex.poll_once().await.unwrap_err().to_string(),
            "UNIQUE constraint failed: block.number"
        );
        drop(exex);

        assert_eq!(db.get_l1_head()?, Some(l1_head));
        assert_eq!(db.get_account(recipient)?, None);
        assert_eq!(db.get_block(U256::ZERO)?, None);

        Ok(())
    }

    #[tokio::test]
    async fn does_not_wait_for_readers() -> eyre::Result<()> {
        let db_file = tempfile::NamedTempFile::new()?;
        let (ctx, handle) = test_exex_context().await?;
        let chain = construct_chain(ctx.head, Vec::new());
        let mut exex = pin!(Rollup::new(ctx, Connection::open(&db_file)?)?.start());

        // An open query keeps the tables locked for reads.
        let connection = Connection::open(&db_file)?;
        let mut statement = connection.prepare("SELECT name FROM sqlite_schema")?;
        let mut rows = statement.query([])?;
        assert!(rows.next()?.is_some());

        handle.send_notification_chain_committed(chain).await?;
        exex.poll_once().await?;

        Ok(())
    }

    #[tokio::test]
    async fn waits_for_other_writers() -> eyre::Result<()> {
        let db_file = tempfile::NamedTempFile::new()?;
        let (ctx, handle) = test_exex_context().await?;
        let chain = construct_chain(ctx.head, vec![deposit(Address::with_last_byte(1), 5)]);
        let mut exex = pin!(Rollup::new(ctx, Connection::open(&db_file)?)?.start());

        let connection = Connection::open(&db_file)?;
        connection.execute_batch("BEGIN IMMEDIATE")?;
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            connection.execute_batch("COMMIT")
        });

        handle.send_notification_chain_committed(chain).await?;
        exex.poll_once().await?;
        writer.join().unwrap()?;

        Ok(())
    }

    #[tokio::test]
    async fn skips_l1_blocks_committed_again() -> eyre::Result<()> {
        let (ctx, _handle) = test_exex_context().await?;
        let mut rollup = Rollup::new(ctx, Connection::open_in_memory()?)?;
        let recipient = Address::with_last_byte(1);

        let mut chain = construct_chain(rollup.ctx.head, vec![deposit(recipient, 5)]);
        rollup.commit(&chain).await?;
        let next = construct_chain(chain.tip().num_hash(), vec![deposit(recipient, 3)]);
        chain.append_chain(next).unwrap();
        rollup.commit(&chain).await?;

        assert_eq!(rollup.db.get_l1_head()?, Some(chain.tip().num_hash()));
        assert_eq!(
            rollup.db.get_account(recipient)?.map(|account| account.balance),
            Some(U256::from(8))
        );

        Ok(())
    }

    #[tokio::test]
    async fn reverts_only_processed_l1_blocks() -> eyre::Result<()> {
        let (ctx, _handle) = test_exex_context().await?;
        let mut rollup = Rollup::new(ctx, Connection::open_in_memory()?)?;
        let recipient = Address::with_last_byte(1);

        let mut chain = construct_chain(rollup.ctx.head, vec![deposit(recipient, 5)]);
        rollup.commit(&chain).await?;
        let next = construct_chain(chain.tip().num_hash(), vec![deposit(recipient, 3)]);
        chain.append_chain(next).unwrap();
        rollup.revert(&chain, None)?;

        assert_eq!(rollup.db.get_l1_head()?, Some(chain.fork_block()));
        assert_eq!(
            rollup.db.get_account(recipient)?.map(|account| account.balance),
            Some(U256::ZERO)
        );

        Ok(())
    }

    #[tokio::test]
    async fn replaces_reorged_l1_blocks() -> eyre::Result<()> {
        let db_file = tempfile::NamedTempFile::new()?;
        let db = Database::new(Connection::open(&db_file)?)?;
        let recipient = Address::with_last_byte(1);

        let (ctx, handle) = test_exex_context().await?;
        let old = construct_chain(ctx.head, vec![deposit(recipient, 5)]);
        let new = construct_chain(ctx.head, vec![deposit(recipient, 3)]);
        let l1_head = new.tip().num_hash();

        let mut exex = pin!(Rollup::new(ctx, Connection::open(&db_file)?)?.start());
        handle.send_notification_chain_committed(old.clone()).await?;
        exex.poll_once().await?;
        handle.send_notification_chain_reorged(old, new).await?;
        exex.poll_once().await?;

        assert_eq!(db.get_l1_head()?, Some(l1_head));
        assert_eq!(db.get_account(recipient)?.map(|account| account.balance), Some(U256::from(3)));

        Ok(())
    }

    #[tokio::test]
    async fn skips_reverts_of_unprocessed_l1_blocks() -> eyre::Result<()> {
        let db_file = tempfile::NamedTempFile::new()?;
        let db = Database::new(Connection::open(&db_file)?)?;
        let recipient = Address::with_last_byte(1);

        let (ctx, handle) = test_exex_context().await?;
        let replaced = construct_chain(
            BlockNumHash::new(0, B256::with_last_byte(1)),
            vec![deposit(recipient, 3)],
        );
        let mut chain = construct_chain(ctx.head, vec![deposit(recipient, 5)]);

        let mut exex = pin!(Rollup::new(ctx, Connection::open(&db_file)?)?.start());
        handle.send_notification_chain_committed(chain.clone()).await?;
        exex.poll_once().await?;

        // The rollup got the first block of the new chain before the reorg.
        let next = construct_chain(chain.tip().num_hash(), vec![deposit(recipient, 2)]);
        chain.append_chain(next).unwrap();
        let l1_head = chain.tip().num_hash();
        handle.send_notification_chain_reorged(replaced, chain).await?;
        exex.poll_once().await?;

        assert_eq!(db.get_l1_head()?, Some(l1_head));
        assert_eq!(db.get_account(recipient)?.map(|account| account.balance), Some(U256::from(7)));

        Ok(())
    }

    #[tokio::test]
    async fn skips_reverts_of_deposits_before_first_start() -> eyre::Result<()> {
        let (ctx, _handle) = test_exex_context().await?;
        let mut rollup = Rollup::new(ctx, Connection::open_in_memory()?)?;
        let recipient = Address::with_last_byte(1);

        let chain = construct_chain(rollup.ctx.head, vec![deposit(recipient, 5)]);
        rollup.db.set_l1_head(chain.tip().num_hash())?;
        rollup.revert(&chain, None)?;

        assert_eq!(rollup.db.get_l1_head()?, Some(chain.fork_block()));
        assert!(rollup.db.get_account(recipient)?.is_none());

        Ok(())
    }

    #[tokio::test]
    async fn rejects_replaced_l1_blocks() -> eyre::Result<()> {
        let (ctx, _handle) = test_exex_context().await?;
        let mut rollup = Rollup::new(ctx, Connection::open_in_memory()?)?;

        let chain = construct_chain(rollup.ctx.head, Vec::new());
        rollup.commit(&chain).await?;
        let l1_head = chain.tip().num_hash();

        let other = construct_chain(BlockNumHash::new(0, B256::with_last_byte(1)), Vec::new());
        assert_eq!(
            rollup.commit(&other).await.unwrap_err().to_string(),
            format!("committed L1 blocks 1..=1 don't follow the last processed L1 block {l1_head:?}, restart the node to continue from it")
        );
        assert_eq!(
            rollup.revert(&other, None).unwrap_err().to_string(),
            format!("reverted L1 blocks 1..=1 don't contain the last processed L1 block {l1_head:?}, restart the node to continue from it")
        );

        Ok(())
    }

    #[tokio::test]
    async fn rejects_l1_blocks_of_both_branches() -> eyre::Result<()> {
        let (ctx, _handle) = test_exex_context().await?;
        let mut rollup = Rollup::new(ctx, Connection::open_in_memory()?)?;
        let l1_head = rollup.ctx.head;

        // The parent of the second block is not the first one.
        let first = construct_chain(l1_head, Vec::new());
        let second = construct_chain(BlockNumHash::new(1, B256::with_last_byte(1)), Vec::new());
        let blocks = first.blocks_iter().chain(second.blocks_iter()).cloned();
        let chain = Chain::new(blocks, ExecutionOutcome::default(), BTreeMap::new());
        assert_eq!(
            rollup.commit(&chain).await.unwrap_err().to_string(),
            format!("committed L1 blocks 1..=2 don't follow the last processed L1 block {l1_head:?}, restart the node to continue from it")
        );

        Ok(())
    }

    #[tokio::test]
    async fn stops_if_transaction_was_rolled_back() -> eyre::Result<()> {
        let (ctx, _handle) = test_exex_context().await?;
        let mut rollup = Rollup::new(ctx, Connection::open_in_memory()?)?;

        // The gas limit is too large, so the block can't be executed. No transaction is open, as
        // after a database error that made SQLite roll it back.
        let chain = construct_chain(
            rollup.ctx.head,
            vec![(ROLLUP_CONTRACT_ADDRESS, submit_block(CHAIN_ID, 0, U256::MAX))],
        );
        assert_eq!(
            rollup.commit(&chain).await.unwrap_err().to_string(),
            "Uint<256> value is too large for u64"
        );
        assert_eq!(rollup.db.get_l1_head()?, Some(rollup.ctx.head));

        Ok(())
    }
}
