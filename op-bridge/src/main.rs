use alloy_primitives::{address, Address};
use alloy_sol_types::{sol, SolEventInterface};
use futures::{Future, FutureExt, TryStreamExt};
use reth::api::{BlockBody, NodeTypes};
use reth_ethereum_primitives::{Block, EthPrimitives, TransactionSigned};
use reth_execution_types::Chain;
use reth_exex::{ExExContext, ExExEvent};
use reth_node_api::FullNodeComponents;
use reth_node_ethereum::EthereumNode;
use reth_primitives_traits::{Log, RecoveredBlock};
use reth_tracing::tracing::info;
use rusqlite::Connection;

sol!(L1StandardBridge, "l1_standard_bridge_abi.json");
use crate::L1StandardBridge::{ETHBridgeFinalized, ETHBridgeInitiated, L1StandardBridgeEvents};

const OP_BRIDGES: [Address; 6] = [
    address!("3154Cf16ccdb4C6d922629664174b904d80F2C35"),
    address!("3a05E5d33d7Ab3864D53aaEc93c8301C1Fa49115"),
    address!("697402166Fbf2F22E970df8a6486Ef171dbfc524"),
    address!("99C9fc46f92E8a1c0deC1b1747d010903E884bE1"),
    address!("735aDBbE72226BD52e818E7181953f42E3b0FF21"),
    address!("3B95bC951EE0f553ba487327278cAc44f29715E5"),
];

/// Initializes the ExEx.
///
/// Opens up a SQLite database and creates the tables (if they don't exist).
async fn init<Node>(
    ctx: ExExContext<Node>,
    mut connection: Connection,
) -> eyre::Result<impl Future<Output = eyre::Result<()>>>
where
    Node: FullNodeComponents<Types: NodeTypes<Primitives = EthPrimitives>>,
{
    create_tables(&mut connection)?;

    Ok(op_bridge_exex(ctx, connection))
}

/// Create SQLite tables if they do not exist.
fn create_tables(connection: &mut Connection) -> rusqlite::Result<()> {
    // Create deposits and withdrawals tables
    create_events_table(connection, "deposits")?;
    create_events_table(connection, "withdrawals")?;

    // Create a bridge contract addresses table and insert known ones with their respective
    // names
    connection.execute(
        r#"
            CREATE TABLE IF NOT EXISTS contracts (
                id              INTEGER PRIMARY KEY,
                address         TEXT NOT NULL UNIQUE,
                name            TEXT NOT NULL
            );
            "#,
        (),
    )?;
    connection.execute(
        r#"
            INSERT OR IGNORE INTO contracts (address, name)
            VALUES
                ('0x3154Cf16ccdb4C6d922629664174b904d80F2C35', 'Base'),
                ('0x3a05E5d33d7Ab3864D53aaEc93c8301C1Fa49115', 'Blast'),
                ('0x697402166Fbf2F22E970df8a6486Ef171dbfc524', 'Blast'),
                ('0x99C9fc46f92E8a1c0deC1b1747d010903E884bE1', 'Optimism'),
                ('0x735aDBbE72226BD52e818E7181953f42E3b0FF21', 'Mode'),
                ('0x3B95bC951EE0f553ba487327278cAc44f29715E5', 'Manta');
            "#,
        (),
    )?;

    info!("Initialized database tables");

    Ok(())
}

