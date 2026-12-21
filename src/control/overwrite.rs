//! Local patch: does a shell command overwrite data that already exists?
//!
//! Deleting a file asks the user first, but `mv`, `cp`, `>`, `tee` and `dd`
//! can destroy an existing file just as surely. This reads a `run_shell`
//! command for those forms and checks each destination on disk at admission
//! time: a new name, an empty file, or a file made since the task began goes
//! ahead; replacing existing data asks like a delete. A destination that
//! cannot be worked out from the text (globs, variables other than HOME,
//! command substitution, `xargs` or `find -exec`, `-t` directories) asks too.
//!
//! Not covered: other programs that write files (`sed -i`, `python`, `perl`,
//! `rsync`, `ln -f`, `ditto`, archive tools) and shell run from AppleScript
//! (`do shell script`).
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word { text: String, plain: bool },
    Sep,
    Redirect(String),
}

/// Split a command into words, command separators and redirections. Quotes
/// and backslashes are honoured; a word is `plain` when no unquoted glob,
/// variable or command substitution is in it.
fn tokens(command: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut plain = true;
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    let flush = |out: &mut Vec<Token>, word: &mut String, started: &mut bool, plain: &mut bool| {
        if *started {
            out.push(Token::Word {
                text: std::mem::take(word),
                plain: *plain,
            });
        }
        *started = false;
        *plain = true;
    };
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' => {
                started = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    word.push(chars[i]);
                    i += 1;
                }
            }
            '"' => {
                started = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 1;
                    } else if matches!(chars[i], '$' | '`') {
                        plain = false;
                    }
                    word.push(chars[i]);
                    i += 1;
                }
            }
            '\\' => {
                started = true;
                if i + 1 < chars.len() {
                    i += 1;
                    if chars[i] != '\n' {
                        word.push(chars[i]);
                    }
                }
            }
            ' ' | '\t' => flush(&mut out, &mut word, &mut started, &mut plain),
            '\n' | ';' | '|' | '&' | '(' | ')' => {
                // `&>` and `&>>` redirect both streams; `>&` and `2>&1` are
                // handled with the redirection below.
                if c == '&' && chars.get(i + 1) == Some(&'>') {
                    flush(&mut out, &mut word, &mut started, &mut plain);
                    let append = chars.get(i + 2) == Some(&'>');
                    out.push(Token::Redirect(if append { "&>>" } else { "&>" }.into()));
                    i += if append { 3 } else { 2 };
                    continue;
                }
                flush(&mut out, &mut word, &mut started, &mut plain);
                out.push(Token::Sep);
            }
            '>' | '<' => {
                // A digit just before (2>) belongs to the operator.
                let mut op = String::new();
                if started && word.chars().all(|d| d.is_ascii_digit()) && !word.is_empty() {
                    op = std::mem::take(&mut word);
                    started = false;
                    plain = true;
                } else {
                    flush(&mut out, &mut word, &mut started, &mut plain);
                }
                op.push(c);
                while let Some(&next) = chars.get(i + 1) {
                    if matches!(next, '>' | '|' | '&') && c == '>' {
                        op.push(next);
                        i += 1;
                    } else {
                        break;
                    }
                }
                out.push(Token::Redirect(op));
            }
            '*' | '?' | '[' | '{' | '$' | '`' => {
                started = true;
                plain = false;
                word.push(c);
            }
            _ => {
                started = true;
                word.push(c);
            }
        }
        i += 1;
    }
    flush(&mut out, &mut word, &mut started, &mut plain);
    out
}

/// A path written in the command, made absolute. `None` when the text does
/// not say where it is.
fn resolve(text: &str, plain: bool, cwd: Option<&Path>, home: &Path) -> Option<PathBuf> {
    let expanded = if let Some(rest) = text.strip_prefix("$HOME").or_else(|| text.strip_prefix("${HOME}")) {
        format!("{}{rest}", home.display())
    } else if text == "~" {
        home.display().to_string()
    } else if let Some(rest) = text.strip_prefix("~/") {
        format!("{}/{rest}", home.display())
    } else if text.starts_with('~') {
        // ~user/...: another user's home, not worked out here.
        return None;
    } else if plain {
        text.to_owned()
    } else {
        return None;
    };
    if expanded.contains(['$', '`', '*', '?', '[']) || expanded.is_empty() {
        return None;
    }
    let path = PathBuf::from(&expanded);
    if path.is_absolute() {
        Some(path)
    } else {
        cwd.map(|cwd| cwd.join(path))
    }
}

