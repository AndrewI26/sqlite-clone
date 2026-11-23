//! The executor: runs parsed statements against tables stored in pages.
//!
//! # Storage
//!
//! Every table is a B+tree (see [`crate::btree`]) mapping rowid → encoded
//! row, identified by its root page. Rowids are assigned automatically, one
//! more than the table's current largest.
//!
//! **Page 0 is the catalog**, the list of tables, like SQLite's
//! `sqlite_schema`. It is itself a B+tree rooted at page 0 whose rows are
//! records of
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

use crate::btree::{self, interior::INTERIOR_TYPE, leaf::LEAF_TYPE};
use crate::eval;
use crate::pager::{Pager, Storage};
use crate::parser::{
    self,
    ast::{Columns, Expr, OrderBy, Statement, Type, Value},
};
use crate::record;

/// Root page of the catalog tree.
const CATALOG_PAGE: usize = 0;

/// A table as described by the catalog.
#[derive(Debug)]
struct Table {
    name: String,
    columns: Vec<(String, Type)>,
    /// Root page of the table's B+tree.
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
            let root = btree::create(&mut pager)?;
            debug_assert_eq!(root, CATALOG_PAGE);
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
            Statement::Select {
                columns,
                table,
                filter,
                order_by,
                limit,
            } => self.select(&table, columns, filter, order_by, limit),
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

        // The catalog row needs the root page, so it can only be built once
        // the tree exists. Check its size first so a too-long definition
        // fails before any page is allocated.
        let mut table = Table {
            name,
            columns,
            root: 0,
        };
        let sql = create_sql(&table);
        let entry = |root| {
            record::encode(&[
                Value::Str(table.name.clone()),
                Value::Int(root as i64),
                Value::Str(sql.clone()),
            ])
        };
        if entry(0).len() > btree::MAX_PAYLOAD {
            return Err("table definition is too long".into());
        }

        table.root = btree::create(&mut self.pager)?;
        let rowid = next_rowid(&mut self.pager, CATALOG_PAGE)?;
        btree::insert(&mut self.pager, CATALOG_PAGE, rowid, &entry(table.root))?;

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
        let rowid = next_rowid(&mut self.pager, root)?;
        btree::insert(&mut self.pager, root, rowid, &record::encode(&values))?;