/// Create a SQLite table for bridge events if it does not exist.
///
/// A transaction can emit several events, so the log index is part of the key. Tables of earlier
/// versions have no log index and allow only one event per transaction. SQLite can't change the
/// constraints of a table, so such a table is created again with the same rows. Their log index
/// stays `NULL`, because it was not stored.
fn create_events_table(connection: &mut Connection, table: &str) -> rusqlite::Result<()> {
    let db_tx = connection.transaction()?;

    let is_old_table = db_tx.query_row(
        "SELECT COUNT(*) > 0 AND SUM(name = 'log_index') = 0 FROM pragma_table_info(?)",
        (table,),
        |row| row.get::<_, bool>(0),
    )?;
    if is_old_table {
        db_tx.execute_batch(&format!(
            r#"
            CREATE TEMP TABLE old_{table} AS SELECT * FROM {table};
            DROP TABLE {table};
            "#
        ))?;
    }

    db_tx.execute_batch(&format!(
        r#"
            CREATE TABLE IF NOT EXISTS {table} (
                id               INTEGER PRIMARY KEY,
                block_number     INTEGER NOT NULL,
                tx_hash          TEXT NOT NULL,
                contract_address TEXT NOT NULL,
                "from"           TEXT NOT NULL,
                "to"             TEXT NOT NULL,
                amount           TEXT NOT NULL,
                log_index        INTEGER,
                UNIQUE (tx_hash, log_index)
            );
            CREATE INDEX IF NOT EXISTS {table}_block_number ON {table} (block_number);
            "#
    ))?;

    if is_old_table {
        db_tx.execute_batch(&format!(
            r#"
            INSERT INTO {table} (id, block_number, tx_hash, contract_address, "from", "to", amount)
            SELECT id, block_number, tx_hash, contract_address, "from", "to", amount
            FROM temp.old_{table};
            DROP TABLE temp.old_{table};
            "#
        ))?;
        info!(table, "Added the log index to the database table");
    }

    db_tx.commit()
}

/// An example of ExEx that listens to ETH bridging events from OP Stack chains
/// and stores deposits and withdrawals in a SQLite database.
async fn op_bridge_exex<Node>(
    mut ctx: ExExContext<Node>,
    mut connection: Connection,
) -> eyre::Result<()>
where
    Node: FullNodeComponents<Types: NodeTypes<Primitives = EthPrimitives>>,
{
    // Process all new chain state notifications
    while let Some(notification) = ctx.notifications.try_next().await? {
        // Revert all deposits and withdrawals
        if let Some(reverted_chain) = notification.reverted_chain() {
            let events = decode_chain_into_events(&reverted_chain);

            let mut deposits = 0;
            let mut withdrawals = 0;

            for (_, tx, _, _, event) in events {
                match event {
                    // L1 -> L2 deposit
                    L1StandardBridgeEvents::ETHBridgeInitiated(ETHBridgeInitiated { .. }) => {
                        let deleted = connection.execute(
                            "DELETE FROM deposits WHERE tx_hash = ?;",
                            (tx.hash().to_string(),),
                        )?;
                        deposits += deleted;
                    }
                    // L2 -> L1 withdrawal
                    L1StandardBridgeEvents::ETHBridgeFinalized(ETHBridgeFinalized { .. }) => {
                        let deleted = connection.execute(
                            "DELETE FROM withdrawals WHERE tx_hash = ?;",
                            (tx.hash().to_string(),),
                        )?;
                        withdrawals += deleted;
                    }
                    _ => continue,
                }
            }

            info!(block_range = ?reverted_chain.range(), %deposits, %withdrawals, "Reverted chain events");
        }

        // Insert all new deposits and withdrawals
        if let Some(committed_chain) = notification.committed_chain() {
            let events = decode_chain_into_events(&committed_chain);

            // If the node was killed before it persisted its latest blocks, their events are still
            // stored, and the node now commits these blocks again or replaces them. Check for such
            // events first, because a `DELETE` waits for all readers even if it deletes nothing.
            // Check outside of the transaction, because one that starts with a read fails if
            // another connection is writing, instead of waiting for it.
            let range = committed_chain.range();
            let has_lost_blocks = connection.query_row(
                r#"
                SELECT EXISTS (SELECT 1 FROM deposits WHERE block_number >= ?1)
                    OR EXISTS (SELECT 1 FROM withdrawals WHERE block_number >= ?1);
                "#,
                (range.start(),),
                |row| row.get::<_, bool>(0),
            )?;

            let db_tx = connection.transaction()?;
            if has_lost_blocks {
                for table in ["deposits", "withdrawals"] {
                    db_tx.execute(
                        &format!("DELETE FROM {table} WHERE block_number >= ?;"),
                        (range.start(),),
                    )?;
                }
            }

            let mut deposits = 0;
            let mut withdrawals = 0;

            for (block, tx, log_index, log, event) in events {
                match event {
                    // L1 -> L2 deposit
                    L1StandardBridgeEvents::ETHBridgeInitiated(ETHBridgeInitiated {
                        amount,
                        from,
                        to,
                        ..
                    }) => {
                        let inserted = db_tx.execute(
                                r#"
                                INSERT INTO deposits (block_number, tx_hash, contract_address, "from", "to", amount, log_index)
                                VALUES (?, ?, ?, ?, ?, ?, ?)
                                "#,
                                (
                                    block.number,
                                    tx.hash().to_string(),
                                    log.address.to_string(),
                                    from.to_string(),
                                    to.to_string(),
                                    amount.to_string(),
                                    log_index,
                                ),
                            )?;
                        deposits += inserted;
                    }
                    // L2 -> L1 withdrawal
                    L1StandardBridgeEvents::ETHBridgeFinalized(ETHBridgeFinalized {
                        amount,
                        from,
                        to,
                        ..
                    }) => {
                        let inserted = db_tx.execute(
                                r#"
                                INSERT INTO withdrawals (block_number, tx_hash, contract_address, "from", "to", amount, log_index)
                                VALUES (?, ?, ?, ?, ?, ?, ?)
                                "#,
                                (
                                    block.number,
                                    tx.hash().to_string(),
                                    log.address.to_string(),
                                    from.to_string(),
                                    to.to_string(),
                                    amount.to_string(),
                                    log_index,
                                ),
                            )?;
                        withdrawals += inserted;
                    }
                    _ => continue,
                };
            }

            db_tx.commit()?;

            info!(block_range = ?range, %deposits, %withdrawals, "Committed chain events");

            // Send a finished height event, signaling the node that we don't need any blocks below
            // this height anymore
            ctx.events.send(ExExEvent::FinishedHeight(committed_chain.tip().num_hash()))?;
        }
    }

    Ok(())
}

