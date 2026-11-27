//! Minimal transaction boundary for catalog and heap-table v0.
//!
//! Stage 6 implements a deliberately small single-writer transaction layer.
//! Dirty catalog and heap pages are staged in memory, written to WAL as full
//! page images on commit, and only then copied to the database file. Rollback
//! drops staged pages, so uncommitted inserts and table creates do not reach the
//! data file through this API.

use rdbms_catalog::{Catalog, CatalogStore, ColumnDef, HeapRow, CATALOG_PAGE_ID};
use rdbms_core::{DbError, DbResult, PageId, RelationId, RowId, SlotId, TxId};
use rdbms_index::{self, BPlusTreePageStore, IndexKey};
use rdbms_page::{Page, PageType};
use rdbms_vfs::{open_page_file, Vfs, VfsFile};
use rdbms_wal::{WalRecordKind, WalWriter};
use std::collections::BTreeMap;
use std::path::Path;

/// First transaction id produced with an empty WAL stream.
pub const FIRST_TX_ID: TxId = TxId(1);

/// Runtime state for a transaction handle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransactionState {
    /// The transaction may still accept writes.
    Active,
    /// The transaction committed successfully.
    Committed,
    /// The transaction was explicitly rolled back.
    RolledBack,
}

/// Catalog/heap handle with a WAL-backed transaction boundary.
pub struct TransactionalStore<F: VfsFile> {
    store: CatalogStore<F>,
    wal: WalWriter<F>,
    needs_recovery: bool,
    active_writer: bool,
}

impl<F: VfsFile> TransactionalStore<F> {
    /// Create a transactional store from an opened catalog store and WAL writer.
    pub fn new(store: CatalogStore<F>, wal: WalWriter<F>) -> Self {
        Self {
            store,
            wal,
            needs_recovery: false,
            active_writer: false,
        }
    }

    /// Borrow the committed catalog snapshot.
    pub fn catalog(&self) -> &Catalog {
        self.store.catalog()
    }

    /// Scan committed heap rows for a relation.
    pub fn full_scan(&self, relation_id: RelationId) -> DbResult<Vec<HeapRow>> {
        self.check_ready()?;
        self.store.full_scan(relation_id)
    }

    /// Read one committed heap row by physical row id.
    pub fn read_row(&self, relation_id: RelationId, row_id: RowId) -> DbResult<Option<HeapRow>> {
        self.check_ready()?;
        self.store.read_row(relation_id, row_id)
    }

    /// Look up row ids through a committed B+Tree index relation.
    pub fn lookup_index(
        &mut self,
        index_relation_id: RelationId,
        key: &IndexKey,
    ) -> DbResult<Vec<RowId>> {
        self.check_ready()?;
        let root_page_id = self
            .store
            .catalog()
            .relation_by_id(index_relation_id)
            .and_then(|relation| relation.index_storage())
            .ok_or(DbError::User(format!(
                "unknown index relation id: {}",
                index_relation_id.0
            )))?
            .root_page_id();
        let mut page_store = CommittedIndexPageStore {
            store: &mut self.store,
        };
        rdbms_index::lookup(&mut page_store, root_page_id, key)
    }

    /// Start one write transaction.
    pub fn begin(&mut self) -> DbResult<Transaction<'_, F>> {
        if self.active_writer {
            return Err(DbError::Retryable(
                "a write transaction is already active".to_string(),
            ));
        }

        self.check_ready()?;
        let tx_id = TxId(
            self.wal
                .max_tx_id()
                .checked_add(1)
                .ok_or_else(|| DbError::User("transaction id overflow".into()))?,
        );
        self.active_writer = true;
        if let Err(error) = self.wal.append(WalRecordKind::BeginTx { tx_id }) {
            self.needs_recovery = true;
            self.active_writer = false;
            return Err(error);
        }

