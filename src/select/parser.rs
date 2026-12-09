use super::{Expression, MAX_DEPTH, MAX_NODES};
use crate::{Error, Result};
use std::iter::Peekable;
use std::str::CharIndices;

const MAX_QUERY_BYTES: usize = 32 * 1024;

#[derive(Debug)]
enum Token {
    Open,
    Close,
    Atom(String),
    Value(String),
}

#[derive(Debug)]
struct Spanned {
    at: usize,
    token: Token,
}

struct Lexer<'a> {
    content: &'a str,
    chars: Peekable<CharIndices<'a>>,
}

impl<'a> Lexer<'a> {
    fn new(content: &'a str) -> Self {
        Self { content, chars: content.char_indices().peekable() }
    }

    fn next(&mut self) -> Result<Option<Spanned>> {
        while let Some((at, character)) = self.chars.next() {
            let token = match character {
                character if character.is_whitespace() => continue,
                '(' => Token::Open,
                ')' => Token::Close,
                '"' => Token::Value(self.quoted(at)?),
                _ => {
                    let mut end = at + character.len_utf8();
                    while let Some(&(index, following)) = self.chars.peek() {
                        if following.is_whitespace() || matches!(following, '(' | ')' | '"') {
                            break;
                        }
                        self.chars.next();
                        end = index + following.len_utf8();
                    }
                    Token::Atom(self.content[at..end].to_owned())
                }
            };
            return Ok(Some(Spanned { at, token }));
        }
        Ok(None)
    }

    fn quoted(&mut self, start: usize) -> Result<String> {
        let mut value = String::new();
        while let Some((index, character)) = self.chars.next() {
            match character {
                '"' => return Ok(value),
                '\\' => match self.chars.next() {
                    Some((_, escaped @ ('"' | '\\'))) => value.push(escaped),
                    _ => return Err(syntax(index, "unsupported quoted escape")),
                },
                character => value.push(character),
            }
        }
        Err(syntax(start, "unterminated quoted token"))
    }
}

struct Parser<'a> {
    lexer: Lexer<'a>,
    lookahead: Option<Spanned>,
    remaining: usize,
    end: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Result<Self> {
        let mut lexer = Lexer::new(text);
        let lookahead = lexer.next()?;
        Ok(Self { lexer, lookahead, remaining: MAX_NODES, end: text.len() })
    }

    fn next(&mut self, expected: &str) -> Result<Spanned> {
        let token = self.lookahead.take().ok_or_else(|| syntax(self.end, expected))?;
        self.lookahead = self.lexer.next()?;
        Ok(token)
    }

    fn expression(&mut self, depth: usize) -> Result<Expression> {
        if depth > MAX_DEPTH || self.remaining == 0 {
            return Err(Error::Limit("selector expression is too complex".into()));
        }
        self.remaining -= 1;
        let start = self.next("expected selector expression")?;
        match start.token {
            Token::Atom(atom) if atom == "all" => Ok(Expression::All),
            Token::Open => self.call(depth),
            _ => Err(syntax(start.at, "expected all or a parenthesized selector")),
        }
    }

    fn call(&mut self, depth: usize) -> Result<Expression> {
        let operation = self.next("expected selector operator")?;
        let Token::Atom(operator) = operation.token else {
            return Err(syntax(operation.at, "expected selector operator"));
        };
        match operator.as_str() {
            "eq" => {
                let field = self.value("expected equality field")?;
                let value = self.value("expected equality value")?;
                self.close()?;
                Expression::eq(&field, &value)
            }
            "prefix" => {
                let field = self.value("expected prefix field")?;
                let value = self.value("expected prefix value")?;
                self.close()?;
                Expression::prefix(&field, &value)
            }
            "and" | "or" => {
                let mut children = Vec::new();
                loop {
                    match &self.lookahead {
                        Some(Spanned { token: Token::Close, .. }) => break,
                        None => return Err(syntax(self.end, "unterminated boolean expression")),
                        Some(_) => children.push(self.expression(depth + 1)?),
                    }
                }
                self.close()?;
                if children.len() < 2 {
                    return Err(syntax(operation.at, "boolean operator requires at least two operands"));
                }
                if operator == "and" {
                    Ok(Expression::And(children))
                } else {
                    Ok(Expression::Or(children))
                }
            }
            _ => Err(syntax(operation.at, "unknown selector operator")),
        }
    }

    fn value(&mut self, expected: &str) -> Result<String> {
        let token = self.next(expected)?;
        match token.token {
            Token::Atom(value) | Token::Value(value) => Ok(value),
            _ => Err(syntax(token.at, expected)),
        }
    }

    fn close(&mut self) -> Result<()> {
        let token = self.next("expected closing parenthesis")?;
        if matches!(token.token, Token::Close) {
            Ok(())
        } else {
            Err(syntax(token.at, "expected closing parenthesis"))
        }
    }
}

fn syntax(offset: usize, message: &str) -> Error {
    Error::Input(format!("selector byte {offset}: {message}"))
}

pub fn parse(text: &str) -> Result<Expression> {
    if text.len() > MAX_QUERY_BYTES {
        return Err(Error::Limit("selector expression exceeds byte limit".into()));
    }
    let mut parser = Parser::new(text)?;
    let result = parser.expression(1)?;
    if let Some(extra) = parser.lookahead {
        return Err(syntax(extra.at, "trailing selector token"));
    }
    Ok(result)
}
