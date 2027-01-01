//! Which commands stand in a command line. A rule of the person is about a command, and a command can
//! be written in many ways.
//!
//! Two readings, for two questions:
//!
//! - [`every_command`], for deny rules: rather one command too many. It gives each command of the line with all
//!   its words, also quoted text and the files of its redirections. In addition it gives each command in a text that
//!   a shell would read: behind `cmd /c`, `powershell -Command`, `bash -c`, `sudo` and the like. Only a block in
//!   brackets that holds several commands is left out of the command around it: its commands stand alone.
//! - [`plain_commands`], for allow rules: only when the line is so simple that nothing else can run.
//!
//! This is a net for mistakes, no sandbox. What a program does after it started, a variable that holds the
//! name of a program, a script and an alias are not seen here.

use base64::Engine as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shell {
    Pwsh,
    Posix,
    Cmd,
}

impl Shell {
    /// The one that `run_command` starts.
    pub(super) fn of_the_tool() -> Self {
        if cfg!(windows) {
            Self::Pwsh
        } else {
            Self::Posix
        }
    }

    fn escape(self) -> char {
        match self {
            Self::Pwsh => '`',
            Self::Posix => '\\',
            Self::Cmd => '^',
        }
    }
}

pub(super) fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The name of a program without its folder and its `.exe`, in lower case.
pub(super) fn program(word: &str) -> String {
    let name = word.trim().rsplit(['/', '\\']).next().unwrap_or_default().to_lowercase();
    let bare = [".exe", ".cmd", ".bat", ".com"].iter().find_map(|end| name.strip_suffix(end));
    bare.filter(|bare| !bare.is_empty()).map(str::to_owned).unwrap_or(name)
}

/// What stands between two commands.
pub(super) fn has_separator(text: &str) -> bool {
    text.contains([';', '&', '|', '\n'])
}

/// Programs that are an `.exe`. Windows runs a `.cmd` through `cmd.exe`, which reads `&`, `|`, `<`, `>`, `^` and `%`
/// in an argument once more, also in quotes. These never go that way, so a commit message with a `&` is only a
/// message.
const EXES: &[&str] = &[
    "git", "gh", "cargo", "rustc", "rg", "grep", "python", "python3", "py", "node", "dotnet", "docker", "kubectl", "go",
    "curl", "ssh", "powershell", "pwsh", "cmd", "bash", "sh", "wsl", "findstr", "tee", "jq", "sed", "awk", "find",
];

/// Words and short names of PowerShell.
const SHORT_NAMES: &[&str] = &[
    "echo", "iex", "saps", "foreach", "function", "filter", "switch", "param", "throw", "?", "%", "sls", "sc", "ac", "where",
    "select", "sort", "cat", "gc", "type", "gci", "ls", "dir", "iwr", "irm", "set", "write",
];

/// The first word of a command of PowerShell itself: `Select-String`.
const VERBS: &[&str] = &[
    "add", "clear", "compare", "convertfrom", "convertto", "copy", "export", "foreach", "format", "get", "group",
    "import", "invoke", "join", "measure", "move", "new", "out", "read", "remove", "rename", "select", "set", "sort",
    "split", "start", "stop", "tee", "test", "update", "wait", "where", "write",
];

fn can_be_cmd_file(word: &str) -> bool {
    let word = word.to_lowercase();
    if word.ends_with(".cmd") || word.ends_with(".bat") {
        return true;
    }
    let name = program(&word);
    let is_powershells = name.split_once('-').is_some_and(|(verb, _)| VERBS.contains(&verb));
    let is_value = word.starts_with(['$', '[', '(', '{', '@']);
    let is_known = EXES.contains(&name.as_str()) || SHORT_NAMES.contains(&name.as_str());
    !(word.ends_with(".exe") || is_powershells || is_value || is_known)
}

const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh", "ash", "rbash", "fish"];

/// They run the command that their arguments name.
const STARTERS: &[&str] = &[
    "sudo", "doas", "gsudo", "env", "nohup", "time", "nice", "ionice", "setsid", "stdbuf", "exec", "command",
    "builtin", "xargs", "winpty", "busybox", "call", "wsl", "start", "unbuffer", "chronic", "caffeinate", "timeout",
    "gtimeout",
];