        let working_catalog = self.store.catalog().clone();
        Ok(Transaction {
            manager: self,
            tx_id,
            working_catalog,
            dirty_pages: BTreeMap::new(),
            state: TransactionState::Active,
        })
    }

    /// Create a table in its own transaction.
    pub fn create_table_autocommit(
        &mut self,
        name: impl Into<String>,
        columns: Vec<ColumnDef>,
    ) -> DbResult<RelationId> {
        let mut transaction = self.begin()?;
        let relation_id = transaction.create_table(name, columns)?;
        transaction.commit()?;
        Ok(relation_id)
    }

    /// Insert one raw row in its own transaction.
    pub fn insert_row_autocommit(
        &mut self,
        relation_id: RelationId,
        bytes: &[u8],
    ) -> DbResult<RowId> {
        let mut transaction = self.begin()?;
        let row_id = transaction.insert_row(relation_id, bytes)?;
        transaction.commit()?;
        Ok(row_id)
    }


    /// Register extension metadata in its own transaction.
    pub fn register_extension_autocommit(
        &mut self,
        name: impl Into<String>,
        abi_version: u32,
        kind: impl Into<String>,
    ) -> DbResult<bool> {
        let mut transaction = self.begin()?;
        let inserted = transaction.register_extension(name, abi_version, kind)?;
        transaction.commit()?;
        Ok(inserted)
    }

    /// Force both database and WAL files through their VFS sync boundaries.
    pub fn sync_data(&mut self) -> DbResult<()> {
        self.check_ready()?;
        let result = self.wal.sync_data().and_then(|_| self.store.sync_data());
        self.needs_recovery = result.is_err();
        result
    }

    /// Consume the handle and return the catalog store plus WAL writer.
    pub fn into_parts(self) -> (CatalogStore<F>, WalWriter<F>) {
        (self.store, self.wal)
    }

    /// Check whether an earlier I/O failure requires closing and reopening this store.
    pub fn check_ready(&self) -> DbResult<()> {
        if self.needs_recovery {
            return Err(DbError::Retryable(
                "close and reopen the database after a failed write".into(),
            ));
        }
        Ok(())
    }

    fn finish_writer(&mut self) {
        self.active_writer = false;
    }
}

/// Open catalog data and WAL files through one VFS implementation.
pub fn open_transactional_store<V>(
    vfs: &V,
    data_path: impl AsRef<Path>,
    wal_path: impl AsRef<Path>,
) -> DbResult<TransactionalStore<V::File>>
where
    V: Vfs,
{
    if data_path.as_ref() == wal_path.as_ref() {
        return Err(DbError::User("data and WAL require separate paths".into()));
    }
    let (wal, records) = WalWriter::open_scanned(vfs.open_database(wal_path.as_ref())?)?;
    let data = open_page_file(vfs, data_path)?;
    let recovered = rdbms_recovery::recover_records(data, &records)?;
    let store = CatalogStore::open(recovered.into_page_file())?;
    Ok(TransactionalStore::new(store, wal))
}

/// Active write transaction.
pub struct Transaction<'a, F: VfsFile> {
    manager: &'a mut TransactionalStore<F>,
    tx_id: TxId,
    working_catalog: Catalog,
    dirty_pages: BTreeMap<PageId, Page>,
    state: TransactionState,
}

impl<'a, F: VfsFile> Transaction<'a, F> {
    /// Transaction id assigned by the manager.
    pub fn tx_id(&self) -> TxId {
        self.tx_id
    }

    /// Current transaction state.
    pub fn state(&self) -> TransactionState {
        self.state
    }

    /// Borrow the transaction-local catalog snapshot.
    pub fn catalog(&self) -> &Catalog {
        &self.working_catalog
    }

    /// Register extension metadata inside this transaction.
    pub fn register_extension(
        &mut self,
        name: impl Into<String>,
        abi_version: u32,
        kind: impl Into<String>,
    ) -> DbResult<bool> {
        self.ensure_active()?;
        let inserted = self
            .working_catalog
            .register_extension_metadata(name, abi_version, kind)?;
        if inserted {
            self.mark_catalog_dirty()?;
        }
        Ok(inserted)
    }

    /// Create a heap table inside this transaction.
    pub fn create_table(
        &mut self,
        name: impl Into<String>,
        columns: Vec<ColumnDef>,
    ) -> DbResult<RelationId> {
        self.ensure_active()?;
        let (relation_id, first_page_id) = self.working_catalog.create_table_metadata(name, columns)?;
        self.dirty_pages
            .insert(first_page_id, Page::new(first_page_id, PageType::Heap));
        self.mark_catalog_dirty()?;
        Ok(relation_id)
    }

