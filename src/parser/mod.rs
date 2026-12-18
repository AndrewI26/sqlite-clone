//! SQL text -> tokens -> `Statement`.
//!
//! Grammar so far:
//!
//! ```text
//! SELECT ( * | <expr> , ... ) FROM <table>
//!     [ WHERE <expr> ]
//!     [ ORDER BY <expr> [ ASC | DESC ] , ... ]
//!     [ LIMIT <integer> ]
//! INSERT INTO <table> VALUES ( <value> , ... )
//! CREATE TABLE <table> ( <column> <type> , ... )
//! ```
//!
//! Each may end with an optional `;`. Expressions are literals, column
//! names, parentheses, `-x`, `NOT x`, the binary operators listed in
//! [`ast::BinaryOp`] with the usual SQL precedence, and `ANY ( <select> )` /
//! `ALL ( <select> )`, whose parentheses are required.

pub mod ast;
pub mod tokenizer;

use ast::{
    BinaryOp, Columns, Expr, NEG_PRECEDENCE, NOT_PRECEDENCE, OrderBy, Statement, Type, UnaryOp,
    Value,
};
use tokenizer::{Keyword, Token};

use crate::parser::ast::QuantifierOp;

/// Parse one SQL statement.
pub fn parse(input: &str) -> Result<Statement, String> {
    let tokens = tokenizer::tokenize(input)?;
    Parser { tokens, pos: 0 }.parse_statement()
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn parse_statement(&mut self) -> Result<Statement, String> {
        let statement = match self.peek() {
            Some(Token::Keyword(Keyword::Select)) => self.parse_select()?,
            Some(Token::Keyword(Keyword::Insert)) => self.parse_insert()?,
            Some(Token::Keyword(Keyword::Create)) => self.parse_create()?,
            Some(t) => return Err(format!("unexpected {t:?} at start of statement")),
            None => return Err("empty statement".into()),
        };

        if self.peek() == Some(&Token::Semicolon) {
            self.next();
        }
        if let Some(t) = self.peek() {
            return Err(format!("unexpected {t:?} after end of statement"));
        }
        Ok(statement)
    }

    // SELECT ( * | <expr>, ... ) FROM <table> [WHERE ..] [ORDER BY ..] [LIMIT ..]
    fn parse_select(&mut self) -> Result<Statement, String> {
        self.expect(Token::Keyword(Keyword::Select))?;
        let columns = if self.eat(Token::Star) {
            Columns::All
        } else {
            Columns::List(self.separated(Self::expr)?)
        };
        self.expect(Token::Keyword(Keyword::From))?;
        let table = self.ident()?;

        let filter = if self.eat(Token::Keyword(Keyword::Where)) {
            Some(self.expr()?)
        } else {
            None
        };

        let mut order_by = Vec::new();
        if self.eat(Token::Keyword(Keyword::Order)) {
            self.expect(Token::Keyword(Keyword::By))?;
            order_by = self.separated(|p| {
                let expr = p.expr()?;
                let descending = if p.eat(Token::Keyword(Keyword::Desc)) {
                    true
                } else {
                    p.eat(Token::Keyword(Keyword::Asc));
                    false
                };
                Ok(OrderBy { expr, descending })
            })?;
        }

        let limit = if self.eat(Token::Keyword(Keyword::Limit)) {
            match self.next() {
                Some(Token::Int(n)) => Some(n as usize),
                other => return Err(format!("expected a number after LIMIT, found {other:?}")),
            }
        } else {
            None
        };

        Ok(Statement::Select {
            columns,
            table,
            filter,
            order_by,
            limit,
        })
    }

    // INSERT INTO <table> VALUES ( <value> , ... )
    fn parse_insert(&mut self) -> Result<Statement, String> {
        self.expect(Token::Keyword(Keyword::Insert))?;
        self.expect(Token::Keyword(Keyword::Into))?;
        let table = self.ident()?;
        self.expect(Token::Keyword(Keyword::Values))?;
        let values = self.comma_list(Self::value)?;
        Ok(Statement::Insert { table, values })
    }

    // CREATE TABLE <table> ( <column> <type> , ... )
    fn parse_create(&mut self) -> Result<Statement, String> {
        self.expect(Token::Keyword(Keyword::Create))?;
        self.expect(Token::Keyword(Keyword::Table))?;
        let table = self.ident()?;
        let columns = self.comma_list(|p| Ok((p.ident()?, p.column_type()?)))?;
        Ok(Statement::Create { table, columns })
    }

    // ---- pieces ----------------------------------------------------------

    /// `( item , item , ... )` with at least one item.
    fn comma_list<T>(
        &mut self,
        item: impl FnMut(&mut Self) -> Result<T, String>,
    ) -> Result<Vec<T>, String> {
        self.expect(Token::LParen)?;
        let items = self.separated(item)?;
        self.expect(Token::RParen)?;
        Ok(items)
    }

    /// `item , item , ...` with at least one item and no brackets.
    fn separated<T>(
        &mut self,
        mut item: impl FnMut(&mut Self) -> Result<T, String>,
    ) -> Result<Vec<T>, String> {
        let mut items = vec![item(self)?];
        while self.eat(Token::Comma) {
            items.push(item(self)?);
        }
        Ok(items)
    }

    fn ident(&mut self) -> Result<String, String> {
        match self.next() {
            Some(Token::Ident(name)) => Ok(name),
            other => Err(format!("expected a name, found {other:?}")),
        }
    }

    fn value(&mut self) -> Result<Value, String> {
        match self.next() {
            Some(Token::Int(n)) => Ok(Value::Int(n)),
            Some(Token::Minus) => match self.next() {
                Some(Token::Int(n)) => Ok(Value::Int(-n)),
                other => Err(format!("expected a number after '-', found {other:?}")),
            },
            Some(Token::Str(s)) => Ok(Value::Str(s)),
            other => Err(format!("expected a value, found {other:?}")),
        }
    }

    // ---- expressions -----------------------------------------------------
    //
    // Precedence climbing: parse one operand, then keep absorbing
    // `<op> <operand>` pairs as long as the operator binds at least as
    // tightly as `min`. The right operand is parsed with `min` one higher,
    // which makes equal-precedence operators group to the left.

    fn expr(&mut self) -> Result<Expr, String> {
        self.expr_with_min(1)
    }

    fn expr_with_min(&mut self, min: u8) -> Result<Expr, String> {
        let mut left = self.operand()?;
        while let Some(op) = self.peek().and_then(binary_op) {
            if op.precedence() < min {
                break;
            }
            self.next();
            let right = self.expr_with_min(op.precedence() + 1)?;
            left = Expr::Binary(Box::new(left), op, Box::new(right));
        }
        Ok(left)
    }

    /// A literal, column, parenthesized expression, or prefix operator.
    fn operand(&mut self) -> Result<Expr, String> {
        match self.next() {
            Some(Token::Int(n)) => Ok(Expr::Literal(Value::Int(n))),
            Some(Token::Str(s)) => Ok(Expr::Literal(Value::Str(s))),
            Some(Token::Ident(name)) => Ok(Expr::Column(name)),
            Some(Token::LParen) => {
                let e = self.expr()?;
                self.expect(Token::RParen)?;
                Ok(e)
            }
            Some(Token::Minus) => {
                // Fold `-<number>` into a negative literal.
                if let Some(&Token::Int(n)) = self.peek() {
                    self.next();
                    return Ok(Expr::Literal(Value::Int(-n)));
                }
                let e = self.expr_with_min(NEG_PRECEDENCE)?;
                Ok(Expr::Unary(UnaryOp::Neg, Box::new(e)))
            }
            Some(Token::Keyword(Keyword::Not)) => {
                let e = self.expr_with_min(NOT_PRECEDENCE)?;
                Ok(Expr::Unary(UnaryOp::Not, Box::new(e)))
            }
            Some(Token::Keyword(Keyword::Any)) => self.quantifier(QuantifierOp::Any),
            Some(Token::Keyword(Keyword::All)) => self.quantifier(QuantifierOp::All),
            other => Err(format!("expected an expression, found {other:?}")),
        }
    }

    fn column_type(&mut self) -> Result<Type, String> {
        match self.next() {
            Some(Token::Keyword(Keyword::Integer)) => Ok(Type::Integer),
            Some(Token::Keyword(Keyword::Text)) => Ok(Type::Text),
            other => Err(format!("expected INTEGER or TEXT, found {other:?}")),
        }
    }

    // ---- token helpers ---------------------------------------------------

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.pos).cloned();
        self.pos += 1;
        token
    }

    /// Consume the next token if it is `token`, and say whether it was.
    fn eat(&mut self, token: Token) -> bool {
        if self.peek() == Some(&token) {
            self.next();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: Token) -> Result<(), String> {
        match self.next() {
            Some(t) if t == expected => Ok(()),
            other => Err(format!("expected {expected:?}, found {other:?}")),
        }
    }

    fn quantifier(&mut self, op: QuantifierOp) -> Result<Expr, String> {
        self.expect(Token::LParen)?;
        let stmt = self.parse_select()?;
        self.expect(Token::RParen)?;
        Ok(Expr::Quantifier(op, Box::new(stmt)))
    }
}

