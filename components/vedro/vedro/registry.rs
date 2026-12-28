/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The client storage registry: storage sheds, shelves, buckets, bottles and the databases created
//! in them, persisted in a SQLite database.

use std::fmt::Debug;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, Transaction};
use uuid::Uuid;
use vedro_types::{BucketMode, StorageIdentifier, StorageType};

use crate::ClientStorageError;

/// <https://storage.spec.whatwg.org/#storage-quota>
/// The storage quota of a storage shelf is an implementation-defined conservative estimate of the
/// total amount of bytes it can hold. We use 10 GiB per shelf, matching Firefox's documented
/// limit (<https://developer.mozilla.org/en-US/docs/Web/API/Storage_API/Storage_quotas_and_eviction_criteria>).
const STORAGE_SHELF_QUOTA_BYTES: u64 = 10 * 1024 * 1024 * 1024;

pub trait RegistryEngine {
    type Error: Debug;
    /// Lists the databases belonging to exactly one storage bottle.
    fn database_paths(
        &mut self,
        bottle_id: i64,
    ) -> Result<Vec<(String, PathBuf)>, ClientStorageError<Self::Error>>;
    /// Look up the registered directory without creating or opening the database.
    fn get_database_path(
        &mut self,
        bottle_id: i64,
        name: String,
    ) -> Result<Option<PathBuf>, ClientStorageError<Self::Error>>;
    fn create_database(
        &mut self,
        bottle_id: i64,
        name: String,
    ) -> Result<(PathBuf, bool), ClientStorageError<Self::Error>>;
    fn delete_database(
        &mut self,
        bottle_id: i64,
        name: String,
    ) -> Result<(), ClientStorageError<Self::Error>>;
    /// Returns the id of the storage bottle; the caller selects the shed and wraps the
    /// bottle in a storage proxy map.
    fn obtain_a_storage_bottle_map(
        &mut self,
        shed: Shed,
        storage_identifier: StorageIdentifier,
        origin: &str,
    ) -> Result<i64, ClientStorageError<Self::Error>>;
    fn persisted(&mut self, origin: &str) -> Result<bool, String>;
    fn persist(&mut self, origin: &str, permission_granted: bool) -> Result<bool, String>;
    fn estimate(&mut self, origin: &str) -> Result<(u64, u64), String>;
}

pub struct SqliteEngine {
    connection: Connection,
    base_dir: PathBuf,
}

impl SqliteEngine {
    pub fn new(base_dir: PathBuf) -> rusqlite::Result<Self> {
        let db_path = base_dir.join("reg.sqlite");
        let mut connection = Connection::open(db_path)?;
        Self::init(&connection)?;
        Self::rebase_directories(&mut connection, &base_dir)?;
        Ok(SqliteEngine {
            connection,
            base_dir,
        })
    }