    /// Create an empty B+Tree index relation inside this transaction.
    pub fn create_index(
        &mut self,
        name: impl Into<String>,
        table_id: RelationId,
        column_name: impl Into<String>,
    ) -> DbResult<(RelationId, PageId)> {
        self.ensure_active()?;
        let (index_relation_id, root_page_id) = self
            .working_catalog
            .create_index_metadata(name, table_id, column_name)?;
        {
            let mut page_store = TransactionIndexPageStore { transaction: self };
            rdbms_index::initialize_root(&mut page_store, root_page_id)?;
        }
        self.mark_catalog_dirty()?;
        Ok((index_relation_id, root_page_id))
    }

    /// Insert one index entry into a B+Tree index relation.
    pub fn insert_index_entry(
        &mut self,
        index_relation_id: RelationId,
        key: IndexKey,
        row_id: RowId,
    ) -> DbResult<()> {
        self.ensure_active()?;
        let root_page_id = self
            .working_catalog
            .relation_by_id(index_relation_id)
            .and_then(|relation| relation.index_storage())
            .ok_or(DbError::User(format!(
                "unknown index relation id: {}",
                index_relation_id.0
            )))?
            .root_page_id();
        let new_root_page_id = {
            let mut page_store = TransactionIndexPageStore { transaction: self };
            rdbms_index::insert(&mut page_store, root_page_id, key, row_id)?
        };
        if new_root_page_id != root_page_id {
            self.working_catalog
                .set_index_root_page(index_relation_id, new_root_page_id)?;
        }
        self.mark_catalog_dirty()?;
        Ok(())
    }

    /// Insert raw row bytes into a heap table inside this transaction.
    pub fn insert_row(&mut self, relation_id: RelationId, bytes: &[u8]) -> DbResult<RowId> {
        self.ensure_active()?;
        self.ensure_heap_relation(relation_id)?;
        let page_ids = self.heap_pages(relation_id)?.to_vec();

        for page_id in page_ids {
            let mut page = self.load_page(page_id)?;
            match page.insert_record(bytes) {
                Ok(slot_id) => {
                    self.dirty_pages.insert(page_id, page);
                    return Ok(RowId { page_id, slot_id });
                }
                Err(DbError::User(_)) => {}
                Err(error) => return Err(error),
            }
        }

        let page_id = self.working_catalog.allocate_page_id()?;
        let mut page = Page::new(page_id, PageType::Heap);
        let slot_id = page.insert_record(bytes)?;
        self.working_catalog.append_heap_page(relation_id, page_id)?;
        self.dirty_pages.insert(page_id, page);
        self.mark_catalog_dirty()?;
        Ok(RowId { page_id, slot_id })
    }

    /// Delete one live heap row, reclaiming its payload space.
    pub fn delete_row(&mut self, relation_id: RelationId, row_id: RowId) -> DbResult<()> {
        self.ensure_active()?;
        if !self.heap_pages(relation_id)?.contains(&row_id.page_id) {
            return Err(DbError::User("row does not belong to table".into()));
        }
        let mut page = self.load_page(row_id.page_id)?;
        if !page.delete_record(row_id.slot_id)? {
            return Err(DbError::Corruption("expected live heap row".into()));
        }
        page.compact()?;
        self.dirty_pages.insert(row_id.page_id, page);
        Ok(())
    }

    /// Remove the exact indexed row, preserving duplicate keys.
    pub fn remove_index_entry(
        &mut self,
        index_id: RelationId,
        key: &IndexKey,
        row_id: RowId,
    ) -> DbResult<()> {
        self.ensure_active()?;
        let root = self
            .working_catalog
            .relation_by_id(index_id)
            .and_then(|r| r.index_storage())
            .ok_or(DbError::InternalInvariant("expected index relation"))?
            .root_page_id();
        rdbms_index::remove(
            &mut TransactionIndexPageStore { transaction: self },
            root,
            key,
            row_id,
        )
    }

