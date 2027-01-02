//! Splits a shell command line into the commands it runs, so each can be matched against rules.
//! CEILING: a tokenizer, not a shell parser; whatever the shell reads another way than it is
//! written is flagged `complex` and always goes to the user. The upgrade is tree-sitter-bash.

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Split {
    pub commands: Vec<String>,
    /// What runs cannot be read off the text: a substitution, a bracket, a heredoc, `$'…'`, a
    /// `${…}` that is more than a name, a comment, or a flag made by quotes, `$` or braces.
    pub complex: bool,
    /// Output is redirected into a file.
    pub writes: bool,
}

pub fn split(line: &str) -> Split {
    let mut out = Split::default();
    let mut current = String::new();
    // Where the word being read starts in `current`.
    let mut word = 0;
    let mut quote: Option<char> = None;
    // Heredocs opened on the current line: each delimiter, and whether `<<-` strips its tabs.
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some('\''), '\'') => {
                quote = None;
                current.push(c);
            }
            (Some('\''), _) => current.push(c),
            (_, '\\') => {
                current.push(c);
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            (Some('"'), '"') => {
                quote = None;
                current.push(c);
            }
            (None, '\'' | '"') => {
                quote = Some(c);
                current.push(c);
            }
            (_, '`') => {
                out.complex = true;
                current.push(c);
            }
            // `$(…)` runs a command and `$'…'` quotes by rules of its own. `${name}` only reads;
            // any other `${…}` can assign, index or expand what the name holds.
            (_, '$') => {
                let mut rest = chars.clone();
                out.complex |= match rest.next() {
                    Some('(') => true,
                    Some('\'') => quote.is_none(),
                    Some('{') => {
                        rest.find(|n| !(n.is_ascii_alphanumeric() || *n == '_')) != Some('}')
                    }
                    _ => false,
                };
                current.push(c);
                current.extend(chars.next_if_eq(&'{'));
            }
            (Some(_), _) => current.push(c),
            (None, ';' | '\n' | '|' | '&') => {
                // `||` and `&&` separate like `|` and `&`; `>&`/`&>` are redirects, not separators.
                if c == '&' && (current.ends_with('>') || chars.peek() == Some(&'>')) {
                    current.push(c);
                    continue;
                }
                if matches!(chars.peek(), Some(&n) if n == c) {
                    chars.next();
                }
                push(&mut out, &mut current, &mut word);
                // A heredoc's body is the command's input, not commands; it ends at a line that
                // is just its delimiter.
                if c == '\n' {
                    for (word, strip_tabs) in heredocs.drain(..) {
                        loop {
                            let body: String = chars.by_ref().take_while(|&b| b != '\n').collect();
                            let body = if strip_tabs {
                                body.trim_start_matches('\t')
                            } else {
                                &body
                            };
                            if body == word || chars.peek().is_none() {
                                break;
                            }
                        }
                    }
                }
            }
            (None, '<') if chars.peek() == Some(&'<') => {
                out.complex = true;
                current.push(c);
                current.extend(chars.next());
                // `<<<` is a here-string: its word is on this line.
                if let Some(third) = chars.next_if_eq(&'<') {
                    current.push(third);
                    continue;
                }
                let strip_tabs = chars
                    .next_if_eq(&'-')
                    .inspect(|&d| current.push(d))
                    .is_some();
                while let Some(space) = chars.next_if(|&s| s == ' ' || s == '\t') {
                    current.push(space);
                }
                let mut word = String::new();
                while let Some(w) = chars.next_if(|&w| {
                    !w.is_whitespace() && !matches!(w, ';' | '|' | '&' | '<' | '>' | '(' | ')')
                }) {
                    current.push(w);
                    if !matches!(w, '\'' | '"' | '\\') {
                        word.push(w);
                    }
                }
                if !word.is_empty() {
                    heredocs.push((word, strip_tabs));
                }
            }
            // A subshell, a substitution or a function's body: its commands are not the one
            // the line would be matched by.
            (None, '(') => {
                out.complex = true;
                current.push(c);
            }
            // A group, or braces that can expand into a flag no rule would see written.
            (None, '{') if current[word..].is_empty() || current[word..].starts_with(DRESS) => {
                out.complex = true;
                current.push(c);
            }
            // A `#` that opens a word comments out the rest of its line, quotes and all.
            (None, '#')
                if current[word..].is_empty() || current.ends_with(['<', '>', '&', ')']) =>
            {
                out.complex = true;
                current.push(c);
            }
            (None, '>') => {
                // `2>&1` and `>/dev/null` go nowhere worth asking about; `>&name` is a file.
                let rest: String = chars.clone().collect();
                let target = rest
                    .trim_start_matches(['>', '&', '|', ' '])
                    .split(|t: char| t.is_whitespace() || ";|&<>()".contains(t))
                    .next()
                    .unwrap_or_default();
                let stream = !target.is_empty() && target.bytes().all(|b| b.is_ascii_digit());
                out.writes |= !(matches!(target, "/dev/null" | "NUL")
                    || rest.starts_with('&') && (stream || target == "-"));
                current.push(c);
                // `>|` overwrites like `>`; its `|` is not a pipe.
                if let Some(bar) = chars.next_if_eq(&'|') {
                    current.push(bar);
                }
            }
            (None, _) => {
                if c.is_whitespace() {
                    out.complex |= dressed(&current[word..]);
                }
                current.push(c);
                if c.is_whitespace() {
                    word = current.len();
                }
            }
        }
    }
    push(&mut out, &mut current, &mut word);
    out
}