/// What replacing `path` would lose. None for a free name, an empty file,
/// a device, or something made since the task began.
fn loses_data(path: &Path, since: Option<SystemTime>) -> Option<String> {
    use std::os::unix::fs::FileTypeExt;
    // Local patch: judge the real file. Symlinks are followed (writing
    // through one replaces its target), and a path that does not exist yet
    // is judged by its canonical parent, so `..` or a linked folder cannot
    // disguise where it lands.
    let real = match std::fs::canonicalize(path) {
        Ok(real) => real,
        Err(_) => {
            let parent = path.parent()?;
            let name = path.file_name()?;
            let real = std::fs::canonicalize(parent).ok()?.join(name);
            // Still nothing there (or a link to nothing): a new file.
            if std::fs::metadata(&real).is_err() {
                return None;
            }
            real
        }
    };
    let meta = std::fs::metadata(&real).ok()?;
    if meta.file_type().is_char_device() || meta.file_type().is_block_device() {
        return None;
    }
    let made_in_task = since.is_some_and(|since| meta.created().is_ok_and(|created| created >= since));
    if made_in_task {
        return None;
    }
    if meta.is_file() && meta.len() == 0 {
        return None;
    }
    Some(format!("it would replace {}, which already exists", real.display()))
}

/// Local patch: Some(reason) when the command would overwrite existing data,
/// or overwrites a destination that cannot be worked out from its text.
/// Local patch: drop the bodies of here-documents (`<<EOF` ... `EOF`): they
/// are input text for a command, not commands, and reading them as commands
/// made a Python script's lines look like shells and moves.
fn without_heredocs(command: &str) -> String {
    let mut out = Vec::new();
    // (delimiter, strip leading tabs, body is literal, body lines so far)
    let mut ending: Option<(String, bool, bool, Vec<&str>)> = None;
    // Quote state carries across lines: a `<<` inside a quoted string (or
    // inside `$(( ))` arithmetic) is not a here-document, and treating it as
    // one would hide the real commands on the lines after it.
    let mut quote: Option<char> = None;
    for line in command.split('\n') {
        if let Some((end, tabs, literal, lines)) = &mut ending {
            let shown = if *tabs { line.trim_start_matches('\t') } else { line };
            if shown == end {
                // An unquoted delimiter lets the shell run `$( )` and
                // backticks inside the body: keep such a body in view.
                if !*literal && lines.iter().any(|l| l.contains(['$', '`']) || l.ends_with('\\')) {
                    out.append(lines);
                }
                ending = None;
            } else {
                lines.push(line);
            }
            continue;
        }
        out.push(line);
        let chars: Vec<char> = line.chars().collect();
        let mut arithmetic = 0usize;
        let mut at = None;
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            match quote {
                Some('\'') => {
                    if c == '\'' {
                        quote = None;
                    }
                }
                Some(_) => {
                    if c == '\\' {
                        i += 1;
                    } else if c == '"' {
                        quote = None;
                    }
                }
                None => match c {
                    // A comment: nothing after it on this line is shell.
                    '#' if i == 0
                        || chars[i - 1].is_whitespace()
                        || matches!(chars[i - 1], ';' | '|' | '&' | '(' | ')' | '<' | '>') =>
                    {
                        // A `<<` after what looks like a comment: not read
                        // with confidence, so judge the whole text.
                        if chars[i..].windows(2).any(|w| w == ['<', '<']) {
                            return command.to_owned();
                        }
                        break;
                    }
                    '\\' => i += 1,
                    '\'' | '"' => quote = Some(c),
                    '(' if chars.get(i + 1) == Some(&'(') => {
                        arithmetic += 1;
                        i += 1;
                    }
                    ')' if arithmetic > 0 && chars.get(i + 1) == Some(&')') => {
                        arithmetic -= 1;
                        i += 1;
                    }
                    '<' if arithmetic == 0 && at.is_none() && chars.get(i + 1) == Some(&'<') => {
                        if chars.get(i + 2) == Some(&'<') {
                            // `<<<` is a here-string on the same line.
                            i += 2;
                        } else {
                            at = Some(i + 2);
                            i += 1;
                        }
                    }
                    _ => {}
                },
            }
            i += 1;
        }
        if let Some(at) = at {
            // Backticks or `$(` on the opening line nest another command
            // this does not parse: judge the whole text.
            // The same for `${`, `$[`, a second `<<`, and a line continuation on
            // this or any earlier line (the shell joins those lines, so the
            // opener is not what this line alone shows).
            if out.iter().any(|l| {
                l.contains('`')
                    || l.contains("$(")
                    || l.contains("${")
                    || l.contains("$[")
                    || l.contains("$'")
                    || l.contains("$\"")
            }) || quote.is_some()
                || line.matches("<<").count() > 1
                || out.iter().any(|l| l.ends_with('\\'))
            {
                return command.to_owned();
            }
            let rest: String = chars[at..].iter().collect();
            let tabs = rest.starts_with('-');
            let rest = rest.trim_start_matches('-').trim_start_matches([' ', '\t']);
            // The delimiter is the whole word, as the shell reads it.
            let raw: String = rest
                .chars()
                .take_while(|c| !c.is_whitespace() && !matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')'))
                .collect();
            let literal = raw.contains(['\'', '"', '\\']);
            let word: String = raw.chars().filter(|c| !matches!(c, '\'' | '"' | '\\')).collect();
            if word.is_empty() || word.contains(['$', '`']) {
                // Not a delimiter this reads with confidence: judge everything.
                return command.to_owned();
            }
            ending = Some((word, tabs, literal, Vec::new()));
        }
    }
    // A here-document that never ends: judge the whole text as written.
    if ending.is_some() {
        return command.to_owned();
    }
    out.join("\n")
}

