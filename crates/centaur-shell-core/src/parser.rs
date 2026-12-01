//! Shell parser: tokens to command lists and script statements.

use alloc::string::String;
use alloc::vec::Vec;

use crate::lexer::{Token, Word};

/// One command in a pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// Program name and arguments.
    pub argv: Vec<Word>,
}

/// A pipeline plus its redirections.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Pipeline {
    /// Commands, left to right.
    pub commands: Vec<Command>,
    /// `> file` or `>> file`.
    pub redirect: Option<Redirect>,
    /// `cmd &`.
    pub background: bool,
    /// `cmd <<< text`.
    pub here: Option<Word>,
}

/// Output redirection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redirect {
    /// Destination path.
    pub path: Word,
    /// Whether the file should be appended to.
    pub append: bool,
}

/// How a list item follows the previous one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connector {
    /// `;` or the first item: always run.
    Always,
    /// `&&`: run only after success.
    And,
    /// `||`: run only after failure.
    Or,
}

/// One pipeline and the connector that guards it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListItem {
    /// The pipeline.
    pub pipeline: Pipeline,
    /// How to decide whether to run it.
    pub connector: Connector,
}

/// One script statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Statement {
    /// A command list.
    List(Vec<ListItem>),
    /// `if CONDITION { ... } else { ... }`.
    If {
        /// Condition command list.
        condition: Vec<ListItem>,
        /// Body when the condition succeeds.
        then_body: Vec<Statement>,
        /// Body when the condition fails.
        else_body: Vec<Statement>,
    },
    /// `for NAME in VALUES { ... }`.
    For {
        /// Loop variable.
        name: String,
        /// Values to iterate.
        values: Vec<Word>,
        /// Loop body.
        body: Vec<Statement>,
    },
    /// `while CONDITION { ... }`.
    While {
        /// Condition command list.
        condition: Vec<ListItem>,
        /// Loop body.
        body: Vec<Statement>,
    },
    /// `def NAME(PARAMS) { ... }`.
    Def {
        /// Function name.
        name: String,
        /// Parameter names.
        params: Vec<String>,
        /// Function body.
        body: Vec<Statement>,
    },
}

/// Where a token list stops.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// End of input.
    End,
    /// The next `{` (a condition).
    LBrace,
    /// A newline, semicolon, or `}` (a script command).
    Statement,
}

/// A cursor over a token slice.
struct Cursor<'a> {
    tokens: &'a [Token],
    index: usize,
}

impl<'a> Cursor<'a> {
    fn new(tokens: &'a [Token]) -> Self {
        Self { tokens, index: 0 }
    }

    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.index)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let token = self.tokens.get(self.index)?;
        self.index += 1;
        Some(token)
    }

    fn skip_separators(&mut self) {
        while matches!(self.peek(), Some(Token::Newline | Token::Semicolon)) {
            self.index += 1;
        }
    }

    fn peek_word(&self) -> Option<&'a str> {
        match self.peek() {
            Some(Token::Word(word)) => Some(word.text.as_str()),
            _ => None,
        }
    }
}

/// Parse one line into a command list.
pub fn parse(tokens: &[Token]) -> Result<Vec<ListItem>, String> {
    let mut cursor = Cursor::new(tokens);
    let items = parse_list(&mut cursor, Stop::End)?;
    if cursor.index < tokens.len() {
        return Err(String::from("unexpected token"));
    }
    Ok(items)
}

/// Parse a whole script into statements.
pub fn parse_script(tokens: &[Token]) -> Result<Vec<Statement>, String> {
    let mut cursor = Cursor::new(tokens);
    let statements = parse_block(&mut cursor, false)?;
    if cursor.index < tokens.len() {
        return Err(String::from("unexpected `}`"));
    }
    Ok(statements)
}