    /// Scan heap rows visible inside this transaction.
    pub fn full_scan(&self, relation_id: RelationId) -> DbResult<Vec<HeapRow>> {
        self.ensure_active()?;
        self.ensure_heap_relation(relation_id)?;
        let mut rows = Vec::new();

        for page_id in self.heap_pages(relation_id)? {
            let page = self.load_page(*page_id)?;
            let header = page.header()?;
            if header.page_type != PageType::Heap {
                return Err(DbError::Corruption(format!(
                    "relation page is not a heap page: {}",
                    page_id.0
                )));
            }

            for slot_index in 0..header.slot_count {
                let slot_id = SlotId(slot_index);
                if let Some(bytes) = page.read_record(slot_id)? {
                    rows.push(HeapRow {
                        row_id: RowId {
                            page_id: *page_id,
                            slot_id,
                        },
                        bytes: bytes.to_vec(),
                    });
                }
            }
        }

        Ok(rows)
    }

    /// Commit staged pages: WAL full-page images, WAL sync, data write, data sync.
    pub fn commit(mut self) -> DbResult<()> {
        self.ensure_active()?;
        self.manager.needs_recovery = true;
        for page in self.dirty_pages.values() {
            self.manager
                .wal
                .append(WalRecordKind::page_image(self.tx_id, page)?)?;
        }
        self.manager
            .wal
            .append(WalRecordKind::CommitTx { tx_id: self.tx_id })?;
        self.manager.wal.sync_data()?;

        for page in self.dirty_pages.values() {
            self.manager.store.page_file_mut().write_page(page)?;
        }
        self.manager.store.sync_data()?;
        self.manager
            .store
            .replace_catalog(self.working_catalog.clone());
        self.manager.needs_recovery = false;
        self.state = TransactionState::Committed;
        self.manager.finish_writer();
        Ok(())
    }

    /// Roll back this transaction by discarding all staged pages.
    pub fn rollback(mut self) -> DbResult<()> {
        self.ensure_active()?;
        let result = self
            .manager
            .wal
            .append(WalRecordKind::AbortTx { tx_id: self.tx_id })
            .and_then(|_| self.manager.wal.sync_data());
        self.manager.needs_recovery = result.is_err();
        self.dirty_pages.clear();
        self.state = TransactionState::RolledBack;
        self.manager.finish_writer();
        result
    }

    fn ensure_active(&self) -> DbResult<()> {
        if self.state == TransactionState::Active {
            Ok(())
        } else {
            Err(DbError::User("transaction is no longer active".to_string()))
        }
    }

    fn mark_catalog_dirty(&mut self) -> DbResult<()> {
        let page = self.working_catalog.to_page()?;
        self.dirty_pages.insert(CATALOG_PAGE_ID, page);
        Ok(())
    }

    fn ensure_heap_relation(&self, relation_id: RelationId) -> DbResult<()> {
        let relation = self.working_catalog.relation_by_id(relation_id).ok_or(DbError::User(
            format!("unknown relation id: {}", relation_id.0),
        ))?;
        if !relation.is_heap_table() {
            return Err(DbError::User(format!(
                "relation is not a heap table: {}",
                relation_id.0
            )));
        }
        Ok(())
    }

    fn heap_pages(&self, relation_id: RelationId) -> DbResult<&[PageId]> {
        let relation = self.working_catalog.relation_by_id(relation_id).ok_or(DbError::User(
            format!("unknown relation id: {}", relation_id.0),
        ))?;
        Ok(relation.heap_pages())
    }

    fn load_page(&self, page_id: PageId) -> DbResult<Page> {
        if let Some(page) = self.dirty_pages.get(&page_id) {
            return Ok(page.clone());
        }
        self.manager.store.page_file().read_page(page_id)
    }
}

impl<'a, F: VfsFile> Drop for Transaction<'a, F> {
    fn drop(&mut self) {
        if self.state == TransactionState::Active {
            self.manager.finish_writer();
        }
    }
}

struct TransactionIndexPageStore<'b, 'a, F: VfsFile> {
    transaction: &'b mut Transaction<'a, F>,
}

impl<'b, 'a, F: VfsFile> BPlusTreePageStore for TransactionIndexPageStore<'b, 'a, F> {
    fn load_page(&mut self, page_id: PageId) -> DbResult<Page> {
        self.transaction.load_page(page_id)
    }

    fn store_page(&mut self, page: Page) -> DbResult<()> {
        let page_id = page.header()?.page_id;
        self.transaction.dirty_pages.insert(page_id, page);
        Ok(())
    }