/// What can open a word and leave nothing of itself in what the shell reads.
const DRESS: [char; 5] = ['-', '$', '\'', '"', '\\'];

/// Whether `word` may be read as a flag that is not written: quotes, escapes or `$` sit in its
/// name (`-e''xec`, `$x-exec`), so a rule that names the flag would miss it.
fn dressed(word: &str) -> bool {
    let name = word.split('=').next().unwrap_or(word);
    let mut read = String::new();
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' | '\\' => {}
            // A name may hold nothing.
            '$' => {
                while chars
                    .next_if(|n| n.is_alphanumeric() || "_{}@*#?!".contains(*n))
                    .is_some()
                {}
            }
            c => read.push(c),
        }
    }
    let letters = read.trim_start_matches('-');
    read != name
        && (1..=2).contains(&(read.len() - letters.len()))
        && letters.starts_with(|c: char| c.is_ascii_alphabetic())
}

fn push(out: &mut Split, current: &mut String, word: &mut usize) {
    out.complex |= dressed(&current[*word..]);
    let command = current.trim();
    if !command.is_empty() {
        out.commands.push(command.to_owned());
    }
    current.clear();
    *word = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_separators_outside_quotes() {
        let s = split("cd src && cargo test | tee 'a|b' ; echo \"x && y\"");
        assert_eq!(
            s.commands,
            vec!["cd src", "cargo test", "tee 'a|b'", "echo \"x && y\""]
        );
        assert!(!s.complex && !s.writes);
    }

    #[test]
    fn flags_substitution_and_heredocs() {
        assert!(split("echo $(rm -rf /)").complex);
        assert!(split("echo `whoami`").complex);
        assert!(split("cat <<EOF\nx\nEOF").complex);
        assert!(!split("echo '$(literal)'").complex);
    }

    #[test]
    fn a_heredoc_body_is_input_not_commands() {
        let s = split("python3 - <<'EOF'\nfor x in y:\n    print(x)  # don't\nEOF\necho done");
        assert_eq!(s.commands, vec!["python3 - <<'EOF'", "echo done"]);
        assert!(s.complex && !s.writes);
        let s = split("cat <<-END > out.txt && wc -l out.txt\n\tline > x\n\tEND\nls");
        assert_eq!(
            s.commands,
            vec!["cat <<-END > out.txt", "wc -l out.txt", "ls"]
        );
        assert!(s.writes);
        assert_eq!(
            split("grep x <<< \"$v\"\nls").commands,
            vec!["grep x <<< \"$v\"", "ls"]
        );
        assert_eq!(split("cat <<EOF\nnever closed").commands, vec!["cat <<EOF"]);
    }

    #[test]
    fn flags_process_substitution_subshells_and_groups() {
        assert!(split("cat <(rm -rf ~)").complex);
        assert!(split("diff <(ls a) <(ls b)").complex);
        assert!(split("tee >(sh)").complex);
        assert!(split("(rm -rf x)").complex);
        assert!(split("echo hi; (rm x)").complex);
        assert!(split("{ rm x; }").complex);
        assert!(split("cat < <(rm x)").complex);
        assert!(split("echo $(cat <(ls))").complex);
        assert!(split("echo \"$(rm x)\"").complex);
        assert!(split("a=(1 2)").complex && split("echo =(rm x)").complex);
        assert!(!split("echo '<(x)' \"(y)\"").complex);
    }

    #[test]
    fn flags_what_the_shell_reads_another_way_than_it_is_written() {
        for line in [
            // A quote escaped inside `$'…'` ends nothing: the rest is not quoted.
            "echo $'\\'' ;rm x; #'",
            // A comment's quote opens nothing: the next line is a command.
            "echo hi # '\nrm x #'",
            "echo hi; #'\nrm x #'",
            // A function of an allowed name, then its call.
            "echo () ( rm x ); echo hi",
            "echo() { rm x; }; echo hi",
            // A value given in passing, then read as arithmetic or as a prompt.
            "echo ${x:='a[$(rm x)]'} ${y[x]}",
            "echo \"${x:=a[\\$(rm x)]}\" ${y[x]}",
            "echo ${x@P}",
            // A flag no rule sees written.
            "find . -e''xec rm x \\;",
            "find . '-exec' rm x \\;",
            "find . \\-delete",
            "find . -ex${y}ec rm x \\;",
            "find . $y-delete",
            "find . {-delet,-tru}e",
            "find . -{delete,true}",
            "git log --out'put'=x",
        ] {
            assert!(split(line).complex, "{line}");
        }
        for line in [
            "echo ${HOME}/x $HOME/my-dir $# a#b '# not' \"# one\"",
            "git log --grep='#12' --format=\"%h %s\" -n 5 HEAD@{1}",
            "git status; echo \"---\"; echo '- item' \"-> done\"",
            "ls src/{a,b} 'my dir' \"$HOME\"",
            "find . -name '*.rs' -newer \"$f\"",
        ] {
            assert!(!split(line).complex, "{line}");
        }
    }

    #[test]
    fn clobber_redirect_is_one_command() {
        let s = split("echo hi >| out.txt");
        assert_eq!(s.commands, vec!["echo hi >| out.txt"]);
        assert!(s.writes);
        assert!(!split("make 2>| /dev/null").writes);
    }

    #[test]
    fn flags_writes_but_not_stream_plumbing() {
        assert!(split("echo hi > out.txt").writes);
        assert!(split("echo hi >> out.txt").writes);
        assert!(!split("cargo build 2>&1").writes);
        assert!(!split("git status > /dev/null").writes);
        // `>&name` is a file, as `&>name` is; only a stream's number, or `-`, is plumbing.
        for line in [
            "echo x >&out.txt",
            "echo x >& out.txt",
            "echo x > NULL",
            "echo x >&$f",
        ] {
            assert!(split(line).writes, "{line}");
        }
        assert!(!split("make >&2; exec 3>&-; ls >/dev/null 2>&1").writes);
        assert!(!split("echo '>' ").writes);
        assert_eq!(
            split("make 2>&1 | tail").commands,
            vec!["make 2>&1", "tail"]
        );
    }
}