/// Parse statements until the end of input or a closing brace.
fn parse_block(cursor: &mut Cursor<'_>, in_brace: bool) -> Result<Vec<Statement>, String> {
    let mut statements = Vec::new();
    loop {
        cursor.skip_separators();
        if in_brace && matches!(cursor.peek(), Some(Token::RBrace)) {
            cursor.index += 1;
            return Ok(statements);
        }
        if cursor.peek().is_none() {
            return if in_brace {
                Err(String::from("unterminated `{`"))
            } else {
                Ok(statements)
            };
        }
        let statement = match cursor.peek_word() {
            Some("if") => {
                cursor.index += 1;
                parse_if(cursor)?
            }
            Some("for") => {
                cursor.index += 1;
                parse_for(cursor)?
            }
            Some("while") => {
                cursor.index += 1;
                parse_while(cursor)?
            }
            Some("def") => {
                cursor.index += 1;
                parse_def(cursor)?
            }
            _ => {
                let items = parse_list(cursor, Stop::Statement)?;
                if items.is_empty() {
                    return Err(String::from("expected a command"));
                }
                Statement::List(items)
            }
        };
        statements.push(statement);
    }
}

fn parse_if(cursor: &mut Cursor<'_>) -> Result<Statement, String> {
    let condition = parse_condition(cursor)?;
    let then_body = parse_braced_block(cursor)?;
    cursor.skip_separators();
    let else_body = if cursor.peek_word() == Some("else") {
        cursor.index += 1;
        parse_braced_block(cursor)?
    } else {
        Vec::new()
    };
    Ok(Statement::If {
        condition,
        then_body,
        else_body,
    })
}

fn parse_for(cursor: &mut Cursor<'_>) -> Result<Statement, String> {
    let name = match cursor.next() {
        Some(Token::Word(word)) => word.text.clone(),
        _ => return Err(String::from("for: need a variable name")),
    };
    if cursor.peek_word() != Some("in") {
        return Err(String::from("for: expected `in`"));
    }
    cursor.index += 1;
    let mut values = Vec::new();
    loop {
        match cursor.peek() {
            Some(Token::Word(word)) => {
                values.push(word.clone());
                cursor.index += 1;
            }
            Some(Token::LBrace) => break,
            Some(Token::Newline) => cursor.index += 1,
            _ => return Err(String::from("for: expected values or `{`")),
        }
    }
    let body = parse_braced_block(cursor)?;
    Ok(Statement::For { name, values, body })
}

fn parse_while(cursor: &mut Cursor<'_>) -> Result<Statement, String> {
    let condition = parse_condition(cursor)?;
    let body = parse_braced_block(cursor)?;
    Ok(Statement::While { condition, body })
}

fn parse_def(cursor: &mut Cursor<'_>) -> Result<Statement, String> {
    let name = match cursor.next() {
        Some(Token::Word(word)) => word.text.clone(),
        _ => return Err(String::from("def: need a function name")),
    };
    let mut params = Vec::new();
    if matches!(cursor.peek(), Some(Token::LParen)) {
        cursor.index += 1;
        loop {
            match cursor.next() {
                Some(Token::RParen) => break,
                Some(Token::Word(word)) if word.text == "," => {}
                Some(Token::Word(word)) => params.push(word.text.clone()),
                _ => return Err(String::from("def: expected a parameter or `)`")),
            }
        }
    }
    let body = parse_braced_block(cursor)?;
    Ok(Statement::Def { name, params, body })
}

/// Parse a condition list and consume its opening brace.
fn parse_condition(cursor: &mut Cursor<'_>) -> Result<Vec<ListItem>, String> {
    let condition = parse_list(cursor, Stop::LBrace)?;
    if condition.is_empty() {
        return Err(String::from("expected a condition"));
    }
    if !matches!(cursor.peek(), Some(Token::LBrace)) {
        return Err(String::from("expected `{` after the condition"));
    }
    Ok(condition)
}

/// Parse `{ statements }`.
fn parse_braced_block(cursor: &mut Cursor<'_>) -> Result<Vec<Statement>, String> {
    cursor.skip_separators();
    if !matches!(cursor.peek(), Some(Token::LBrace)) {
        return Err(String::from("expected `{`"));
    }
    cursor.index += 1;
    parse_block(cursor, true)
}

