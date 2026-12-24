use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, Bytes, B256, U256};
use evm2::{
    block::bundle_state::{BundleState, PlainStorageChangeset, PlainStorageRevert, RevertToSlot},
    bytecode::Bytecode,
    evm::AccountInfo,
};
use reth_ethereum_primitives::Block;
use reth_primitives_traits::{RecoveredBlock, StorageEntry};
use reth_provider::OriginalValuesKnown;
use rusqlite::Connection;
use std::{
    collections::{hash_map::Entry, HashMap},
    error::Error,
    fmt::{Debug, Display, Formatter},
    str::FromStr,
    sync::{Arc, Mutex, MutexGuard},
};

/// Type used to initialize the bundle state.
type BundleStateInit =
    HashMap<Address, (Option<AccountInfo>, Option<AccountInfo>, HashMap<B256, (U256, U256)>)>;

/// Types used inside RevertsInit to initialize the reverts.
pub type AccountRevertInit = (Option<Option<AccountInfo>>, Vec<StorageEntry>);

/// Type used to initialize the reverts.
pub type RevertsInit = HashMap<Address, AccountRevertInit>;

#[derive(Debug)]
pub struct Database {
    connection: Arc<Mutex<Connection>>,
}

impl Database {
    /// Create new database with the provided connection.
    pub fn new(connection: Connection) -> eyre::Result<Self> {
        // Every L1 block writes to the database. In this mode, writes don't wait for readers.
        connection.pragma_update(None, "journal_mode", "WAL")?;
        let database = Self { connection: Arc::new(Mutex::new(connection)) };
        database.create_tables()?;
        Ok(database)
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        self.connection.lock().expect("failed to acquire database lock")
    }

    fn create_tables(&self) -> eyre::Result<()> {
        self.connection().execute_batch(
            "CREATE TABLE IF NOT EXISTS block (
                id     INTEGER PRIMARY KEY,
                number TEXT UNIQUE,
                data   TEXT
            );
            CREATE TABLE IF NOT EXISTS account (
                id      INTEGER PRIMARY KEY,
                address TEXT UNIQUE,
                data    TEXT
            );
            CREATE TABLE IF NOT EXISTS account_revert (
                id           INTEGER PRIMARY KEY,
                block_number TEXT,
                address      TEXT,
                data         TEXT,
                UNIQUE (block_number, address)
            );
            CREATE TABLE IF NOT EXISTS storage (
                id      INTEGER PRIMARY KEY,
                address TEXT,
                key     TEXT,
                data    TEXT,
                UNIQUE (address, key)
            );
            CREATE TABLE IF NOT EXISTS storage_revert (
                id           INTEGER PRIMARY KEY,
                block_number TEXT,
                address      TEXT,
                key          TEXT,
                data         TEXT,
                UNIQUE (block_number, address, key)
            );
            CREATE TABLE IF NOT EXISTS bytecode (
                id   INTEGER PRIMARY KEY,
                hash TEXT UNIQUE,
                data TEXT
            );
            CREATE TABLE IF NOT EXISTS l1_genesis (
                id   INTEGER PRIMARY KEY CHECK (id = 0),
                hash TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS l1_head (
                id     INTEGER PRIMARY KEY CHECK (id = 0),
                number INTEGER NOT NULL,
                hash   TEXT NOT NULL
            );",
        )?;
        Ok(())
    }

    /// Begin a transaction that contains all changes until [`Self::commit_transaction`].
    pub fn begin_transaction(&self) -> eyre::Result<()> {
        // Take the write lock now. A transaction that starts with a read fails at its first write
        // if another connection is writing, instead of waiting for it.
        self.connection().execute_batch("BEGIN IMMEDIATE")?;
        Ok(())
    }

    /// Commit all changes since [`Self::begin_transaction`].
    pub fn commit_transaction(&self) -> eyre::Result<()> {
        self.connection().execute_batch("COMMIT")?;
        Ok(())
    }

    /// Returns whether the transaction of [`Self::begin_transaction`] is still open. SQLite rolls
    /// it back on some errors, for example if the disk is full.
    pub fn in_transaction(&self) -> bool {
        !self.connection().is_autocommit()
    }

