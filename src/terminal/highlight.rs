#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Command,
    Arg,
    Flag,
    Path,
    StringLit,
    Operator,
    Comment,
    Whitespace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub kind: TokenKind,
}

fn is_operator(c: char) -> bool {
    matches!(c, '|' | '&' | ';' | '<' | '>')
}

fn scan_quoted(chars: &[char], start: usize) -> usize {
    let quote = chars[start];
    let n = chars.len();
    let mut i = start + 1;
    while i < n && chars[i] != quote {
        if quote == '"' && chars[i] == '\\' && i + 1 < n {
            i += 2;
        } else {
            i += 1;
        }
    }
    if i < n {
        i += 1;
    }
    i
}

fn assignment_prefix_end(chars: &[char], start: usize) -> Option<usize> {
    let n = chars.len();
    let first = *chars.get(start)?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut i = start + 1;
    while i < n && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
        i += 1;
    }
    match chars.get(i) {
        Some('=') => Some(i + 1),
        Some('+') if chars.get(i + 1) == Some(&'=') => Some(i + 2),
        _ => None,
    }
}

fn try_scan_assignment(chars: &[char], start: usize, spans: &mut Vec<Span>) -> Option<usize> {
    let val_start = assignment_prefix_end(chars, start)?;
    let n = chars.len();
    let mut i = val_start;
    let mut seg_start = start;
    while i < n && !chars[i].is_whitespace() && !is_operator(chars[i]) {
        if matches!(chars[i], '\'' | '"') {
            if seg_start < i {
                spans.push(Span {
                    text: chars[seg_start..i].iter().collect(),
                    kind: TokenKind::Arg,
                });
            }
            let end = scan_quoted(chars, i);
            spans.push(Span {
                text: chars[i..end].iter().collect(),
                kind: TokenKind::StringLit,
            });
            i = end;
            seg_start = i;
        } else if chars[i] == '\\' && i + 1 < n {
            i += 2;
        } else {
            i += 1;
        }
    }
    if seg_start < i {
        spans.push(Span {
            text: chars[seg_start..i].iter().collect(),
            kind: TokenKind::Arg,
        });
    }
    Some(i)
}

