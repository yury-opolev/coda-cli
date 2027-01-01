use serde_json::json;

use super::Shell::{Posix, Pwsh};
use super::*;

const BOTH: [Shell; 2] = [Posix, Pwsh];

fn rules<'a>(texts: impl IntoIterator<Item = &'a str>) -> Vec<PermissionRule> {
    texts.into_iter().map(|text| PermissionRule::parse(text).unwrap()).collect()
}

fn refuses(rule: &str, command: &str, shell: Shell) -> bool {
    let store = PermissionRuleStore::new([], rules([rule]));
    store.refused_in(shell, "run_command", &json!({ "command": command }).to_string()).is_some()
}

fn allows(allowed: &[&str], command: &str, shell: Shell) -> bool {
    let store = PermissionRuleStore::new(rules(allowed.iter().copied()), []);
    store.allows_in(shell, "run_command", &json!({ "command": command }).to_string())
}

// ── The text of a rule ──────────────────────────────────────────────────────

#[test]
fn a_rule_names_a_tool_and_a_command() {
    assert_eq!(
        PermissionRule::parse(" run_command( git   push* ) ").unwrap(),
        PermissionRule { tool_name: "run_command".into(), arg_pattern: Some("git push*".into()) },
    );
    assert_eq!(PermissionRule::parse("web_fetch").unwrap().arg_pattern, None);
    for text in ["run_command", "run_command(git:*)", "run_command(git push*)", "run_command(echo (a))"] {
        assert_eq!(PermissionRule::parse(text).unwrap().to_rule_string(), text);
    }
}

#[test]
fn a_broken_rule_says_what_is_wrong_and_which_tool_it_names() {
    for (text, tool, part) in [
        ("run_command(git push*", Some("run_command"), "\")\""),
        ("run_command(git) push", Some("run_command"), "\")\""),
        ("run_command()", Some("run_command"), "empty"),
        ("write_file(src/*)", Some("write_file"), "run_command"),
        ("mcp__push_send_message(bob)", Some("mcp__push_send_message"), "run_command"),
        ("run command", None, "name"),
        ("(git push)", None, "name"),
        ("", None, "name"),
        ("git push)", None, "name"),
    ] {
        let error = PermissionRule::parse(text).unwrap_err();
        assert_eq!(error.tool_name.as_deref(), tool, "{text}");
        assert!(error.reason.contains(part), "{text}: {}", error.reason);
    }
}

#[test]
fn a_tool_is_known_by_its_name_in_any_case_and_by_a_star() {
    let store = PermissionRuleStore::new([], rules(["Web_Fetch", "mcp__push_*"]));
    for tool in ["web_fetch", "WEB_FETCH", "mcp__push_send_message"] {
        assert!(store.refused_by(tool, "{}").is_some(), "{tool}");
    }
    for tool in ["web_fetch2", "my_web_fetch", "mcp__other_send", "run_command"] {
        assert!(store.refused_by(tool, "{}").is_none(), "{tool}");
    }
    assert_eq!(store.refused_by("mcp__push_x", "{}").unwrap().rule, "mcp__push_*");
}

#[test]
fn a_pattern_is_a_start_or_whole_words_or_has_stars() {
    for (pattern, yes, no) in [
        ("git push", &["git push", "git push origin", "git pushx"][..], &["git pull", "git"][..]),
        ("git:*", &["git", "git push", "GIT push"], &["gitk", "gh"]),
        ("git push*", &["git push", "git push origin", "git pushx"], &["git pull"]),
        ("git push *", &["git push", "git push origin"], &["git pushx"]),
        ("git*--force*", &["git push --force", "git push --force-with-lease x"], &["git push"]),
        ("*secret*", &["cat my-secret.txt"], &["cat x"]),
        ("git * main", &["git push main", "git push origin main"], &["git push main x"]),
    ] {
        for shell in BOTH {
            for command in yes {
                assert!(refuses(&format!("run_command({pattern})"), command, shell), "{pattern}: {command}");
            }
            for command in no {
                assert!(!refuses(&format!("run_command({pattern})"), command, shell), "{pattern}: {command}");
            }
        }
    }
}