/// Decode chain of blocks into a flattened list of receipt logs with their index in the block, and
/// filter only [L1StandardBridgeEvents].
fn decode_chain_into_events(
    chain: &Chain,
) -> impl Iterator<
    Item = (&RecoveredBlock<Block>, &TransactionSigned, usize, &Log, L1StandardBridgeEvents),
> {
    chain
        // Get all blocks and receipts
        .blocks_and_receipts()
        // Get all logs, numbered per block
        .flat_map(|(block, receipts)| {
            block
                .body()
                .transactions_iter()
                .zip(receipts.iter())
                .flat_map(|(tx, receipt)| receipt.logs.iter().map(move |log| (tx, log)))
                .enumerate()
                .map(move |(log_index, (tx, log))| (block, tx, log_index, log))
        })
        // Get all logs from expected bridge contracts
        .filter(|(_, _, _, log)| OP_BRIDGES.contains(&log.address))
        // Decode and filter bridge events
        .filter_map(|(block, tx, log_index, log)| {
            L1StandardBridgeEvents::decode_raw_log(log.topics(), &log.data.data)
                .ok()
                .map(|event| (block.as_ref(), tx, log_index, log, event))
        })
}

fn main() -> eyre::Result<()> {
    reth::cli::Cli::parse_args().run(|builder, _| async move {
        let handle = builder
            .node(EthereumNode::default())
            .install_exex("OPBridge", move |ctx| {
                // Rust seems to trigger a bogus higher-ranked lifetime error when using
                // just an async closure here -- using `spawn_blocking` avoids this
                // particular issue.
                //
                // To avoid the higher ranked lifetime error we use `spawn_blocking`
                // which will move the closure to another blocking-allowed thread,
                // then execute.
                //
                // Source: https://github.com/vados-cosmonic/wasmCloud/commit/440e8c377f6b02f45eacb02692e4d2fabd53a0ec
                tokio::task::spawn_blocking(move || {
                    tokio::runtime::Handle::current().block_on(async move {
                        let connection = Connection::open("op_bridge.db")?;
                        init(ctx, connection).await
                    })
                })
                .map(|result| result.map_err(Into::into).and_then(|result| result))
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
    use alloy_primitives::{Address, TxKind, U256};
    use alloy_sol_types::SolEvent;
    use reth::api::Block as _;
    use reth_ethereum_primitives::{
        Block, BlockBody, Receipt, Transaction, TransactionSigned, TxType,
    };
    use reth_execution_types::{Chain, ExecutionOutcome};
    use reth_exex_test_utils::{test_exex_context, PollOnce};
    use reth_primitives_traits::{Header, Log};
    use reth_testing_utils::generators::sign_tx_with_random_key_pair;
    use rusqlite::Connection;
    use std::{collections::BTreeMap, pin::pin, thread, time::Duration};

    /// Given the address of a bridge contract and an event, construct a transaction signed with a
    /// random private key and a receipt for that transaction.
    fn construct_tx_and_receipt<E: SolEvent>(
        to: Address,
        event: E,
    ) -> eyre::Result<(TransactionSigned, Receipt)> {
        let tx = Transaction::Legacy(TxLegacy { to: TxKind::Call(to), ..Default::default() });
        let log = Log::new(
            to,
            event.encode_topics().into_iter().map(|topic| topic.0).collect(),
            event.encode_data().into(),
        )
        .ok_or_else(|| eyre::eyre!("failed to encode event"))?;
        #[allow(clippy::needless_update)] // side-effect of optimism fields
        let receipt = Receipt {
            tx_type: TxType::Legacy,
            success: true,
            cumulative_gas_used: 0,
            logs: vec![log],
            ..Default::default()
        };
        Ok((sign_tx_with_random_key_pair(&mut rand::rng(), tx), receipt))
    }

    /// Construct a deposit event with random addresses.
    fn deposit(amount: u64) -> ETHBridgeInitiated {
        ETHBridgeInitiated {
            from: Address::random(),
            to: Address::random(),
            amount: U256::from(amount),
            extraData: Default::default(),
        }
    }

    /// Construct a withdrawal event with random addresses.
    fn withdrawal(amount: u64) -> ETHBridgeFinalized {
        ETHBridgeFinalized {
            from: Address::random(),
            to: Address::random(),
            amount: U256::from(amount),
            extraData: Default::default(),
        }
    }

    /// Construct a chain with one block that contains the given transactions.
    fn construct_chain(number: u64, transactions: Vec<(TransactionSigned, Receipt)>) -> Chain {
        let (transactions, receipts) = transactions.into_iter().unzip();
        let block = Block {
            header: Header { number, ..Default::default() },
            body: BlockBody { transactions, ..Default::default() },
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

    /// Block number, transaction hash, amount and log index of a stored event.
    type StoredEvent = (u64, String, String, Option<u64>);

    /// Read all events of a table in the order in which they were stored.
    fn stored_events(connection: &Connection, table: &str) -> rusqlite::Result<Vec<StoredEvent>> {
        connection
            .prepare(&format!(
                "SELECT block_number, tx_hash, amount, log_index FROM {table} ORDER BY id"
            ))?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
            .collect()
    }

    #[tokio::test]
    async fn test_exex() -> eyre::Result<()> {
        // Initialize the test Execution Extension context with all dependencies
        let (ctx, handle) = test_exex_context().await?;
        // Create a temporary database file, so we can access it later for assertions
        let db_file = tempfile::NamedTempFile::new()?;

        // Initialize the ExEx
        let mut exex = pin!(super::init(ctx, Connection::open(&db_file)?).await?);

        // Generate random "from" and "to" addresses for deposit and withdrawal events
        let from_address = Address::random();
        let to_address = Address::random();

        // Construct deposit event, transaction and receipt
        let deposit_event = L1StandardBridge::ETHBridgeInitiated {
            from: from_address,
            to: to_address,
            amount: U256::from(100),
            extraData: Default::default(),
        };
        let (deposit_tx, deposit_tx_receipt) =
            construct_tx_and_receipt(OP_BRIDGES[0], deposit_event.clone())?;

        // Construct withdrawal event, transaction and receipt
        let withdrawal_event = L1StandardBridge::ETHBridgeFinalized {
            from: from_address,
            to: to_address,
            amount: U256::from(200),
            extraData: Default::default(),
        };
        let (withdrawal_tx, withdrawal_tx_receipt) =
            construct_tx_and_receipt(OP_BRIDGES[1], withdrawal_event.clone())?;

        // Construct a block
        let block = Block {
            header: Header::default(),
            body: BlockBody { transactions: vec![deposit_tx, withdrawal_tx], ..Default::default() },
        }
        .seal_slow()
        .try_recover()
        .unwrap();

        // Construct a chain
        let chain = Chain::new(
            vec![block.clone()],
            ExecutionOutcome::new(
                Default::default(),
                vec![vec![deposit_tx_receipt, withdrawal_tx_receipt]],
                block.number,
                vec![Requests::default()],
            ),
            BTreeMap::new(),
        );

        // Send a notification that the chain has been committed
        handle.send_notification_chain_committed(chain.clone()).await?;
        // Poll the ExEx once, it will process the notification that we just sent
        exex.poll_once().await?;

        let connection = Connection::open(&db_file)?;

        // Assert that the deposit event was parsed correctly and inserted into the database
        let deposits: Vec<(u64, String, String, String, String, String)> = connection
            .prepare(r#"SELECT block_number, contract_address, "from", "to", amount, tx_hash FROM deposits"#)?
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(deposits.len(), 1);
        assert_eq!(
            deposits[0],
            (
                block.number,
                OP_BRIDGES[0].to_string(),
                from_address.to_string(),
                to_address.to_string(),
                deposit_event.amount.to_string(),
                block.body().transactions[0].hash().to_string()
            )
        );

        // Assert that the withdrawal event was parsed correctly and inserted into the database
        let withdrawals: Vec<(u64, String, String, String, String, String)> = connection
            .prepare(r#"SELECT block_number, contract_address, "from", "to", amount, tx_hash FROM withdrawals"#)?
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(withdrawals.len(), 1);
        assert_eq!(
            withdrawals[0],
            (
                block.number,
                OP_BRIDGES[1].to_string(),
                from_address.to_string(),
                to_address.to_string(),
                withdrawal_event.amount.to_string(),
                block.body().transactions[1].hash().to_string()
            )
        );

        // Send a notification that the same chain has been reverted
        handle.send_notification_chain_reverted(chain).await?;
        // Poll the ExEx once, it will process the notification that we just sent
        exex.poll_once().await?;

        // Assert that the deposit was removed from the database
        let deposits = connection
            .prepare(r#"SELECT block_number, contract_address, "from", "to", amount, tx_hash FROM deposits"#)?
            .query_map([], |_| {
                Ok(())
            })?
            .count();
        assert_eq!(deposits, 0);

        // Assert that the withdrawal was removed from the database
        let withdrawals = connection
            .prepare(r#"SELECT block_number, contract_address, "from", "to", amount, tx_hash FROM withdrawals"#)?
            .query_map([], |_| {
                Ok(())
            })?
            .count();
        assert_eq!(withdrawals, 0);

        Ok(())
    }

    #[tokio::test]
    async fn stores_every_event_of_a_transaction() -> eyre::Result<()> {
        let (ctx, handle) = test_exex_context().await?;
        let db_file = tempfile::NamedTempFile::new()?;
        let mut exex = pin!(super::init(ctx, Connection::open(&db_file)?).await?);
        let connection = Connection::open(&db_file)?;

        // The first log of the block is not from a bridge contract, but it counts for the log index
        let other = construct_tx_and_receipt(Address::random(), deposit(1))?;
        let (tx, mut receipt) = construct_tx_and_receipt(OP_BRIDGES[0], deposit(2))?;
        receipt.logs.extend(construct_tx_and_receipt(OP_BRIDGES[0], withdrawal(3))?.1.logs);
        receipt.logs.extend(construct_tx_and_receipt(OP_BRIDGES[0], deposit(4))?.1.logs);
        receipt.logs.extend(construct_tx_and_receipt(OP_BRIDGES[0], withdrawal(5))?.1.logs);
        let tx_hash = tx.hash().to_string();
        let chain = construct_chain(1, vec![other, (tx, receipt)]);

        // The node commits the block again if it was killed before it persisted the block
        for _ in 0..2 {
            handle.send_notification_chain_committed(chain.clone()).await?;
            exex.poll_once().await?;

            assert_eq!(
                stored_events(&connection, "deposits")?,
                [
                    (1, tx_hash.clone(), "2".to_string(), Some(1)),
                    (1, tx_hash.clone(), "4".to_string(), Some(3)),
                ]
            );
            assert_eq!(
                stored_events(&connection, "withdrawals")?,
                [
                    (1, tx_hash.clone(), "3".to_string(), Some(2)),
                    (1, tx_hash.clone(), "5".to_string(), Some(4)),
                ]
            );
        }

        handle.send_notification_chain_reverted(chain).await?;
        exex.poll_once().await?;
        assert_eq!(stored_events(&connection, "deposits")?, []);
        assert_eq!(stored_events(&connection, "withdrawals")?, []);

        Ok(())
    }

    #[tokio::test]
    async fn replaces_events_of_lost_blocks() -> eyre::Result<()> {
        let (ctx, handle) = test_exex_context().await?;
        let db_file = tempfile::NamedTempFile::new()?;
        let mut exex = pin!(super::init(ctx, Connection::open(&db_file)?).await?);
        let connection = Connection::open(&db_file)?;

        let (tx, receipt) = construct_tx_and_receipt(OP_BRIDGES[0], deposit(1))?;
        let tx_hash = tx.hash().to_string();

        // The node was killed before it persisted block 2. After the restart, the transaction is in
        // block 1 of another chain.
        for number in [2, 1] {
            let chain = construct_chain(number, vec![(tx.clone(), receipt.clone())]);
            handle.send_notification_chain_committed(chain).await?;
            exex.poll_once().await?;

            assert_eq!(
                stored_events(&connection, "deposits")?,
                [(number, tx_hash.clone(), "1".to_string(), Some(0))]
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn blocks_without_events_do_not_wait_for_readers() -> eyre::Result<()> {
        let (ctx, handle) = test_exex_context().await?;
        let db_file = tempfile::NamedTempFile::new()?;
        let mut exex = pin!(super::init(ctx, Connection::open(&db_file)?).await?);
        let connection = Connection::open(&db_file)?;

        let deposit = construct_tx_and_receipt(OP_BRIDGES[0], deposit(1))?;
        handle.send_notification_chain_committed(construct_chain(1, vec![deposit])).await?;
        exex.poll_once().await?;

        // The open query locks the database for writes
        let mut statement = connection.prepare("SELECT id FROM deposits")?;
        let mut rows = statement.query(())?;
        assert!(rows.next()?.is_some());

        handle.send_notification_chain_committed(construct_chain(2, Vec::new())).await?;
        exex.poll_once().await?;

        Ok(())
    }

    #[tokio::test]
    async fn waits_for_other_writers() -> eyre::Result<()> {
        let (ctx, handle) = test_exex_context().await?;
        let db_file = tempfile::NamedTempFile::new()?;
        let mut exex = pin!(super::init(ctx, Connection::open(&db_file)?).await?);

        let connection = Connection::open(&db_file)?;
        connection.execute_batch("BEGIN IMMEDIATE")?;
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            connection.execute_batch("COMMIT")
        });

        let deposit = construct_tx_and_receipt(OP_BRIDGES[0], deposit(1))?;
        handle.send_notification_chain_committed(construct_chain(1, vec![deposit])).await?;
        exex.poll_once().await?;
        writer.join().unwrap()?;

        Ok(())
    }

    #[tokio::test]
    async fn migrates_tables_without_log_index() -> eyre::Result<()> {
        let old = construct_tx_and_receipt(OP_BRIDGES[0], deposit(1))?;
        let (tx, mut receipt) = construct_tx_and_receipt(OP_BRIDGES[0], deposit(2))?;
        receipt.logs.extend(construct_tx_and_receipt(OP_BRIDGES[0], deposit(3))?.1.logs);
        let old_tx_hash = old.0.hash().to_string();
        let tx_hash = tx.hash().to_string();

        // Create the tables of the earlier version. It stored the first event of the second
        // transaction, and then the second event stopped the node.
        let db_file = tempfile::NamedTempFile::new()?;
        let mut connection = Connection::open(&db_file)?;
        for table in ["deposits", "withdrawals"] {
            connection.execute_batch(&format!(
                r#"
                CREATE TABLE {table} (
                    id               INTEGER PRIMARY KEY,
                    block_number     INTEGER NOT NULL,
                    tx_hash          TEXT NOT NULL UNIQUE,
                    contract_address TEXT NOT NULL,
                    "from"           TEXT NOT NULL,
                    "to"             TEXT NOT NULL,
                    amount           TEXT NOT NULL
                );
                "#
            ))?;
        }
        for (block_number, tx_hash, amount) in [(1, &old_tx_hash, "1"), (2, &tx_hash, "2")] {
            connection.execute(
                r#"
                INSERT INTO deposits (block_number, tx_hash, contract_address, "from", "to", amount)
                VALUES (?, ?, '', '', '', ?)
                "#,
                (block_number, tx_hash, amount),
            )?;
        }

        let (ctx, handle) = test_exex_context().await?;
        let mut exex = pin!(super::init(ctx, Connection::open(&db_file)?).await?);
        assert_eq!(
            stored_events(&connection, "deposits")?,
            [
                (1, old_tx_hash.clone(), "1".to_string(), None),
                (2, tx_hash.clone(), "2".to_string(), None),
            ]
        );

        // The node was killed before it persisted the second block, so it commits the block again
        let chain = construct_chain(2, vec![(tx, receipt)]);
        handle.send_notification_chain_committed(chain).await?;
        exex.poll_once().await?;
        // Another start must not migrate the tables again
        create_tables(&mut connection)?;
        assert_eq!(
            stored_events(&connection, "deposits")?,
            [
                (1, old_tx_hash, "1".to_string(), None),
                (2, tx_hash.clone(), "2".to_string(), Some(0)),
                (2, tx_hash.clone(), "3".to_string(), Some(1)),
            ]
        );

        // The event without a log index can still be reverted
        handle.send_notification_chain_reverted(construct_chain(1, vec![old])).await?;
        exex.poll_once().await?;
        assert_eq!(
            stored_events(&connection, "deposits")?,
            [
                (2, tx_hash.clone(), "2".to_string(), Some(0)),
                (2, tx_hash, "3".to_string(), Some(1)),
            ]
        );

        Ok(())
    }
}
