//! End-to-end tests that run the `fsm-gen` binary on small fixture trees.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A scratch directory that is removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("fsm-gen-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        Self(dir)
    }

    fn write(&self, rel: &str, contents: &str) {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.0.join(rel))
            .unwrap_or_else(|e| panic!("reading {rel}: {e}\n{}", self.listing()))
    }

    fn listing(&self) -> String {
        let mut out = String::new();
        list(&self.0, &self.0, &mut out);
        out
    }

    fn run_raw(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_fsm-gen"))
            .args(args)
            .current_dir(&self.0)
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        let output = self.run_raw(args);
        assert!(
            output.status.success(),
            "fsm-gen failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn list(root: &Path, dir: &Path, out: &mut String) {
    let mut entries: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
    entries.sort_by_key(|e| e.path());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            list(root, &path, out);
        } else {
            out.push_str(&format!("{}\n", path.strip_prefix(root).unwrap().display()));
        }
    }
}

#[test]
fn config_without_include_guards_keeps_guards_on() {
    let s = Scratch::new("config-default");
    s.write(
        "src/a.rs",
        r#"state_machine! { Name: F, States: {
            Idle => { process: |ctx, evt| {
                if ctx.ready { Transition::To(Self::Run) } else { Transition::None }
            } },
            Run => { process: |_c, _e| { Transition::None } },
        } }"#,
    );
    s.write(
        ".typed-fsm.toml",
        "[mermaid]\nscan_dir = \"src\"\noutput_dir = \"out\"\n",
    );
    s.run(&[]);
    let out = s.read("out/F/F.mermaid");
    assert!(out.contains("[ if ctx.ready ]"), "{out}");
}

#[test]
fn duplicate_fsm_names_get_separate_diagrams() {
    let s = Scratch::new("duplicates");
    for n in 1..=2 {
        s.write(
            &format!("src/f{n}.rs"),
            &format!(
                "state_machine! {{ Name: Session, States: {{ \
                 Only{n} => {{ process: |_c, _e| {{ Transition::None }} }} }} }}"
            ),
        );
    }
    let output = s.run(&["--scan", "src", "--output", "out"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("`Session` is defined 2 times"), "{stderr}");
    assert!(s.read("out/Session-f1/Session.mermaid").contains("Only1"));
    assert!(s.read("out/Session-f2/Session.mermaid").contains("Only2"));
}

#[test]
fn fsms_that_only_reference_each_other_still_get_a_diagram() {
    let s = Scratch::new("cycle");
    s.write(
        "src/a.rs",
        r#"
        state_machine! { Name: Parent, States: {
            A => { process: |c, e| { let _ = Child::X; Transition::None } } } }
        state_machine! { Name: Child, States: {
            X => { process: |c, e| { let _ = Parent::A; Transition::None } } } }
        "#,
    );
    s.run(&["--scan", "src", "--output", "out"]);
    let out = s.read("out/Child/Child.mermaid");
    assert!(out.contains("state \"X\""), "{out}");
    assert!(out.contains("state \"A\""), "{out}");
}

const NESTED: &str = r#"
    state_machine! { Name: Top, Context: PCtx, States: {
        Running => { process: |ctx, evt| { ctx.volume.dispatch(&mut (), evt); Transition::None } } } }
    state_machine! { Name: Vol, States: {
        Low => { process: |_c, _e| { Transition::None } } } }
"#;

#[test]
fn cleanup_removes_only_what_fsm_gen_generated() {
    let s = Scratch::new("cleanup");
    s.write("src/a.rs", NESTED);
    s.write("src/ctx.rs", "struct PCtx { volume: Vol }");
    // Hand-written files and empty directories in the output directory.
    s.write("docs/arquitetura.mermaid", "graph TD; A-->B");
    fs::create_dir_all(s.0.join("empty")).unwrap();
    fs::create_dir_all(s.0.join(".git/refs/heads")).unwrap();

    // Output into the project root, twice, as in the report.
    s.run(&["--scan", "src", "--output", "."]);
    assert!(s.read("Top/Top.mermaid").contains("state \"Low\""));
    s.run(&["--scan", "src", "--output", "."]);

    assert_eq!(s.read("docs/arquitetura.mermaid"), "graph TD; A-->B");
    assert!(s.0.join("empty").is_dir());
    assert!(s.0.join(".git/refs/heads").is_dir());
    assert!(s.0.join("Top/Top.mermaid").is_file());

    // Removing the FSM removes its diagrams and the directories made for them.
    s.write("src/a.rs", "");
    s.run(&["--scan", "src", "--output", "."]);
    assert!(!s.0.join("Top").exists(), "{}", s.listing());
    assert!(!s.0.join(".fsm-gen-manifest").exists(), "{}", s.listing());
    assert_eq!(s.read("docs/arquitetura.mermaid"), "graph TD; A-->B");
}

#[test]
fn cleanup_keeps_user_files_inside_generated_directories() {
    let s = Scratch::new("cleanup-user-file");
    s.write("src/a.rs", NESTED);
    s.write("src/ctx.rs", "struct PCtx { volume: Vol }");
    s.run(&["--scan", "src", "--output", "out"]);
    s.write("out/Top/notes.md", "mine");
    s.write("src/a.rs", "");
    s.run(&["--scan", "src", "--output", "out"]);
    assert_eq!(s.read("out/Top/notes.md"), "mine");
    assert!(!s.0.join("out/Top/Top.mermaid").exists());
}

#[test]
fn qualified_state_machine_macro_is_found() {
    let s = Scratch::new("qualified-macro");
    s.write(
        "src/a.rs",
        "typed_fsm::state_machine! { Name: F, States: { \
         Only => { process: |_c, _e| { Transition::None } } } }",
    );
    s.run(&["--scan", "src", "--output", "out"]);
    assert!(s.read("out/F/F.mermaid").contains("state \"Only\""));
}

#[test]
fn missing_explicit_config_file_is_an_error() {
    let s = Scratch::new("missing-config");
    let output = s.run_raw(&["--config", "ci/does-not-exist.toml"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ci/does-not-exist.toml"), "{stderr}");
}

#[test]
fn duplicate_struct_names_are_ambiguous_not_last_wins() {
    let s = Scratch::new("duplicate-structs");
    s.write("src/a.rs", NESTED);
    s.write("src/ctx.rs", "struct PCtx { volume: Vol }");
    s.write("src/zz_other.rs", "struct PCtx { unrelated: u8 }");
    let output = s.run(&["--scan", "src", "--output", "out"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("struct `PCtx` is defined more than once"),
        "{stderr}"
    );
}
