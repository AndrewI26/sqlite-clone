#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Keyword(Keyword),
    Ident(String),
    Int(i64),
    Str(String),
    LParen,
    RParen,
    Comma,
    Semicolon,
    Star,
    Eq,
    /// `!=` or `<>`
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Plus,
    Minus,
    Slash,
    Percent,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Keyword {
    Select,
    From,
    Insert,
    Into,
    Values,
    Create,
    Table,
    Integer,
    Text,
    Where,
    Order,
    By,
    Asc,
    Desc,
    Limit,
    And,
    Or,
    Not,
    All,
    Any,
}

impl Keyword {
    fn from_word(word: &str) -> Option<Keyword> {
        match word.to_ascii_uppercase().as_str() {
            "SELECT" => Some(Keyword::Select),
            "FROM" => Some(Keyword::From),
            "INSERT" => Some(Keyword::Insert),
            "INTO" => Some(Keyword::Into),
            "VALUES" => Some(Keyword::Values),
            "CREATE" => Some(Keyword::Create),
            "TABLE" => Some(Keyword::Table),
            "INTEGER" | "INT" => Some(Keyword::Integer),
            "TEXT" => Some(Keyword::Text),
            "WHERE" => Some(Keyword::Where),
            "ORDER" => Some(Keyword::Order),
            "BY" => Some(Keyword::By),
            "ASC" => Some(Keyword::Asc),
            "DESC" => Some(Keyword::Desc),
            "LIMIT" => Some(Keyword::Limit),
            "AND" => Some(Keyword::And),
            "OR" => Some(Keyword::Or),
            "NOT" => Some(Keyword::Not),
            "ALL" => Some(Keyword::All),
            "ANY" => Some(Keyword::Any),
            _ => None,
        }
    }
}

pub fn tokenize(input: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();

    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c.is_alphabetic() || c == '_' {
            let mut word = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_alphanumeric() || c == '_' {
                    word.push(c);
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push(match Keyword::from_word(&word) {
                Some(kw) => Token::Keyword(kw),
                None => Token::Ident(word),
            });
        } else if c.is_ascii_digit() {
            let mut num = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_ascii_digit() {
                    num.push(c);
                    chars.next();
                } else {
                    break;
                }
            }
            let n = num
                .parse()
                .map_err(|_| format!("number too large: {num}"))?;
            tokens.push(Token::Int(n));
        } else if c == '\'' {
            chars.next(); // opening quote
            let mut s = String::new();
            loop {
                match chars.next() {
                    Some('\'') => break,
                    Some(c) => s.push(c),
                    None => return Err("unterminated string".into()),
                }
            }
            tokens.push(Token::Str(s));
        } else {
            chars.next();
            // Two-character operators look at the character after `c`.
            let mut followed_by = |next: char| chars.next_if_eq(&next).is_some();
            tokens.push(match c {
                '(' => Token::LParen,
                ')' => Token::RParen,
                ',' => Token::Comma,
                ';' => Token::Semicolon,
                '*' => Token::Star,
                '+' => Token::Plus,
                '-' => Token::Minus,
                '/' => Token::Slash,
                '%' => Token::Percent,
                '=' => Token::Eq,
                '<' if followed_by('=') => Token::LtEq,
                '<' if followed_by('>') => Token::NotEq,
                '<' => Token::Lt,
                '>' if followed_by('=') => Token::GtEq,
                '>' => Token::Gt,
                '!' if followed_by('=') => Token::NotEq,
                _ => return Err(format!("unexpected character '{c}'")),
            });
        }
    }

    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_star() {
        assert_eq!(
            tokenize("select * FROM users;").unwrap(),
            vec![
                Token::Keyword(Keyword::Select),
                Token::Star,
                Token::Keyword(Keyword::From),
                Token::Ident("users".into()),
                Token::Semicolon,
            ]
        );
    }

    #[test]
    fn literals() {
        assert_eq!(
            tokenize("(42, 'hi there')").unwrap(),
            vec![
                Token::LParen,
                Token::Int(42),
                Token::Comma,
                Token::Str("hi there".into()),
                Token::RParen,
            ]
        );
    }

    #[test]
    fn unterminated_string_errors() {
        assert!(tokenize("'oops").is_err());
    }

    #[test]
    fn operators() {
        use Token::*;
        assert_eq!(
            tokenize("= != <> < <= > >= + - * / %").unwrap(),
            vec![
                Eq, NotEq, NotEq, Lt, LtEq, Gt, GtEq, Plus, Minus, Star, Slash, Percent
            ]
        );
        // No spaces needed, and `<` / `>` alone don't swallow what follows.
        assert_eq!(
            tokenize("a<=1>b<-2").unwrap(),
            vec![
                Ident("a".into()),
                LtEq,
                Int(1),
                Gt,
                Ident("b".into()),
                Lt,
                Minus,
                Int(2),
            ]
        );
    }

    #[test]
    fn lone_bang_errors() {
        assert!(tokenize("a ! b").is_err());
    }

    #[test]
    fn new_keywords() {
        use Keyword::*;
        assert_eq!(
            tokenize("where order by asc desc limit and or not any all").unwrap(),
            [Where, Order, By, Asc, Desc, Limit, And, Or, Not, Any, All]
                .map(Token::Keyword)
                .to_vec()
        );
    }
}