/// A command can stand directly behind them.
const KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "do", "while", "until", "return", "try", "catch", "finally", "begin", "process",
    "end", "!", ".", "coproc",
];

// ── Every command ───────────────────────────────────────────────────────────

const MAX_DEPTH: usize = 12;
/// Characters that are read before a line counts as one that cannot be checked.
const MAX_WORK: usize = 1_000_000;

pub(super) struct Commands {
    /// In each way in which a rule could name them.
    pub(super) texts: Vec<String>,
    /// The whole lines, for a rule that names more than one command.
    pub(super) lines: Vec<String>,
    /// `false`: something in the line cannot be read.
    pub(super) is_complete: bool,
}

pub(super) fn every_command(line: &str, shell: Shell) -> Commands {
    let mut reader =
        Reader { texts: Vec::new(), lines: Vec::new(), is_complete: true, work: MAX_WORK, is_from_pipe: false };
    reader.read(line, shell, 0);
    Commands { texts: reader.texts, lines: reader.lines, is_complete: reader.is_complete }
}

struct Reader {
    texts: Vec<String>,
    lines: Vec<String>,
    is_complete: bool,
    work: usize,
    /// It reads what comes through a pipe into a shell. Another pipe in there starts no further reading.
    is_from_pipe: bool,
}

/// One command of a line.
#[derive(Default)]
struct Command {
    words: Vec<String>,
    /// The words and the redirections, without quotes.
    all: Vec<String>,
    as_written: String,
    /// It stands behind the `&` of PowerShell, so its first word is a program, whatever it looks like.
    is_called: bool,
}

/// The words of a line, as they are found.
#[derive(Default)]
struct Found {
    commands: Vec<Command>,
    command: Command,
    word: Option<String>,
    /// The next word is the file of a redirection.
    is_target: bool,
    /// Those files, and the texts of `<<<`.
    targets: Vec<String>,
}

impl Found {
    fn push(&mut self, text: &str) {
        self.word.get_or_insert_default().push_str(text);
    }

    fn push_char(&mut self, c: char) {
        self.word.get_or_insert_default().push(c);
    }

    fn end_word(&mut self) {
        if let Some(word) = self.word.take() {
            self.command.all.push(word.clone());
            if std::mem::take(&mut self.is_target) {
                self.targets.push(word);
            } else {
                self.command.words.push(word);
            }
        }
    }

    fn end_command(&mut self) {
        self.end_word();
        self.is_target = false;
        let command = std::mem::take(&mut self.command);
        if !command.all.is_empty() {
            self.commands.push(command);
        }
    }
}

impl Reader {
    /// Counts `len` characters of work. `false`: it is enough.
    fn works(&mut self, len: usize) -> bool {
        let left = self.work.checked_sub(len + 1);
        self.work = left.unwrap_or_default();
        self.is_complete &= left.is_some();
        left.is_some()
    }

    /// `false`: it is too deep.
    fn goes_deeper(&mut self, depth: usize) -> bool {
        self.is_complete &= depth <= MAX_DEPTH;
        depth <= MAX_DEPTH
    }

    /// `text` is one command, in one of the ways in which a rule could name it.
    fn add(&mut self, text: &str) {
        let text = collapse(text);
        if self.works(text.len()) && self.texts.last() != Some(&text) {
            self.texts.push(text);
        }
    }

    fn read(&mut self, text: &str, shell: Shell, depth: usize) {
        if !self.goes_deeper(depth) || !self.works(text.len()) {
            return;
        }
        self.lines.push(collapse(text));
        let chars: Vec<char> = text.chars().map(|c| usual(c, shell)).collect();
        let Some(found) = self.split(&chars, shell, depth) else {
            // A quote without its end. Then none of them holds anything together.
            let bare: String = chars.iter().map(|&c| if matches!(c, '"' | '\'') { ' ' } else { c }).collect();
            return self.read(&bare, shell, depth + 1);
        };
        let mut input_of = None;
        let mut others = vec![&found.targets];
        for command in &found.commands {
            self.add(&command.as_written);
            if !(shell == Shell::Pwsh && !command.is_called && command.words.first().is_some_and(|first| is_text(first))) {
                self.add(&command.all.join(" "));
            }
            match self.statement(&command.words, command.is_called, shell, depth) {
                Some(shell) => input_of = Some(shell),
                None => others.push(&command.words),
            }
        }
        // `echo git push | sh`, `('git push ' + $b) | iex`. The shell itself is not part of what it reads.
        if let Some(shell) = input_of.filter(|_| !self.is_from_pipe) {
            self.is_from_pipe = true;
            for words in others {
                self.read(&words.join(" "), shell, depth + 1);
                self.read(&without_quotes(&words.join(" ")), shell, depth + 1);
                self.read(&words.get(1..).unwrap_or_default().join(" "), shell, depth + 1);
            }
            self.is_from_pipe = false;
        }
    }

