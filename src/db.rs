//! The executor: runs parsed statements against tables stored in pages.
//!
//! # Storage
//!
//! Every table is a single leaf page (see [`crate::btree::leaf`]) holding its
//! rows by rowid. Until B+tree splits exist, a table is full once that one
//! page is full.
//!
//! **Page 0 is the catalog**, the list of tables, like SQLite's
//! `sqlite_schema`. It is itself a leaf page whose rows are records of
//!
//! ```text
//! (name TEXT, root_page INTEGER, sql TEXT)
//! ```
//!
//! where `sql` is a `CREATE TABLE` statement. Opening a database reads the
//! catalog and re-parses each `sql` to learn the table's columns.
//!
//! # Durability
//!
//! Every statement that changes data flushes the pager before returning, so
//! a successful `CREATE`/`INSERT` is on disk. There are no transactions yet:
//! a crash in the middle of a flush can leave a half-written file.

use crate::btree::leaf::{InsertError, Leaf, LeafMut};
use crate::pager::{Pager, Storage};
use crate::parser::{
    self,
    ast::{Statement, Type, Value},
};
use crate::record;

/// Page number of the catalog.
const CATALOG_PAGE: usize = 0;

/// A table as described by the catalog.
#[derive(Debug)]
struct Table {
    name: String,
    columns: Vec<(String, Type)>,
    /// Page holding the table's rows.
    root: usize,
}

/// What a statement produced.
#[derive(Debug, PartialEq)]
pub enum Output {
    /// The statement changed something and returns no rows.
    Done,
    /// Result of a `SELECT`: column names, then one `Vec` per row.
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
}

pub struct Database<S: Storage> {
    pager: Pager<S>,
    /// Loaded from the catalog on open, kept in step with it afterwards.
    tables: Vec<Table>,
}

impl<S: Storage> Database<S> {
    /// Open a database on `storage`, creating an empty catalog if the
    /// storage has no pages yet.
    pub fn open(storage: S) -> Result<Self, String> {
        let mut pager = Pager::new(storage);
        if pager.num_pages() == 0 {
            LeafMut::init(pager.page_mut(CATALOG_PAGE).map_err(io_err)?);
            pager.flush().map_err(io_err)?;
        }
        let tables = read_catalog(&mut pager)?;
        Ok(Self { pager, tables })
    }

    /// Names of all tables, in creation order.
    pub fn table_names(&self) -> Vec<&str> {
        self.tables.iter().map(|t| t.name.as_str()).collect()
    }

    /// Run one statement.
    pub fn execute(&mut self, statement: Statement) -> Result<Output, String> {
        match statement {
            Statement::Create { table, columns } => self.create(table, columns),
            Statement::Insert { table, values } => self.insert(&table, values),
            Statement::Select { table } => self.select(&table),
        }
    }

    fn create(&mut self, name: String, columns: Vec<(String, Type)>) -> Result<Output, String> {
        if self.find_table(&name).is_ok() {
            return Err(format!("table {name} already exists"));
        }
        for (i, (column, _)) in columns.iter().enumerate() {
            if columns[..i].iter().any(|(c, _)| c == column) {
                return Err(format!("duplicate column name: {column}"));
            }
        }

        let table = Table {
            name,
            columns,
            root: self.pager.num_pages(),
        };
        let entry = record::encode(&[
            Value::Str(table.name.clone()),
            Value::Int(table.root as i64),
            Value::Str(create_sql(&table)),
        ]);

        // Add the catalog row first: if the catalog is full, nothing changes.
        let catalog = self.pager.page_mut(CATALOG_PAGE).map_err(io_err)?;
        let mut catalog = LeafMut::new(catalog)?;
        let rowid = next_rowid(&catalog.as_ref());
        catalog.insert(rowid, &entry).map_err(|e| match e {
            InsertError::Full => "too many tables: the catalog page is full".to_string(),
            InsertError::DuplicateKey => unreachable!("rowid is past the last one"),
        })?;
        LeafMut::init(self.pager.page_mut(table.root).map_err(io_err)?);

        self.pager.flush().map_err(io_err)?;
        self.tables.push(table);
        Ok(Output::Done)
    }

    fn insert(&mut self, name: &str, values: Vec<Value>) -> Result<Output, String> {
        let table = self.find_table(name)?;
        if values.len() != table.columns.len() {
            return Err(format!(
                "table {name} has {} columns but {} values were supplied",
                table.columns.len(),
                values.len()
            ));
        }
        for ((column, ty), value) in table.columns.iter().zip(&values) {
            if !matches!(
                (ty, value),
                (Type::Integer, Value::Int(_)) | (Type::Text, Value::Str(_))
            ) {
                return Err(format!("column {column} expects {ty:?}, got {value}"));
            }
        }

        let root = table.root;
        let page = self.pager.page_mut(root).map_err(io_err)?;
        let mut leaf = LeafMut::new(page)?;
        let rowid = next_rowid(&leaf.as_ref());
        leaf.insert(rowid, &record::encode(&values))
            .map_err(|e| match e {
                InsertError::Full => {
                    format!("table {name} is full (a table is one page until B+tree splits exist)")
                }
                InsertError::DuplicateKey => unreachable!("rowid is past the last one"),
            })?;

        self.pager.flush().map_err(io_err)?;
        Ok(Output::Done)
    }

