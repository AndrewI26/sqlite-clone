//! SQL text -> tokens -> `Statement`.
//!
//! Grammar so far:
//!   SELECT * FROM <table>
//!   INSERT INTO <table> VALUES ( <value> , ... )
//!   CREATE TABLE <table> ( <column> <type> , ... )
//! Each may end with an optional `;`.

pub mod ast;
pub mod tokenizer;

use ast::{BinaryOp, Expr, NEG_PRECEDENCE, NOT_PRECEDENCE, Statement, Type, UnaryOp, Value};
use tokenizer::{Keyword, Token};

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

    // SELECT * FROM <table>
    fn parse_select(&mut self) -> Result<Statement, String> {
        self.expect(Token::Keyword(Keyword::Select))?;
        self.expect(Token::Star)?;
        self.expect(Token::Keyword(Keyword::From))?;
        let table = self.ident()?;
        Ok(Statement::Select { table })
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
        mut item: impl FnMut(&mut Self) -> Result<T, String>,
    ) -> Result<Vec<T>, String> {
        self.expect(Token::LParen)?;
        let mut items = vec![item(self)?];
        while self.peek() == Some(&Token::Comma) {
            self.next();
            items.push(item(self)?);
        }
        self.expect(Token::RParen)?;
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

    fn expect(&mut self, expected: Token) -> Result<(), String> {
        match self.next() {
            Some(t) if t == expected => Ok(()),
            other => Err(format!("expected {expected:?}, found {other:?}")),
        }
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

    #[test]
    fn select() {
        assert_eq!(
            parse("SELECT * FROM users;").unwrap(),
            Statement::Select {
                table: "users".into()
            }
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
    }
}