    /// `None`: a quote has no end.
    fn split(&mut self, chars: &[char], shell: Shell, depth: usize) -> Option<Found> {
        let mut found = Found::default();
        // After a bracket without its end no other one is looked for.
        let mut has_ends = true;
        let mut i = 0;
        while let Some(&c) = chars.get(i) {
            let next = chars.get(i + 1).copied();
            let start = i;
            // What of it stands in the command as it is written. `None`: all.
            let mut written = None;
            i += 1;
            match c {
                _ if c == shell.escape() => match next {
                    Some('\r' | '\n') => {
                        i += 1 + usize::from(next == Some('\r') && chars.get(i + 1) == Some(&'\n'));
                        if shell == Shell::Pwsh {
                            found.end_word();
                        }
                    }
                    Some(next) => {
                        found.push_char(next);
                        i += 1;
                    }
                    None => {}
                },
                '\'' if shell != Shell::Cmd => {
                    found.push("");
                    loop {
                        match chars.get(i)? {
                            '\'' if shell == Shell::Pwsh && chars.get(i + 1) == Some(&'\'') => i += 1,
                            '\'' => break,
                            _ => {}
                        }
                        found.push_char(chars[i]);
                        i += 1;
                    }
                    i += 1;
                }
                '"' => {
                    let end = i + end_of_quote(&chars[i..], shell)?;
                    let content = &chars[i..end];
                    if shell != Shell::Cmd {
                        self.look_inside(content, shell, depth);
                    }
                    found.push(&unescaped(content, shell));
                    i = end + 1;
                }
                '`' if shell == Shell::Posix => match chars[i..].iter().position(|&c| c == '`') {
                    Some(len) => {
                        let inner: String = chars[i..i + len].iter().collect();
                        self.read(&inner, shell, depth + 1);
                        let block = block('`', &inner, '`');
                        found.push(&block);
                        written = Some(block);
                        i += len + 1;
                    }
                    None => {
                        found.end_command();
                        written = Some(String::new());
                    }
                },
                '@' if shell == Shell::Pwsh && found.word.is_none() && matches!(next, Some('"' | '\'')) => {
                    let Some((start, end)) = here_string(&chars[i..]) else { continue };
                    let content = &chars[i + start..i + end];
                    if next == Some('"') {
                        self.look_inside(content, shell, depth);
                        found.push(&unescaped(content, shell));
                    } else {
                        found.push(&content.iter().collect::<String>());
                    }
                    i += end + 3;
                }
                '#' if shell != Shell::Cmd && found.word.is_none() => {
                    i += chars[i..].iter().take_while(|c| !matches!(c, '\r' | '\n')).count();
                    written = Some(String::new());
                }
                '<' if shell == Shell::Pwsh && next == Some('#') => {
                    let end = chars[i..].windows(2).position(|pair| pair == ['#', '>']);
                    i = end.map_or(chars.len(), |at| i + at + 2);
                    written = Some(String::new());
                }
                '(' | '{' => match has_ends.then(|| end_of_bracket(&chars[i - 1..], shell)).flatten() {
                    Some(len) => {
                        let inner: String = chars[i..i + len - 1].iter().collect();
                        self.read(&inner, shell, depth + 1);
                        let block = block(c, &inner, chars[i + len - 1]);
                        found.push(&block);
                        written = Some(block);
                        i += len;
                    }
                    None => {
                        has_ends = false;
                        found.end_command();
                        written = Some(String::new());
                    }
                },
                ')' | '}' | ';' | '|' | '&' | '\r' | '\n' => {
                    found.end_command();
                    let is_single = next != Some('&') && (start == 0 || chars[start - 1] != '&');
                    found.command.is_called = shell == Shell::Pwsh && c == '&' && is_single;
                    written = Some(String::new());
                }
                '<' | '>' => {
                    // `2>`, `*>`
                    let is_number = |word: &str| word.chars().all(|c| c.is_ascii_digit() || c == '*');
                    let number = if found.word.as_deref().is_some_and(is_number) { found.word.take() } else { None };
                    found.end_word();
                    i += chars[i..].iter().take_while(|c| matches!(c, '<' | '>' | '&' | '|')).count();
                    found.command.all.push(number.unwrap_or_default() + &chars[start..i].iter().collect::<String>());
                    found.is_target = true;
                }
                _ if c.is_whitespace() => found.end_word(),
                _ => found.push_char(c),
            }
            match written {
                Some(text) => found.command.as_written.push_str(&text),
                None => found.command.as_written.extend(&chars[start..i]),
            }
        }
        found.end_command();
        Some(found)
    }