pub fn highlight(line: &str) -> Vec<Span> {
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut spans = Vec::new();
    let mut i = 0;
    let mut expect_command = true;

    while i < n {
        let c = chars[i];

        if c.is_whitespace() {
            let start = i;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            spans.push(Span {
                text: chars[start..i].iter().collect(),
                kind: TokenKind::Whitespace,
            });
            continue;
        }

        if c == '#' {
            spans.push(Span {
                text: chars[i..].iter().collect(),
                kind: TokenKind::Comment,
            });
            break;
        }

        if is_operator(c) {
            let start = i;
            while i < n && is_operator(chars[i]) {
                i += 1;
            }
            spans.push(Span {
                text: chars[start..i].iter().collect(),
                kind: TokenKind::Operator,
            });
            expect_command = true;
            continue;
        }

        if c == '\'' || c == '"' {
            let end = scan_quoted(&chars, i);
            spans.push(Span {
                text: chars[i..end].iter().collect(),
                kind: TokenKind::StringLit,
            });
            i = end;
            expect_command = false;
            continue;
        }

        if expect_command && let Some(end) = try_scan_assignment(&chars, i, &mut spans) {
            i = end;
            continue;
        }

        let start = i;
        while i < n
            && !chars[i].is_whitespace()
            && !is_operator(chars[i])
            && !matches!(chars[i], '\'' | '"' | '#')
        {
            i += 1;
        }
        let word: String = chars[start..i].iter().collect();
        let kind = if expect_command {
            TokenKind::Command
        } else if word.starts_with('-') {
            TokenKind::Flag
        } else if word.contains('/') {
            TokenKind::Path
        } else {
            TokenKind::Arg
        };
        spans.push(Span { text: word, kind });
        expect_command = false;
    }

    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(line: &str) -> Vec<(String, TokenKind)> {
        highlight(line)
            .into_iter()
            .map(|s| (s.text, s.kind))
            .collect()
    }

    fn non_ws_kinds(line: &str) -> Vec<(String, TokenKind)> {
        kinds(line)
            .into_iter()
            .filter(|(_, kind)| *kind != TokenKind::Whitespace)
            .collect()
    }

    fn assert_tiles(line: &str) {
        let joined: String = highlight(line).into_iter().map(|s| s.text).collect();
        assert_eq!(joined, line);
    }

    #[test]
    fn command_args_flags_strings() {
        assert_tiles("git commit -m \"a msg\"");
        let k = kinds("git commit -m \"a msg\"");
        assert_eq!(k[0], ("git".into(), TokenKind::Command));
        assert_eq!(k[2], ("commit".into(), TokenKind::Arg));
        assert_eq!(k[4], ("-m".into(), TokenKind::Flag));
        assert_eq!(k[6], ("\"a msg\"".into(), TokenKind::StringLit));
    }

    #[test]
    fn command_resets_after_pipe_and_operators() {
        let k = kinds("cat f | grep x");
        assert_eq!(k[0].1, TokenKind::Command);
        assert_eq!(k[2].1, TokenKind::Arg);
        assert_eq!(k[4].1, TokenKind::Operator);
        assert_eq!(k[6].1, TokenKind::Command);
        assert_tiles("cat f | grep x");
    }

    #[test]
    fn paths_and_comments() {
        let k = kinds("ls src/main.rs # look");
        assert_eq!(k[0].1, TokenKind::Command);
        assert_eq!(k[2].1, TokenKind::Path);
        assert!(k.iter().any(|(_, kind)| *kind == TokenKind::Comment));
        assert_tiles("ls src/main.rs # look");
    }

    #[test]
    fn unterminated_quote_consumes_rest() {
        assert_tiles("echo \"open");
        let k = kinds("echo \"open");
        assert_eq!(k.last().unwrap().1, TokenKind::StringLit);
    }

    #[test]
    fn double_operator_runs() {
        let k = kinds("a && b");
        assert_eq!(k[2], ("&&".into(), TokenKind::Operator));
        assert_eq!(k[4].1, TokenKind::Command);
        assert_tiles("a && b");
    }

    #[test]
    fn command_position_wins_over_flag_and_path_shapes() {
        assert_eq!(kinds("-v")[0], ("-v".into(), TokenKind::Command));
        assert_eq!(
            kinds("./run.sh now")[0],
            ("./run.sh".into(), TokenKind::Command)
        );
        let k = kinds("ls -v ./run.sh");
        assert_eq!(k[2].1, TokenKind::Flag);
        assert_eq!(k[4].1, TokenKind::Path);
    }

    #[test]
    fn leading_operator_and_quoted_first_word() {
        let k = kinds("| grep x");
        assert_eq!(k[0], ("|".into(), TokenKind::Operator));
        assert_eq!(k[2].1, TokenKind::Command);
        assert_tiles("| grep x");
        let k = kinds("'./a b' c");
        assert_eq!(k[0], ("'./a b'".into(), TokenKind::StringLit));
        assert_eq!(k[2].1, TokenKind::Arg);
    }

    #[test]
    fn multibyte_text_tiles_exactly() {
        assert_tiles("echo 你好 世界 | grep 好");
        let k = kinds("echo 你好");
        assert_eq!(k[2], ("你好".into(), TokenKind::Arg));
    }

    #[test]
    fn multiple_env_assignments_before_command() {
        let line = r#"TTY7_LOG=debug TTY7_RUNTIME_DIR="/tmp/tty7-dev" TTY7_CONFIG_DIR="/tmp/tty7-dev" ./target/debug/tty7-app"#;
        assert_tiles(line);
        assert_eq!(
            non_ws_kinds(line),
            vec![
                ("TTY7_LOG=debug".into(), TokenKind::Arg),
                ("TTY7_RUNTIME_DIR=".into(), TokenKind::Arg),
                ("\"/tmp/tty7-dev\"".into(), TokenKind::StringLit),
                ("TTY7_CONFIG_DIR=".into(), TokenKind::Arg),
                ("\"/tmp/tty7-dev\"".into(), TokenKind::StringLit),
                ("./target/debug/tty7-app".into(), TokenKind::Command),
            ]
        );
    }

    #[test]
    fn single_unquoted_env_with_path_value_before_command() {
        let line = "TTY7_RUNTIME_DIR=/tmp/tty7-dev ./app --flag /x";
        assert_tiles(line);
        assert_eq!(
            non_ws_kinds(line),
            vec![
                ("TTY7_RUNTIME_DIR=/tmp/tty7-dev".into(), TokenKind::Arg),
                ("./app".into(), TokenKind::Command),
                ("--flag".into(), TokenKind::Flag),
                ("/x".into(), TokenKind::Path),
            ]
        );
    }

    #[test]
    fn empty_and_append_env_assignments() {
        let line = "FOO= BAR+=baz cmd";
        assert_tiles(line);
        assert_eq!(
            non_ws_kinds(line),
            vec![
                ("FOO=".into(), TokenKind::Arg),
                ("BAR+=baz".into(), TokenKind::Arg),
                ("cmd".into(), TokenKind::Command),
            ]
        );
    }

    #[test]
    fn quoted_and_concatenated_env_values() {
        let line = r#"A="x | y" B='a # b' C="a \"q\" b" PATH="$HOME/bin":/usr/bin cmd"#;
        assert_tiles(line);
        assert_eq!(
            non_ws_kinds(line),
            vec![
                ("A=".into(), TokenKind::Arg),
                ("\"x | y\"".into(), TokenKind::StringLit),
                ("B=".into(), TokenKind::Arg),
                ("'a # b'".into(), TokenKind::StringLit),
                ("C=".into(), TokenKind::Arg),
                ("\"a \\\"q\\\" b\"".into(), TokenKind::StringLit),
                ("PATH=".into(), TokenKind::Arg),
                ("\"$HOME/bin\"".into(), TokenKind::StringLit),
                (":/usr/bin".into(), TokenKind::Arg),
                ("cmd".into(), TokenKind::Command),
            ]
        );
    }

    #[test]
    fn escaped_space_in_unquoted_assignment() {
        let line = r"FOO=hello\ world cmd";
        assert_tiles(line);
        assert_eq!(
            non_ws_kinds(line),
            vec![
                (r"FOO=hello\ world".into(), TokenKind::Arg),
                ("cmd".into(), TokenKind::Command),
            ]
        );
    }

    #[test]
    fn env_assignments_after_operators() {
        let line1 = r#"echo hi | A=1 B="2" grep hi"#;
        assert_tiles(line1);
        assert_eq!(
            non_ws_kinds(line1),
            vec![
                ("echo".into(), TokenKind::Command),
                ("hi".into(), TokenKind::Arg),
                ("|".into(), TokenKind::Operator),
                ("A=1".into(), TokenKind::Arg),
                ("B=".into(), TokenKind::Arg),
                ("\"2\"".into(), TokenKind::StringLit),
                ("grep".into(), TokenKind::Command),
                ("hi".into(), TokenKind::Arg),
            ]
        );

        let line2 = "a && X=1 Y=2 b";
        assert_tiles(line2);
        assert_eq!(
            non_ws_kinds(line2),
            vec![
                ("a".into(), TokenKind::Command),
                ("&&".into(), TokenKind::Operator),
                ("X=1".into(), TokenKind::Arg),
                ("Y=2".into(), TokenKind::Arg),
                ("b".into(), TokenKind::Command),
            ]
        );
    }

    #[test]
    fn standalone_env_assignments_have_no_command() {
        for line in ["FOO=bar", r#"FOO=1 BAR="2""#] {
            assert_tiles(line);
            assert!(
                !kinds(line)
                    .iter()
                    .any(|(_, kind)| *kind == TokenKind::Command),
                "expected no Command token in {line:?}"
            );
        }
    }

    #[test]
    fn invalid_assignment_names_stay_commands() {
        for (line, first) in [
            ("=foo bar", "=foo"),
            ("123=foo bar", "123=foo"),
            ("./a=b c", "./a=b"),
            ("--foo=bar c", "--foo=bar"),
            ("FOO-BAR=1 c", "FOO-BAR=1"),
        ] {
            assert_tiles(line);
            let k = kinds(line);
            assert_eq!(k[0], (first.into(), TokenKind::Command), "line={line:?}");
            assert_eq!(k[2].1, TokenKind::Arg, "line={line:?}");
        }
    }

    #[test]
    fn hash_in_assignment_vs_comment() {
        let line1 = "COLOR=#fff cmd";
        assert_tiles(line1);
        assert_eq!(
            non_ws_kinds(line1),
            vec![
                ("COLOR=#fff".into(), TokenKind::Arg),
                ("cmd".into(), TokenKind::Command),
            ]
        );

        let line2 = "FOO=bar # comment";
        assert_tiles(line2);
        assert_eq!(
            non_ws_kinds(line2),
            vec![
                ("FOO=bar".into(), TokenKind::Arg),
                ("# comment".into(), TokenKind::Comment),
            ]
        );
    }

    #[test]
    fn unterminated_quote_in_assignment_tiles() {
        let line = "FOO=\"open bar";
        assert_tiles(line);
        let k = kinds(line);
        assert_eq!(
            k,
            vec![
                ("FOO=".into(), TokenKind::Arg),
                ("\"open bar".into(), TokenKind::StringLit),
            ]
        );
    }

    #[test]
    fn quote_escape_edge_cases() {
        for (line, expected) in [
            (
                r#"echo "a \"b\" c" next"#,
                vec![
                    ("echo", TokenKind::Command),
                    (r#""a \"b\" c""#, TokenKind::StringLit),
                    ("next", TokenKind::Arg),
                ],
            ),
            (
                r#"echo "a\\" next"#,
                vec![
                    ("echo", TokenKind::Command),
                    (r#""a\\""#, TokenKind::StringLit),
                    ("next", TokenKind::Arg),
                ],
            ),
            (
                r"echo 'a\' next",
                vec![
                    ("echo", TokenKind::Command),
                    (r"'a\'", TokenKind::StringLit),
                    ("next", TokenKind::Arg),
                ],
            ),
            (r"FOO=bar\", vec![(r"FOO=bar\", TokenKind::Arg)]),
            (
                r#"echo "open\"#,
                vec![
                    ("echo", TokenKind::Command),
                    (r#""open\"#, TokenKind::StringLit),
                ],
            ),
        ] {
            assert_tiles(line);
            let want: Vec<(String, TokenKind)> =
                expected.into_iter().map(|(s, k)| (s.into(), k)).collect();
            assert_eq!(non_ws_kinds(line), want, "line={line:?}");
        }
    }
}