    fn allocate_page(&mut self) -> DbResult<PageId> {
        self.transaction.working_catalog.allocate_page_id()
    }
}

struct CommittedIndexPageStore<'a, F: VfsFile> {
    store: &'a mut CatalogStore<F>,
}

impl<'a, F: VfsFile> BPlusTreePageStore for CommittedIndexPageStore<'a, F> {
    fn load_page(&mut self, page_id: PageId) -> DbResult<Page> {
        self.store.page_file().read_page(page_id)
    }

    fn store_page(&mut self, _page: Page) -> DbResult<()> {
        Err(DbError::InternalInvariant(
            "read-only index page store cannot write pages",
        ))
    }

    fn allocate_page(&mut self) -> DbResult<PageId> {
        Err(DbError::InternalInvariant(
            "read-only index page store cannot allocate pages",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdbms_recovery::DatabasePaths;
    use rdbms_vfs::StdVfs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn autocommit_create_insert_and_full_scan() -> DbResult<()> {
        let paths = temp_database_paths("autocommit_scan");
        let vfs = StdVfs::new();
        let mut store = open_transactional_store(&vfs, paths.data_path(), paths.wal_path())?;

        let relation_id = store.create_table_autocommit(
            "events",
            vec![ColumnDef::new("payload", "bytes")],
        )?;
        let row_id = store.insert_row_autocommit(relation_id, b"first event")?;
        let rows = store.full_scan(relation_id)?;

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].row_id, row_id);
        assert_eq!(rows[0].bytes, b"first event".to_vec());

        cleanup_database_paths(paths);
        Ok(())
    }

    #[test]
    fn autocommit_registers_extension_metadata() -> DbResult<()> {
        let paths = temp_database_paths("register_extension");
        let vfs = StdVfs::new();
        let mut store = open_transactional_store(&vfs, paths.data_path(), paths.wal_path())?;

        assert!(store.register_extension_autocommit("stdlib", 1, "static")?);
        assert!(!store.register_extension_autocommit("stdlib", 1, "static")?);
        let extension = store
            .catalog()
            .extension_by_name("stdlib")
            .ok_or(DbError::InternalInvariant("extension metadata missing"))?;
        assert_eq!(extension.abi_version, 1);
        assert_eq!(extension.kind, "static");

        cleanup_database_paths(paths);
        Ok(())
    }

    #[test]
    fn rollback_drops_uncommitted_insert() -> DbResult<()> {
        let paths = temp_database_paths("rollback_insert");
        let vfs = StdVfs::new();
        let mut store = open_transactional_store(&vfs, paths.data_path(), paths.wal_path())?;
        let relation_id = store.create_table_autocommit(
            "items",
            vec![ColumnDef::new("payload", "bytes")],
        )?;

        {
            let mut transaction = store.begin()?;
            transaction.insert_row(relation_id, b"uncommitted")?;
            assert_eq!(transaction.full_scan(relation_id)?.len(), 1);
            transaction.rollback()?;
        }

        assert!(store.full_scan(relation_id)?.is_empty());

        cleanup_database_paths(paths);
        Ok(())
    }

    #[test]
    fn rollback_drops_uncommitted_table_create() -> DbResult<()> {
        let paths = temp_database_paths("rollback_create");
        let vfs = StdVfs::new();
        let mut store = open_transactional_store(&vfs, paths.data_path(), paths.wal_path())?;

        {
            let mut transaction = store.begin()?;
            let relation_id = transaction.create_table(
                "scratch",
                vec![ColumnDef::new("payload", "bytes")],
            )?;
            assert!(transaction.catalog().relation_by_id(relation_id).is_some());
            transaction.rollback()?;
        }

        assert!(store.catalog().relation_by_name("scratch").is_none());

        cleanup_database_paths(paths);
        Ok(())
    }

    #[test]
    fn committed_pages_can_be_recovered_from_wal() -> DbResult<()> {
        let paths = temp_database_paths("recovery_from_wal");
        let vfs = StdVfs::new();
        let relation_id;

        {
            let mut store = open_transactional_store(&vfs, paths.data_path(), paths.wal_path())?;
            let mut transaction = store.begin()?;
            relation_id = transaction.create_table(
                "audit",
                vec![ColumnDef::new("payload", "bytes")],
            )?;
            transaction.insert_row(relation_id, b"committed through wal")?;
            transaction.commit()?;
        }

        std::fs::remove_file(paths.data_path())?;

        let store = open_transactional_store(&vfs, paths.data_path(), paths.wal_path())?;
        let rows = store.full_scan(relation_id)?;

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].bytes, b"committed through wal".to_vec());