    /// `"$(git push)"`
    fn look_inside(&mut self, content: &[char], shell: Shell, depth: usize) {
        let mut i = 0;
        while let Some(&c) = content.get(i) {
            i += 1;
            if c == shell.escape() {
                i += 1;
            } else if c == '$' && content.get(i) == Some(&'(') {
                let len = end_of_bracket(&content[i..], shell).unwrap_or(content.len() - i);
                let inner: String = content[i + 1..i + len].iter().collect();
                self.read(&inner, shell, depth + 1);
                i += len + 1;
            } else if c == '`' {
                let len = content[i..].iter().take_while(|&&c| c != '`').count();
                let inner: String = content[i..i + len].iter().collect();
                self.read(&inner, shell, depth + 1);
                i += len + 1;
            }
        }
    }

    /// One command with what can stand before it. The shell that runs what comes through its input, when
    /// this command is one.
    fn statement(&mut self, words: &[String], is_called: bool, shell: Shell, depth: usize) -> Option<Shell> {
        let mut is_called = is_called;
        let mut words = words.to_vec();
        while let Some(first) = words.first().cloned() {
            let second = words.get(1).cloned().unwrap_or_default();
            let is_variable = first.starts_with(['$', '[']);
            let is_before = first.is_empty() || KEYWORDS.contains(&first.to_lowercase().as_str());
            if is_before || is_assignment(&first) {
                is_called |= first == ".";
                words.remove(0);
            } else if shell == Shell::Cmd && first.len() > 1 && first.starts_with('@') {
                words[0].remove(0);
            } else if let Some((_, value)) = first.split_once('=').filter(|_| is_variable) {
                words[0] = value.to_owned();
            } else if let Some((_, value)) = second.split_once('=').filter(|(op, _)| is_variable && op.len() < 3) {
                words.remove(0);
                words[0] = value.to_owned();
            } else if first.starts_with('[') {
                // `[void] …`
                words.remove(0);
            } else {
                break;
            }
        }
        if shell == Shell::Pwsh && !is_called && words.first().is_some_and(|first| is_text(first)) {
            return None;
        }
        self.command(&words, shell, depth)
    }