/// Parse a command list until `stop`.
fn parse_list(cursor: &mut Cursor<'_>, stop: Stop) -> Result<Vec<ListItem>, String> {
    let mut items = Vec::new();
    let mut current = Pipeline::default();
    let mut connector = Connector::Always;
    let mut pending_redirect: Option<bool> = None;
    let mut pending_here = false;
    let mut expect_command = true;

    loop {
        let token = match cursor.peek() {
            Some(token) => token,
            None => {
                finish(&mut items, &mut current, connector)?;
                break;
            }
        };
        match token {
            Token::Word(word) => {
                cursor.index += 1;
                if let Some(append) = pending_redirect.take() {
                    current.redirect = Some(Redirect {
                        path: word.clone(),
                        append,
                    });
                    continue;
                }
                if pending_here {
                    pending_here = false;
                    current.here = Some(word.clone());
                    continue;
                }
                if current.commands.is_empty() {
                    current.commands.push(Command { argv: Vec::new() });
                }
                if let Some(command) = current.commands.last_mut() {
                    command.argv.push(word.clone());
                }
                expect_command = false;
            }
            Token::Pipe => {
                cursor.index += 1;
                if expect_command {
                    return Err(String::from("unexpected `|`"));
                }
                current.commands.push(Command { argv: Vec::new() });
                expect_command = true;
            }
            Token::Redirect { append } => {
                cursor.index += 1;
                // `where size > 1kb` uses `>` as a comparison operator. The
                // parser disambiguates by command name and position.
                let is_where = current
                    .commands
                    .last()
                    .and_then(|command| command.argv.first())
                    .is_some_and(|word| word.text == "where")
                    && !current
                        .commands
                        .last()
                        .is_some_and(|command| command.argv.iter().any(|word| word.text == ">"));
                if is_where {
                    if let Some(command) = current.commands.last_mut() {
                        command.argv.push(Word::literal(">"));
                    }
                } else {
                    if expect_command || pending_redirect.is_some() {
                        return Err(String::from("unexpected redirection"));
                    }
                    pending_redirect = Some(*append);
                }
            }
            Token::HereString => {
                cursor.index += 1;
                if expect_command || pending_here {
                    return Err(String::from("unexpected `<<<`"));
                }
                pending_here = true;
            }
            Token::Semicolon => {
                cursor.index += 1;
                finish(&mut items, &mut current, connector)?;
                connector = Connector::Always;
                expect_command = true;
                if stop == Stop::Statement {
                    return Ok(items);
                }
            }
            Token::Newline => {
                cursor.index += 1;
                finish(&mut items, &mut current, connector)?;
                connector = Connector::Always;
                expect_command = true;
                if stop == Stop::Statement {
                    return Ok(items);
                }
            }
            Token::AndAnd | Token::OrOr => {
                let and = matches!(token, Token::AndAnd);
                cursor.index += 1;
                finish(&mut items, &mut current, connector)?;
                connector = if and { Connector::And } else { Connector::Or };
                expect_command = true;
            }
            Token::Background => {
                cursor.index += 1;
                current.background = true;
                finish(&mut items, &mut current, connector)?;
                connector = Connector::Always;
                expect_command = true;
            }
            Token::LBrace => {
                if stop == Stop::LBrace {
                    finish(&mut items, &mut current, connector)?;
                    return Ok(items);
                }
                return Err(String::from("unexpected `{`"));
            }
            Token::RBrace => {
                finish(&mut items, &mut current, connector)?;
                if stop == Stop::Statement {
                    return Ok(items);
                }
                return Err(String::from("unexpected `}`"));
            }
            Token::LParen | Token::RParen => {
                return Err(String::from("unexpected parenthesis"));
            }
        }
    }
    Ok(items)
}

