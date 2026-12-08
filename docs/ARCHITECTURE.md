# Plan

A from-scratch SQLite clone in Rust. Each layer only talks to the one below it.

```
SQL text
  -> REPL        reads lines, handles .exit / .tables etc.
  -> Tokenizer   &str -> tokens
  -> Parser      tokens -> AST (CREATE / INSERT / SELECT ...)
  -> Executor    walks the AST, evaluates WHERE, uses the catalog
  -> B+tree      rowid -> row bytes, one tree per table
  -> Pager       4 KiB pages, cached in memory, the only file I/O
  -> .db file
```

## How the pieces work

- **Pager**: the file is an array of 4096-byte pages; page `n` is at offset `n * 4096`. Load pages on demand, mark changed ones dirty, write them back after every write statement.
- **Pages / nodes**: leaf pages hold rows sorted by rowid (slotted page: pointer array at the front, cells packed from the back). Interior pages hold `(child page, key)` pairs.
- **Records**: a row is encoded as column count, a type tag per column, then the values.
- **B+tree**: insert finds the right leaf; when it's full, split it in half and push a key up to the parent (the root splitting adds a level). Leaves link to their right sibling so scans are easy.
- **Catalog**: page 0 is a special table of `(name, root_page, sql)`, like SQLite's `sqlite_schema`. On open, read it to learn which tables exist.
- **Parser**: hand-written recursive descent; precedence climbing for expressions.
- **Executor**: SELECT = scan the table's tree, decode each row, filter, project.

## Data flow

- Input is parsed in `main.rs` using `parser::parse`, which tokenizes query and returns a vector of `Statement` structs to represent the queries.
- Those statments are then acted on with `db.execute(stmt)`.
- The `db.execute` method then unpacks the statment and calls its own method based on the result.
  - Select queries:
    - Select runs look up the table in self.tables (in memory catalog)
    - Validate query
    - Scan the B+tree follow the leftmost children to find a node, then walk right.
    - Decode the bytes into known Rust types then apply the filters.
    - Apply other sorts or limits if specified and return the output row
  - Insert queries:
    - Validate the query
    - Walk down the rightmost edge of the B+tree to find the last row stored.
    - Encode the row to bytes then call `btree::insert`, which inserts into the B+tree.
    - This operation only writes to pages in memory, then `pager.flush()` is called which writes to disk.
  - Create table queries:
    - Allocates a new empty leaf page as the tables root
    - Inserts a new row into the catalog tree

## Catalog

- Records what tables exist, what columns they have, where their data is stored

## Pager

The layer between the B+tree and the file. The B+tree never does I/O; it asks the pager for pages by number.

- `page(n)`: read-only access. Loads page `n` from storage on first use and caches it. A page past the end comes back zeroed.
- `page_mut(n)`: same, but marks the page dirty. Touching a page past the end grows the database, which is how new pages are allocated (the next page is always `num_pages()`).
- `flush()`: writes only the dirty pages, then fsyncs. Every write statement flushes before it returns, so a successful `CREATE`/`INSERT` is on disk.
- Cached pages are raw 4096-byte arrays in the same format as on disk, so loading or saving a page is a plain copy with no serialization step.
- Nothing is ever evicted: every page touched stays in memory. A real database would bound the cache (e.g. LRU) and write dirty pages back before evicting them.
- Storage is a trait with two backends: `FileStorage` (page `n` at offset `n * 4096`) and `MemoryStorage` (used with no file path, and in tests).

## Data storage

### File

The file is just 4096-byte pages. Size is always a multiple of 4096.

Each page is one of two types, identified by byte 0: 1 = leaf, 2 = interior.
Pages refer to each other by page number (u32)

#### Leaf page (holds row)

```text
offset  size  field
0       1     page_type = 1
1       1     reserved (0)
2       2     cell_count            u16
4       2     cell_content_start    u16   offset of the lowest cell; 4096 when empty
6       2     reserved (0)
8       4     next_leaf             u32   right sibling's page number; 0 = none
12      2×N   slot array            N × u16 cell offsets, sorted by rowid
...           free space
...           cells, packed against the end of the page
4096
```

#### Interior page

```text
offset  size   field
0       1      page_type = 2
1       1      reserved (0)
2       2      key_count     u16
4       4      right_child   u32   child for rowids > every key
8       12×K   cells, sorted by key:
                 [child: u32][key: i64]   child holds rowids ≤ key
```

#### Record

[column_count: u8] [type tag: u8 × column_count] [values in column order]

tag 1 = INTEGER → 8 bytes, i64
tag 2 = TEXT    → u32 byte length, then that many UTF-8 bytes

#### Details

- All integers are little-endian.
- Leaf cell: `[rowid: i64][payload_len: u16][payload]`, where the payload is a record. Cells sit in insertion order; only the slots are sorted.
- Interior cells are fixed-size (12 bytes), so cell `i` is at `8 + 12i` and no slot array is needed. Max 340 keys per page.
- A record is at most 2030 bytes (about half a page), so a full leaf can always split into two. There are no overflow pages.
- Records don't store column names; those come from the catalog's `sql`.
- Page order in the file is allocation order, not tree order.

#### Example

Page 1 after `INSERT INTO users VALUES (1, 'alice')` (offsets within the page):

```text
0000: 01 00 01 00 E2 0F 00 00 00 00 00 00   leaf, 1 cell, content at 4066, next_leaf=0
000C: E2 0F                                 slot 0 -> 4066
0FE2: 01 00 00 00 00 00 00 00               rowid 1
      14 00                                 payload length 20
      02 01 02                              2 columns: INTEGER, TEXT
      01 00 00 00 00 00 00 00               1
      05 00 00 00 61 6C 69 63 65            "alice"
```

## Milestones

1. REPL loop with `.exit`
2. Hardcoded table: `insert 1 alice` / `select`, rows saved to a single page, still there after a restart
3. Tokenizer + parser for `CREATE TABLE`, `INSERT`, `SELECT *`
4. Leaf pages + record encoding, so real tables work
5. B+tree splits (more than one page of rows)
6. Catalog on page 0: multiple tables, `.tables`
7. `WHERE`, column lists, `ORDER BY`, `LIMIT`
8. `UPDATE` / `DELETE`
9. Stretch: transactions/journal, indexes, joins