    /// The first word is a program.
    fn command(&mut self, words: &[String], shell: Shell, depth: usize) -> Option<Shell> {
        let (first, args) = words.split_first()?;
        let size = words.iter().map(|word| word.len() + 1).sum();
        // `@{ cmd = 'git push' }` is a table.
        let is_entry = shell == Shell::Pwsh && args.first().is_some_and(|arg| arg.starts_with('='));
        if is_entry || !self.goes_deeper(depth) || !self.works(size) {
            return None;
        }
        let depth = depth + 1;
        if shell == Shell::Pwsh && words.iter().any(|word| list(word).is_some()) {
            // `& git @('push', 'origin')`
            let words: Vec<String> = words
                .iter()
                .flat_map(|word| match list(word) {
                    Some(items) => items.split([',', ' ']).filter(|item| !item.is_empty()).map(str::to_owned).collect(),
                    None => vec![word.clone()],
                })
                .collect();
            self.command(&words, shell, depth);
        }
        if shell != Shell::Posix && can_be_cmd_file(first) {
            for arg in args {
                for rest in arg.split(['&', '|', '<', '>', '^', '%', '\n']).skip(1) {
                    self.read(rest, Shell::Cmd, depth);
                }
            }
        }
        let name = program(first);
        let starts = after_options(args, &name);
        for start in std::iter::once(0).chain(starts.iter().copied().filter(|&start| start > 0)) {
            if !self.works(size) {
                return None;
            }
            self.add(&format!("{name} {}", args[start..].join(" ")));
        }
        match name.as_str() {
            "cmd" => {
                let mut options = args.iter().take_while(|arg| arg.starts_with('/')).enumerate();
                let body = options.find_map(|(at, arg)| {
                    let lower = arg.to_ascii_lowercase();
                    let end = ["/c", "/k", "/r"].iter().find_map(|option| lower.find(option))? + 2;
                    Some(format!("{} {}", &arg[end..], as_line(&args[at + 1..])))
                });
                let Some(body) = body else { return Some(Shell::Cmd) };
                self.read(body.trim(), Shell::Cmd, depth);
                None
            }
            "powershell" | "pwsh" => self.powershell(args, depth),
            "iex" | "invoke-expression" | "eval" => {
                let skipped = usize::from(args.first().is_some_and(|arg| arg.starts_with('-')));
                let body = args[skipped..].join(" ");
                self.read(&body, shell, depth);
                self.read(&without_quotes(&body), shell, depth);
                body.is_empty().then_some(shell)
            }
            "find" => {
                let is_exec = |arg: &str| ["-exec", "-execdir", "-ok", "-okdir"].contains(&arg);
                for (at, _) in args.iter().enumerate().filter(|(_, arg)| is_exec(arg)) {
                    self.command(&args[at + 1..], shell, depth);
                }
                None
            }
            "start-process" | "saps" => {
                self.start_process(args, shell, depth);
                None
            }
            _ if SHELLS.contains(&name.as_str()) => {
                let is_command = |arg: &String| arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c');
                let Some(at) = args.iter().position(is_command) else {
                    for &start in &starts {
                        self.command(&args[start..], Shell::Posix, depth);
                    }
                    let reads_input = starts.is_empty() || args.iter().any(|arg| arg == "-s");
                    return reads_input.then_some(Shell::Posix);
                };
                if let Some(body) = args[at + 1..].iter().find(|arg| !arg.starts_with('-')) {
                    self.read(body, Shell::Posix, depth);
                }
                None
            }
            _ if STARTERS.contains(&name.as_str()) => {
                if name == "start" {
                    self.start_process(args, shell, depth);
                }
                // `timeout 60 …`, `start "a title" …`
                let has_first = ["timeout", "gtimeout", "start"].contains(&name.as_str());
                let mut input = None;
                for start in starts {
                    input = self.statement(&args[start..], true, shell, depth).or(input);
                    if name == "env" {
                        // `env -S "git push"`
                        self.read(&args[start], shell, depth);
                    }
                    if has_first {
                        input = self.statement(&args[start + 1..], true, shell, depth).or(input);
                    }
                }
                input
            }
            _ => None,
        }
    }

