//! CPython 3.13 `shlex.split` with comments disabled and POSIX quoting.

use crate::Error;

#[derive(Clone, Copy)]
enum State {
    Word,
    SingleQuote,
    DoubleQuote,
}

/// Split a command without interpreting operators, expansions or comments.
///
/// Match `shlex.split(command, comments=False, posix=True)`, including its
/// preservation of backslash-newline and its narrow double-quote escape rules.
pub(super) fn split(command: &str) -> Result<Vec<String>, Error> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut state = State::Word;
    let mut characters = command.chars();

    while let Some(character) = characters.next() {
        match state {
            State::Word => match character {
                ' ' | '\t' | '\r' | '\n' => {
                    if started {
                        words.push(std::mem::take(&mut word));
                        started = false;
                    }
                }
                '\'' => {
                    started = true;
                    state = State::SingleQuote;
                }
                '"' => {
                    started = true;
                    state = State::DoubleQuote;
                }
                '\\' => {
                    word.push(characters.next().ok_or(Error::NoEscapedCharacter)?);
                    started = true;
                }
                _ => {
                    word.push(character);
                    started = true;
                }
            },
            State::SingleQuote => {
                if character == '\'' {
                    state = State::Word;
                } else {
                    word.push(character);
                }
            }
            State::DoubleQuote => match character {
                '"' => state = State::Word,
                '\\' => {
                    let escaped = characters.next().ok_or(Error::NoEscapedCharacter)?;
                    // shlex removes the slash only before a double quote or
                    // another slash. In particular, $ and newline retain it.
                    if escaped != '"' && escaped != '\\' {
                        word.push('\\');
                    }
                    word.push(escaped);
                }
                _ => word.push(character),
            },
        }
    }

    if !matches!(state, State::Word) {
        return Err(Error::NoClosingQuotation);
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_split(command: &str, expected: &[&str]) {
        let expected: Vec<String> = expected.iter().map(|word| (*word).to_owned()).collect();
        assert_eq!(split(command).unwrap(), expected, "command: {command:?}");
    }

    #[test]
    fn only_space_tab_cr_and_lf_separate_words() {
        assert_split("", &[]);
        assert_split(" \t\r\n ", &[]);
        assert_split(" a\tb\rc\nd \r\n", &["a", "b", "c", "d"]);
        assert_split(
            "a\u{b}b\u{c}c\u{a0}d\u{2003}e",
            &["a\u{b}b\u{c}c\u{a0}d\u{2003}e"],
        );
        assert_split("a\0b", &["a\0b"]);
    }

    #[test]
    fn quotes_concatenate_and_empty_quoted_words_are_retained() {
        assert_split("'' \"\" a''b", &["", "", "ab"]);
        assert_split("a''b\"\"c", &["abc"]);
        assert_split("\"a'b\" 'c\"d'", &["a'b", "c\"d"]);
        assert_split("a'日本 語'\"🙂\"", &["a日本 語🙂"]);
        assert_split("''\"\"\t''", &["", ""]);
    }

    #[test]
    fn unquoted_backslash_escapes_the_next_character_without_line_continuation() {
        assert_split(r"\ a\ b", &[" a b"]);
        assert_split(r#"\# \; \" \'"#, &["#", ";", "\"", "'"]);
        assert_split("\\\\", &["\\"]);
        assert_split("a\\\nb", &["a\nb"]);
        assert_split("a\\\r\nb", &["a\r", "b"]);
        assert_split("\\\"", &["\""]);
    }

    #[test]
    fn single_quotes_preserve_backslashes_and_double_quotes_literally() {
        assert_split(r"'a\b'", &[r"a\b"]);
        assert_split("'a\\\nb'", &["a\\\nb"]);
        assert_split("'a\"b'", &["a\"b"]);
        assert_split("'a\tb\rc\nd'", &["a\tb\rc\nd"]);
    }

    #[test]
    fn double_quotes_unescape_only_backslash_and_double_quote() {
        // Expectations checked with the local CPython 3.13 shlex module.
        assert_split(r#""a\qb""#, &[r"a\qb"]);
        assert_split(r#""a\$b""#, &[r"a\$b"]);
        assert_split(r#""a\`b""#, &[r"a\`b"]);
        assert_split(r#""a\'b""#, &[r"a\'b"]);
        assert_split(r#""a\\b""#, &[r"a\b"]);
        assert_split(r#""a\"b""#, &["a\"b"]);
        assert_split("\"a\\\nb\"", &["a\\\nb"]);
        assert_split("\"a\\\r\nb\"", &["a\\\r\nb"]);
    }

    #[test]
    fn comments_operators_and_expansions_remain_literal() {
        assert_split("# comment here", &["#", "comment", "here"]);
        assert_split("a#b", &["a#b"]);
        assert_split(
            "a|b && c;d >out $(x) `y` * ? [abc] ~ $HOME",
            &[
                "a|b", "&&", "c;d", ">out", "$(x)", "`y`", "*", "?", "[abc]", "~", "$HOME",
            ],
        );
    }

    #[test]
    fn malformed_input_uses_the_cpython_eof_error_precedence() {
        for command in ["'", "\"", "'abc\\", "\"abc", "a'b", "\"a\\\""] {
            assert!(
                matches!(split(command), Err(Error::NoClosingQuotation)),
                "command: {command:?}"
            );
        }
        for command in ["\\", "a\\", "\"abc\\", "a\"b\\", "'a'\\"] {
            assert!(
                matches!(split(command), Err(Error::NoEscapedCharacter)),
                "command: {command:?}"
            );
        }
    }
}
