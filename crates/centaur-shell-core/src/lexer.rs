//! Shell lexer.
//!
//! The lexer keeps words plus the control tokens the evaluator needs: pipes,
//! `&&`, `||`, `;`, `&`, newlines, braces for script blocks, parentheses for
//! function definitions, redirections, and here-strings.

use alloc::string::String;
use alloc::vec::Vec;

/// One word, with its quoting state preserved for expansion and globbing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Word {
    /// The decoded text, without quotes.
    pub text: String,
    /// Whether any part of the word was quoted.
    pub quoted: bool,
    /// Whether `$name`/`$?` expansion applies. Single quotes clear this.
    pub expand: bool,
}

impl Word {
    /// An unquoted word.
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            quoted: false,
            expand: true,
        }
    }

    /// A literal word (already expanded or quoted).
    pub fn literal(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            quoted: true,
            expand: false,
        }
    }
}

/// A lexical token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    /// A word.
    Word(Word),
    /// `|`.
    Pipe,
    /// `||`.
    OrOr,
    /// `&&`.
    AndAnd,
    /// `>` or `>>`.
    Redirect {
        /// Whether the file should be appended to.
        append: bool,
    },
    /// `<<<` and the word that follows it.
    HereString,
    /// `;`.
    Semicolon,
    /// `&`.
    Background,
    /// A line break, which separates statements in a script.
    Newline,
    /// `{`.
    LBrace,
    /// `}`.
    RBrace,
    /// `(`.
    LParen,
    /// `)`.
    RParen,
}

/// A lexer error with a byte offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LexError {
    /// Byte offset in the input.
    pub offset: usize,
    /// Description.
    pub message: String,
}

/// Tokenise `input`.
pub fn lex(input: &str) -> Result<Vec<Token>, LexError> {
    let bytes = input.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0usize;

    while index < bytes.len() {
        match bytes[index] {
            b' ' | b'\t' | b'\r' => index += 1,
            b'\n' => {
                tokens.push(Token::Newline);
                index += 1;
            }
            b'|' => {
                if bytes.get(index + 1) == Some(&b'|') {
                    tokens.push(Token::OrOr);
                    index += 2;
                } else {
                    tokens.push(Token::Pipe);
                    index += 1;
                }
            }
            b'&' => {
                if bytes.get(index + 1) == Some(&b'&') {
                    tokens.push(Token::AndAnd);
                    index += 2;
                } else {
                    tokens.push(Token::Background);
                    index += 1;
                }
            }
            b';' => {
                tokens.push(Token::Semicolon);
                index += 1;
            }
            b'{' => {
                tokens.push(Token::LBrace);
                index += 1;
            }
            b'}' => {
                tokens.push(Token::RBrace);
                index += 1;
            }
            b'(' => {
                tokens.push(Token::LParen);
                index += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                index += 1;
            }
            b'<' => {
                if bytes.get(index + 1) == Some(&b'<') && bytes.get(index + 2) == Some(&b'<') {
                    tokens.push(Token::HereString);
                    index += 3;
                } else {
                    return Err(LexError {
                        offset: index,
                        message: String::from("input redirection is not supported; use <<<"),
                    });
                }
            }
            b'>' => {
                let next = bytes.get(index + 1).copied();
                if next == Some(b'=') {
                    tokens.push(Token::Word(Word::literal(">=")));
                    index += 2;
                } else {
                    let append = next == Some(b'>');
                    tokens.push(Token::Redirect { append });
                    index += if append { 2 } else { 1 };
                }
            }
            _ => {
                let (word, next) = lex_word(input, index)?;
                tokens.push(Token::Word(word));
                index = next;
            }
        }
    }
    Ok(tokens)
}