    fn powershell(&mut self, args: &[String], depth: usize) -> Option<Shell> {
        const WITH_VALUE: &[&str] = &[
            "executionpolicy", "windowstyle", "workingdirectory", "version", "inputformat", "outputformat",
            "psconsolefile", "configurationname", "configurationfile", "settingsfile", "custompipename",
        ];
        let mut at = 0;
        while let Some(arg) = args.get(at) {
            // What is no option is the script or the command, and what follows belongs to it.
            let option = arg.strip_prefix(['-', '/']).filter(|option| option.chars().all(char::is_alphabetic));
            let Some(option) = option.map(str::to_lowercase).filter(|_| arg != "-") else { break };
            let is = |name: &str| !option.is_empty() && name.starts_with(&option);
            at += 1;
            if is("command") || option == "cwa" || option == "commandwithargs" {
                let body = as_line(&args[at..]);
                if body == "-" {
                    return Some(Shell::Pwsh);
                }
                self.read(&body, Shell::Pwsh, depth);
                return None;
            }
            if is("encodedcommand") || option == "ec" {
                match args.get(at).and_then(|text| decoded(text)) {
                    Some(body) => self.read(&body, Shell::Pwsh, depth),
                    None => self.is_complete = false,
                }
                return None;
            }
            if is("file") {
                return self.command(&args[at..], Shell::Pwsh, depth);
            }
            at += usize::from(WITH_VALUE.iter().any(|name| is(name)) || ["ep", "wd", "if", "of"].contains(&option.as_str()));
        }
        let rest = args.get(at..).unwrap_or_default();
        if rest.is_empty() || rest == ["-"] {
            return Some(Shell::Pwsh);
        }
        // `pwsh` takes it for a script, and `powershell` for a command.
        self.command(rest, Shell::Pwsh, depth);
        self.read(&as_line(rest), Shell::Pwsh, depth);
        None
    }

    /// `Start-Process -FilePath git -ArgumentList 'push', 'origin'`
    fn start_process(&mut self, args: &[String], shell: Shell, depth: usize) {
        const WITH_VALUE: &[&str] = &["workingdirectory", "windowstyle", "verb", "credential", "environment"];
        let (mut file, mut rest) = (None, Vec::new());
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let option = arg.strip_prefix('-').map(str::to_lowercase).filter(|option| !option.is_empty());
            let is = |name: &str| option.as_ref().is_some_and(|option| name.starts_with(option.as_str()));
            if is("filepath") {
                file = args.next();
            } else if is("argumentlist") || is("args") || (option.is_none() && file.is_some()) {
                let mut item = if option.is_some() { args.next() } else { Some(arg) };
                while let Some(words) = item {
                    let words = &list(words).unwrap_or_else(|| words.clone());
                    rest.extend(words.split([',', ' ']).filter(|word| !word.is_empty()).map(str::to_owned));
                    item = if words.ends_with(',') { args.next() } else { None };
                }
            } else if option.is_none() {
                file = Some(arg);
            } else if WITH_VALUE.iter().any(|name| is(name)) || arg.to_lowercase().starts_with("-redirect") {
                args.next();
            }
        }
        if let Some(file) = file {
            let file = list(file).unwrap_or_else(|| file.clone());
            let words: Vec<String> = std::iter::once(file).chain(rest).collect();
            self.command(&words, shell, depth);
        }
    }
}

/// A block as a word of the command around it. With several commands in it, it stands for itself.
fn block(open: char, inner: &str, close: char) -> String {
    format!("{open}{}{close}", if has_separator(inner) { "…" } else { inner })
}

/// PowerShell takes typographic quotes and dashes for the usual ones.
fn usual(c: char, shell: Shell) -> char {
    match c {
        _ if shell != Shell::Pwsh => c,
        '“' | '”' | '„' => '"',
        '‘' | '’' | '‚' | '‛' => '\'',
        '–' | '—' | '―' => '-',
        _ => c,
    }
}

/// A string with spaces that begins a command of PowerShell is a text: `'git push ' + $b`. The path of a program
/// is not.
fn is_text(word: &str) -> bool {
    word.contains(char::is_whitespace) && {
        let name = program(word);
        let is_program = [".exe", ".cmd", ".bat", ".com", ".ps1", ".sh"].iter().any(|end| word.to_lowercase().ends_with(end));
        !word.contains(['/', '\\']) || (name.contains(char::is_whitespace) && !is_program)
    }
}

/// The items of `@('push', 'origin')` or `("push")`, with the commas and without the quotes.
fn list(word: &str) -> Option<String> {
    let items = word.strip_prefix('@').unwrap_or(word).strip_prefix('(')?.strip_suffix(')')?;
    (!items.contains(['(', ')', '$', ';', '|'])).then(|| items.replace(['"', '\''], ""))
}

fn without_quotes(text: &str) -> String {
    text.replace(['"', '\'', '(', ')'], " ")
}

/// They take a whole command line as an argument.
fn takes_line(name: &str) -> bool {
    SHELLS.contains(&name) || ["cmd", "powershell", "pwsh", "iex", "invoke-expression", "eval"].contains(&name)
}