    // Older readers use the full path in the registry. After a move or copy,
    // rebase every valid entry together, including databases not opened yet.
    fn rebase_directories(connection: &mut Connection, base_dir: &Path) -> rusqlite::Result<()> {
        let tx = connection.transaction()?;
        let mut changes = Vec::new();
        {
            let mut query = tx.prepare("SELECT id, path FROM directories")?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                let stored = PathBuf::from(row.get::<_, String>(1)?);
                if let Some(relative) = database_suffix(&stored) {
                    let local = base_dir.join(relative);
                    if local != stored {
                        changes.push((row.get::<_, i64>(0)?, local));
                    }
                }
            }
        }
        for (id, path) in changes {
            let text = path
                .to_str()
                .ok_or_else(|| rusqlite::Error::InvalidPath(path.clone()))?;
            tx.execute("UPDATE directories SET path = ?1 WHERE id = ?2", (text, id))?;
        }
        tx.commit()
    }

    /// Creates a registry whose SQLite database is kept in memory, for tests.
    ///
    /// Only the registry database is in memory. `create_database()` still creates directories
    /// under `base_dir/bottles`, so callers should pass a temporary directory.
    pub fn memory(base_dir: PathBuf) -> rusqlite::Result<Self> {
        let connection = Connection::open_in_memory()?;
        Self::init(&connection)?;
        Ok(SqliteEngine {
            connection,
            base_dir,
        })
    }

    fn init(connection: &Connection) -> rusqlite::Result<()> {
        connection.execute(r#"PRAGMA foreign_keys = ON;"#, [])?;
        connection.execute(
            r#"CREATE TABLE IF NOT EXISTS sheds (
            id INTEGER PRIMARY KEY,
            storage_type TEXT NOT NULL,
            browsing_context TEXT
        );"#,
            [],
        )?;

        // Note: indices required for ON CONFLICT to work.
        connection.execute(
            r#"CREATE UNIQUE INDEX IF NOT EXISTS idx_sheds_local
        ON sheds(storage_type) WHERE browsing_context IS NULL;"#,
            [],
        )?;
        connection.execute(
            r#"CREATE UNIQUE INDEX IF NOT EXISTS idx_sheds_session
        ON sheds(browsing_context) WHERE browsing_context IS NOT NULL;"#,
            [],
        )?;

        connection.execute(
            r#"CREATE TABLE IF NOT EXISTS shelves (
            id INTEGER PRIMARY KEY,
            shed_id INTEGER NOT NULL,
            origin TEXT NOT NULL,
            UNIQUE (shed_id, origin),
            FOREIGN KEY (shed_id) REFERENCES sheds(id) ON DELETE CASCADE
        );"#,
            [],
        )?;

        // Note: name is to support https://wicg.github.io/storage-buckets/
        connection.execute(
            r#"CREATE TABLE IF NOT EXISTS buckets (
            id INTEGER PRIMARY KEY,
            shelf_id INTEGER NOT NULL UNIQUE,
            persisted BOOLEAN DEFAULT 0,
            name TEXT,
            mode TEXT,
            expires DATETIME,
            FOREIGN KEY (shelf_id) REFERENCES shelves(id) ON DELETE CASCADE
        );"#,
            [],
        )?;

        // Note: quota not in db, hardcoded at https://storage.spec.whatwg.org/#storage-endpoint-quota
        connection.execute(
            r#"CREATE TABLE IF NOT EXISTS bottles (
                    id INTEGER PRIMARY KEY,
                    bucket_id INTEGER NOT NULL,
                    identifier TEXT NOT NULL,  -- "idb", "ls", "opfs", "cache"
                    UNIQUE (bucket_id, identifier),
                    FOREIGN KEY (bucket_id) REFERENCES buckets(id) ON DELETE CASCADE
                );"#,
            [],
        )?;

        connection.execute(
            r#"CREATE TABLE IF NOT EXISTS databases (
                    id INTEGER PRIMARY KEY,
                    bottle_id INTEGER NOT NULL,
                    name TEXT NOT NULL,
                    UNIQUE (bottle_id, name),
                    FOREIGN KEY (bottle_id) REFERENCES bottles(id) ON DELETE CASCADE
                );
                "#,
            [],
        )?;

        connection.execute(
            r#"CREATE TABLE IF NOT EXISTS directories (
                id INTEGER PRIMARY KEY,
                database_id INTEGER NOT NULL UNIQUE,
                path TEXT NOT NULL,
                FOREIGN KEY (database_id) REFERENCES databases(id) ON DELETE CASCADE
            );"#,
            [],
        )?;

        connection.execute_batch(
            r#"
                CREATE UNIQUE INDEX IF NOT EXISTS sheds_local_identity_idx
                ON sheds(storage_type)
                WHERE storage_type = 'local' AND browsing_context IS NULL;

                CREATE UNIQUE INDEX IF NOT EXISTS sheds_session_identity_idx
                ON sheds(storage_type, browsing_context)
                WHERE storage_type = 'session' AND browsing_context IS NOT NULL;

                CREATE UNIQUE INDEX IF NOT EXISTS shelves_origin_shed_identity_idx
                ON shelves(origin, shed_id);
            "#,
        )?;
        // TODO: Delete expired and non-persistent buckets on startup
        Ok(())
    }
}

