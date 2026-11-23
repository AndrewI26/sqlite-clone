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
        table: String,
    },
}

#[derive(Debug, PartialEq)]
pub enum Type {
    Integer,
    Text,
}

#[derive(Debug, PartialEq)]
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