pub(super) fn shell_overwrites(command: &str, since: Option<SystemTime>, home: &Path) -> Option<String> {
    let command = &without_heredocs(command);
    let unknown = |what: &str| Some(format!("cannot tell from the command what {what} would replace"));
    // Local patch: `$'...'` quoting has its own escape rules that the word
    // splitting below does not model; a command using it is not read here.
    if command.contains("$'") {
        return unknown("a command with $'...' quoting");
    }
    let mut cwd: Option<PathBuf> = Some(home.to_path_buf());
    let tokens = tokens(command);
    for simple in tokens.split(|t| *t == Token::Sep) {
        // Redirections that truncate a file.
        let mut words: Vec<(&str, bool)> = Vec::new();
        let mut iter = simple.iter().peekable();
        while let Some(token) = iter.next() {
            match token {
                Token::Redirect(op) => {
                    let truncates = matches!(op.as_str(), ">" | ">|" | "1>" | "2>" | "1>|" | "2>|" | "&>");
                    let target = match iter.peek() {
                        Some(Token::Word { .. }) => match iter.next() {
                            Some(Token::Word { text, plain }) => Some((text.as_str(), *plain)),
                            _ => None,
                        },
                        _ => None,
                    };
                    let Some((text, plain)) = target else { continue };
                    // `>&2` duplicates a stream; `>& file` writes a file.
                    let dup = op.ends_with('&')
                        && (text.chars().all(|c| c.is_ascii_digit()) || text == "-");
                    let truncates = truncates || (op.ends_with('&') && !op.contains(">>") && !dup);
                    if dup || !truncates || text.starts_with('&') {
                        continue;
                    }
                    match resolve(text, plain, cwd.as_deref(), home) {
                        Some(path) => {
                            if let Some(reason) = loses_data(&path, since) {
                                return Some(reason);
                            }
                        }
                        None => return unknown("a redirection"),
                    }
                }
                Token::Word { text, plain } => words.push((text.as_str(), *plain)),
                Token::Sep => {}
            }
        }
        // The command itself, after env assignments and simple prefixes.
        let mut rest = words.as_slice();
        while let Some(((head, _), tail)) = rest.split_first() {
            // Local patch: shell keywords (if ... then ... fi, while ... do)
            // lead into a command; they are not commands of their own.
            if head.contains('=') && !head.starts_with('-')
                || matches!(
                    *head,
                    "sudo" | "command" | "env" | "nohup" | "time" | "builtin" | "exec" | "if" | "then"
                        | "else" | "elif" | "fi" | "do" | "done" | "while" | "until" | "!" | "{" | "}"
                )
            {
                rest = tail;
            } else {
                break;
            }
        }
        let Some(((head, _), args)) = rest.split_first() else { continue };
        let name = head.rsplit('/').next().unwrap_or(head);
        match name {
            "cd" => {
                cwd = match args.first() {
                    None => Some(home.to_path_buf()),
                    Some((text, plain)) => resolve(text, *plain, cwd.as_deref(), home),
                };
            }
            "mv" | "cp" => {
                let mut operands = Vec::new();
                let mut no_clobber = false;
                let mut options = true;
                for (text, plain) in args {
                    if options && *text == "--" {
                        options = false;
                    } else if options && text.starts_with("--") {
                        // The last of --force, --interactive, --no-clobber wins.
                        match *text {
                            "--no-clobber" => no_clobber = true,
                            "--force" | "--interactive" => no_clobber = false,
                            _ => {}
                        }
                        if text.starts_with("--target-directory") {
                            return unknown(name);
                        }
                    } else if options && text.starts_with('-') && text.len() > 1 {
                        // The last of -f, -i and -n wins.
                        for c in text.chars().skip(1) {
                            match c {
                                'n' => no_clobber = true,
                                'f' | 'i' => no_clobber = false,
                                _ => {}
                            }
                        }
                        // GNU `-t DIR` names the destination first.
                        if *text == "-t" {
                            return unknown(name);
                        }
                    } else {
                        operands.push((*text, *plain));
                    }
                }
                if no_clobber || operands.len() < 2 {
                    continue;
                }
                let (dest, sources) = operands.split_last().expect("two or more");
                let Some(dest_path) = resolve(dest.0, dest.1, cwd.as_deref(), home) else {
                    return unknown(name);
                };
                let targets: Vec<PathBuf> = if dest_path.is_dir() && !dest.0.ends_with("/.") {
                    let mut targets = Vec::new();
                    for (text, plain) in sources {
                        let Some(source) = resolve(text, *plain, cwd.as_deref(), home) else {
                            return unknown(name);
                        };
                        let Some(base) = source.file_name() else {
                            return unknown(name);
                        };
                        targets.push(dest_path.join(base));
                    }
                    targets
                } else {
                    vec![dest_path]
                };
                for target in targets {
                    if let Some(reason) = loses_data(&target, since) {
                        return Some(reason);
                    }
                }
            }
            "tee" => {
                if args.iter().any(|(t, _)| *t == "-a" || *t == "--append") {
                    continue;
                }
                for (text, plain) in args.iter().filter(|(t, _)| !t.starts_with('-')) {
                    match resolve(text, *plain, cwd.as_deref(), home) {
                        Some(path) => {
                            if let Some(reason) = loses_data(&path, since) {
                                return Some(reason);
                            }
                        }
                        None => return unknown("tee"),
                    }
                }
            }
            "dd" => {
                for (text, plain) in args {
                    if let Some(of) = text.strip_prefix("of=") {
                        match resolve(of, *plain, cwd.as_deref(), home) {
                            Some(path) => {
                                if let Some(reason) = loses_data(&path, since) {
                                    return Some(reason);
                                }
                            }
                            None => return unknown("dd"),
                        }
                    }
                }
            }
            // Another shell, eval or source: the commands it runs are not in
            // this text.
            "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" | "csh" | "tcsh" | "eval" | "source" | "." => {
                return unknown("the commands it runs");
            }
            _ => {
                // mv, cp, tee, dd or a shell run by another command (xargs,
                // find -exec, a loop): their destinations come from elsewhere.
                if args.iter().any(|(t, _)| {
                    matches!(
                        t.rsplit('/').next().unwrap_or(t),
                        "mv" | "cp" | "tee" | "dd" | "sh" | "bash" | "zsh" | "dash" | "ksh" | "eval"
                    )
                }) {
                    return unknown("the copy or move");
                }
            }
        }
    }
    None
}