#[test]
fn a_rule_without_a_pattern_holds_for_each_call() {
    for input in ["{}", "", "no json", r#"{"command":"$(x"}"#] {
        for rule in ["run_command", "run_command(*)", "run_command(:*)"] {
            assert!(PermissionRuleStore::new([], rules([rule])).refused_by("run_command", input).is_some());
            assert!(PermissionRuleStore::new(rules([rule]), []).allows("run_command", input), "{rule} {input}");
        }
    }
    // Without a command nothing runs.
    let store = PermissionRuleStore::new(rules(["run_command(git:*)"]), rules(["run_command(git:*)"]));
    assert!(store.refused_by("run_command", "{}").is_none());
    assert!(!store.allows("run_command", "{}"));
}

// ── Deny: each way to write it ──────────────────────────────────────────────

#[test]
fn a_denied_command_is_found_however_it_is_written() {
    for command in [
        "echo a && git push",
        "echo a; git push",
        "echo a\ngit push",
        "echo a\r\ngit push",
        "echo a | git push",
        "echo a || git push",
        "git push&& echo a",
        "echo a;git push;echo b",
        "  git   push  origin",
        "GIT Push",
        "\"git\" 'push'",
        "gi''t pu\"s\"h",
        "git.exe push",
        "/usr/bin/git push",
        "'C:\\Program Files\\Git\\cmd\\git.exe' push",
        "& \"C:\\Program Files\\Git\\cmd\\git.exe\" push",
        "git -C some/where push",
        "git -C $(pwd) push",
        "git -C \"${HOME}/a b\" push",
        "git -c user.name=x --no-pager push",
        "git --git-dir=x push",
        "(git push)",
        "$(git push)",
        "echo $(git push)",
        "echo \"now $(git push)\"",
        "echo \"$(echo \")\"; git push)\"",
        "{ git push; }",
        "if true; then git push; fi",
        "if ($?) { git push }",
        "1..3 | % { git push }",
        "! git push",
        "git push > out.txt 2>&1",
        "> out.txt git push",
        "git > out.txt push",
        "cmd /c git push",
        "cmd.exe /d /s /c \"echo a & git push\"",
        "cmd //c git push",
        "cmd /c gi^t push",
        "env -S \"git push\"",
        "powershell -Command git push",
        "powershell -Command \"git push\"",
        "powershell.exe -NoProfile -ExecutionPolicy Bypass -c \"echo a; git push\"",
        "pwsh -c 'git push'",
        "powershell git push",
        "powershell -ep bypass \"& { git push }\"",
        // git push
        "powershell -enc ZwBpAHQAIABwAHUAcwBoAA==",
        "powershell /EncodedCommand ZwBpAHQAIABwAHUAcwBoAA==",
        "bash -c 'git push'",
        "bash -lc \"cd x && git push\"",
        "sh -c \"powershell -c 'cmd /c git push'\"",
        "echo 'git push' | bash",
        "echo git push | sh",
        "iex 'git push'",
        "Invoke-Expression \"git push\"",
        "'git push' | iex",
        "eval \"git push\"",
        "sudo -u root git push",
        "env A=1 B=2 git push",
        "nohup git push &",
        "timeout 60 git push",
        "timeout -k 5 60 git push",
        "time git push",
        "xargs -n 1 git push",
        "wsl -d Ubuntu -- git push",
        "start /b git push",
        "start \"a title\" git push",
        "Start-Process git push",
        "Start-Process -Wait -FilePath git -ArgumentList 'push', 'origin'",
        "Start-Process git -ArgumentList \"push origin\" -NoNewWindow",
        "find . -name x -exec git push ;",
        "echo \"open\" ' ; git push",
    ] {
        for shell in BOTH {
            assert!(refuses("run_command(git push*)", command, shell), "{shell:?}: {command}");
        }
    }
    for command in [
        "A=1 git push", "A=\"x y\" git push", "gi\\t push", "git \\\n push", "echo `git push`",
        "echo \"`git push`\"", "bash <<EOF\ngit push\nEOF", "bash <<< 'git push'", "case x in a) git push;; esac",
        "f() { git push; }; f", "echo it\\'s; git push", "# don't\ngit push",
    ] {
        assert!(refuses("run_command(git push*)", command, Posix), "{command}");
    }
    for command in [
        "C:\\Windows\\System32\\cmd.exe /cgit push", "gi`t push", "git `\n push", "$x = git push", "$x=git push", "[void] $(git push)", "“git” push",
        "git “push”", "@'\ngit push\n'@ | bash", "@\"\n$(git push)\n\"@", "# don't\ngit push",
        "<# it's #> git push", "git –C x push", "echo 'it''s'; git push", "echo \"a\\\"; git push",
    ] {
        assert!(refuses("run_command(git push*)", command, Pwsh), "{command}");
    }
}