    /// Assign the database to the L1 chain with the given genesis hash. Returns an error if it
    /// already belongs to another L1 chain.
    pub fn assign_to_l1_chain(&self, genesis_hash: B256) -> eyre::Result<()> {
        let connection = self.connection();
        let hash =
            connection.query_row("SELECT hash FROM l1_genesis", [], |row| row.get::<_, String>(0));
        match hash {
            Ok(hash) => eyre::ensure!(
                hash == genesis_hash.to_string(),
                "the rollup database belongs to the L1 chain with genesis {hash}, delete it or start the node in another directory"
            ),
            // Only write if it is needed. A write fails if another connection writes for too long.
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                connection.execute(
                    "INSERT INTO l1_genesis (id, hash) VALUES (0, ?)",
                    [genesis_hash.to_string()],
                )?;
            }
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    /// Get the last L1 block whose changes are in the database.
    pub fn get_l1_head(&self) -> eyre::Result<Option<BlockNumHash>> {
        let l1_head = self.connection().query_row::<(u64, String), _, _>(
            "SELECT number, hash FROM l1_head",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        );
        match l1_head {
            Ok((number, hash)) => Ok(Some(BlockNumHash::new(number, B256::from_str(&hash)?))),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Set the last L1 block whose changes are in the database.
    pub fn set_l1_head(&self, l1_head: BlockNumHash) -> eyre::Result<()> {
        self.connection().execute(
            "INSERT INTO l1_head (id, number, hash) VALUES (0, ?, ?) ON CONFLICT(id) DO UPDATE SET number = excluded.number, hash = excluded.hash",
            (l1_head.number, l1_head.hash.to_string()),
        )?;
        Ok(())
    }

    /// Insert block with bundle into the database.
    pub fn insert_block_with_bundle(
        &self,
        block: &RecoveredBlock<Block>,
        bundle: BundleState,
    ) -> eyre::Result<()> {
        let mut connection = self.connection();
        let tx = connection.savepoint()?;

        tx.execute(
            "INSERT INTO block (number, data) VALUES (?, ?)",
            (block.header().number.to_string(), serde_json::to_string(block)?),
        )?;

        // A reverted block with the same number leaves its rows behind.
        for table in ["account_revert", "storage_revert"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE block_number = ?"),
                (block.header().number.to_string(),),
            )?;
        }

        let (changeset, reverts) = bundle.to_plain_state_and_reverts(OriginalValuesKnown::Yes);

        for (address, account) in changeset.accounts {
            if let Some(account) = account {
                tx.execute(
                    "INSERT INTO account (address, data) VALUES (?, ?) ON CONFLICT(address) DO UPDATE SET data = excluded.data",
                    (address.to_string(), serde_json::to_string(&account)?),
                )?;
            } else {
                tx.execute("DELETE FROM account WHERE address = ?", (address.to_string(),))?;
            }
        }

        if reverts.accounts.len() > 1 {
            eyre::bail!("too many blocks in account reverts");
        }
        if let Some(account_reverts) = reverts.accounts.into_iter().next() {
            for (address, account) in account_reverts {
                tx.execute(
                    "INSERT INTO account_revert (block_number, address, data) VALUES (?, ?, ?) ON CONFLICT(block_number, address) DO UPDATE SET data = excluded.data",
                    (block.header().number.to_string(), address.to_string(), serde_json::to_string(&account)?),
                )?;
            }
        }

        // The reverts of a wiped account contain its stored slots, so write them before the
        // changes.
        if reverts.storage.len() > 1 {
            eyre::bail!("too many blocks in storage reverts");
        }
        if let Some(storage_reverts) = reverts.storage.into_iter().next() {
            for PlainStorageRevert { address, wiped, storage_revert } in storage_reverts {
                let storage = storage_revert
                    .into_iter()
                    .map(|(k, v)| (B256::new(k.to_be_bytes()), v))
                    .collect::<Vec<_>>();
                let wiped_storage = if wiped {
                    get_storages(&tx, address)?
                        .into_iter()
                        .map(|(k, v)| (k, RevertToSlot::Some(v)))
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                for (key, data) in storage.into_iter().chain(wiped_storage) {
                    let data_str = match data {
                        RevertToSlot::Some(value) => value.to_string(),
                        RevertToSlot::Destroyed => "destroyed".to_string(),
                    };
                    tx.execute(
                    "INSERT INTO storage_revert (block_number, address, key, data) VALUES (?, ?, ?, ?) ON CONFLICT(block_number, address, key) DO UPDATE SET data = excluded.data",
                    (block.header().number.to_string(), address.to_string(), key.to_string(), data_str),
                )?;
                }
            }
        }

        for PlainStorageChangeset { address, wipe_storage, storage } in changeset.storage {
            if wipe_storage {
                tx.execute("DELETE FROM storage WHERE address = ?", (address.to_string(),))?;
            }

            for (key, data) in storage {
                tx.execute(
                    "INSERT INTO storage (address, key, data) VALUES (?, ?, ?) ON CONFLICT(address, key) DO UPDATE SET data = excluded.data",
                    (address.to_string(), B256::from(key).to_string(), data.to_string()),
                )?;
            }
        }

        for (hash, bytecode) in changeset.contracts {
            tx.execute(
                "INSERT INTO bytecode (hash, data) VALUES (?, ?) ON CONFLICT(hash) DO NOTHING",
                (hash.to_string(), bytecode.original_bytes().to_string()),
            )?;
        }

        tx.commit()?;

        Ok(())
    }

    /// Reverts the tip block from the database, checking it against the provided block number.
    ///
    /// The code is adapted from <https://github.com/paradigmxyz/reth/blob/a8cd1f71a03c773c24659fc28bfed2ba5f2bd97b/crates/storage/provider/src/providers/database/provider.rs#L365-L540>
    pub fn revert_tip_block(&self, block_number: U256) -> eyre::Result<()> {
        let mut connection = self.connection();
        let tx = connection.savepoint()?;

        // Block numbers are stored as text, which sorts 9 after 10.
        let tip_block_number = tx
            .query_row::<String, _, _>(
                "SELECT number FROM block ORDER BY CAST(number AS INTEGER) DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .map(|data| U256::from_str(&data))??;
        if block_number != tip_block_number {
            eyre::bail!("Reverts can only be done from the tip. Attempted to revert block {} with tip block {}", block_number, tip_block_number);
        }

        tx.execute("DELETE FROM block WHERE number = ?", (block_number.to_string(),))?;

        let mut state = BundleStateInit::new();
        let mut reverts = RevertsInit::new();

        let account_reverts = tx
            .prepare("SELECT address, data FROM account_revert WHERE block_number = ?")?
            .query((block_number.to_string(),))?
            .mapped(|row| {
                Ok((
                    Address::from_str(row.get_ref(0)?.as_str()?),
                    serde_json::from_str::<Option<AccountInfo>>(row.get_ref(1)?.as_str()?),
                ))
            })
            .map(|result| {
                let (address, data) = result?;
                Ok((address?, data?))
            })
            .collect::<eyre::Result<Vec<_>>>()?;

        for (address, old_info) in account_reverts {
            // insert old info into reverts
            reverts.entry(address).or_default().0 = Some(old_info.clone());

            match state.entry(address) {
                Entry::Vacant(entry) => {
                    let new_info = get_account(&tx, address)?;
                    entry.insert((old_info, new_info, HashMap::new()));
                }
                Entry::Occupied(mut entry) => {
                    // overwrite old account state
                    entry.get_mut().0 = old_info;
                }
            }
        }

        let storage_reverts = tx
            .prepare("SELECT address, key, data FROM storage_revert WHERE block_number = ?")?
            .query((block_number.to_string(),))?
            .mapped(|row| {
                Ok((
                    row.get_ref(0)?.as_str()?.to_string(),
                    row.get_ref(1)?.as_str()?.to_string(),
                    row.get_ref(2)?.as_str()?.to_string(),
                ))
            })
            .map(|result| {
                let (address_str, key_str, data_str) = result?;
                let data =
                    if data_str == "destroyed" { U256::ZERO } else { U256::from_str(&data_str)? };
                Ok((Address::from_str(&address_str)?, B256::from_str(&key_str)?, data))
            })
            .collect::<eyre::Result<Vec<_>>>()?;

        for (address, key, old_data) in storage_reverts.into_iter().rev() {
            let old_storage = StorageEntry { key, value: old_data };

            // insert old info into reverts
            reverts.entry(address).or_default().1.push(old_storage);

            // get account state or insert from plain state
            let account_state = match state.entry(address) {
                Entry::Vacant(entry) => {
                    let present_info = get_account(&tx, address)?;
                    entry.insert((present_info.clone(), present_info, HashMap::new()))
                }
                Entry::Occupied(entry) => entry.into_mut(),
            };

            // match storage
            match account_state.2.entry(old_storage.key) {
                Entry::Vacant(entry) => {
                    let new_value = get_storage(&tx, address, old_storage.key)?.unwrap_or_default();
                    entry.insert((old_storage.value, new_value));
                }
                Entry::Occupied(mut entry) => {
                    entry.get_mut().0 = old_storage.value;
                }
            };
        }

        // iterate over local plain state remove all account and all storages
        for (address, (old_account, new_account, storage)) in state {
            // revert account if needed
            if old_account != new_account {
                if let Some(account) = old_account {
                    upsert_account(&tx, address, |_| Ok(account))?;
                } else {
                    delete_account(&tx, address)?;
                }
            }

            // revert storages
            for (storage_key, (old_storage_value, _new_storage_value)) in storage {
                // delete previous value
                delete_storage(&tx, address, storage_key)?;

                // insert value if needed
                if !old_storage_value.is_zero() {
                    upsert_storage(&tx, address, storage_key, old_storage_value)?;
                }
            }
        }

        tx.commit()?;

        Ok(())
    }

    /// Get block by number.
    pub fn get_block(&self, number: U256) -> eyre::Result<Option<RecoveredBlock<Block>>> {
        let block = self.connection().query_row::<String, _, _>(
            "SELECT data FROM block WHERE number = ?",
            (number.to_string(),),
            |row| row.get(0),
        );
        match block {
            Ok(data) => Ok(Some(serde_json::from_str(&data)?)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Insert new account if it does not exist, update otherwise. The provided closure is called
    /// with the current account, if it exists.
    pub fn upsert_account(
        &self,
        address: Address,
        f: impl FnOnce(Option<AccountInfo>) -> eyre::Result<AccountInfo>,
    ) -> eyre::Result<()> {
        upsert_account(&self.connection(), address, f)
    }

    /// Get account by address.
    pub fn get_account(&self, address: Address) -> eyre::Result<Option<AccountInfo>> {
        get_account(&self.connection(), address)
    }
}

/// Insert new account if it does not exist, update otherwise. The provided closure is called
/// with the current account, if it exists. Connection can be either
/// [rusqlite::Transaction] or [rusqlite::Connection].
fn upsert_account(
    connection: &Connection,
    address: Address,
    f: impl FnOnce(Option<AccountInfo>) -> eyre::Result<AccountInfo>,
) -> eyre::Result<()> {
    let account = get_account(connection, address)?;
    let account = f(account)?;
    connection.execute(
        "INSERT INTO account (address, data) VALUES (?, ?) ON CONFLICT(address) DO UPDATE SET data = excluded.data",
        (address.to_string(), serde_json::to_string(&account)?),
    )?;

    Ok(())
}

/// Delete account by address. Connection can be either [rusqlite::Transaction] or
/// [rusqlite::Connection].
fn delete_account(connection: &Connection, address: Address) -> eyre::Result<()> {
    connection.execute("DELETE FROM account WHERE address = ?", (address.to_string(),))?;
    Ok(())
}

/// Get account by address using the database connection. Connection can be either
/// [rusqlite::Transaction] or [rusqlite::Connection].
fn get_account(connection: &Connection, address: Address) -> eyre::Result<Option<AccountInfo>> {
    match connection.query_row::<String, _, _>(
        "SELECT data FROM account WHERE address = ?",
        (address.to_string(),),
        |row| row.get(0),
    ) {
        Ok(account_info) => Ok(Some(serde_json::from_str(&account_info)?)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Insert new storage if it does not exist, update otherwise. Connection can be either
/// [rusqlite::Transaction] or [rusqlite::Connection].
fn upsert_storage(
    connection: &Connection,
    address: Address,
    key: B256,
    data: U256,
) -> eyre::Result<()> {
    connection.execute(
        "INSERT INTO storage (address, key, data) VALUES (?, ?, ?) ON CONFLICT(address, key) DO UPDATE SET data = excluded.data",
        (address.to_string(), key.to_string(), data.to_string()),
    )?;
    Ok(())
}

/// Delete storage by address and key. Connection can be either [rusqlite::Transaction] or
/// [rusqlite::Connection].
fn delete_storage(connection: &Connection, address: Address, key: B256) -> eyre::Result<()> {
    connection.execute(
        "DELETE FROM storage WHERE address = ? AND key = ?",
        (address.to_string(), key.to_string()),
    )?;
    Ok(())
}

/// Get all storages for the provided address using the database connection. Connection can be
/// either [rusqlite::Transaction] or [rusqlite::Connection].
fn get_storages(connection: &Connection, address: Address) -> eyre::Result<Vec<(B256, U256)>> {
    connection
        .prepare("SELECT key, data FROM storage WHERE address = ?")?
        .query((address.to_string(),))?
        .mapped(|row| {
            Ok((
                B256::from_str(row.get_ref(0)?.as_str()?),
                U256::from_str(row.get_ref(1)?.as_str()?),
            ))
        })
        .map(|result| {
            let (key, data) = result?;
            Ok((key?, data?))
        })
        .collect()
}

/// Get storage for the provided address by key using the database connection. Connection can be
/// either [rusqlite::Transaction] or [rusqlite::Connection].
fn get_storage(connection: &Connection, address: Address, key: B256) -> eyre::Result<Option<U256>> {
    match connection.query_row::<String, _, _>(
        "SELECT data FROM storage WHERE address = ? AND key = ?",
        (address.to_string(), key.to_string()),
        |row| row.get(0),
    ) {
        Ok(data) => Ok(Some(U256::from_str(&data)?)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl reth_evm::Database for Database {
    type Error = RollUpDbError;

    fn get_account(&mut self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
        Ok(Database::get_account(self, *address)?)
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> Result<Bytecode, Self::Error> {
        let bytecode = self.connection().query_row::<String, _, _>(
            "SELECT data FROM bytecode WHERE hash = ?",
            (code_hash.to_string(),),
            |row| row.get(0),
        );
        match bytecode {
            Ok(data) => Ok(Bytecode::new_raw(Bytes::from_str(&data).unwrap())),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(Bytecode::default()),
            Err(err) => Err(RollUpDbError(err.into())),
        }
    }

    fn get_storage(&mut self, address: &Address, key: &U256) -> Result<U256, Self::Error> {
        Ok(get_storage(&self.connection(), *address, (*key).into())
            .map(|data| data.unwrap_or_default())?)
    }

    fn get_block_hash(&mut self, number: &U256) -> Result<B256, Self::Error> {
        // No special handling for a missing block is needed, because evm2 does block number bound
        // checks on its own.
        // See https://github.com/alloy-rs/evm2/blob/v1.0.0/crates/evm2/src/interpreter/instructions/block.rs#L10-L21.
        let block =
            self.get_block(*number)?.ok_or_else(|| eyre::eyre!("block {number} not found"))?;
        Ok(block.hash())
    }
}

/// Error type for the database
#[derive(Debug)]
pub struct RollUpDbError(pub eyre::Error);

impl Display for RollUpDbError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl std::error::Error for RollUpDbError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.source()
    }
}

impl From<eyre::Error> for RollUpDbError {
    fn from(value: eyre::Report) -> Self {
        Self(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use alloy_primitives::map::U256Map;

    /// Construct an empty block with the given number.
    fn block(number: u64) -> RecoveredBlock<Block> {
        let header = Header { number, ..Default::default() };
        RecoveredBlock::new_unhashed(Block { header, ..Default::default() }, Vec::new())
    }

    #[test]
    fn revert_ignores_earlier_block_with_same_number() -> eyre::Result<()> {
        let address = Address::with_last_byte(1);
        let account = |balance| AccountInfo::default().with_balance(U256::from(balance));
        // Changes the balance from 10 to the given one, and slot 1 from 0 to the given value.
        let bundle = |number, balance, value| {
            let slot = U256::from(1);
            BundleState::builder(number..=number)
                .state_original_account_info(address, account(10))
                .state_present_account_info(address, account(balance))
                .state_storage(address, U256Map::from_iter([(slot, (U256::ZERO, value))]))
                .revert_account_info(number, address, Some(Some(account(10))))
                .revert_storage(number, address, vec![(slot, U256::ZERO)])
                .build()
        };

        let database = Database::new(Connection::open_in_memory()?)?;
        database.upsert_account(address, |_| Ok(account(10)))?;

        database.insert_block_with_bundle(&block(0), BundleState::default())?;
        database.insert_block_with_bundle(&block(1), bundle(1, 11, U256::from(5)))?;
        database.revert_tip_block(U256::from(1))?;
        database.revert_tip_block(U256::ZERO)?;

        // The new block 1 changes nothing, so its revert has to keep the state of the new block 0.
        database.insert_block_with_bundle(&block(0), bundle(0, 13, U256::from(9)))?;
        database.insert_block_with_bundle(&block(1), BundleState::default())?;
        database.revert_tip_block(U256::from(1))?;

        assert_eq!(database.get_account(address)?, Some(account(13)));
        assert_eq!(
            get_storage(&database.connection(), address, B256::with_last_byte(1))?,
            Some(U256::from(9))
        );

        Ok(())
    }

    #[test]
    fn reverts_tip_block_after_block_9() -> eyre::Result<()> {
        let database = Database::new(Connection::open_in_memory()?)?;
        database.insert_block_with_bundle(&block(9), BundleState::default())?;
        database.insert_block_with_bundle(&block(10), BundleState::default())?;

        database.revert_tip_block(U256::from(10))?;

        assert_eq!(database.get_block(U256::from(10))?, None);
        assert_eq!(database.get_block(U256::from(9))?, Some(block(9)));

        Ok(())
    }
}