/// <https://storage.spec.whatwg.org/#storage-shed>
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Shed {
    /// The user agent’s storage shed, holding local storage.
    Local,
    /// The storage shed of a traversable navigable, holding session storage. Identified by
    /// the string form of the browsing context used as the traversable navigable.
    Session(String),
}

impl Shed {
    fn storage_type(&self) -> StorageType {
        match self {
            Shed::Local => StorageType::Local,
            Shed::Session(_) => StorageType::Session,
        }
    }
}

fn ensure_storage_shed(shed: &Shed, tx: &Transaction) -> rusqlite::Result<i64> {
    let storage_type = shed.storage_type();
    match shed {
        Shed::Session(browsing_context) => {
            tx.execute(
                "INSERT INTO sheds (storage_type, browsing_context) VALUES (?1, ?2) ON CONFLICT DO NOTHING;",
                (storage_type.as_str(), browsing_context.as_str()),
            )?;

            tx.query_row(
                "SELECT id FROM sheds WHERE storage_type = ?1 AND browsing_context = ?2;",
                (storage_type.as_str(), browsing_context.as_str()),
                |row| row.get(0),
            )
        },
        Shed::Local => {
            tx.execute(
                "INSERT INTO sheds (storage_type, browsing_context) VALUES (?1, NULL) ON CONFLICT DO NOTHING;",
                [storage_type.as_str()],
            )?;

            tx.query_row(
                "SELECT id FROM sheds WHERE storage_type = ?1 AND browsing_context IS NULL;",
                [storage_type.as_str()],
                |row| row.get(0),
            )
        },
    }
}

/// <https://storage.spec.whatwg.org/#create-a-storage-bucket>
fn create_a_storage_bucket(
    shelf_id: i64,
    storage_type: StorageType,
    tx: &Transaction,
) -> rusqlite::Result<i64> {
    // Step 1. Let bucket be null.
    // Step 2. If type is "local", then set bucket to a new local storage bucket.
    let bucket_id: i64 = if let StorageType::Local = storage_type {
        tx.query_row(
            "INSERT INTO buckets (mode, shelf_id) VALUES (?1, ?2)
             ON CONFLICT(shelf_id) DO UPDATE SET shelf_id = excluded.shelf_id
             RETURNING id;",
            [BucketMode::default().as_str(), &shelf_id.to_string()],
            |row| row.get(0),
        )?
    } else {
        // Step 3. Otherwise:
        // Step 3.1. Assert: type is "session".
        // Step 3.2. Set bucket to a new session storage bucket.
        tx.query_row(
            "INSERT INTO buckets (shelf_id) VALUES (?1)
             ON CONFLICT(shelf_id) DO UPDATE SET shelf_id = excluded.shelf_id
             RETURNING id;",
            [&shelf_id.to_string()],
            |row| row.get(0),
        )?
    };

    // Step 4. For each endpoint of registered storage endpoints whose types contain type,
    // set bucket’s bottle map[endpoint’s identifier] to
    // a new storage bottle whose quota is endpoint’s quota.

    // <https://storage.spec.whatwg.org/#registered-storage-endpoints>
    let registered_endpoints = match storage_type {
        StorageType::Local => vec![
            StorageIdentifier::Caches,
            StorageIdentifier::IndexedDB,
            StorageIdentifier::LocalStorage,
            StorageIdentifier::ServiceWorkerRegistrations,
        ],
        StorageType::Session => vec![StorageIdentifier::SessionStorage],
    };

    for identifier in registered_endpoints {
        tx.execute(
            "INSERT INTO bottles (bucket_id, identifier) VALUES (?1, ?2)
             ON CONFLICT(bucket_id, identifier) DO NOTHING;",
            (bucket_id, identifier.as_str()),
        )?;
    }

    // Step 5. Return bucket.
    Ok(bucket_id)
}

