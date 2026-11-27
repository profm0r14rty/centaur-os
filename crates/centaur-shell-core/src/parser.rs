//! Shell parser: tokens to pipelines.

use alloc::string::String;
use alloc::vec::Vec;

use crate::lexer::{Token, Word};

/// One command in a pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// Program name and arguments.
    pub argv: Vec<Word>,
}

/// A pipeline plus its redirection.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Pipeline {
    /// Commands, left to right.
    pub commands: Vec<Command>,
    /// `> file` or `>> file`.
    pub redirect: Option<Redirect>,
    /// `cmd &`.
    pub background: bool,
}

/// Output redirection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redirect {
    /// Destination path.
    pub path: String,
    /// Whether to append instead of replace.
    pub append: bool,
}

/// Parse one line into pipelines separated by `;`.
pub fn parse(tokens: &[Token]) -> Result<Vec<Pipeline>, String> {
    let mut pipelines = Vec::new();
    let mut current = Pipeline::default();
    let mut expect_command = true;

    for token in tokens {
        match token {
            Token::Word(word) => {
                if current.commands.is_empty() {
                    current.commands.push(Command { argv: Vec::new() });
                }
                if let Some(command) = current.commands.last_mut() {
                    command.argv.push(word.clone());
                }
                expect_command = false;
            }
            Token::Pipe => {
                if expect_command {
                    return Err(String::from("unexpected `|`"));
                }
                current.commands.push(Command { argv: Vec::new() });
                expect_command = true;
            }
            Token::Redirect { append } => {
                if expect_command {
                    return Err(String::from("unexpected redirection"));
                }
                // `where size > 1kb` uses `>` as a comparison operator, not a
                // redirect. The parser disambiguates by command name; a real
                // redirect after `where` can be written at the end of another
                // stage.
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
                        command.argv.push(Word {
                            text: String::from(">"),
                            quoted: true,
                        });
                    }
                } else {
                    current.redirect = Some(Redirect {
                        path: String::new(),
                        append: *append,
                    });
                }
            }
            Token::Semicolon => {
                finish(&mut pipelines, &mut current)?;
                expect_command = true;
            }
            Token::Background => {
                current.background = true;
                finish(&mut pipelines, &mut current)?;
                expect_command = true;
            }
        }
    }
    finish(&mut pipelines, &mut current)?;
    Ok(pipelines)
}

/// Finish the current pipeline into `pipelines`.
fn finish(pipelines: &mut Vec<Pipeline>, current: &mut Pipeline) -> Result<(), String> {
    if current.commands.is_empty() {
        if current.redirect.is_some() {
            return Err(String::from("redirection without a command"));
        }
        return Ok(());
    }
    // A redirection swallows the trailing word as its path.
    if let Some(redirect) = &mut current.redirect {
        if redirect.path.is_empty() {
            let path = current
                .commands
                .last_mut()
                .and_then(|command| command.argv.pop())
                .map(|word| word.text);
            match path {
                Some(path) if !path.is_empty() => redirect.path = path,
                _ => return Err(String::from("redirection needs a path")),
            }
            if current
                .commands
                .last()
                .is_some_and(|command| command.argv.is_empty())
            {
                return Err(String::from("redirection without a command"));
            }
        }
    }
    if current
        .commands
        .iter()
        .any(|command| command.argv.is_empty())
    {
        return Err(String::from("empty command in pipeline"));
    }
    pipelines.push(core::mem::take(current));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::lex;

    fn parse_line(line: &str) -> Vec<Pipeline> {
        parse(&lex(line).expect("lex")).expect("parse")
    }

    #[test]
    fn parses_a_pipeline() {
        let pipelines = parse_line("ls | where size > 1kb | sort-by name");
        assert_eq!(pipelines.len(), 1);
        assert_eq!(pipelines[0].commands.len(), 3);
        assert_eq!(pipelines[0].commands[1].argv[0].text, "where");
    }

    #[test]
    fn parses_redirect_and_background() {
        let pipelines = parse_line("echo hi > out.txt ; sleep 1 &");
        assert_eq!(pipelines.len(), 2);
        assert_eq!(
            pipelines[0].redirect.as_ref().expect("redirect").path,
            "out.txt"
        );
        assert_eq!(pipelines[0].commands[0].argv[0].text, "echo");
        assert!(pipelines[1].background);
    }

    #[test]
    fn rejects_empty_segments() {
        assert!(parse(&lex("| ls").expect("lex")).is_err());
        assert!(parse(&lex("ls |").expect("lex")).is_err());
        assert!(parse(&lex("> out").expect("lex")).is_err());
    }
}