/// The binary operator a token stands for, if any.
fn binary_op(token: &Token) -> Option<BinaryOp> {
    Some(match token {
        Token::Keyword(Keyword::Or) => BinaryOp::Or,
        Token::Keyword(Keyword::And) => BinaryOp::And,
        Token::Eq => BinaryOp::Eq,
        Token::NotEq => BinaryOp::NotEq,
        Token::Lt => BinaryOp::Lt,
        Token::LtEq => BinaryOp::LtEq,
        Token::Gt => BinaryOp::Gt,
        Token::GtEq => BinaryOp::GtEq,
        Token::Plus => BinaryOp::Add,
        Token::Minus => BinaryOp::Sub,
        Token::Star => BinaryOp::Mul,
        Token::Slash => BinaryOp::Div,
        Token::Percent => BinaryOp::Mod,
        _ => return None,
    })
}

/// Parse a lone expression.
#[cfg(test)]
pub fn parse_expr(input: &str) -> Result<Expr, String> {
    let mut parser = Parser {
        tokens: tokenizer::tokenize(input)?,
        pos: 0,
    };
    let e = parser.expr()?;
    match parser.peek() {
        None => Ok(e),
        Some(t) => Err(format!("unexpected {t:?} after expression")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str) -> Box<Expr> {
        Box::new(Expr::Column(name.into()))
    }

    fn int(n: i64) -> Box<Expr> {
        Box::new(Expr::Literal(Value::Int(n)))
    }

    /// Parse, then print with minimal parentheses.
    fn reprint(input: &str) -> String {
        parse_expr(input).unwrap().to_string()
    }

    #[test]
    fn expression_tree() {
        use BinaryOp::*;
        assert_eq!(
            parse_expr("a + 2 * b > 10").unwrap(),
            Expr::Binary(
                Box::new(Expr::Binary(
                    col("a"),
                    Add,
                    Box::new(Expr::Binary(int(2), Mul, col("b")))
                )),
                Gt,
                int(10),
            )
        );
    }

    #[test]
    fn precedence_and_associativity() {
        // Printing back with minimal parentheses shows how each input grouped.
        assert_eq!(reprint("1 + 2 * 3"), "1 + 2 * 3");
        assert_eq!(reprint("(1 + 2) * 3"), "(1 + 2) * 3");
        assert_eq!(reprint("1 - 2 - 3"), "1 - 2 - 3");
        assert_eq!(reprint("1 - (2 - 3)"), "1 - (2 - 3)");
        assert_eq!(
            reprint("a = 1 OR b = 2 AND c = 3"),
            "a = 1 OR b = 2 AND c = 3"
        );
        assert_eq!(
            reprint("(a = 1 OR b = 2) AND c = 3"),
            "(a = 1 OR b = 2) AND c = 3"
        );
        assert_eq!(reprint("((((x))))"), "x");
    }

    #[test]
    fn not_binds_looser_than_comparison() {
        assert_eq!(
            parse_expr("NOT a = 1").unwrap(),
            Expr::Unary(
                UnaryOp::Not,
                Box::new(Expr::Binary(col("a"), BinaryOp::Eq, int(1)))
            )
        );
        assert_eq!(reprint("NOT a = 1 AND b"), "NOT a = 1 AND b");
        assert_eq!(reprint("NOT (a AND b)"), "NOT (a AND b)");
    }

    #[test]
    fn negation() {
        assert_eq!(parse_expr("-5").unwrap(), *int(-5));
        assert_eq!(
            parse_expr("-a * 2").unwrap(),
            Expr::Binary(
                Box::new(Expr::Unary(UnaryOp::Neg, col("a"))),
                BinaryOp::Mul,
                int(2)
            )
        );
        assert_eq!(reprint("-(a + 1)"), "-(a + 1)");
        assert_eq!(reprint("- -a"), "-(-a)");
        assert_eq!(reprint("3 - -2"), "3 - -2");
    }

    #[test]
    fn strings_and_comparisons() {
        assert_eq!(reprint("name <> 'bob'"), "name != 'bob'");
        assert_eq!(reprint("a<=b"), "a <= b");
        assert_eq!(reprint("age % 2 = 0"), "age % 2 = 0");
    }

    #[test]
    fn expression_errors() {
        for bad in ["", "1 +", "(1", "1 2", "* 3", "a AND", "NOT"] {
            assert!(parse_expr(bad).is_err(), "{bad:?} should not parse");
        }
    }

    fn subquery(table: &str) -> Box<Statement> {
        Box::new(Statement::Select {
            columns: Columns::List(vec![*col("x")]),
            table: table.into(),
            filter: None,
            order_by: vec![],
            limit: None,
        })
    }

    #[test]
    fn any_and_all() {
        assert_eq!(
            parse_expr("a = ANY (SELECT x FROM t)").unwrap(),
            Expr::Binary(
                col("a"),
                BinaryOp::Eq,
                Box::new(Expr::Quantifier(QuantifierOp::Any, subquery("t"))),
            )
        );
        assert_eq!(
            parse_expr("a > all(select x from t)").unwrap(),
            Expr::Binary(
                col("a"),
                BinaryOp::Gt,
                Box::new(Expr::Quantifier(QuantifierOp::All, subquery("t"))),
            )
        );
    }

    #[test]
    fn any_and_all_bind_as_atoms() {
        // The parentheses close the subquery, so operators after them apply
        // to the whole comparison, not to the subquery.
        assert_eq!(
            reprint("a = ANY (SELECT x FROM t) AND b = 1"),
            "a = ANY (SELECT x FROM t) AND b = 1"
        );
        assert_eq!(
            reprint("NOT a < ALL (SELECT x FROM t WHERE x > 0 ORDER BY x DESC LIMIT 3)"),
            "NOT a < ALL (SELECT x FROM t WHERE x > 0 ORDER BY x DESC LIMIT 3)"
        );
        assert_eq!(
            reprint("a = ANY (SELECT * FROM t WHERE b = ALL (SELECT x FROM u))"),
            "a = ANY (SELECT * FROM t WHERE b = ALL (SELECT x FROM u))"
        );
    }

    #[test]
    fn any_and_all_need_parentheses() {
        for bad in [
            "a = ANY SELECT x FROM t",
            "a = ALL SELECT x FROM t",
            "a = ANY (SELECT x FROM t",
            "a = ALL SELECT x FROM t)",
            "a = ANY ()",
            "a = ANY",
            "a = ANY (1)",
            "a = ANY (INSERT INTO t VALUES (1))",
            "a = ANY (SELECT x FROM t;)",
        ] {
            assert!(parse_expr(bad).is_err(), "{bad:?} should not parse");
        }
        assert!(parse("SELECT * FROM t WHERE a = ANY SELECT x FROM u").is_err());
    }

    #[test]
    fn select() {
        assert_eq!(
            parse("SELECT * FROM users;").unwrap(),
            Statement::Select {
                columns: Columns::All,
                table: "users".into(),
                filter: None,
                order_by: vec![],
                limit: None,
            }
        );
    }

    #[test]
    fn select_with_everything() {
        assert_eq!(
            parse(
                "SELECT name, age + 1 FROM users WHERE age >= 18 \
                 ORDER BY age DESC, name ASC, id LIMIT 10;"
            )
            .unwrap(),
            Statement::Select {
                columns: Columns::List(vec![
                    *col("name"),
                    Expr::Binary(col("age"), BinaryOp::Add, int(1)),
                ]),
                table: "users".into(),
                filter: Some(Expr::Binary(col("age"), BinaryOp::GtEq, int(18))),
                order_by: vec![
                    OrderBy {
                        expr: *col("age"),
                        descending: true
                    },
                    OrderBy {
                        expr: *col("name"),
                        descending: false
                    },
                    OrderBy {
                        expr: *col("id"),
                        descending: false
                    },
                ],
                limit: Some(10),
            }
        );
    }

    #[test]
    fn select_star_is_not_multiplication() {
        // `*` right after SELECT means all columns; elsewhere it multiplies.
        let Statement::Select { columns, .. } = parse("SELECT a * 2 FROM t").unwrap() else {
            panic!()
        };
        assert_eq!(
            columns,
            Columns::List(vec![Expr::Binary(col("a"), BinaryOp::Mul, int(2))])
        );
    }

    #[test]
    fn insert() {
        assert_eq!(
            parse("insert into users values (1, 'alice')").unwrap(),
            Statement::Insert {
                table: "users".into(),
                values: vec![Value::Int(1), Value::Str("alice".into())],
            }
        );
    }

    #[test]
    fn insert_negative_numbers() {
        assert_eq!(
            parse("INSERT INTO t VALUES (-5, 0, - 3)").unwrap(),
            Statement::Insert {
                table: "t".into(),
                values: vec![Value::Int(-5), Value::Int(0), Value::Int(-3)],
            }
        );
        assert!(parse("INSERT INTO t VALUES (-'x')").is_err());
    }

    #[test]
    fn create() {
        assert_eq!(
            parse("CREATE TABLE users (id INTEGER, name TEXT);").unwrap(),
            Statement::Create {
                table: "users".into(),
                columns: vec![("id".into(), Type::Integer), ("name".into(), Type::Text)],
            }
        );
    }

    #[test]
    fn errors() {
        assert!(parse("").is_err());
        assert!(parse("SELECT FROM users").is_err());
        assert!(parse("SELECT * FROM users extra").is_err());
        assert!(parse("INSERT INTO users VALUES ()").is_err());
        for bad in [
            "SELECT * FROM t WHERE",
            "SELECT * FROM t ORDER age",
            "SELECT * FROM t ORDER BY",
            "SELECT * FROM t LIMIT",
            "SELECT * FROM t LIMIT 'x'",
            "SELECT * FROM t LIMIT 5 WHERE a = 1", // clauses out of order
            "SELECT a, FROM t",
            "SELECT *, a FROM t",
        ] {
            assert!(parse(bad).is_err(), "{bad:?} should not parse");
        }
    }
}
