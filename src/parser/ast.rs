#[derive(Debug, PartialEq)]
pub enum Statement {
    Create {
        table: String,
        columns: Vec<(String, Type)>,
    },
    Insert {
        table: String,
        values: Vec<Value>,
    },
    Select {
        columns: Columns,
        table: String,
        /// `WHERE`: keep only rows where this is true.
        filter: Option<Expr>,
        /// `ORDER BY`: sort keys, most significant first.
        order_by: Vec<OrderBy>,
        /// `LIMIT`: return at most this many rows.
        limit: Option<usize>,
    },
}

/// What a `SELECT` returns for each row.
#[derive(Debug, PartialEq)]
pub enum Columns {
    /// `*`: every column of the table, in table order.
    All,
    /// One value per expression.
    List(Vec<Expr>),
}

/// One `ORDER BY` key.
#[derive(Debug, PartialEq)]
pub struct OrderBy {
    pub expr: Expr,
    pub descending: bool,
}

#[derive(Debug, PartialEq)]
pub enum Type {
    Integer,
    Text,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Str(String),
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Value::Int(n) => write!(f, "{n}"),
            Value::Str(s) => write!(f, "{s}"),
        }
    }
}

/// An expression, as in `WHERE age + 1 > 30 AND name != 'bob'`.
#[derive(Debug, PartialEq)]
pub enum Expr {
    Literal(Value),
    /// A column of the current row, by name.
    Column(String),
    Unary(UnaryOp, Box<Expr>),
    Binary(Box<Expr>, BinaryOp, Box<Expr>),
    Quantifier(QuantifierOp, Box<Statement>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UnaryOp {
    /// `-x`
    Neg,
    /// `NOT x`
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinaryOp {
    Or,
    And,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QuantifierOp {
    All,
    Any,
}

/// How tightly `NOT x` binds: looser than comparisons, so `NOT a = b` means
/// `NOT (a = b)`, but tighter than `AND`.
pub const NOT_PRECEDENCE: u8 = 3;
/// How tightly `-x` binds: tighter than any binary operator.
pub const NEG_PRECEDENCE: u8 = 7;
/// Precedence of a literal or column, which never needs parentheses.
const ATOM_PRECEDENCE: u8 = 8;

impl BinaryOp {
    /// Higher binds tighter. All binary operators are left-associative.
    pub fn precedence(self) -> u8 {
        use BinaryOp::*;
        match self {
            Or => 1,
            And => 2,
            // NOT_PRECEDENCE (3) sits here.
            Eq | NotEq | Lt | LtEq | Gt | GtEq => 4,
            Add | Sub => 5,
            Mul | Div | Mod => 6,
        }
    }

    fn symbol(self) -> &'static str {
        use BinaryOp::*;
        match self {
            Or => "OR",
            And => "AND",
            Eq => "=",
            NotEq => "!=",
            Lt => "<",
            LtEq => "<=",
            Gt => ">",
            GtEq => ">=",
            Add => "+",
            Sub => "-",
            Mul => "*",
            Div => "/",
            Mod => "%",
        }
    }
}

impl Expr {
    fn precedence(&self) -> u8 {
        match self {
            Expr::Literal(_) | Expr::Column(_) => ATOM_PRECEDENCE,
            Expr::Unary(UnaryOp::Neg, _) => NEG_PRECEDENCE,
            Expr::Unary(UnaryOp::Not, _) => NOT_PRECEDENCE,
            Expr::Binary(_, op, _) => op.precedence(),
            Expr::Quantifier(op, stmt) => ATOM_PRECEDENCE,
            // TODO: In parsing, make sure quatifiers have brackets around stmt
        }
    }
}

/// Prints SQL that parses back to the same expression, with parentheses
/// only where precedence needs them. Used as a `SELECT` column's heading.
impl std::fmt::Display for Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        /// Write `e`, in parentheses if it binds looser than `min`.
        fn sub(f: &mut std::fmt::Formatter, e: &Expr, min: u8) -> std::fmt::Result {
            if e.precedence() < min {
                write!(f, "({e})")
            } else {
                write!(f, "{e}")
            }
        }
        match self {
            Expr::Literal(Value::Int(n)) => write!(f, "{n}"),
            Expr::Literal(Value::Str(s)) => write!(f, "'{s}'"),
            Expr::Column(name) => write!(f, "{name}"),
            // Parenthesize anything but an atom, so `-(-x)` never prints as
            // `--x`, which is a comment in real SQL.
            Expr::Unary(UnaryOp::Neg, e) => {
                write!(f, "-")?;
                sub(f, e, ATOM_PRECEDENCE)
            }
            Expr::Unary(UnaryOp::Not, e) => {
                write!(f, "NOT ")?;
                sub(f, e, NOT_PRECEDENCE)
            }
            Expr::Binary(l, op, r) => {
                // Left-associative: `a - b - c` is `(a - b) - c`, so only the
                // right side needs parentheses at equal precedence.
                sub(f, l, op.precedence())?;
                write!(f, " {} ", op.symbol())?;
                sub(f, r, op.precedence() + 1)
            }
        }
    }
}
