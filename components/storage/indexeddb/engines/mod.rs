/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::VecDeque;

use malloc_size_of::MallocSizeOf;
use malloc_size_of_derive::MallocSizeOf;
#[cfg(test)]
use storage_traits::indexeddb::CreateObjectResult;
use storage_traits::indexeddb::{AsyncOperation, IndexedDBIndex, IndexedDBTxnMode, KeyPath};

pub use self::sqlite::SqliteEngine;

mod sqlite;

#[derive(MallocSizeOf)]
pub struct KvsOperation {
    pub store_name: String,
    pub operation: AsyncOperation,
}

#[derive(MallocSizeOf)]
pub struct KvsTransaction {
    // Mode could be used by a more optimal implementation of transactions
    // that has different allocated threadpools for reading and writing
    pub mode: IndexedDBTxnMode,
    pub requests: VecDeque<KvsOperation>,
}

pub trait KvsEngine: MallocSizeOf {
    type Error: std::error::Error;

    /// One writer owns the backing database until the logical transaction ends.
    fn writer_id(&self) -> Option<u64>;
    fn begin_write(&mut self, txn: u64) -> Result<(), Self::Error>;
    fn commit_write(&mut self, txn: u64, version: Option<u64>) -> Result<(), Self::Error>;
    fn rollback_write(&mut self, txn: u64) -> Result<(), Self::Error>;

    #[cfg(test)]
    fn create_store(
        &self,
        store_name: &str,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    ) -> Result<CreateObjectResult, Self::Error>;

    #[cfg(test)]
    fn delete_store(&self, store_name: &str) -> Result<(), Self::Error>;

    fn process_transaction(
        &self,
        transaction: KvsTransaction,
        on_complete: Box<dyn FnOnce() + Send + 'static>,
    );

    fn key_generator_current_number(&self, store_name: &str) -> Option<i64>;
    fn key_path(&self, store_name: &str) -> Option<KeyPath>;
    fn object_store_names(&self) -> Result<Vec<String>, Self::Error>;
    fn indexes(&self, store_name: &str) -> Result<Vec<IndexedDBIndex>, Self::Error>;

    fn version(&self) -> Result<u64, Self::Error>;
    fn set_version(&self, version: u64) -> Result<(), Self::Error>;
}
