mod btree;
mod db;
mod eval;
mod pager;
mod parser;
mod record;

use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use db::{Database, Output};
use pager::{FileStorage, MemoryStorage, Storage};

/// Usage: `sqlite_clone [FILE]`. Without a file the database lives in memory
/// and is gone on exit.
fn main() -> ExitCode {
    let result = match std::env::args().nth(1) {
        Some(path) => FileStorage::open(&path)
            .map_err(|e| format!("cannot open {path}: {e}"))
            .and_then(Database::open)
            .map(repl),
        None => {
            println!("Using a temporary in-memory database. Pass a file path to save it.");
            Database::open(MemoryStorage::new()).map(repl)
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn repl<S: Storage>(mut db: Database<S>) {
    let mut lines = io::stdin().lock().lines();
    loop {
        print!("db > ");
        io::stdout().flush().unwrap();

        let Some(Ok(line)) = lines.next() else { break };
        let line = line.trim();
        match line {
            "" => {}
            ".exit" => break,
            ".tables" => {
                for name in db.table_names() {
                    println!("{name}");
                }
            }
            _ if line.starts_with('.') => println!("Error: unknown command {line}"),
            _ => match parser::parse(line).and_then(|s| db.execute(s)) {
                Ok(Output::Done) => {}
                Ok(Output::Rows { columns, rows }) => print_rows(&columns, &rows),
                Err(e) => println!("Error: {e}"),
            },
        }
    }
}

/// Print a header and one line per row, columns separated by ` | `.
fn print_rows(columns: &[String], rows: &[Vec<parser::ast::Value>]) {
    println!("{}", columns.join(" | "));
    for row in rows {
        let cells: Vec<String> = row.iter().map(ToString::to_string).collect();
        println!("{}", cells.join(" | "));
    }
}