/// <https://storage.spec.whatwg.org/#create-a-storage-shelf>
fn create_a_storage_shelf(
    shed: i64,
    origin: &str,
    storage_type: StorageType,
    tx: &Transaction,
) -> rusqlite::Result<StorageShelf> {
    // To create a storage shelf, given a storage type type, run these steps:
    // Step 1. Let shelf be a new storage shelf.
    // Step 2.  Set shelf’s bucket map["default"] to the result of running create a storage bucket with type.
    let shelf_id: i64 = tx.query_row(
        "INSERT INTO shelves (shed_id, origin) VALUES (?1, ?2)
         ON CONFLICT(shed_id, origin) DO UPDATE SET origin = excluded.origin
         RETURNING id;",
        [&shed.to_string(), origin],
        |row| row.get(0),
    )?;

    // Step 3. Return shelf.
    Ok(StorageShelf {
        default_bucket_id: create_a_storage_bucket(shelf_id, storage_type, tx)?,
    })
}

/// <https://storage.spec.whatwg.org/#obtain-a-storage-shelf>
fn obtain_a_storage_shelf(
    shed: i64,
    origin: &str,
    storage_type: StorageType,
    tx: &Transaction,
) -> rusqlite::Result<StorageShelf> {
    create_a_storage_shelf(shed, origin, storage_type, tx)
}

/// <https://storage.spec.whatwg.org/#storage-shelf>
///
/// A storage shelf exists for each storage key within a storage shed. It holds a bucket map, which
/// is a map of strings to storage buckets.
struct StorageShelf {
    default_bucket_id: i64,
}

/// <https://storage.spec.whatwg.org/#obtain-a-local-storage-shelf>
///
/// To obtain a local storage shelf, given an environment settings object environment, return the
/// result of running obtain a storage shelf with the user agent’s storage shed, environment, and
/// "local".
fn obtain_a_local_storage_shelf(origin: &str, tx: &Transaction) -> Result<StorageShelf, String> {
    let shed = ensure_storage_shed(&Shed::Local, tx).map_err(|error| error.to_string())?;
    obtain_a_storage_shelf(shed, origin, StorageType::Local, tx).map_err(|error| error.to_string())
}

/// <https://storage.spec.whatwg.org/#bucket-mode>
///
/// A local storage bucket has a mode, which is "best-effort" or "persistent". It is initially
/// "best-effort".
fn bucket_mode(bucket_id: i64, tx: &Transaction) -> rusqlite::Result<BucketMode> {
    let mode: String = tx.query_row(
        "SELECT mode FROM buckets WHERE id = ?1;",
        [bucket_id],
        |row| row.get(0),
    )?;
    Ok(BucketMode::from_str(&mode).unwrap_or_default())
}

/// <https://storage.spec.whatwg.org/#dom-storagemanager-persist>
///
/// Set bucket’s mode to "persistent".
fn set_bucket_mode(bucket_id: i64, mode: BucketMode, tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE buckets SET mode = ?1, persisted = ?2 WHERE id = ?3;",
        (
            mode.as_str(),
            matches!(mode, BucketMode::Persistent),
            bucket_id,
        ),
    )?;
    Ok(())
}

fn database_directory(id: Uuid) -> PathBuf {
    let dir = id.to_string();
    let cluster = dir.chars().last().unwrap();
    Path::new("bottles").join(cluster.to_string()).join(dir)
}

// Never use a stored absolute path as a filesystem root. Only accept the
// layout generated by this registry, including the matching cluster.
fn database_suffix(stored: &Path) -> Option<PathBuf> {
    let id = Uuid::parse_str(stored.file_name()?.to_str()?).ok()?;
    let relative = database_directory(id);
    stored.ends_with(&relative).then_some(relative)
}

fn database_path(base_dir: &Path, stored: &Path) -> rusqlite::Result<PathBuf> {
    let relative =
        database_suffix(stored).ok_or_else(|| rusqlite::Error::InvalidPath(stored.to_owned()))?;
    // A symlink in an intermediate component could redirect deletion to a
    // different profile even when the path itself looks correct.
    let mut local = base_dir.to_owned();
    for component in relative.iter() {
        local.push(component);
        match fs::symlink_metadata(&local) {
            Ok(metadata) if metadata.is_dir() => {},
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            _ => return Err(rusqlite::Error::InvalidPath(local)),
        }
    }
    Ok(local)
}

