//! Quoting of values that are printed as part of a copy-pasteable command.

/// Quote a value for the shell the user is most likely running.
///
/// The printed commands are meant to be pasted into a terminal, so the syntax
/// has to match the platform's default shell: POSIX shells on Unix, and
/// `cmd.exe` on Windows.
pub fn quote(value: &str) -> String {
    #[cfg(not(windows))]
    {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
    // cmd.exe passes the command line through to the program, which parses it
    // with the C runtime rules: backslashes are literal unless they precede a
    // quote.
    #[cfg(windows)]
    {
        let mut quoted = String::from("\"");
        let mut backslashes = 0;
        for c in value.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    quoted.push_str(&"\\".repeat(2 * backslashes + 1));
                    quoted.push('"');
                    backslashes = 0;
                }
                c => {
                    quoted.push_str(&"\\".repeat(backslashes));
                    quoted.push(c);
                    backslashes = 0;
                }
            }
        }
        quoted.push_str(&"\\".repeat(2 * backslashes));
        quoted.push('"');
        quoted
    }
}

/// Quote a path for display in a printed command.
pub fn quote_path(path: &std::path::Path) -> String {
    quote(&path.display().to_string())
}

/// Split a command line with the C runtime rules that `cmd.exe` programs use.
///
/// Only for tests: it is the inverse of [`quote`] on Windows.
#[cfg(all(test, windows))]
pub(crate) fn split_windows_command_line(command_line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut in_quotes = false;
    let mut backslashes = 0;
    for c in command_line.chars() {
        match c {
            '\\' => {
                backslashes += 1;
                in_word = true;
            }
            '"' => {
                word.push_str(&"\\".repeat(backslashes / 2));
                if backslashes % 2 == 0 {
                    in_quotes = !in_quotes;
                } else {
                    word.push('"');
                }
                backslashes = 0;
                in_word = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                word.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                word.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                word.push(c);
                in_word = true;
            }
        }
    }
    word.push_str(&"\\".repeat(backslashes));
    if in_word {
        words.push(word);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_a_path() {
        let quoted = quote_path(std::path::Path::new("dir with space/run.bin"));
        assert!(quoted.contains("dir with space/run.bin"));
        assert_ne!(quoted, "dir with space/run.bin");
    }

    #[cfg(unix)]
    #[test]
    fn posix_quotes_are_single_quoted() {
        assert_eq!(quote("a'b"), r#"'a'"'"'b'"#);
    }

    #[cfg(windows)]
    #[test]
    fn windows_quotes_are_double_quoted() {
        assert_eq!(quote(r"C:\a b\run.bin"), r#""C:\a b\run.bin""#);
        assert_eq!(quote(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote("a\\"), r#""a\\""#);
    }

    /// Whatever the value, a quoted argument must survive being split back.
    #[cfg(windows)]
    #[hegel::test]
    fn quoting_round_trips_through_the_windows_parser(tc: hegel::TestCase) {
        let value = tc.draw(hegel::generators::text().exclude_characters("\0"));
        let command_line = format!("bombadil {}", quote(&value));
        let words = split_windows_command_line(&command_line);
        assert_eq!(words, ["bombadil", value.as_str()]);
    }

    #[test]
    fn printed_commands_quote_every_path() {
        // A path with a space and a cmd.exe metacharacter used to be printed
        // bare, so the suggested command could not be pasted back in.
        let path = std::path::Path::new("out dir & more/run.bin");
        let printed = format!("bombadil trace {}", quote_path(path));
        assert!(printed.contains('"') || printed.contains('\''));
        assert!(printed.contains("out dir & more"));
    }
}