    fn select(&mut self, name: &str) -> Result<Output, String> {
        let table = self.find_table(name)?;
        let columns = table.columns.iter().map(|(c, _)| c.clone()).collect();
        let root = table.root;

        let leaf = Leaf::new(self.pager.page(root).map_err(io_err)?)?;
        let rows = leaf
            .iter()
            .map(|(rowid, payload)| {
                record::decode(payload).map_err(|e| format!("row {rowid} of {name}: {e}"))
            })
            .collect::<Result<_, _>>()?;
        Ok(Output::Rows { columns, rows })
    }

    fn find_table(&self, name: &str) -> Result<&Table, String> {
        self.tables
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(|| format!("no such table: {name}"))
    }

    #[cfg(test)]
    fn into_storage(self) -> S {
        self.pager.into_storage()
    }
}

/// Read every table from the catalog page.
fn read_catalog<S: Storage>(pager: &mut Pager<S>) -> Result<Vec<Table>, String> {
    let catalog = Leaf::new(pager.page(CATALOG_PAGE).map_err(io_err)?)
        .map_err(|e| format!("not a database file: page 0 is not a catalog ({e})"))?;

    catalog
        .iter()
        .map(|(rowid, payload)| {
            let bad = |why: &str| format!("corrupt catalog entry {rowid}: {why}");
            let row = record::decode(payload).map_err(|e| bad(&e))?;
            let [Value::Str(name), Value::Int(root), Value::Str(sql)] = row.as_slice() else {
                return Err(bad("expected (name, root_page, sql)"));
            };
            let Ok(Statement::Create { table, columns }) = parser::parse(sql) else {
                return Err(bad(&format!("unreadable sql {sql:?}")));
            };
            if &table != name {
                return Err(bad("name does not match its sql"));
            }
            Ok(Table {
                name: table,
                columns,
                root: usize::try_from(*root).map_err(|_| bad("negative root page"))?,
            })
        })
        .collect()
}

/// The `CREATE TABLE` statement that describes `table`, stored in the catalog.
fn create_sql(table: &Table) -> String {
    let columns: Vec<String> = table
        .columns
        .iter()
        .map(|(name, ty)| {
            let ty = match ty {
                Type::Integer => "INTEGER",
                Type::Text => "TEXT",
            };
            format!("{name} {ty}")
        })
        .collect();
    format!("CREATE TABLE {} ({})", table.name, columns.join(", "))
}

/// One more than the largest rowid in the page, or 1 if it is empty.
fn next_rowid(leaf: &Leaf) -> i64 {
    match leaf.cell_count() {
        0 => 1,
        n => leaf.rowid(n - 1) + 1,
    }
}