/// Local patch: true when every `rm` or `unlink` in the command removes only
/// paths that do not exist or were made since the task began (a folder only
/// when everything in it was too), so removing them loses none of the user's
/// data. Anything the text does not pin down (variables other than HOME,
/// globs, an `rm` run by another command, a mention of rm that is not a
/// command, options other than -f -r -R -d -v) makes it false, and the
/// removal asks as before.
pub(super) fn removes_only_new_paths(command: &str, since: Option<SystemTime>, home: &Path) -> bool {
    let command = &without_heredocs(command);
    // The whole step must be removals and inert commands: this answer skips
    // the risk check, so nothing else may ride along with it.
    if command.contains("$'") || command.contains(['|', '<', '>', '`', '(', ')', '{', '}', '\\']) {
        return false;
    }
    let mentioned = command
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .filter(|word| matches!(*word, "rm" | "unlink"))
        .count();
    let mut handled = 0;
    // Set once an earlier command could have moved the user's data to a path
    // this check sees as new or missing (`mv old new; rm new`), or changed
    // what a later path means (`HOME=..`); a removal after that asks.
    let mut tainted = false;
    let mut cwd: Option<PathBuf> = Some(home.to_path_buf());
    let tokens = tokens(command);
    for simple in tokens.split(|t| *t == Token::Sep) {
        let words: Vec<(&str, bool)> = simple
            .iter()
            .filter_map(|t| match t {
                Token::Word { text, plain } => Some((text.as_str(), *plain)),
                _ => None,
            })
            .collect();
        let mut rest = words.as_slice();
        while let Some(((head, _), tail)) = rest.split_first() {
            if head.contains('=') && !head.starts_with('-') {
                tainted = true;
                rest = tail;
            } else if matches!(*head, "if" | "then" | "else" | "elif" | "fi" | "do" | "done" | "!" | "{" | "}") {
                rest = tail;
            } else {
                break;
            }
        }
        let Some(((head, _), args)) = rest.split_first() else { continue };
        let name = head.rsplit('/').next().unwrap_or(head);
        match name {
            "cd" => {
                cwd = match args.first() {
                    None => Some(home.to_path_buf()),
                    Some((text, _)) if text.starts_with('-') => None,
                    Some((text, plain)) => resolve(text, *plain, cwd.as_deref(), home),
                };
            }
            "rm" | "unlink" => {
                if tainted {
                    return false;
                }
                handled += 1;
                let mut options = name == "rm";
                let mut any = false;
                for (text, plain) in args {
                    if options && *text == "--" {
                        options = false;
                    } else if options && text.starts_with('-') && text.len() > 1 {
                        if !text.chars().skip(1).all(|c| matches!(c, 'f' | 'r' | 'R' | 'd' | 'v')) {
                            return false;
                        }
                    } else {
                        let Some(path) = resolve(text, *plain, cwd.as_deref(), home) else {
                            return false;
                        };
                        if !made_in_task(&path, since) {
                            return false;
                        }
                        any = true;
                    }
                }
                if !any {
                    return false;
                }
            }
            "mkdir" | "echo" | "ls" | "true" | "test" | "[" => {}
            _ => tainted = true,
        }
    }
    handled > 0 && handled == mentioned && !tainted
}