/// Finish the current pipeline into `items`.
fn finish(
    items: &mut Vec<ListItem>,
    current: &mut Pipeline,
    connector: Connector,
) -> Result<(), String> {
    if current.commands.is_empty() {
        if current.redirect.is_some() || current.here.is_some() {
            return Err(String::from("redirection without a command"));
        }
        return Ok(());
    }
    if current
        .redirect
        .as_ref()
        .is_some_and(|redirect| redirect.path.text.is_empty())
    {
        return Err(String::from("redirection needs a path"));
    }
    if current
        .commands
        .iter()
        .any(|command| command.argv.is_empty())
    {
        return Err(String::from("empty command in pipeline"));
    }
    items.push(ListItem {
        pipeline: core::mem::take(current),
        connector,
    });
    Ok(())
}

impl Pipeline {
    /// Reconstruct a source line, used to re-run a background job.
    pub fn to_source(&self) -> String {
        let mut line = String::new();
        for (index, command) in self.commands.iter().enumerate() {
            if index > 0 {
                line.push_str(" | ");
            }
            for (word_index, word) in command.argv.iter().enumerate() {
                if word_index > 0 {
                    line.push(' ');
                }
                line.push_str(&word.text);
            }
        }
        if let Some(here) = &self.here {
            line.push_str(" <<< ");
            line.push_str(&here.text);
        }
        if let Some(redirect) = &self.redirect {
            line.push_str(if redirect.append { " >> " } else { " > " });
            line.push_str(&redirect.path.text);
        }
        if self.background {
            line.push_str(" &");
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::lex;

    fn parse_line(line: &str) -> Vec<ListItem> {
        parse(&lex(line).expect("lex")).expect("parse")
    }

    #[test]
    fn parses_a_pipeline() {
        let items = parse_line("ls | where size > 1kb | sort-by name");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].pipeline.commands.len(), 3);
        assert_eq!(items[0].pipeline.commands[1].argv[0].text, "where");
    }

    #[test]
    fn parses_redirect_and_background() {
        let items = parse_line("echo hi > out.txt ; sleep 1 &");
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0]
                .pipeline
                .redirect
                .as_ref()
                .expect("redirect")
                .path
                .text,
            "out.txt"
        );
        assert_eq!(items[0].pipeline.commands[0].argv[0].text, "echo");
        assert!(items[1].pipeline.background);
    }

    #[test]
    fn parses_connectors_and_here_strings() {
        let items = parse_line("a && b || c ; cat <<< hi");
        assert_eq!(items.len(), 4);
        assert_eq!(items[1].connector, Connector::And);
        assert_eq!(items[2].connector, Connector::Or);
        assert_eq!(items[3].connector, Connector::Always);
        assert_eq!(items[3].pipeline.here.as_ref().expect("here").text, "hi");
    }

    #[test]
    fn rejects_empty_segments() {
        assert!(parse(&lex("| ls").expect("lex")).is_err());
        assert!(parse(&lex("ls |").expect("lex")).is_err());
        assert!(parse(&lex("> out").expect("lex")).is_err());
    }

    #[test]
    fn parses_scripts() {
        let text = "\
let n = 0
if test $n -eq 0 {
  echo zero
} else {
  echo other
}
for x in a b {
  echo $x
}
while test $n -lt 2 {
  let n = $n + 1
}
def greet(name) {
  echo hi $name
}
greet world
source more.cen
";
        let statements = parse_script(&lex(text).expect("lex")).expect("parse");
        assert_eq!(statements.len(), 7);
        assert!(matches!(statements[1], Statement::If { .. }));
        assert!(matches!(statements[2], Statement::For { .. }));
        assert!(matches!(statements[3], Statement::While { .. }));
        assert!(matches!(statements[4], Statement::Def { .. }));
    }

    #[test]
    fn unterminated_blocks_are_errors() {
        assert!(parse_script(&lex("if true {").expect("lex")).is_err());
        assert!(parse_script(&lex("}").expect("lex")).is_err());
    }
}
