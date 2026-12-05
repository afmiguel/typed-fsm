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
    // The manifest stays, owned by the scan, with nothing listed.
    assert_eq!(s.read(".fsm-gen-manifest"), "scan src\n");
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

#[cfg(unix)]
#[test]
fn cleanup_does_not_follow_symlinks_out_of_the_output_directory() {
    let s = Scratch::new("symlink");
    s.write("src/a.rs", NESTED);
    s.write("src/ctx.rs", "struct PCtx { volume: Vol }");
    s.run(&["--scan", "src", "--output", "out"]);

    // Replace the generated `Top` directory with a symlink to user files.
    s.write("other/Top.mermaid", "precious");
    fs::remove_dir_all(s.0.join("out/Top")).unwrap();
    std::os::unix::fs::symlink("../other", s.0.join("out/Top")).unwrap();

    // Cleanup must not delete through it, and writing must not go through it.
    let output = s.run_raw(&["--scan", "src", "--output", "out"]);
    assert!(!output.status.success());
    assert_eq!(s.read("other/Top.mermaid"), "precious");
    s.write("src/a.rs", "");
    s.run(&["--scan", "src", "--output", "out"]);
    assert_eq!(s.read("other/Top.mermaid"), "precious");
}

#[test]
fn files_from_an_interrupted_run_are_cleaned_up_later() {
    let s = Scratch::new("interrupted");
    s.write(
        "src/a.rs",
        r#"
        state_machine! { Name: Alpha, States: { A => { process: |_c, _e| { Transition::None } } } }
        state_machine! { Name: Zeta, States: { Z => { process: |_c, _e| { Transition::None } } } }
        "#,
    );
    // A directory where Zeta's diagram goes makes the run fail after Alpha.
    fs::create_dir_all(s.0.join("out/Zeta/Zeta.mermaid")).unwrap();
    let output = s.run_raw(&["--scan", "src", "--output", "out"]);
    assert!(!output.status.success());
    assert!(s.0.join("out/Alpha/Alpha.mermaid").is_file());

    fs::remove_dir_all(s.0.join("out/Zeta")).unwrap();
    s.write("src/a.rs", "");
    s.run(&["--scan", "src", "--output", "out"]);
    assert!(!s.0.join("out/Alpha").exists(), "{}", s.listing());
}

#[test]
fn a_second_scan_needs_force_to_take_over_an_output_directory() {
    let s = Scratch::new("owned-output");
    s.write(
        "one/a.rs",
        "state_machine! { Name: One, States: { A => { process: |_c, _e| { Transition::None } } } }",
    );
    s.write(
        "two/b.rs",
        "state_machine! { Name: Two, States: { B => { process: |_c, _e| { Transition::None } } } }",
    );
    s.run(&["--scan", "one", "--output", "out"]);
    assert_eq!(
        s.read("out/.fsm-gen-manifest"),
        "scan ../one\nf One/One.mermaid\nd One\n"
    );

    let output = s.run_raw(&["--scan", "two", "--output", "out"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("scan `../one`") && stderr.contains("--force"),
        "{stderr}"
    );
    assert!(s.0.join("out/One/One.mermaid").is_file(), "{}", s.listing());

    s.run(&["--scan", "two", "--output", "out", "--force"]);
    assert!(!s.0.join("out/One").exists(), "{}", s.listing());
    assert!(s.0.join("out/Two/Two.mermaid").is_file(), "{}", s.listing());
}

#[test]
fn spellings_of_the_same_scan_path_are_one_scan() {
    let s = Scratch::new("scan-spellings");
    s.write(
        "src/a.rs",
        "state_machine! { Name: Old, States: { A => { process: |_c, _e| { Transition::None } } } }",
    );
    s.run(&["--scan", "src", "--output", "out"]);
    s.write(
        "src/a.rs",
        "state_machine! { Name: New, States: { A => { process: |_c, _e| { Transition::None } } } }",
    );
    let absolute = s.0.join("src").display().to_string();
    s.run(&["--scan", &absolute, "--output", "out"]);
    s.run(&["--scan", "./src/", "--output", "out"]);
    assert!(!s.0.join("out/Old").exists(), "{}", s.listing());
    assert!(s.0.join("out/New/New.mermaid").is_file(), "{}", s.listing());
}

#[test]
fn unreadable_file_is_skipped_with_a_warning() {
    let s = Scratch::new("non-utf8");
    s.write(
        "src/a.rs",
        "state_machine! { Name: F, States: { A => { process: |_c, _e| { Transition::None } } } }",
    );
    fs::write(s.0.join("src/latin1.rs"), b"// caf\xe9\n").unwrap();
    let output = s.run(&["--scan", "src", "--output", "out"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("skipping") && stderr.contains("latin1.rs"),
        "{stderr}"
    );
    assert!(s.0.join("out/F/F.mermaid").is_file());
}

#[test]
fn unknown_config_key_is_an_error() {
    let s = Scratch::new("unknown-key");
    s.write(".typed-fsm.toml", "[mermaid]\ninclude-guards = false\n");
    let output = s.run_raw(&[]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("include-guards"), "{stderr}");
}

#[test]
fn a_second_run_on_the_same_output_directory_fails() {
    let s = Scratch::new("locked");
    s.write(
        "src/a.rs",
        "state_machine! { Name: F, States: { A => { process: |_c, _e| { Transition::None } } } }",
    );
    s.run(&["--scan", "src", "--output", "out"]);

    // Hold the lock as a running fsm-gen would.
    let held = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(s.0.join("out/.fsm-gen-manifest"))
        .unwrap();
    held.lock().unwrap();
    let output = s.run_raw(&["--scan", "src", "--output", "out"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("another fsm-gen run is using out"),
        "{stderr}"
    );
    assert!(s.0.join("out/F/F.mermaid").is_file(), "{}", s.listing());

    // Released, as when the other run exits or crashes.
    drop(held);
    s.run(&["--scan", "src", "--output", "out"]);
}
