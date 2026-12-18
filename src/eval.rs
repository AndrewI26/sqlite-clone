//! Evaluating expressions against one row.
//!
//! # Rules
//!
//! - **Booleans are integers**, as in SQLite: comparisons, `AND`, `OR` and
//!   `NOT` produce `1` or `0`, and `WHERE` keeps a row when its expression
//!   is a nonzero integer. Using text where a boolean is needed is an error.
//! - **Any two values can be compared.** Integers compare numerically, text
//!   compares byte by byte, and every integer sorts before every text value
//!   (SQLite's order too). So `age = 'ten'` is simply false.
//! - **Arithmetic needs integers.** Text operands, overflow and division by
//!   zero are errors. (SQLite would return NULL, which this database
//!   doesn't have yet.)
//! - `AND` and `OR` stop early: `0 AND x` never evaluates `x`.

use std::cmp::Ordering;

use crate::parser::ast::{BinaryOp, Expr, QuantifierOp, UnaryOp, Value};

/// Check that every column `expr` mentions is in `columns`, so a typo is
/// reported even when the table has no rows to evaluate against.
pub fn check(expr: &Expr, columns: &[String]) -> Result<(), String> {
    match expr {
        Expr::Literal(_) => Ok(()),
        Expr::Column(name) => column_index(name, columns).map(|_| ()),
        Expr::Unary(_, e) => check(e, columns),
        Expr::Binary(l, _, r) => {
            check(l, columns)?;
            check(r, columns)
        }
        Expr::Quantifier(op, _) => Err(unsupported_quantifier(*op)),
    }
}

fn unsupported_quantifier(op: QuantifierOp) -> String {
    format!("{} subqueries are not supported yet", op.keyword())
}

/// Evaluate `expr` for one row. `row[i]` is the value of `columns[i]`.
pub fn eval(expr: &Expr, columns: &[String], row: &[Value]) -> Result<Value, String> {
    let eval = |e| eval(e, columns, row);
    match expr {
        Expr::Literal(v) => Ok(v.clone()),
        Expr::Column(name) => Ok(row[column_index(name, columns)?].clone()),

        Expr::Unary(UnaryOp::Neg, e) => {
            let n = int(&eval(e)?, "-")?;
            n.checked_neg().map(Value::Int).ok_or_else(overflow)
        }
        Expr::Unary(UnaryOp::Not, e) => Ok(boolean(!is_true(&eval(e)?)?)),
        Expr::Quantifier(op, _) => Err(unsupported_quantifier(*op)),

        Expr::Binary(l, BinaryOp::And, r) => {
            Ok(boolean(is_true(&eval(l)?)? && is_true(&eval(r)?)?))
        }
        Expr::Binary(l, BinaryOp::Or, r) => Ok(boolean(is_true(&eval(l)?)? || is_true(&eval(r)?)?)),

        Expr::Binary(l, op, r) => {
            let (l, r) = (eval(l)?, eval(r)?);
            let ordering = compare(&l, &r);
            use BinaryOp::*;
            match op {
                Eq => Ok(boolean(ordering == Ordering::Equal)),
                NotEq => Ok(boolean(ordering != Ordering::Equal)),
                Lt => Ok(boolean(ordering == Ordering::Less)),
                LtEq => Ok(boolean(ordering != Ordering::Greater)),
                Gt => Ok(boolean(ordering == Ordering::Greater)),
                GtEq => Ok(boolean(ordering != Ordering::Less)),
                Add | Sub | Mul | Div | Mod => arithmetic(*op, &l, &r),
                And | Or => unreachable!("handled above"),
            }
        }
    }
}

/// Whether a value counts as true in `WHERE`, `AND`, `OR` and `NOT`.
pub fn is_true(value: &Value) -> Result<bool, String> {
    match value {
        Value::Int(n) => Ok(*n != 0),
        Value::Str(s) => Err(format!("expected a true/false value, got text '{s}'")),
    }
}

/// Total order over values: integers numerically, then all text byte-wise.
pub fn compare(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Int(a), Value::Int(b)) => a.cmp(b),
        (Value::Str(a), Value::Str(b)) => a.cmp(b),
        (Value::Int(_), Value::Str(_)) => Ordering::Less,
        (Value::Str(_), Value::Int(_)) => Ordering::Greater,
    }
}

fn arithmetic(op: BinaryOp, l: &Value, r: &Value) -> Result<Value, String> {
    let symbol = match op {
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        _ => "%",
    };
    let (a, b) = (int(l, symbol)?, int(r, symbol)?);
    if b == 0 && matches!(op, BinaryOp::Div | BinaryOp::Mod) {
        return Err("division by zero".into());
    }
    let result = match op {
        BinaryOp::Add => a.checked_add(b),
        BinaryOp::Sub => a.checked_sub(b),
        BinaryOp::Mul => a.checked_mul(b),
        BinaryOp::Div => a.checked_div(b),
        _ => a.checked_rem(b),
    };
    result.map(Value::Int).ok_or_else(overflow)
}