fn io_err(e: std::io::Error) -> String {
    format!("I/O error: {e}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pager::storage::test_util::TempPath;
    use crate::pager::{FileStorage, MemoryStorage};

    fn run<S: Storage>(db: &mut Database<S>, sql: &str) -> Result<Output, String> {
        db.execute(parser::parse(sql)?)
    }

    fn rows<S: Storage>(db: &mut Database<S>, table: &str) -> Vec<Vec<Value>> {
        match run(db, &format!("SELECT * FROM {table}")).unwrap() {
            Output::Rows { rows, .. } => rows,
            Output::Done => panic!("SELECT returned no rows"),
        }
    }

    fn users() -> Database<MemoryStorage> {
        let mut db = Database::open(MemoryStorage::new()).unwrap();
        run(&mut db, "CREATE TABLE users (id INTEGER, name TEXT)").unwrap();
        db
    }

    fn row(id: i64, name: &str) -> Vec<Value> {
        vec![Value::Int(id), Value::Str(name.into())]
    }

    #[test]
    fn new_database_is_empty() {
        let db = Database::open(MemoryStorage::new()).unwrap();
        assert!(db.table_names().is_empty());
    }

    #[test]
    fn insert_then_select() {
        let mut db = users();
        assert_eq!(
            run(&mut db, "SELECT * FROM users").unwrap(),
            Output::Rows {
                columns: vec!["id".into(), "name".into()],
                rows: vec![],
            }
        );
        run(&mut db, "INSERT INTO users VALUES (1, 'alice')").unwrap();
        run(&mut db, "INSERT INTO users VALUES (2, 'bob')").unwrap();
        assert_eq!(rows(&mut db, "users"), vec![row(1, "alice"), row(2, "bob")]);
    }

    #[test]
    fn rows_come_back_in_insertion_order() {
        let mut db = users();
        for (id, name) in [(30, "c"), (10, "a"), (20, "b")] {
            run(
                &mut db,
                &format!("INSERT INTO users VALUES ({id}, '{name}')"),
            )
            .unwrap();
        }
        assert_eq!(
            rows(&mut db, "users"),
            vec![row(30, "c"), row(10, "a"), row(20, "b")]
        );
    }

    #[test]
    fn tables_are_separate() {
        let mut db = users();
        run(&mut db, "CREATE TABLE pets (name TEXT)").unwrap();
        run(&mut db, "INSERT INTO users VALUES (1, 'alice')").unwrap();
        run(&mut db, "INSERT INTO pets VALUES ('rex')").unwrap();
        assert_eq!(db.table_names(), vec!["users", "pets"]);
        assert_eq!(rows(&mut db, "users"), vec![row(1, "alice")]);
        assert_eq!(rows(&mut db, "pets"), vec![vec![Value::Str("rex".into())]]);
    }

    #[test]
    fn errors() {
        let mut db = users();
        let err = |db: &mut Database<_>, sql| run(db, sql).unwrap_err();
        assert!(err(&mut db, "SELECT * FROM nope").contains("no such table"));
        assert!(err(&mut db, "INSERT INTO nope VALUES (1)").contains("no such table"));
        assert!(err(&mut db, "CREATE TABLE users (x INTEGER)").contains("already exists"));
        assert!(err(&mut db, "CREATE TABLE t (a INTEGER, a TEXT)").contains("duplicate column"));
        assert!(err(&mut db, "INSERT INTO users VALUES (1)").contains("2 columns"));
        assert!(err(&mut db, "INSERT INTO users VALUES ('x', 'y')").contains("expects Integer"));
        assert!(err(&mut db, "INSERT INTO users VALUES (1, 2)").contains("expects Text"));
        assert!(
            rows(&mut db, "users").is_empty(),
            "failed inserts add nothing"
        );
        assert_eq!(db.table_names(), vec!["users"]);
    }

    #[test]
    fn full_table_errors_and_keeps_existing_rows() {
        let mut db = users();
        let name = "x".repeat(100);
        let mut inserted = 0;
        let err = loop {
            match run(
                &mut db,
                &format!("INSERT INTO users VALUES ({inserted}, '{name}')"),
            ) {
                Ok(_) => inserted += 1,
                Err(e) => break e,
            }
        };
        assert!(err.contains("is full"), "{err}");
        assert!(inserted > 10);
        assert_eq!(rows(&mut db, "users").len(), inserted as usize);
    }

    #[test]
    fn everything_survives_reopen() {
        let mut db = users();
        run(&mut db, "INSERT INTO users VALUES (1, 'alice')").unwrap();
        run(&mut db, "CREATE TABLE pets (name TEXT, age INTEGER)").unwrap();
        run(&mut db, "INSERT INTO pets VALUES ('rex', 3)").unwrap();

        let mut db = Database::open(db.into_storage()).unwrap();
        assert_eq!(db.table_names(), vec!["users", "pets"]);
        assert_eq!(rows(&mut db, "users"), vec![row(1, "alice")]);
        assert_eq!(
            rows(&mut db, "pets"),
            vec![vec![Value::Str("rex".into()), Value::Int(3)]]
        );
        // Still writable after reopening, and rowids carry on.
        run(&mut db, "INSERT INTO users VALUES (2, 'bob')").unwrap();
        assert_eq!(rows(&mut db, "users"), vec![row(1, "alice"), row(2, "bob")]);
    }

    #[test]
    fn survives_reopen_on_disk() {
        let path = TempPath::new();
        {
            let mut db = Database::open(FileStorage::open(&path).unwrap()).unwrap();
            run(&mut db, "CREATE TABLE users (id INTEGER, name TEXT)").unwrap();
            run(&mut db, "INSERT INTO users VALUES (1, 'alice')").unwrap();
            // No explicit flush: each statement is already on disk.
        }
        let mut db = Database::open(FileStorage::open(&path).unwrap()).unwrap();
        assert_eq!(rows(&mut db, "users"), vec![row(1, "alice")]);
    }

    #[test]
    fn rejects_file_that_is_not_a_database() {
        let mut storage = MemoryStorage::new();
        storage
            .write_page(0, &[0xFF; crate::pager::PAGE_SIZE])
            .unwrap();
        let err = Database::open(storage).err().unwrap();
        assert!(err.contains("not a database"), "{err}");
    }

    #[test]
    fn catalog_stores_create_sql() {
        let mut db = users();
        let catalog = Leaf::new(db.pager.page(CATALOG_PAGE).unwrap()).unwrap();
        let entry = record::decode(catalog.payload(0)).unwrap();
        assert_eq!(
            entry,
            vec![
                Value::Str("users".into()),
                Value::Int(1),
                Value::Str("CREATE TABLE users (id INTEGER, name TEXT)".into()),
            ]
        );
    }
}