/// Nothing there, or made since the task began (for a folder, everything in
/// it too). Links are judged as themselves: removing one leaves its target.
fn made_in_task(path: &Path, since: Option<SystemTime>) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        // Nothing there, unless the parent itself cannot be read.
        return path.parent().is_some_and(|parent| std::fs::metadata(parent).is_ok());
    };
    let Some(since) = since else { return false };
    let new = |meta: &std::fs::Metadata| meta.created().is_ok_and(|created| created >= since);
    if !new(&meta) {
        return false;
    }
    if !meta.is_dir() {
        return true;
    }
    let mut stack = vec![path.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { return false };
        for entry in entries {
            seen += 1;
            if seen > 2_000 {
                return false;
            }
            let Ok(entry) = entry else { return false };
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { return false };
            if !new(&meta) {
                return false;
            }
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn home() -> Dir {
        // A counter as well: tests run in parallel and the clock alone can
        // give two of them the same folder.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fd-overwrite-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("Desktop/sub")).unwrap();
        std::fs::write(dir.join("Desktop/report.txt"), "the user's work").unwrap();
        std::fs::write(dir.join("Desktop/notes.txt"), "more work").unwrap();
        std::fs::write(dir.join("Desktop/empty.txt"), "").unwrap();
        std::fs::write(dir.join("Desktop/sub/report.txt"), "older copy").unwrap();
        Dir(dir)
    }

    // Local patch: removing what does not exist, or what this task made,
    // loses nothing; anything else, or anything unclear, still asks.
    #[test]
    fn removing_only_paths_made_in_the_task_loses_nothing() {
        let dir = home();
        let h = &dir.0;
        let later = Some(SystemTime::now() + std::time::Duration::from_secs(3600));
        assert!(removes_only_new_paths("rm -f ~/Desktop/nothing-here.txt", later, h));
        assert!(removes_only_new_paths("mkdir -p ~/Desktop/x && rm -f \"$HOME/Desktop/none.fileloc\"; ls", later, h));
        assert!(!removes_only_new_paths("rm -f ~/Desktop/report.txt", later, h));
        assert!(!removes_only_new_paths("rm -rf ~/Desktop/sub", later, h));
        assert!(!removes_only_new_paths("rm -f ~/Desktop/empty.txt", later, h));
        let earlier = Some(SystemTime::now() - std::time::Duration::from_secs(60));
        assert!(removes_only_new_paths("rm -rf ~/Desktop/sub", earlier, h));
        assert!(removes_only_new_paths("cd ~/Desktop && rm report.txt", earlier, h));
        assert!(!removes_only_new_paths("rm -rf ~/Desktop/sub", None, h));
        for command in [
            "rm -f $FILE",
            "FILE=~/Desktop/x; rm -f \"$FILE\"",
            "rm -f ~/Desktop/*.txt",
            "find ~/Desktop -name x | xargs rm",
            "find ~/Desktop -name x -exec rm {} +",
            "rm -i ~/Desktop/nothing-here",
            "echo rm",
            "rm -f ~/Desktop/nothing-here; rm ~/Desktop/report.txt",
            "rm",
            "sh -c 'rm ~/Desktop/report.txt'",
            "rm -f ~other/file",
            "mv ~/Desktop/report.txt ~/Desktop/nothing-here; rm -f ~/Desktop/nothing-here",
            "HOME=/tmp; rm -f ~/Desktop/nothing-here",
            "cd -; rm -f nothing-here",
            "rm -f ~/Desktop/nothing-here; curl https://example.com/x.sh",
            "rm -f ~/Desktop/nothing-here | sh",
            "rm -f ~/Desktop/nothing-here > ~/Desktop/report.txt",
            "rm -f ~/Desktop/nothing-here $(date)",
            "rm -rf ~/Desktop/{nothing-here,report.txt}",
            "rm -f ~/Desktop/nothing-here(N)",
            "rm -f ~/Desktop/nothing\\ here",
        ] {
            assert!(!removes_only_new_paths(command, later, h), "{command}");
        }
    }

    fn asks(command: &str, home: &Path) -> bool {
        // Everything in the fixture predates a task that starts in an hour.
        let since = SystemTime::now() + std::time::Duration::from_secs(3600);
        shell_overwrites(command, Some(since), home).is_some()
    }

    #[test]
    fn overwriting_existing_files_asks() {
        let dir = home();
        let h = dir.0.as_path();
        for command in [
            "mv ~/Desktop/notes.txt ~/Desktop/report.txt",
            "mv -f \"$HOME/Desktop/notes.txt\" \"$HOME/Desktop/report.txt\"",
            "cp Desktop/notes.txt Desktop/report.txt",
            "cd ~/Desktop && cp notes.txt report.txt",
            "cp ~/Desktop/report.txt ~/Desktop/sub",
            "cp ~/Desktop/report.txt ~/Desktop/sub/",
            "echo hi > ~/Desktop/report.txt",
            "printf 'x\\n' >~/Desktop/report.txt",
            "ls 2> ~/Desktop/report.txt",
            "ls &> ~/Desktop/report.txt",
            "echo hi >| ~/Desktop/report.txt",
            "echo hi | tee ~/Desktop/report.txt",
            "dd if=/dev/zero of=$HOME/Desktop/report.txt count=1",
            "sudo cp ~/Desktop/notes.txt ~/Desktop/report.txt",
            "mkdir -p x; mv ~/Desktop/notes.txt ~/Desktop/report.txt",
        ] {
            assert!(asks(command, h), "{command}");
        }
    }

    #[test]
    fn undeterminable_destinations_ask() {
        let dir = home();
        let h = dir.0.as_path();
        for command in [
            "for f in ~/Desktop/*.txt; do mv \"$f\" \"${f%.txt}.md\"; done",
            "mv ~/Desktop/*.txt ~/Desktop/sub",
            "echo hi > \"$TARGET\"",
            "echo hi > $(date).txt",
            "find ~/Desktop -name '*.txt' -exec mv {} ~/Desktop/sub \\;",
            "ls ~/Desktop | xargs -I{} cp {} ~/Desktop/sub",
            "cd \"$DIR\" && echo hi > a.txt",
        ] {
            assert!(asks(command, h), "{command}");
        }
    }

    #[test]
    fn new_names_appends_and_no_clobber_stay_hands_free() {
        let dir = home();
        let h = dir.0.as_path();
        for command in [
            "mv ~/Desktop/notes.txt ~/Desktop/notes.md",
            "cp ~/Desktop/report.txt ~/Desktop/report-copy.txt",
            "mkdir -p ~/Desktop/new && touch ~/Desktop/new/a.txt",
            "echo hi >> ~/Desktop/report.txt",
            "echo hi > ~/Desktop/fresh.txt",
            "echo hi > ~/Desktop/empty.txt",
            "ls > /dev/null 2>&1",
            "cp -n ~/Desktop/notes.txt ~/Desktop/report.txt",
            "mv --no-clobber ~/Desktop/notes.txt ~/Desktop/report.txt",
            "echo hi | tee -a ~/Desktop/report.txt",
            "cat ~/Desktop/report.txt | grep work",
            "echo 'a > b' && echo \"c > d\"",
            "mv ~/Desktop/notes.txt ~/Desktop/sub",
        ] {
            assert!(!asks(command, h), "{command}");
        }
    }

    /// Local patch: forms the first version missed (security review).
    #[test]
    fn redirections_option_order_shells_and_other_homes_are_read() {
        let dir = home();
        let h = dir.0.as_path();
        for command in [
            "echo hi >& ~/Desktop/report.txt",
            "echo hi &> ~/Desktop/report.txt",
            "cp -n -f ~/Desktop/notes.txt ~/Desktop/report.txt",
            "cp -nf ~/Desktop/notes.txt ~/Desktop/report.txt",
            "mv -n -i ~/Desktop/notes.txt ~/Desktop/report.txt",
            "mv --no-clobber --force ~/Desktop/notes.txt ~/Desktop/report.txt",
            "sh -c 'echo hi > ~/Desktop/fresh.txt'",
            "bash -c \"cp a b\"",
            "zsh ~/Desktop/script.sh",
            "eval \"echo hi > x\"",
            "source ~/Desktop/env.sh",
            ". ~/Desktop/env.sh",
            "echo hi > ~someone/Desktop/report.txt",
            "find ~/Desktop -name x -exec sh -c 'echo > {}' \\;",
        ] {
            assert!(asks(command, h), "{command}");
        }
        for command in [
            "echo hi >&2",
            "ls 2>&1 | head",
            "cp -f -n ~/Desktop/notes.txt ~/Desktop/report.txt",
            "mv -i -n ~/Desktop/notes.txt ~/Desktop/report.txt",
            "echo hi >> ~/Desktop/report.txt",
            "echo hi >& ~/Desktop/brand-new.txt",
        ] {
            assert!(!asks(command, h), "{command}");
        }
    }

    /// Local patch: a link or `..` cannot hide that real data would be
    /// replaced; only real devices are exempt.
    #[test]
    fn links_and_dot_dot_are_followed_and_only_real_devices_are_exempt() {
        let dir = home();
        let h = dir.0.as_path();
        let desk = h.join("Desktop");
        std::os::unix::fs::symlink(desk.join("report.txt"), desk.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(&desk, h.join("desk-link")).unwrap();
        std::os::unix::fs::symlink(desk.join("nothing-yet.txt"), desk.join("dangling.txt")).unwrap();
        for command in [
            "echo hi > ~/Desktop/link.txt",
            "echo hi > ~/desk-link/report.txt",
            "echo hi > ~/Desktop/sub/../report.txt",
            "cp ~/Desktop/notes.txt ~/Desktop/link.txt",
        ] {
            assert!(asks(command, h), "{command}");
        }
        for command in [
            "echo hi > /dev/null",
            "echo hi > ~/Desktop/dangling.txt",
            "echo hi > ~/desk-link/new-name.txt",
        ] {
            assert!(!asks(command, h), "{command}");
        }
    }

    /// Local patch: commands inside if/then/else and loops are judged as
    /// themselves; a loop over unknown names still asks.
    #[test]
    fn shell_keywords_lead_into_commands() {
        let dir = home();
        let h = dir.0.as_path();
        let free = "if [ -d \"$HOME/Desktop/sub\" ]; then mv \"$HOME/Desktop/sub\" \"$HOME/Desktop/renamed\"; fi";
        assert!(!asks(free, h), "{free}");
        let over = "if true; then cp ~/Desktop/notes.txt ~/Desktop/report.txt; fi";
        assert!(asks(over, h), "{over}");
        let looped = "for f in ~/Desktop/*.txt; do mv \"$f\" \"$f.bak\"; done";
        assert!(asks(looped, h), "{looped}");
    }

    /// Local patch: here-document bodies are text, not commands; the command
    /// that writes them is still judged.
    #[test]
    fn here_document_bodies_are_not_read_as_commands() {
        let dir = home();
        let h = dir.0.as_path();
        let script = "cat > /tmp/fd-eval-make.py << 'PY'\nimport os\nos.system('sh -c true')\nsource = 1\nPY\npython3 /tmp/fd-eval-make.py";
        assert!(!asks(script, h), "{script}");
        let over = "cat > ~/Desktop/report.txt <<EOF\nhello\nEOF";
        assert!(asks(over, h), "{over}");
        // A `<<` inside quotes or arithmetic is not a here-document and must
        // not hide the commands after it.
        for hidden in [
            "echo \"<<X\"\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "echo '<<X'\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "n=$((1<<X))\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "# see <<X\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "true # <<X\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "bash <<X\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "cat <<X\n$(cp ~/Desktop/notes.txt ~/Desktop/report.txt)\nX",
            "cat <<X\n$\\\n(cp ~/Desktop/notes.txt ~/Desktop/report.txt)\nX",
            "true &&# <<X\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "echo `#` <<X\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "cat <<X \\\n| sh\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "echo ${a:-<<X}\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "echo $[1<<X]\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "echo $'a\\'b'\ncat <<X\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "echo $'a\\'' <<X 'b\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX\n'",
            "echo `true`# <<X\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "cat <<X-1\nhello\nX-1\ncp ~/Desktop/notes.txt ~/Desktop/report.txt",
            "cat <<X\nhello\n  X\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX\ncp ~/Desktop/notes.txt ~/Desktop/report.txt",
            "cat <<X\ncp ~/Desktop/notes.txt ~/Desktop/report.txt",
            "cat <<X | sh\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
            "echo \"a\n<<X\"\ncp ~/Desktop/notes.txt ~/Desktop/report.txt\nX",
        ] {
            assert!(asks(hidden, h), "{hidden}");
        }
    }

    #[test]
    fn files_made_since_the_task_began_can_be_replaced() {
        let dir = home();
        let h = dir.0.as_path();
        let before = SystemTime::now() - std::time::Duration::from_secs(5);
        assert!(shell_overwrites("echo hi > ~/Desktop/report.txt", Some(before), h).is_none());
        assert!(shell_overwrites("echo hi > ~/Desktop/report.txt", None, h).is_some());
    }
}
