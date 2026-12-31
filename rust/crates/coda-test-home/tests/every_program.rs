//! Each test program of the workspace has the guard. A new crate and a new file count too: the list
//! comes from cargo.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

coda_test_home::guard!();

const GUARD: &str = "coda_test_home::guard!();";

fn metadata(workspace: &Path) -> Value {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--no-deps", "--offline", "--format-version", "1"])
        .current_dir(workspace)
        .output()
        .expect("cargo runs");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).expect("cargo writes JSON")
}

/// Whether `source` has the guard on a line of its own, for each build of a test.
fn is_guarded(source: &str, is_library_or_program: bool) -> bool {
    let lines: Vec<&str> = source.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    lines.iter().enumerate().any(|(at, line)| {
        let above = at.checked_sub(1).map_or("", |above| lines[above]);
        let is_whole = if is_library_or_program { above == "#[cfg(test)]" } else { !above.starts_with("#[") };
        *line == GUARD && is_whole
    })
}

/// What is wrong in `workspace`, one line for each.
fn missing(workspace: &Path) -> Vec<String> {
    let metadata = metadata(workspace);
    let packages = metadata["packages"].as_array().expect("packages");
    let mut wrong = Vec::new();
    for package in packages {
        let name = package["name"].as_str().unwrap_or_default();
        for target in package["targets"].as_array().expect("targets") {
            let kinds: Vec<&str> = target["kind"].as_array().expect("kinds").iter().filter_map(Value::as_str).collect();
            if target["doctest"] == true {
                wrong.push(format!("{name}: a doc test has no guard. Put `doctest = false` into [lib]."));
            }
            // A benchmark runs when somebody asks for it, whatever cargo says about tests.
            if kinds == ["custom-build"] || (target["test"] != true && kinds != ["bench"]) {
                continue;
            }
            let path = Path::new(target["src_path"].as_str().unwrap_or_default());
            let source = std::fs::read_to_string(path).unwrap_or_default();
            let has_cfg = !matches!(kinds[..], ["test"] | ["bench"]);
            if !is_guarded(&source, has_cfg) {
                let above = if has_cfg { "#[cfg(test)] and " } else { "" };
                let path = path.strip_prefix(workspace).unwrap_or(path).display();
                wrong.push(format!("{name}: {path} has no guard. Add {above}`{GUARD}`."));
            }
        }
    }
    // A crate that is no member has tests that cargo does not name here.
    for folder in std::fs::read_dir(workspace.join("crates")).into_iter().flatten().flatten() {
        let manifest = folder.path().join("Cargo.toml");
        let is_member = packages.iter().any(|package| Path::new(package["manifest_path"].as_str().unwrap_or_default()) == manifest);
        if manifest.is_file() && !is_member {
            wrong.push(format!("{} is no member of the workspace.", manifest.display()));
        }
    }
    wrong
}

#[test]
fn every_test_program_of_the_workspace_has_a_guard() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).expect("the workspace");
    let wrong = missing(workspace);
    assert!(wrong.is_empty(), "A test could use the person's own files or login:\n{}", wrong.join("\n"));
}

/// A workspace with one crate of each kind of test program.
fn small_workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let put = |path: &str, text: &str| {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let own = format!("#[cfg(test)]\n{GUARD}\n");
    put("Cargo.toml", "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n");
    put("crates/a/Cargo.toml", "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\ndoctest = false\n");
    put("crates/a/src/lib.rs", &own);
    put("crates/a/src/main.rs", &format!("fn main() {{}}\n{own}"));
    put("crates/a/src/bin/tool.rs", &format!("fn main() {{}}\n{own}"));
    put("crates/a/tests/one.rs", GUARD);
    put("crates/a/tests/two/main.rs", GUARD);
    put("crates/a/benches/fast.rs", &format!("{GUARD}\nfn main() {{}}\n"));
    put("crates/a/examples/shown.rs", "fn main() {}\n");
    dir
}

#[test]
fn a_guard_that_is_gone_is_named() {
    let workspace = small_workspace();
    assert_eq!(missing(workspace.path()), Vec::<String>::new());
    let files = ["src/lib.rs", "src/main.rs", "src/bin/tool.rs", "tests/one.rs", "tests/two/main.rs", "benches/fast.rs"];
    for file in files {
        let path = workspace.path().join("crates/a").join(file);
        let before = std::fs::read_to_string(&path).unwrap();
        // Gone, in a comment, or only for some builds.
        for instead in ["", &format!("// {GUARD}"), &format!("#[cfg(unix)]\n{GUARD}")] {
            std::fs::write(&path, before.replace("#[cfg(test)]\n", "").replace(GUARD, instead)).unwrap();
            let wrong = missing(workspace.path());
            assert_eq!(wrong.len(), 1, "{file}: {wrong:?}");
            assert!(wrong[0].replace('\\', "/").contains(file), "{wrong:?}");
        }
        std::fs::write(&path, before).unwrap();
    }
}