fn registered_database_path(
    connection: &Connection,
    base_dir: &Path,
    bottle_id: i64,
    name: &str,
) -> rusqlite::Result<Option<PathBuf>> {
    connection
        .query_row(
            "SELECT directories.path FROM databases
             JOIN directories ON directories.database_id = databases.id
             WHERE databases.bottle_id = ?1 AND databases.name = ?2",
            (bottle_id, name),
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|stored| database_path(base_dir, Path::new(&stored)))
        .transpose()
}

/// <https://storage.spec.whatwg.org/#storage-usage>
///
/// The storage usage of a storage shelf is an implementation-defined rough estimate of the amount
/// of bytes used by it.
///
/// This cannot be an exact amount as user agents might, and are encouraged to, use deduplication,
/// compression, and other techniques that obscure exactly how much bytes a storage shelf uses.
fn storage_usage_for_bucket(
    base_dir: &Path,
    bucket_id: i64,
    tx: &Transaction,
) -> Result<u64, String> {
    let mut stmt = tx
        .prepare(
            "SELECT directories.path
             FROM directories
             JOIN databases ON directories.database_id = databases.id
             JOIN bottles ON databases.bottle_id = bottles.id
             WHERE bottles.bucket_id = ?1;",
        )
        .map_err(|error| error.to_string())?;

    let rows = stmt
        .query_map([bucket_id], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?;

    let mut usage = 0_u64;
    for path in rows {
        let stored = path.map_err(|error| error.to_string())?;
        let local =
            database_path(base_dir, Path::new(&stored)).map_err(|error| error.to_string())?;
        usage += directory_size(&local)?;
    }
    Ok(usage)
}

/// <https://storage.spec.whatwg.org/#storage-quota>
///
/// The storage quota of a storage shelf is an implementation-defined conservative estimate of the
/// total amount of bytes it can hold. This amount should be less than the total storage space on
/// the device. It must not be a function of the available storage space on the device.
///
/// User agents are strongly encouraged to consider navigation frequency, recency of visits,
/// bookmarking, and permission for "persistent-storage" when determining quotas.
///
/// Directly or indirectly revealing available storage space can lead to fingerprinting and leaking
/// information outside the scope of the origin involved.
fn storage_quota_for_bucket(_bucket_id: i64, _tx: &Transaction) -> Result<u64, String> {
    Ok(STORAGE_SHELF_QUOTA_BYTES)
}

/// <https://storage.spec.whatwg.org/#storage-usage>
///
/// The storage usage of a storage shelf is an implementation-defined rough estimate of the amount
/// of bytes used by it.
fn directory_size(path: &Path) -> Result<u64, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.to_string()),
    };
    if metadata.is_file() {
        return Ok(metadata.len());
    }

    if !metadata.is_dir() {
        return Ok(0);
    }

    let mut size = 0_u64;
    for entry in fs::read_dir(path).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        size += directory_size(&entry.path())?;
    }
    Ok(size)
}

impl RegistryEngine for SqliteEngine {
    type Error = rusqlite::Error;

