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

    fn run(&self, args: &[&str]) -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_fsm-gen"))
            .args(args)
            .current_dir(&self.0)
            .output()
            .unwrap();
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