/// `A=1 git push`
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Where the content of `'⏎…⏎'@` starts and ends, for the text behind the first `@`.
fn here_string(chars: &[char]) -> Option<(usize, usize)> {
    let quote = *chars.first()?;
    let line_end = chars.iter().position(|&c| c == '\n')?;
    if !chars[1..line_end].iter().all(|c| c.is_whitespace()) {
        return None;
    }
    let end = line_end + chars[line_end..].windows(3).position(|end| end == ['\n', quote, '@'])?;
    Some(((line_end + 1).min(end), end))
}

/// Where the closing `"` stands, for the text behind the opening one.
fn end_of_quote(chars: &[char], shell: Shell) -> Option<usize> {
    let mut i = 0;
    loop {
        match *chars.get(i)? {
            '"' if shell == Shell::Pwsh && chars.get(i + 1) == Some(&'"') => i += 1,
            '"' => return Some(i),
            c if c == shell.escape() && shell != Shell::Cmd => i += 1,
            '$' if shell != Shell::Cmd && chars.get(i + 1) == Some(&'(') => {
                i += 1 + end_of_bracket(&chars[i + 1..], shell)?;
            }
            _ => {}
        }
        i += 1;
    }
}

/// Where the bracket ends that `chars` begins with.
fn end_of_bracket(chars: &[char], shell: Shell) -> Option<usize> {
    let mut open = 0_usize;
    let mut i = 0;
    loop {
        match *chars.get(i)? {
            '(' | '{' => open += 1,
            ')' | '}' if open == 1 => return Some(i),
            ')' | '}' => open -= 1,
            c if c == shell.escape() => i += 1,
            quote @ ('"' | '\'') if quote == '"' || shell != Shell::Cmd => {
                i += 1 + chars.get(i + 1..)?.iter().position(|&c| c == quote)?;
            }
            _ => {}
        }
        i += 1;
    }
}

fn unescaped(content: &[char], shell: Shell) -> String {
    let mut text = String::new();
    let mut chars = content.iter().copied().peekable();
    while let Some(c) = chars.next() {
        let next = chars.peek().copied();
        let is_escape = match shell {
            Shell::Pwsh => c == '`' || (c == '"' && next == Some('"')),
            Shell::Posix => c == '\\' && matches!(next, Some('$' | '`' | '"' | '\\' | '\n')),
            Shell::Cmd => false,
        };
        text.extend(match next.filter(|_| is_escape) {
            Some(_) => chars.next().map(|next| match next {
                'n' if c == '`' => '\n',
                'r' if c == '`' => '\r',
                't' if c == '`' => '\t',
                _ => next,
            }),
            None => Some(c),
        });
    }
    text
}

/// The arguments as one line again. A single one is a line already.
fn as_line(args: &[String]) -> String {
    let quoted = |arg: &String| match arg.contains([' ', '\t']) && !arg.contains(['"', '(', '{']) {
        true => format!("\"{arg}\""),
        false => arg.clone(),
    };
    match args {
        [line] => line.clone(),
        _ => args.iter().map(quoted).collect::<Vec<_>>().join(" "),
    }
}