    fn database_paths(
        &mut self,
        bottle_id: i64,
    ) -> Result<Vec<(String, PathBuf)>, ClientStorageError<Self::Error>> {
        let mut query = self.connection.prepare(
            "SELECT databases.name, directories.path FROM databases
             JOIN directories ON directories.database_id = databases.id
             WHERE databases.bottle_id = ?1",
        )?;
        let rows = query.query_map([bottle_id], |row| {
            let path: String = row.get(1)?;
            Ok((
                row.get(0)?,
                database_path(&self.base_dir, Path::new(&path))?,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn get_database_path(
        &mut self,
        bottle_id: i64,
        name: String,
    ) -> Result<Option<PathBuf>, ClientStorageError<Self::Error>> {
        Ok(registered_database_path(
            &self.connection,
            &self.base_dir,
            bottle_id,
            &name,
        )?)
    }

    /// Create a database for the indexedDB endpoint.
    fn create_database(
        &mut self,
        bottle_id: i64,
        name: String,
    ) -> Result<(PathBuf, bool), ClientStorageError<Self::Error>> {
        let tx = self.connection.transaction()?;

        if let Some(path) = registered_database_path(&tx, &self.base_dir, bottle_id, &name)? {
            // The profile may have been restored without this database's files.
            if path
                .try_exists()
                .map_err(|_| ClientStorageError::DirectoryCreationFailed)?
            {
                return Ok((path, false));
            }
            fs::create_dir_all(&path).map_err(|_| ClientStorageError::DirectoryCreationFailed)?;
            return Ok((path, true));
        }

        let database_id: i64 = tx
            .query_row(
                "INSERT INTO databases (bottle_id, name) VALUES (?1, ?2)
             ON CONFLICT(bottle_id, name) DO UPDATE SET name = excluded.name
            RETURNING id;",
                (bottle_id, name),
                |row| row.get(0),
            )
            .map_err(ClientStorageError::Internal)?;

        let path = database_path(&self.base_dir, &database_directory(Uuid::new_v4()))?;

        let path_str = path.to_str().ok_or_else(|| {
            ClientStorageError::Internal(rusqlite::Error::InvalidParameterName(String::from(
                "path",
            )))
        })?;

        tx.execute(
            "INSERT INTO directories (database_id, path) VALUES (?1, ?2);",
            (database_id, path_str),
        )
        .map_err(ClientStorageError::Internal)?;

        tx.commit().map_err(ClientStorageError::Internal)?;

        std::fs::create_dir_all(&path).map_err(|_| ClientStorageError::DirectoryCreationFailed)?;

        Ok((path, true))
    }

    /// Delete a database for the indexedDB endpoint.
    fn delete_database(
        &mut self,
        bottle_id: i64,
        name: String,
    ) -> Result<(), ClientStorageError<Self::Error>> {
        let tx = self.connection.transaction()?;

        let path = registered_database_path(&tx, &self.base_dir, bottle_id, &name)?
            .ok_or(ClientStorageError::DatabaseDoesNotExist)?;
        tx.execute(
            "DELETE FROM databases WHERE bottle_id = ?1 AND name = ?2;",
            (bottle_id, name),
        )?;

        if tx.changes() == 0 {
            return Err(ClientStorageError::DatabaseDoesNotExist);
        }
        // Note: directory deleted through SQL cascade.

        tx.commit()?;

        // Delete the directory on disk.
        // Note: on Windows this needs to be done outside of the transaction,
        // because the transaction holds a file lock.
        match fs::remove_dir_all(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(ClientStorageError::DirectoryDeletionFailed),
        }
    }

    /// <https://storage.spec.whatwg.org/#obtain-a-storage-bottle-map>
    fn obtain_a_storage_bottle_map(
        &mut self,
        shed: Shed,
        storage_identifier: StorageIdentifier,
        origin: &str,
    ) -> Result<i64, ClientStorageError<Self::Error>> {
        let tx = self.connection.transaction()?;

        // Steps 1-3 (selecting the shed) are done by the caller.
        let storage_type = shed.storage_type();
        let shed_id = ensure_storage_shed(&shed, &tx)?;

        // Step 4. Let shelf be the result of running obtain a storage shelf, with shed,
        // environment, and type.
        // Step 5. If shelf is failure, then return failure.
        let shelf = obtain_a_storage_shelf(shed_id, origin, storage_type, &tx)?;

        // Step 6. Let bucket be shelf’s bucket map["default"].
        let bucket_id = shelf.default_bucket_id;

        let bottle_id: i64 = tx.query_row(
            "SELECT id FROM bottles WHERE bucket_id = ?1 AND identifier = ?2;",
            (bucket_id, storage_identifier.as_str()),
            |row| row.get(0),
        )?;

        tx.commit()?;

        // Step 7. Let bottle be bucket’s bottle map[identifier].
        // Note: Steps 8-10 (creating and returning the storage proxy map) are done by the
        // caller, which owns the IPC handle that the proxy map needs.
        Ok(bottle_id)
    }

    fn persisted(&mut self, origin: &str) -> Result<bool, String> {
        let tx = self
            .connection
            .transaction()
            .map_err(|error| error.to_string())?;

        // <https://storage.spec.whatwg.org/#dom-storagemanager-persisted>
        // Let shelf be the result of running obtain a local storage shelf with this’s relevant
        // settings object.
        let shelf = obtain_a_local_storage_shelf(origin, &tx)?;

        // Let persisted be true if shelf’s bucket map["default"]'s mode is "persistent";
        // otherwise false.
        // It will be false when there’s an internal error.
        let persisted = bucket_mode(shelf.default_bucket_id, &tx)
            .is_ok_and(|mode| mode == BucketMode::Persistent) &&
            tx.commit().is_ok();

        Ok(persisted)
    }

    fn persist(&mut self, origin: &str, permission_granted: bool) -> Result<bool, String> {
        let tx = self
            .connection
            .transaction()
            .map_err(|error| error.to_string())?;

        // <https://storage.spec.whatwg.org/#dom-storagemanager-persist>
        // Let shelf be the result of running obtain a local storage shelf with this’s relevant
        // settings object.
        let shelf = obtain_a_local_storage_shelf(origin, &tx)?;

        // Let bucket be shelf’s bucket map["default"].
        let bucket_id = shelf.default_bucket_id;

        // Let persisted be true if bucket’s mode is "persistent"; otherwise false.
        // It will be false when there’s an internal error.
        let mut persisted =
            bucket_mode(bucket_id, &tx).is_ok_and(|mode| mode == BucketMode::Persistent);

        // If persisted is false and permission is "granted", then:
        // Set bucket’s mode to "persistent".
        // If there was no internal error, then set persisted to true.
        if !persisted && permission_granted {
            persisted = set_bucket_mode(bucket_id, BucketMode::Persistent, &tx).is_ok();
        }

        if tx.commit().is_err() {
            persisted = false;
        }

        Ok(persisted)
    }

    fn estimate(&mut self, origin: &str) -> Result<(u64, u64), String> {
        let tx = self
            .connection
            .transaction()
            .map_err(|error| error.to_string())?;

        // <https://storage.spec.whatwg.org/#dom-storagemanager-estimate>
        // Let shelf be the result of running obtain a local storage shelf with this’s relevant
        // settings object.
        let shelf = obtain_a_local_storage_shelf(origin, &tx)?;

        // Let usage be storage usage for shelf.
        let usage = storage_usage_for_bucket(&self.base_dir, shelf.default_bucket_id, &tx)?;
        // Let quota be storage quota for shelf.
        let quota = storage_quota_for_bucket(shelf.default_bucket_id, &tx)?;

        tx.commit().map_err(|error| error.to_string())?;

        Ok((usage, quota))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_and_moved_profiles_use_their_own_databases() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let original = root.join("original");
        let copy = root.join("copy");
        let moved = root.join("moved");
        fs::create_dir_all(&original).unwrap();
        let origin = "https://example.test";
        let mut registry = SqliteEngine::new(original.clone()).unwrap();
        let bottle = registry
            .obtain_a_storage_bottle_map(Shed::Local, StorageIdentifier::IndexedDB, origin)
            .unwrap();
        let (source, _) = registry.create_database(bottle, "books".into()).unwrap();
        fs::write(source.join("data"), b"original").unwrap();
        drop(registry);

        let relative = source.strip_prefix(&original).unwrap();
        let target = copy.join(relative);
        fs::create_dir_all(&target).unwrap();
        fs::copy(original.join("reg.sqlite"), copy.join("reg.sqlite")).unwrap();
        fs::write(target.join("data"), b"copy").unwrap();
        let mut registry = SqliteEngine::new(copy.clone()).unwrap();
        let stored: String = registry
            .connection
            .query_row("SELECT path FROM directories", [], |row| row.get(0))
            .unwrap();
        assert_eq!(Path::new(&stored), target);
        assert_eq!(registry.estimate(origin).unwrap().0, 4);
        let (path, created) = registry.create_database(bottle, "books".into()).unwrap();
        assert!(!created);
        assert_eq!(path, target);
        registry.delete_database(bottle, "books".into()).unwrap();
        assert!(!target.exists());
        assert_eq!(fs::read(source.join("data")).unwrap(), b"original");
        drop(registry);

        fs::rename(&original, &moved).unwrap();
        let mut registry = SqliteEngine::new(moved.clone()).unwrap();
        let (path, created) = registry.create_database(bottle, "books".into()).unwrap();
        assert!(!created);
        assert_eq!(path, moved.join(relative));
        assert_eq!(fs::read(path.join("data")).unwrap(), b"original");
        drop(registry);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lookup_and_delete_do_not_recreate_missing_directories() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let mut registry = SqliteEngine::memory(root.clone()).unwrap();
        let origin = "https://example.test";
        let bottle = registry
            .obtain_a_storage_bottle_map(Shed::Local, StorageIdentifier::IndexedDB, origin)
            .unwrap();
        assert_eq!(
            registry.get_database_path(bottle, "books".into()).unwrap(),
            None
        );
        assert!(!root.exists());
        let (path, created) = registry.create_database(bottle, "books".into()).unwrap();
        assert!(created);
        let other = registry
            .obtain_a_storage_bottle_map(
                Shed::Local,
                StorageIdentifier::IndexedDB,
                "https://other.test",
            )
            .unwrap();
        assert!(registry.database_paths(other).unwrap().is_empty());
        assert_eq!(
            registry.database_paths(bottle).unwrap(),
            [("books".into(), path.clone())]
        );
        fs::remove_dir_all(&path).unwrap();
        assert_eq!(
            registry
                .get_database_path(bottle, "books".into())
                .unwrap()
                .as_ref(),
            Some(&path)
        );
        assert_eq!(registry.estimate(origin).unwrap().0, 0);
        assert!(!path.exists());
        let (reopened, created) = registry.create_database(bottle, "books".into()).unwrap();
        assert!(created);
        assert_eq!(reopened, path);
        assert!(path.is_dir());
        fs::remove_dir_all(&path).unwrap();
        registry.delete_database(bottle, "books".into()).unwrap();
        assert!(!path.exists());
        assert_eq!(
            registry.get_database_path(bottle, "books".into()).unwrap(),
            None
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reject_invalid_directory_before_deleting_the_registry_row() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let mut registry = SqliteEngine::memory(root.clone()).unwrap();
        let bottle = registry
            .obtain_a_storage_bottle_map(
                Shed::Local,
                StorageIdentifier::IndexedDB,
                "https://example.test",
            )
            .unwrap();
        let (path, _) = registry.create_database(bottle, "books".into()).unwrap();
        let other = root.join("other");
        fs::create_dir(&other).unwrap();
        registry
            .connection
            .execute(
                "UPDATE directories SET path = ?1",
                [other.to_str().unwrap()],
            )
            .unwrap();
        assert!(registry.get_database_path(bottle, "books".into()).is_err());
        assert!(registry.delete_database(bottle, "books".into()).is_err());
        assert!(registry.create_database(bottle, "books".into()).is_err());
        assert!(path.exists());
        assert!(other.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn reject_redirected_bottle_directory() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let original = root.join("original");
        let copy = root.join("copy");
        let relative = database_directory(Uuid::new_v4());
        fs::create_dir_all(original.join(&relative)).unwrap();
        fs::create_dir(&copy).unwrap();
        std::os::unix::fs::symlink(original.join("bottles"), copy.join("bottles")).unwrap();
        assert!(database_path(&copy, &relative).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