/// Read one word starting at `index`.
fn lex_word(input: &str, index: usize) -> Result<(Word, usize), LexError> {
    let bytes = input.as_bytes();
    let mut text = String::new();
    let mut quoted = false;
    let mut expand = true;
    let mut cursor = index;

    while cursor < bytes.len() {
        let byte = bytes[cursor];
        match byte {
            b' ' | b'\t' | b'\r' | b'\n' | b'|' | b';' | b'&' | b'>' | b'<' | b'{' | b'}'
            | b'(' | b')' => break,
            b'\'' => {
                quoted = true;
                expand = false;
                cursor += 1;
                let start = cursor;
                while cursor < bytes.len() && bytes[cursor] != b'\'' {
                    cursor += 1;
                }
                if cursor >= bytes.len() {
                    return Err(LexError {
                        offset: start,
                        message: String::from("unterminated single quote"),
                    });
                }
                // The indices are UTF-8 boundaries because the quote is ASCII
                // and the input is a `&str`.
                let segment = input.get(start..cursor).ok_or(LexError {
                    offset: start,
                    message: String::from("invalid UTF-8 boundary"),
                })?;
                text.push_str(segment);
                cursor += 1;
            }
            b'"' => {
                quoted = true;
                cursor += 1;
                loop {
                    if cursor >= bytes.len() {
                        return Err(LexError {
                            offset: cursor,
                            message: String::from("unterminated double quote"),
                        });
                    }
                    match bytes[cursor] {
                        b'"' => {
                            cursor += 1;
                            break;
                        }
                        b'\\' => {
                            let Some(next) = input[cursor + 1..].chars().next() else {
                                return Err(LexError {
                                    offset: cursor,
                                    message: String::from("trailing backslash"),
                                });
                            };
                            let decoded = match next {
                                'n' => '\n',
                                't' => '\t',
                                '\\' => '\\',
                                '"' => '"',
                                '$' => '$',
                                other => other,
                            };
                            text.push(decoded);
                            cursor += 1 + next.len_utf8();
                        }
                        _ => {
                            let Some(character) = input[cursor..].chars().next() else {
                                return Err(LexError {
                                    offset: cursor,
                                    message: String::from("invalid UTF-8"),
                                });
                            };
                            text.push(character);
                            cursor += character.len_utf8();
                        }
                    }
                }
            }
            b'\\' => {
                let Some(next) = input[cursor + 1..].chars().next() else {
                    return Err(LexError {
                        offset: cursor,
                        message: String::from("trailing backslash"),
                    });
                };
                text.push(next);
                cursor += 1 + next.len_utf8();
            }
            _ => {
                let Some(character) = input[cursor..].chars().next() else {
                    return Err(LexError {
                        offset: cursor,
                        message: String::from("invalid UTF-8"),
                    });
                };
                text.push(character);
                cursor += character.len_utf8();
            }
        }
    }

    if text.is_empty() && !quoted {
        return Err(LexError {
            offset: index,
            message: String::from("expected a word"),
        });
    }
    Ok((
        Word {
            text,
            quoted,
            expand,
        },
        cursor,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn words(tokens: &[Token]) -> Vec<&str> {
        tokens
            .iter()
            .filter_map(|token| match token {
                Token::Word(word) => Some(word.text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn splits_words_and_operators() {
        let tokens = lex("ls | where size > 1kb ; echo hi &").expect("lex");
        assert_eq!(
            words(&tokens),
            vec!["ls", "where", "size", "1kb", "echo", "hi"]
        );
        assert_eq!(tokens[1], Token::Pipe);
        assert!(tokens.contains(&Token::Redirect { append: false }));
        assert!(tokens.contains(&Token::Semicolon));
        assert!(tokens.contains(&Token::Background));
    }

    #[test]
    fn quotes_keep_spaces_and_operators() {
        let tokens = lex("echo \"a | b\" 'c ; d'").expect("lex");
        assert_eq!(words(&tokens), vec!["echo", "a | b", "c ; d"]);
        match &tokens[1] {
            Token::Word(word) => {
                assert!(word.quoted);
                assert!(word.expand);
            }
            _ => panic!("expected a word"),
        }
        match &tokens[2] {
            Token::Word(word) => {
                assert!(word.quoted);
                assert!(!word.expand);
            }
            _ => panic!("expected a word"),
        }
    }

    #[test]
    fn escapes_decode() {
        let tokens = lex("echo a\\ b \"x\\\"y\"").expect("lex");
        assert_eq!(words(&tokens), vec!["echo", "a b", "x\"y"]);
    }

    #[test]
    fn unterminated_quotes_are_errors() {
        assert!(lex("echo \"oops").is_err());
        assert!(lex("echo 'oops").is_err());
    }

    #[test]
    fn redirect_append_is_recognised() {
        assert_eq!(
            lex("echo hi >> log").expect("lex")[2],
            Token::Redirect { append: true }
        );
    }

    #[test]
    fn logic_newlines_and_blocks() {
        let tokens = lex("a && b || c\nif x {\n y\n}").expect("lex");
        assert!(tokens.contains(&Token::AndAnd));
        assert!(tokens.contains(&Token::OrOr));
        assert!(tokens.contains(&Token::Newline));
        assert!(tokens.contains(&Token::LBrace));
        assert!(tokens.contains(&Token::RBrace));
    }

    #[test]
    fn here_strings_and_parens() {
        let tokens = lex("cat <<< hi ; def f(x) { echo $x }").expect("lex");
        assert!(tokens.contains(&Token::HereString));
        assert!(tokens.contains(&Token::LParen));
        assert!(tokens.contains(&Token::RParen));
    }
}