        cleanup_database_paths(paths);
        Ok(())
    }

    #[test]
    fn reopen_allocates_above_unfinished_and_aborted_transactions() -> DbResult<()> {
        let paths = temp_database_paths("identity");
        let vfs = StdVfs::new();
        for (id, rollback) in [(17, true), (19, false)] {
            let mut wal = WalWriter::new(vfs.open_database(paths.wal_path())?)?;
            wal.append(WalRecordKind::BeginTx { tx_id: TxId(id) })?;
            if rollback {
                wal.append(WalRecordKind::AbortTx { tx_id: TxId(id) })?;
            }
            wal.sync_data()?;
        }
        for expected in [20, 21] {
            let mut store = open_transactional_store(&vfs, paths.data_path(), paths.wal_path())?;
            let tx = store.begin()?;
            assert_eq!(tx.tx_id(), TxId(expected));
            tx.rollback()?;
        }
        cleanup_database_paths(paths);
        Ok(())
    }

    #[test]
    fn failed_data_install_requires_reopen_and_recovers_committed_row() -> DbResult<()> {
        use rdbms_vfs::StdVfsFile;
        use std::cell::Cell;
        use std::rc::Rc;

        struct FaultFile {
            inner: StdVfsFile,
            fail_write: Rc<Cell<bool>>,
            data: bool,
        }
        impl VfsFile for FaultFile {
            fn read_exact_at(&self, pos: u64, buf: &mut [u8]) -> DbResult<()> {
                self.inner.read_exact_at(pos, buf)
            }
            fn write_all_at(&mut self, pos: u64, buf: &[u8]) -> DbResult<()> {
                if self.data && self.fail_write.replace(false) {
                    return Err(std::io::Error::other("injected data write failure").into());
                }
                self.inner.write_all_at(pos, buf)
            }
            fn len(&self) -> DbResult<u64> {
                self.inner.len()
            }
            fn sync_data(&mut self) -> DbResult<()> {
                self.inner.sync_data()
            }
        }
        struct FaultVfs {
            paths: DatabasePaths,
            fail_write: Rc<Cell<bool>>,
        }
        impl Vfs for FaultVfs {
            type File = FaultFile;
            fn open_database(&self, path: &Path) -> DbResult<FaultFile> {
                Ok(FaultFile {
                    inner: StdVfs::new().open_database(path)?,
                    fail_write: self.fail_write.clone(),
                    data: path == self.paths.data_path(),
                })
            }
        }

        let vfs = FaultVfs {
            paths: temp_database_paths("failed_install"),
            fail_write: Rc::default(),
        };
        let open = || open_transactional_store(&vfs, vfs.paths.data_path(), vfs.paths.wal_path());
        let mut store = open()?;
        let id = store.create_table_autocommit("t", vec![ColumnDef::new("v", "bytes")])?;
        vfs.fail_write.set(true);
        assert!(matches!(
            store.insert_row_autocommit(id, b"once"),
            Err(DbError::Io(_))
        ));
        assert!(store.begin().is_err());
        assert!(store.full_scan(id).is_err());
        drop(store);
        let recovered = open()?;
        let rows = recovered.full_scan(id)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].bytes, b"once");
        drop(recovered);
        cleanup_database_paths(vfs.paths);
        Ok(())
    }

    fn temp_database_paths(test_name: &str) -> DatabasePaths {
        let base = temp_base_path(test_name);
        DatabasePaths::new(base.with_extension("dbonrs"), base.with_extension("wal"))
    }

    fn temp_base_path(test_name: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        path.push(format!(
            "rdbms_tx_{test_name}_{}_{}",
            std::process::id(),
            nanos
        ));
        path
    }

    fn cleanup_database_paths(paths: DatabasePaths) {
        let _ = std::fs::remove_file(paths.data_path());
        let _ = std::fs::remove_file(paths.wal_path());
    }
}