        self.pager.flush().map_err(io_err)?;
        Ok(Output::Done)
    }

    /// Scan the whole table in rowid order, keep rows matching `filter`,
    /// sort by `order_by`, cut to `limit`, then evaluate `columns`.
    fn select(
        &mut self,
        name: &str,
        columns: Columns,
        filter: Option<Expr>,
        order_by: Vec<OrderBy>,
        limit: Option<usize>,
    ) -> Result<Output, String> {
        let table = self.find_table(name)?;
        let names: Vec<String> = table.columns.iter().map(|(c, _)| c.clone()).collect();
        let root = table.root;

        let outputs = match columns {
            Columns::All => names.iter().map(|n| Expr::Column(n.clone())).collect(),
            Columns::List(exprs) => exprs,
        };
        // Catch unknown columns up front, even if no row would reach them.
        for expr in filter
            .iter()
            .chain(&outputs)
            .chain(order_by.iter().map(|o| &o.expr))
        {
            eval::check(expr, &names)?;
        }

        // Each kept row as (its ORDER BY keys, its output values). Keys are
        // computed from the full row, so you can sort by a column you don't
        // select.
        let mut results: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
        for (rowid, payload) in btree::scan(&mut self.pager, root)? {
            // Without ORDER BY, rows come out in scan order, so stop at the limit.
            if order_by.is_empty() && limit.is_some_and(|n| results.len() >= n) {
                break;
            }
            let row =
                record::decode(&payload).map_err(|e| format!("row {rowid} of {name}: {e}"))?;
            if let Some(filter) = &filter
                && !eval::is_true(&eval::eval(filter, &names, &row)?)?
            {
                continue;
            }
            let keys = order_by
                .iter()
                .map(|o| eval::eval(&o.expr, &names, &row))
                .collect::<Result<_, _>>()?;
            let values = outputs
                .iter()
                .map(|e| eval::eval(e, &names, &row))
                .collect::<Result<_, _>>()?;
            results.push((keys, values));
        }

        // Stable, so rows with equal keys keep their rowid order.
        results.sort_by(|(a, _), (b, _)| {
            order_by
                .iter()
                .zip(a.iter().zip(b))
                .map(|(o, (a, b))| {
                    let ordering = eval::compare(a, b);
                    if o.descending {
                        ordering.reverse()
                    } else {
                        ordering
                    }
                })
                .find(|ordering| ordering.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if let Some(n) = limit {
            results.truncate(n);
        }

        Ok(Output::Rows {
            columns: outputs.iter().map(ToString::to_string).collect(),
            rows: results.into_iter().map(|(_, values)| values).collect(),
        })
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

/// Read every table from the catalog tree.
fn read_catalog<S: Storage>(pager: &mut Pager<S>) -> Result<Vec<Table>, String> {
    let page_type = pager.page(CATALOG_PAGE).map_err(io_err)?[0];
    if page_type != LEAF_TYPE && page_type != INTERIOR_TYPE {
        return Err(format!(
            "not a database file: page 0 has unknown type {page_type}"
        ));
    }

    btree::scan(pager, CATALOG_PAGE)?
        .into_iter()
        .map(|(rowid, payload)| {
            let bad = |why: &str| format!("corrupt catalog entry {rowid}: {why}");
            let row = record::decode(&payload).map_err(|e| bad(&e))?;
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

/// One more than the largest rowid in the tree, or 1 if it is empty.
fn next_rowid<S: Storage>(pager: &mut Pager<S>, root: usize) -> Result<i64, String> {
    match btree::last_rowid(pager, root)? {
        None => Ok(1),
        Some(i64::MAX) => Err("out of rowids".into()),
        Some(last) => Ok(last + 1),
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
    fn tables_grow_past_one_page() {
        let mut db = users();
        let name = "x".repeat(100);
        let expected: Vec<Vec<Value>> = (0..5000).map(|id| row(id, &name)).collect();
        for id in 0..5000 {
            run(
                &mut db,
                &format!("INSERT INTO users VALUES ({id}, '{name}')"),
            )
            .unwrap();
        }
        assert!(db.pager.num_pages() > 100);
        assert_eq!(rows(&mut db, "users"), expected);

        let mut db = Database::open(db.into_storage()).unwrap();
        assert_eq!(rows(&mut db, "users"), expected);
    }

    #[test]
    fn many_tables() {
        let mut db = Database::open(MemoryStorage::new()).unwrap();
        let long_name = "c".repeat(100);
        for t in 0..300 {
            run(&mut db, &format!("CREATE TABLE t{t} ({long_name} INTEGER)")).unwrap();
            run(&mut db, &format!("INSERT INTO t{t} VALUES ({t})")).unwrap();
        }
        let mut db = Database::open(db.into_storage()).unwrap();
        assert_eq!(db.table_names().len(), 300);
        assert_eq!(rows(&mut db, "t0"), vec![vec![Value::Int(0)]]);
        assert_eq!(rows(&mut db, "t299"), vec![vec![Value::Int(299)]]);
    }

    #[test]
    fn row_too_large() {
        let mut db = users();
        let big = "x".repeat(btree::MAX_PAYLOAD);
        let err = run(&mut db, &format!("INSERT INTO users VALUES (1, '{big}')")).unwrap_err();
        assert!(err.contains("most allowed"), "{err}");
        assert!(rows(&mut db, "users").is_empty());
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
        let catalog = btree::scan(&mut db.pager, CATALOG_PAGE).unwrap();
        assert_eq!(catalog.len(), 1);
        assert_eq!(
            record::decode(&catalog[0].1).unwrap(),
            vec![
                Value::Str("users".into()),
                Value::Int(1),
                Value::Str("CREATE TABLE users (id INTEGER, name TEXT)".into()),
            ]
        );
    }

    // ---- SELECT clauses ---------------------------------------------------

    /// A `people` table: (id, name, age).
    fn people() -> Database<MemoryStorage> {
        let mut db = Database::open(MemoryStorage::new()).unwrap();
        run(
            &mut db,
            "CREATE TABLE people (id INTEGER, name TEXT, age INTEGER)",
        )
        .unwrap();
        for (id, name, age) in [
            (1, "carol", 41),
            (2, "alice", 30),
            (3, "dave", 17),
            (4, "bob", 30),
            (5, "erin", 25),
        ] {
            run(
                &mut db,
                &format!("INSERT INTO people VALUES ({id}, '{name}', {age})"),
            )
            .unwrap();
        }
        db
    }

    /// Run a query and return (column headings, rows as strings).
    fn query(db: &mut Database<MemoryStorage>, sql: &str) -> (Vec<String>, Vec<String>) {
        match run(db, sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
            Output::Rows { columns, rows } => (
                columns,
                rows.iter()
                    .map(|r| {
                        r.iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join("|")
                    })
                    .collect(),
            ),
            Output::Done => panic!("{sql} returned no rows"),
        }
    }

    fn query_rows(db: &mut Database<MemoryStorage>, sql: &str) -> Vec<String> {
        query(db, sql).1
    }

    #[test]
    fn where_filters_rows() {
        let mut db = people();
        assert_eq!(
            query_rows(&mut db, "SELECT name FROM people WHERE age >= 30"),
            ["carol", "alice", "bob"]
        );
        assert_eq!(
            query_rows(
                &mut db,
                "SELECT name FROM people WHERE age = 30 AND name != 'bob'"
            ),
            ["alice"]
        );
        assert_eq!(
            query_rows(
                &mut db,
                "SELECT id FROM people WHERE NOT (age < 18 OR age > 40)"
            ),
            ["2", "4", "5"]
        );
        assert!(query_rows(&mut db, "SELECT * FROM people WHERE age > 100").is_empty());
    }

    #[test]
    fn column_lists_and_expressions() {
        let mut db = people();
        assert_eq!(
            query(
                &mut db,
                "SELECT name, age + 1, id * 10 FROM people WHERE id <= 2"
            ),
            (
                vec!["name".into(), "age + 1".into(), "id * 10".into()],
                vec!["carol|42|10".into(), "alice|31|20".into()]
            )
        );
        // Columns in any order, repeated, or constant.
        assert_eq!(
            query_rows(&mut db, "SELECT age, id, id, 'x' FROM people WHERE id = 3"),
            ["17|3|3|x"]
        );
    }

    #[test]
    fn order_by() {
        let mut db = people();
        assert_eq!(
            query_rows(&mut db, "SELECT name FROM people ORDER BY name"),
            ["alice", "bob", "carol", "dave", "erin"]
        );
        assert_eq!(
            query_rows(&mut db, "SELECT name FROM people ORDER BY age DESC"),
            ["carol", "alice", "bob", "erin", "dave"],
            "ties (alice, bob) keep rowid order"
        );
        assert_eq!(
            query_rows(&mut db, "SELECT name FROM people ORDER BY age, name DESC"),
            ["dave", "erin", "bob", "alice", "carol"]
        );
        // Sorting by an expression, and by a column that isn't selected.
        assert_eq!(
            query_rows(&mut db, "SELECT id FROM people ORDER BY age % 10, id"),
            ["2", "4", "1", "5", "3"]
        );
    }

    #[test]
    fn limit() {
        let mut db = people();
        assert_eq!(
            query_rows(&mut db, "SELECT id FROM people LIMIT 2"),
            ["1", "2"]
        );
        assert!(query_rows(&mut db, "SELECT id FROM people LIMIT 0").is_empty());
        assert_eq!(
            query_rows(&mut db, "SELECT id FROM people LIMIT 99").len(),
            5
        );
        // LIMIT applies after WHERE and ORDER BY.
        assert_eq!(
            query_rows(
                &mut db,
                "SELECT name FROM people WHERE age > 18 ORDER BY age DESC LIMIT 2"
            ),
            ["carol", "alice"]
        );
    }

    #[test]
    fn select_errors() {
        let mut db = people();
        let err = |db: &mut Database<_>, sql| run(db, sql).unwrap_err();
        assert!(err(&mut db, "SELECT height FROM people").contains("no such column: height"));
        assert!(err(&mut db, "SELECT * FROM people WHERE height > 1").contains("height"));
        assert!(err(&mut db, "SELECT * FROM people ORDER BY height").contains("height"));
        assert!(err(&mut db, "SELECT * FROM people WHERE name").contains("true/false"));
        assert!(err(&mut db, "SELECT age / (id - 3) FROM people").contains("division by zero"));

        // Unknown columns are caught even when the table is empty.
        run(&mut db, "CREATE TABLE empty (a INTEGER)").unwrap();
        assert!(err(&mut db, "SELECT * FROM empty WHERE b = 1").contains("no such column: b"));
    }

    #[test]
    fn where_on_a_multi_page_table() {
        let mut db = users();
        for id in 1..=3000 {
            run(
                &mut db,
                &format!("INSERT INTO users VALUES ({id}, 'user {id}')"),
            )
            .unwrap();
        }
        assert_eq!(
            rows(&mut db, "users").len(),
            3000,
            "sanity: the table spans many pages"
        );
        let got = match run(
            &mut db,
            "SELECT id FROM users WHERE id % 1000 = 0 ORDER BY id DESC",
        )
        .unwrap()
        {
            Output::Rows { rows, .. } => rows,
            Output::Done => unreachable!(),
        };
        assert_eq!(
            got,
            vec![
                vec![Value::Int(3000)],
                vec![Value::Int(2000)],
                vec![Value::Int(1000)]
            ]
        );
    }
}