/// Where the arguments begin that are no options. An option can have a value, so the word behind it
/// counts as both. Of git it is known.
fn after_options(args: &[String], name: &str) -> Vec<usize> {
    const GITS_WITH_VALUE: &[&str] =
        &["-C", "-c", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env", "--attr-source"];
    let is_option = |arg: &String| arg.starts_with('-') || (name == "start" && arg.starts_with('/'));
    let mut is_reached = vec![false; args.len() + 2];
    is_reached[0] = true;
    let mut starts = Vec::new();
    for (at, arg) in args.iter().enumerate() {
        if !is_reached[at] {
            continue;
        }
        if !is_option(arg) {
            starts.push(at);
            continue;
        }
        let has_value = GITS_WITH_VALUE.contains(&arg.as_str());
        is_reached[at + 1] |= name != "git" || !has_value;
        is_reached[at + 2] |= name != "git" || has_value;
    }
    starts
}

/// The text of `-EncodedCommand`.
fn decoded(text: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(text.trim()).ok()?;
    let units = bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
    String::from_utf16(&units.collect::<Vec<_>>()).ok()
}

// ── Plain commands ──────────────────────────────────────────────────────────

/// The commands of a line that has nothing but commands with fixed words. `None`: it has more, so nobody
/// can say here what runs.
pub(super) fn plain_commands(line: &str, shell: Shell) -> Option<Vec<String>> {
    let is_windows = shell == Shell::Pwsh;
    let chars: Vec<char> = line.replace("\r\n", "\n").chars().collect();
    let is_strange = |c: char| {
        let is_space = c.is_whitespace() || c.is_control();
        (is_space && !matches!(c, ' ' | '\n' | '\t')) || usual(c, shell) != c
    };
    if shell == Shell::Cmd || chars.iter().any(|&c| is_strange(c)) {
        return None;
    }
    let mut found = Found::default();
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        let next = chars.get(i + 1).copied();
        i += 1;
        match c {
            '$' | '`' | '(' | ')' | '{' | '}' | '<' => return None,
            '\\' if !is_windows => return None,
            '#' if found.word.is_none() => return None,
            '@' if is_windows && found.word.is_none() => return None,
            '\'' | '"' => {
                let end = i + chars[i..].iter().position(|&end| end == c)?;
                let content: String = chars[i..end].iter().collect();
                let is_open = c == '"' && (content.contains(['$', '`']) || (!is_windows && content.contains('\\')));
                // PowerShell hands a quote in an argument, and a `\` before its end, to a program in
                // another way than they are written.
                let is_doubtful = is_windows
                    && (content.contains('"') || content.ends_with('\\') || chars.get(end + 1) == Some(&c));
                if is_open || is_doubtful {
                    return None;
                }
                found.push(&content);
                i = end + 1;
            }
            '&' if next == Some('&') => {
                found.end_command();
                i += 1;
            }
            '&' if is_windows => return None,
            ';' | '|' | '&' | '\n' => found.end_command(),
            '>' => {
                if found.word.take().is_some_and(|word| !word.chars().all(|c| c.is_ascii_digit())) {
                    return None;
                }
                i += chars[i..].iter().take_while(|&&c| c == ' ').count();
                let target = chars[i..].iter().take_while(|c| !matches!(c, ' ' | '\t' | '\n' | ';' | '|'));
                let target: String = target.collect();
                let nowhere = if is_windows { "$null" } else { "/dev/null" };
                if !["&1", "&2", nowhere].contains(&target.to_lowercase().as_str()) {
                    return None;
                }
                i += target.chars().count();
            }
            ' ' | '\t' => found.end_word(),
            _ => found.push_char(c),
        }
    }
    found.end_command();
    if found.commands.is_empty() || !found.commands.iter().all(|command| is_plain(&command.words, is_windows)) {
        return None;
    }
    Some(found.commands.iter().map(|command| collapse(&command.words.join(" "))).collect())
}

/// Whether the command is its words and nothing more. A shell could run a second one.
fn is_plain(words: &[String], is_windows: bool) -> bool {
    let Some((first, args)) = words.split_first() else { return false };
    if first.contains(char::is_whitespace) || (is_windows && args.iter().any(|arg| arg == "--%")) {
        return false;
    }
    let name = program(first);
    let name = name.as_str();
    let is_powershell = ["powershell", "pwsh"].contains(&name);
    let runs_text = takes_line(name) || ["start-process", "saps"].contains(&name) || STARTERS.contains(&name);
    // Nobody can see in a name whether Windows runs a `.cmd` file, so there it counts for each program.
    let is_for_cmd = |word: &String| word.contains(['&', '|', '<', '>', '^', '%', '(', ')', '\n']);
    if is_windows && words.iter().any(is_for_cmd) {
        return false;
    }
    let has_more = |arg: &String| arg.contains([';', '&', '|', '<', '>', '$', '(', '{', '`', '^', '%', '\n']);
    let is_encoded = |arg: &String| {
        let option = arg.strip_prefix(['-', '/']).map(str::to_lowercase).unwrap_or_default();
        !option.is_empty() && ("encodedcommand".starts_with(&option) || option == "ec")
    };
    !(runs_text && args.iter().any(has_more)) && !(is_powershell && args.iter().any(is_encoded))
}