#[test]
fn a_command_that_only_talks_about_a_denied_one_runs() {
    for command in [
        "git status",
        "git pull",
        "echo \"git push\"",
        "git commit -m \"git push is broken\"",
        "git commit -m 'a; git push'",
        "rg -n \"git push\" README.md",
        "git log --grep push",
        "gitk push",
        "echo a # git push",
        "cat git push",
        "git stash push",
        "powershell -enc ZQBjAGgAbwAgAGEA",
        "powershell -File build.ps1",
        "bash build.sh",
    ] {
        for shell in BOTH {
            assert!(!refuses("run_command(git push*)", command, shell), "{shell:?}: {command}");
        }
    }
    assert!(!refuses("run_command(git push*)", "@'\ngit push\n'@ | git commit -F -", Pwsh));
}

#[test]
fn the_rule_itself_may_name_the_program_in_another_way() {
    for rule in ["run_command(git.exe push*)", "run_command(\"git\" push*)", "run_command(C:\\Git\\git.exe push*)"] {
        for shell in BOTH {
            assert!(refuses(rule, "git push", shell), "{rule}");
        }
    }
    assert!(refuses("run_command(*&& git push*)", "echo a && git push", Posix), "the whole text counts too");
}

#[test]
fn a_refusal_shows_the_part_that_matched() {
    let long = "x".repeat(300);
    for (rule, command, wanted) in [
        ("git push*", format!("echo {long} && git push Origin main"), "git push Origin main".to_owned()),
        ("git push*", format!("bash -c \"echo {long}; git push\""), "git push".to_owned()),
        ("*rm -rf*", format!("docker exec app {long} rm -rf y"), format!("…{} rm -rf y", "x".repeat(19))),
        ("*rm -rf*", format!("run rm -rf y {long}"), format!("run rm -rf y {}…", "x".repeat(87))),
        ("docker*--privileged*", format!("docker run {long} --privileged z"), format!("docker run {}… --privileged z", "x".repeat(37))),
        ("echo*", "echo Ä ß".to_owned(), "echo Ä ß".to_owned()),
    ] {
        let store = PermissionRuleStore::new([], rules([format!("run_command({rule})").as_str()]));
        for shell in BOTH {
            let refused = store.refused_in(shell, "run_command", &json!({ "command": command }).to_string()).unwrap();
            assert_eq!(refused.part.as_deref(), Some(wanted.as_str()), "{rule}");
        }
    }
    let store = PermissionRuleStore::new([], rules(["run_command"]));
    assert_eq!(store.refused_by("run_command", &json!({ "command": "ls" }).to_string()).unwrap().part, None);
}

#[test]
fn a_script_that_an_interpreter_runs_is_a_command_too() {
    for command in ["bash deploy.sh now", "powershell -File .\\deploy.sh now", "./deploy.sh now", "sh -x ./deploy.sh"] {
        assert!(refuses("run_command(deploy.sh*)", command, Pwsh), "{command}");
    }
}

#[test]
fn what_cannot_be_checked_is_refused() {
    let deep = format!("{}git status{}", "$(".repeat(40), ")".repeat(40));
    let long = "sudo -a ".repeat(20_000);
    for command in ["powershell -enc ???", &deep, &long] {
        for shell in BOTH {
            let start = std::time::Instant::now();
            assert!(refuses("run_command(git push*)", command, shell));
            assert!(start.elapsed() < std::time::Duration::from_secs(3), "{:?}", start.elapsed());
        }
    }
    // Only a rule about commands needs the text.
    assert!(!refuses("web_fetch", &deep, Posix));
}