/// The integer inside `value`, or an error naming the operator that needed it.
fn int(value: &Value, op: &str) -> Result<i64, String> {
    match value {
        Value::Int(n) => Ok(*n),
        Value::Str(s) => Err(format!("cannot use {op} on text '{s}'")),
    }
}

fn boolean(b: bool) -> Value {
    Value::Int(b as i64)
}

fn overflow() -> String {
    "integer overflow".into()
}

fn column_index(name: &str, columns: &[String]) -> Result<usize, String> {
    columns
        .iter()
        .position(|c| c == name)
        .ok_or_else(|| format!("no such column: {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_expr;

    fn columns() -> Vec<String> {
        vec!["id".into(), "name".into(), "age".into()]
    }

    fn row() -> Vec<Value> {
        vec![Value::Int(7), Value::Str("alice".into()), Value::Int(30)]
    }

    fn try_eval(src: &str) -> Result<Value, String> {
        eval(&parse_expr(src).unwrap(), &columns(), &row())
    }

    fn eval_ok(src: &str) -> Value {
        try_eval(src).unwrap_or_else(|e| panic!("{src}: {e}"))
    }

    fn eval_err(src: &str) -> String {
        try_eval(src).expect_err(src)
    }

    fn int(n: i64) -> Value {
        Value::Int(n)
    }

    #[test]
    fn literals_and_columns() {
        assert_eq!(eval_ok("42"), int(42));
        assert_eq!(eval_ok("'hi'"), Value::Str("hi".into()));
        assert_eq!(eval_ok("name"), Value::Str("alice".into()));
        assert_eq!(eval_ok("age"), int(30));
    }

    #[test]
    fn arithmetic() {
        assert_eq!(eval_ok("age + id * 2"), int(44));
        assert_eq!(eval_ok("(age + id) * 2"), int(74));
        assert_eq!(eval_ok("age - 40"), int(-10));
        assert_eq!(eval_ok("-age"), int(-30));
        assert_eq!(eval_ok("age / 7"), int(4));
        assert_eq!(eval_ok("-7 / 2"), int(-3), "truncates toward zero");
        assert_eq!(eval_ok("age % 7"), int(2));
    }

    #[test]
    fn arithmetic_errors() {
        assert!(eval_err("age / 0").contains("division by zero"));
        assert!(eval_err("age % (id - 7)").contains("division by zero"));
        assert!(eval_err("9223372036854775807 + 1").contains("overflow"));
        assert!(eval_err("-(-9223372036854775807 - 1)").contains("overflow"));
        assert!(eval_err("name + 1").contains("text"));
        assert!(eval_err("-name").contains("text"));
    }

    #[test]
    fn comparisons() {
        for (src, expected) in [
            ("age = 30", 1),
            ("age != 30", 0),
            ("age < 30", 0),
            ("age <= 30", 1),
            ("age > 29", 1),
            ("age >= 31", 0),
            ("name = 'alice'", 1),
            ("name < 'bob'", 1),
            ("name > 'Alice'", 1), // byte order: lowercase after uppercase
            ("age = '30'", 0),     // integer vs text: never equal
            ("age < 'a'", 1),      // integers sort before text
        ] {
            assert_eq!(eval_ok(src), int(expected), "{src}");
        }
    }

    #[test]
    fn logic() {
        for (src, expected) in [
            ("age > 18 AND name = 'alice'", 1),
            ("age > 18 AND name = 'bob'", 0),
            ("age < 18 OR name = 'alice'", 1),
            ("NOT age = 30", 0),
            ("NOT 0", 1),
            ("5 AND -1", 1), // any nonzero integer is true
        ] {
            assert_eq!(eval_ok(src), int(expected), "{src}");
        }
    }

    #[test]
    fn and_or_short_circuit() {
        // The right side would error if it were evaluated.
        assert_eq!(eval_ok("0 AND 1 / 0"), int(0));
        assert_eq!(eval_ok("1 OR 1 / 0"), int(1));
        assert!(eval_err("1 AND 1 / 0").contains("division"));
    }

    #[test]
    fn text_is_not_a_boolean() {
        assert!(eval_err("name AND 1").contains("true/false"));
        assert!(eval_err("NOT name").contains("true/false"));
    }

    #[test]
    fn unknown_column() {
        assert!(eval_err("height > 1").contains("no such column: height"));
        let expr = parse_expr("age > 1 AND height < 2").unwrap();
        let err = check(&expr, &columns()).unwrap_err();
        assert!(err.contains("height"), "{err}");
        assert!(check(&parse_expr("age + id").unwrap(), &columns()).is_ok());
    }

    #[test]
    fn compare_orders_ints_before_text() {
        let mut values = vec![
            Value::Str("b".into()),
            int(10),
            Value::Str("a".into()),
            int(-3),
        ];
        values.sort_by(compare);
        assert_eq!(
            values,
            vec![
                int(-3),
                int(10),
                Value::Str("a".into()),
                Value::Str("b".into())
            ]
        );
    }
}