#[test]
fn a_new_file_a_new_crate_and_a_doc_test_are_named() {
    let workspace = small_workspace();
    let path = |path: &str| workspace.path().join(path);
    std::fs::write(path("crates/a/tests/new.rs"), "#[test]\nfn works() {}\n").unwrap();
    std::fs::create_dir_all(path("crates/b/src")).unwrap();
    std::fs::write(path("crates/b/Cargo.toml"), "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(path("crates/b/src/lib.rs"), "").unwrap();
    let wrong = missing(workspace.path());
    assert_eq!(wrong.len(), 3, "{wrong:?}");
    // Not named in the workspace, it still counts.
    std::fs::write(path("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = [\"crates/a\"]\nexclude = [\"crates/b\"]\n").unwrap();
    let wrong = missing(workspace.path());
    assert!(wrong.iter().any(|line| line.contains("no member")), "{wrong:?}");
}

/// What a test program and the programs that it starts have.
#[test]
fn a_guarded_program_and_its_children_have_nothing_of_the_person() {
    let home = std::path::PathBuf::from(std::env::var_os("CODA_HOME").unwrap());
    assert!(home.starts_with(std::env::temp_dir()), "{}", home.display());
    for name in ["USERPROFILE", "HOME", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME"] {
        assert!(Path::new(&std::env::var_os(name).unwrap()).starts_with(&home), "{name}");
    }
    for name in ["ANTHROPIC_API_KEY", "GH_TOKEN", "GITHUB_TOKEN", "CODA_SERVE_API_KEY"] {
        assert!(std::env::var_os(name).is_none(), "{name}");
    }
    if std::env::var_os("CODA_TEST_IS_CHILD").is_some() {
        return;
    }
    // The child is not guarded by its parent here, and somebody is logged in.
    let child = |has_parent: bool| {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["a_guarded_program_and_its_children_have_nothing_of_the_person", "--exact"])
            .env("CODA_TEST_IS_CHILD", "1");
        if !has_parent {
            let person = std::env::temp_dir().join("person");
            child.env_remove("CODA_TEST_HOME").env("CODA_HOME", "C:/person").env("HOME", &person).env("USERPROFILE", &person);
            child.env("GH_TOKEN", "x").env("ANTHROPIC_API_KEY", "x").env("CODA_SERVE_API_KEY", "x");
        }
        let output = child.output().unwrap();
        assert!(output.status.success(), "{has_parent}: {}", String::from_utf8_lossy(&output.stdout));
    };
    child(true);
    child(false);
}

/// The only way to a real profile: its folder is named, and the test runs alone in a program of its own.
#[test]
fn a_real_profile_is_used_only_when_it_is_named_and_by_one_test_alone() {
    let run = |home: Option<&Path>| {
        let mut run = Command::new(std::env::current_exe().unwrap());
        run.args(["uses_a_real_profile", "--exact", "--ignored"]).env_remove("CODA_TEST_REAL_HOME");
        if let Some(home) = home {
            run.env("CODA_TEST_REAL_HOME", home);
        }
        run.output().unwrap()
    };
    let named = tempfile::tempdir().unwrap();
    let output = run(Some(named.path()));
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    assert!(named.path().join("used").is_file());
    let output = run(None);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Name the folder"), "{output:?}");
}

#[ignore = "driven by the test above"]
#[test]
fn uses_a_real_profile() {
    let own = std::env::var_os("CODA_HOME");
    if !coda_test_home::runs_with_real_home("uses_a_real_profile") {
        // The tests beside it still have the empty home.
        assert_eq!(std::env::var_os("CODA_HOME"), own);
        assert!(std::env::var_os("HTTPS_PROXY").is_some());
        return;
    }
    assert_eq!(std::env::var_os("CODA_HOME"), std::env::var_os("CODA_TEST_REAL_HOME"));
    assert!(std::env::var_os("HTTPS_PROXY").is_none());
    std::fs::write(Path::new(&own.unwrap()).join("used"), "").unwrap();
}

/// No test reaches another computer, also not by accident.
#[test]
fn requests_to_other_computers_have_no_way_out() {
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        assert_eq!(std::env::var(name).unwrap(), "http://127.0.0.1:9");
    }
    assert!(std::env::var("NO_PROXY").unwrap().contains("127.0.0.1"));
}