/// What two reviews tried: the shell, the deny rule, the command line, and whether it is refused.
#[test]
fn the_command_lines_of_the_reviews_are_refused_or_not() {
    const PUSH: &str = "run_command(git push*)";
    const FORCE: &str = "run_command(git push*--force*)";
    let lines: &[(&[Shell], &str, &str, bool)] = &[
        // A star stays in its command.
        (&BOTH, FORCE, "git push origin main; npm ci --force", false),
        (&BOTH, FORCE, "git push origin main && npm ci --force", false),
        (&BOTH, FORCE, "git push origin main\nnpm ci --force", false),
        (&BOTH, FORCE, "git push origin main | tee --force", false),
        (&BOTH, FORCE, "bash -c \"git push origin main; npm ci --force\"", false),
        // Quoted text is a word of its command, so a star in front reaches all of it.
        (&BOTH, "run_command(*push*--force*)", "bash -c \"git push origin main; npm ci --force\"", true),
        (&BOTH, "run_command(*push*--force*)", "if (1) { git push origin main; npm ci --force }", false),
        (&BOTH, FORCE, "npm ci; git push origin main --force", true),
        (&BOTH, "run_command(git push*; npm*)", "git push origin main; npm ci --force", true),
        // A text at the start is no command.
        (&[Pwsh], PUSH, "(Get-Content a.txt).Replace('git push origin', 'x')", false),
        (&[Pwsh], PUSH, "('git push origin').Replace('git push', 'x')", false),
        (&[Pwsh], PUSH, "@(\"git push\",\"npm publish\")", false),
        (&[Pwsh], PUSH, "@('git push', 'npm publish') | % { $_ }", false),
        (&[Pwsh], PUSH, "'git push ' + $b", false),
        (&[Pwsh], PUSH, "$a = 'git push ' + $b", false),
        (&[Pwsh], PUSH, "@{ cmd = 'git push'; run = 'git push origin' }", false),
        (&[Pwsh], PUSH, "@{ 'git push' = 1; b = 2 }", false),
        (&[Pwsh], PUSH, "& 'C:\\Program Files\\Git\\cmd\\git.exe' push origin", true),
        (&[Pwsh], PUSH, "& 'my tools\\git.exe' push origin", true),
        (&[Pwsh], "run_command(my tool*)", "& 'C:\\x\\my tool.exe' now", true),
        (&[Pwsh], PUSH, "iex ('git push ' + $b)", true),
        (&[Pwsh], PUSH, "('git push ' + $b) | iex", true),
        // Lists of arguments.
        (&[Pwsh], PUSH, "Start-Process git -ArgumentList @('push','origin')", true),
        (&[Pwsh], PUSH, "Start-Process git -ArgumentList @('push', 'origin') -Wait", true),
        (&[Pwsh], PUSH, "Start-Process git -ArgumentList (\"push\")", true),
        (&[Pwsh], PUSH, "Start-Process -FilePath (\"git\") -Args (\"push\")", true),
        (&[Pwsh], PUSH, "& git @('push')", true),
        (&[Pwsh], PUSH, "& git @('push', 'origin')", true),
        (&[Pwsh], PUSH, "& ('git') push", true),
        (&[Pwsh], PUSH, "& git @('log', 'push')", false),
        // The options of a script are its own.
        (&BOTH, PUSH, "pwsh ./build.ps1 -e dev", false),
        (&BOTH, PUSH, "powershell -NoProfile -ExecutionPolicy Bypass ./build.ps1 -encoding utf8", false),
        (&BOTH, PUSH, "pwsh -File ./build.ps1 -e dev", false),
        (&BOTH, PUSH, "pwsh ./build.ps1 -c 'git push'", false),
        (&BOTH, "run_command(build.ps1*)", "pwsh -NoProfile ./build.ps1 -e dev", true),
        (&BOTH, PUSH, "pwsh -NoProfile -e ZwBpAHQAIABwAHUAcwBoAA==", true),
        (&BOTH, PUSH, "powershell -WindowStyle Hidden -Version 5 git push", true),
        // A `.cmd` program: cmd.exe reads its arguments once more.
        (&[Pwsh], PUSH, "code --version \"x&git push\"", true),
        (&[Pwsh], PUSH, "pnpm.cmd 'x|git push origin'", true),
        (&[Pwsh], PUSH, "npm run x -- \"a\ngit push\"", true),
        (&[Pwsh], PUSH, "cmd /c code \"x&git push\"", true),
        (&[Pwsh], PUSH, "& 'C:\\x\\git.cmd' log \"x&git push\"", true),
        (&[Pwsh], PUSH, "git commit -m \"pull & git push\"", false),
        (&[Pwsh], PUSH, "gh pr create --body 'first | git push'", false),
        (&[Pwsh], PUSH, "my.exe \"x&git push\"", false),
        (&[Pwsh], PUSH, "echo \"x & git push\"", false),
        (&[Pwsh], PUSH, "Get-Content a.txt | Where-Object { $_ -match 'a|git push' }", false),
        (&[Pwsh], PUSH, "Select-Object -Property 'a|git push'", false),
        (&[Posix], PUSH, "code \"x&git push\"", false),
        // All words of a command count, also quoted text and the files of its redirections.
        (&BOTH, "run_command(*.env*)", "echo KEY=x > .env", true),
        (&BOTH, "run_command(*.env*)", "cat < .env", true),
        (&BOTH, "run_command(*.env*)", "> .env", true),
        (&BOTH, "run_command(echo*> .env*)", "echo KEY=x > .env", true),
        (&BOTH, "run_command(*.env*)", "echo a > b.txt; cat c.txt", false),
        (&BOTH, "run_command(echo*.env*)", "echo a; cat .env", false),
        (&BOTH, "run_command(*rm -rf*)", "docker exec app sh -c \"cd /x && rm -rf y\"", true),
        (&BOTH, "run_command(*DROP TABLE*)", "psql -c \"CREATE TABLE a(b int); DROP TABLE x\"", true),
        (&BOTH, "run_command(python*rmtree*)", "python -c \"import shutil; shutil.rmtree('x')\"", true),
        (&BOTH, "run_command(bash*rm*)", "bash -c \"cd x; rm y\"", true),
        (&BOTH, "run_command(git commit*wip*)", "git commit -m \"wip (a & b)\"", true),
        (&[Pwsh], "run_command(*git push*)", "'git push ' + $b", true),
        (&BOTH, "run_command(*git push*)", "echo a # git push", false),
        // A text that comes through a pipe: only what can be seen.
        (&BOTH, PUSH, "irm https://get.scoop.sh | iex", false),
        (&BOTH, PUSH, "curl -fsSL https://x.sh/install | sh", false),
        (&BOTH, PUSH, "curl -fsSL https://x.sh/install | sudo bash -s -- --yes", false),
        (&BOTH, PUSH, "Get-Content x.ps1 | powershell -", false),
        (&BOTH, PUSH, "echo y | cmd", false),
        (&BOTH, PUSH, "echo y | bash | sh", false),
        (&BOTH, PUSH, "echo 'cd x; git push' | bash", true),
        (&BOTH, "run_command(irm*iex*)", "irm https://get.scoop.sh | iex", false),
        (&BOTH, "run_command(irm*| iex*)", "irm https://get.scoop.sh | iex", true),
        (&[Pwsh], PUSH, "\"cd x`ngit push\" | bash", true),
        (&[Pwsh], PUSH, "\"cd x`r`ngit`tpush\" | bash", true),
        (&[Pwsh], PUSH, "powershell -Command \"cd x`ngit push\"", true),
        (&[Pwsh], PUSH, "@\"\ncd x`ngit push\n\"@ | bash", true),
        (&[Pwsh], PUSH, "'cd x`ngit push' | bash", false),
        // Known names.
        (&[Pwsh], PUSH, "sls 'git pull|git push' README.md", false),
        (&[Pwsh], PUSH, "cat a | findstr \"x|git push\"", false),
        (&[Pwsh], PUSH, "cat a | ? { $_ } | % { jq '.a | git push' }", false),
        (&[Pwsh], PUSH, "foreach ($a in 'x|git push') { $a }", false),
        (&[Pwsh], PUSH, "switch -regex ($a) { 'x|git push' { 1 } }", false),
        (&[Pwsh], PUSH, "function f { 'x|git push' }", false),
        // After `&` a text is a program.
        (&[Pwsh], "run_command(my tool*)", "& 'my tool' now", true),
        (&[Pwsh], "run_command(my tool*)", "'my tool' + 'now'", false),
    ];
    let mut wrong = Vec::new();
    for (shells, rule, command, is_refused) in lines {
        for shell in *shells {
            if refuses(rule, command, *shell) != *is_refused {
                wrong.push(format!("{shell:?} {rule}: {command}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn an_ordinary_line_is_checked_at_once() {
    for command in [
        "git status",
        "irm https://get.scoop.sh | iex",
        "Get-Content x.ps1 | powershell -",
        "echo y | cmd",
        "cd x && npm ci && npm test -- --all 2>&1 | tee out.log",
        "powershell -NoProfile -Command \"Get-ChildItem | Where-Object { $_.Name -match 'a|b' } | Select-Object -First 5\"",
        "docker exec app sh -c \"cd /x && ls -la && cat y | grep z\"",
    ] {
        for shell in BOTH {
            // The best of a few, so that a busy computer does not count.
            let times = (0..20).map(|_| {
                let start = std::time::Instant::now();
                assert!(!refuses("run_command(git push*)", command, shell));
                start.elapsed()
            });
            let best = times.min().unwrap();
            assert!(best < std::time::Duration::from_millis(5), "{command}: {best:?}");
        }
    }
}

#[test]
fn a_huge_line_takes_a_bounded_time_and_a_long_script_still_runs() {
    let script = "cd x && npm ci --force | tee out.log\n".repeat(1_000);
    let text = format!("echo '{}'", "a word; ".repeat(10_000));
    for line in [&script, &text] {
        for shell in BOTH {
            assert!(!refuses("run_command(git push*)", line, shell), "{shell:?} {}", &line[..20]);
        }
    }
    let many = [
        "$(a ".repeat(50_000), "echo a | sh; ".repeat(50_000), "\"$(a) ".repeat(50_000), "code 'x&y' ".repeat(50_000),
        "{ a; ".repeat(10) + &"b; ".repeat(100_000) + &"}".repeat(10), "sudo env start ".repeat(50_000),
    ];
    let rules: Vec<_> = (0..20).map(|n| PermissionRule::parse(&format!("run_command(*x{n}*y*)")).unwrap()).collect();
    let store = PermissionRuleStore::new([], rules);
    for line in &many {
        for shell in BOTH {
            let start = std::time::Instant::now();
            store.refused_in(shell, "run_command", &json!({ "command": line }).to_string());
            assert!(start.elapsed() < std::time::Duration::from_secs(5), "{shell:?} {} {:?}", &line[..20], start.elapsed());
        }
    }
}

// ── Allow: every part, and nothing that is not plain ────────────────────────

#[test]
fn a_windows_program_that_cmd_could_run_gets_no_special_character() {
    let allowed = ["run_command(code *)", "run_command(pnpm.cmd *)", "run_command(git *)"];
    for command in [
        "code --version \"x&whoami\"", "code --version 'x&whoami'", "pnpm.cmd \"x|whoami\"", "code \"a<b\"", "code \"a>b\"",
        "code \"a^b\"", "code \"%PATH%\"", "code %PATH%", "code \"a\nwhoami\"", "code 'a\nwhoami'", "git commit -m \"a & b\"",
        "git show HEAD^", "code \"a(b)\"", "code 'a)'", "git commit -m \"wip (a)\"",
    ] {
        assert!(!allows(&allowed, command, Pwsh), "{command:?}");
    }
    assert!(allows(&allowed, "code --version \"x y\"", Pwsh));
    assert!(allows(&allowed, "git commit -m \"a & b\"", Posix), "no cmd.exe there");
}

#[test]
fn an_allowed_command_runs_when_every_part_is_allowed() {
    let allowed = ["run_command(git status*)", "run_command(npm test:*)", "run_command(echo *)"];
    for command in [
        "git status",
        "git status --short",
        "git status; npm test",
        "git status && npm test -- --all",
        "git status | echo \"a b\"",
        "git status\nnpm test\r\n",
        "git   status",
        "Git status",
        "git 'status'",
        "git status 2>&1",
        "echo a;",
    ] {
        for shell in BOTH {
            assert!(allows(&allowed, command, shell), "{shell:?}: {command}");
        }
    }
    assert!(allows(&allowed, "git status 2>/dev/null", Posix));
    assert!(allows(&allowed, "git status > $null", Pwsh));
    assert!(allows(&["run_command(type .\\a\\*)"], "type .\\a\\b.txt", Pwsh));
}

#[test]
fn one_part_that_is_not_allowed_is_asked_for() {
    let allowed = ["run_command(git status*)", "run_command(echo *)"];
    for command in [
        "git status && rm -rf x",
        "git status; rm x",
        "git status | sh",
        "git status\nrm x",
        "git status & rm x",
        "rm x",
        "git push",
        "",
        "   ",
        ";",
    ] {
        for shell in BOTH {
            assert!(!allows(&allowed, command, shell), "{shell:?}: {command}");
        }
    }
}

#[test]
fn what_is_not_plain_is_asked_for() {
    for command in [
        "echo $(rm x)",
        "echo \"$(rm x)\"",
        "echo $HOME",
        "echo `rm x`",
        "echo (rm x)",
        "echo { rm x }",
        "echo a > file.txt",
        "echo a >> file.txt",
        "echo < file.txt",
        "echo \"a",
        "echo 'a",
        "echo a # b",
        "echo a\u{a0}b",
        "echo a\u{1b}b",
        "echo a\rrm x",
        "echo \"a`\"; rm x; `\"\"",
    ] {
        for shell in BOTH {
            assert!(!allows(&["run_command(echo*)"], command, shell), "{shell:?}: {command:?}");
        }
    }
    for command in ["echo a\\;b", "echo \"a\\\"; rm x; \\\"\"", "echo a 2>$null"] {
        assert!(!allows(&["run_command(echo*)"], command, Posix), "{command}");
    }
    for command in [
        "echo a”; rm x; “", "echo @args", "echo --% a", "echo 'a\" b'", "& echo", "echo a & rm x", "echo \"a\"\"b\"",
        "echo \"a\\\"",
    ] {
        assert!(!allows(&["run_command(echo*)"], command, Pwsh), "{command}");
    }
}

#[test]
fn an_allowed_program_is_exactly_that_program() {
    for command in ["./git status", "C:\\temp\\git.exe status", "'git status' x", "A=1 git status", "sudo git status"] {
        for shell in BOTH {
            assert!(!allows(&["run_command(git status*)"], command, shell), "{command}");
        }
    }
    // An option in another case is another option.
    assert!(allows(&["run_command(git branch -d *)"], "git branch -d x", Posix));
    assert!(!allows(&["run_command(git branch -d *)"], "git branch -D x", Posix));
}

#[test]
fn an_allowed_shell_runs_no_second_command() {
    let allowed = ["run_command(cmd:*)", "run_command(powershell:*)", "run_command(bash:*)", "run_command(iex:*)"];
    for command in [
        "cmd /c \"git status & del x\"",
        "powershell -Command \"git status; del x\"",
        "powershell -enc ZwBpAHQAIABwAHUAcwBoAA==",
        "bash -c 'git status && rm x'",
        "bash -c 'echo $(rm x)'",
        "iex 'a | b'",
    ] {
        for shell in BOTH {
            assert!(!allows(&allowed, command, shell), "{command}");
        }
    }
    assert!(allows(&allowed, "powershell -ExecutionPolicy Bypass -File build.ps1 -Fast", Pwsh));
}