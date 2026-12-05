use anyhow::Context as _;
use clap::Parser;
use ra_ap_syntax::{
    ast::{self, AstNode, HasName},
    match_ast, Edition, SourceFile,
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use typed_fsm_diagram_core::{
    analyze_function, canonical_type_text, collect_referenced_fsms, generate_mermaid_hierarchical,
    generate_mermaid_simple, parse_macro_body, transition_warnings, FsmDefinition,
    FunctionRegistry,
};
use walkdir::WalkDir;

const DEFAULT_CONFIG: &str = ".typed-fsm.toml";

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None, rename_all = "snake_case")]
struct Args {
    /// Source directory or file to scan for state_machine! macros
    #[arg(short, long)]
    scan: Option<String>,

    /// Path to the configuration file
    #[arg(short, long)]
    config: Option<String>,

    /// Override the output directory specified in the config
    #[arg(short, long)]
    output: Option<String>,

    /// Include guards in the generated diagrams
    #[arg(
        long = "include-guards",
        alias = "include_guards",
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    include_guards: Option<bool>,

    /// Take over an output directory that holds diagrams from a different
    /// scan, removing them
    #[arg(long)]
    force: bool,
}

// Unknown keys are an error, so a misspelling such as `include-guards`
// (the CLI flag's spelling) isn't silently ignored.
#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    mermaid: MermaidConfig,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
enum DiagramMode {
    Simple,
    Hierarchical,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
enum BreakdownMode {
    None,
    Flat,
    Nested,
    Both,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct MermaidConfig {
    #[serde(default = "default_scan_dir")]
    scan_dir: String,
    #[serde(default = "default_output_dir")]
    output_dir: String,
    #[serde(default = "default_mode")]
    mode: DiagramMode,
    #[serde(default = "default_breakdown")]
    breakdown: BreakdownMode,
    #[serde(default = "default_include_guards")]
    include_guards: bool,
}

impl Default for MermaidConfig {
    fn default() -> Self {
        Self {
            scan_dir: default_scan_dir(),
            output_dir: default_output_dir(),
            mode: default_mode(),
            breakdown: default_breakdown(),
            include_guards: default_include_guards(),
        }
    }
}

fn default_scan_dir() -> String {
    "src".to_string()
}
fn default_output_dir() -> String {
    "target/docs/diagrams".to_string()
}
fn default_mode() -> DiagramMode {
    DiagramMode::Hierarchical
}
fn default_breakdown() -> BreakdownMode {
    BreakdownMode::Flat
}
fn default_include_guards() -> bool {
    true
}

struct WorkspaceFinder {
    found_fsms: Vec<FsmDefinition>,
    /// Source file of each entry in `found_fsms`, at the same index.
    fsm_sources: Vec<PathBuf>,
    found_structs: HashMap<String, HashMap<String, String>>,
    found_functions: FunctionRegistry,
    found_aliases: HashMap<String, String>,
    /// Struct and alias names defined more than once. They are looked up by
    /// bare name, so a duplicate can't be resolved and is dropped instead of
    /// letting the last file scanned win.
    ambiguous_structs: BTreeSet<String>,
    ambiguous_aliases: BTreeSet<String>,
}

impl WorkspaceFinder {
    fn scan_node(&mut self, node: ra_ap_syntax::SyntaxNode, source_path: &Path) {
        for child in node.descendants() {
            match_ast! {
                match child {
                    ast::MacroCall(it) => {
                        // Match the last segment, so `typed_fsm::state_machine!` counts.
                        let is_state_machine = it
                            .path()
                            .and_then(|p| p.segment())
                            .and_then(|s| s.name_ref())
                            .is_some_and(|n| n.text() == "state_machine");
                        if is_state_machine {
                            if let Some(token_tree) = it.token_tree() {
                                match parse_macro_body(token_tree) {
                                    Ok(fsm) => {
                                        self.found_fsms.push(fsm);
                                        self.fsm_sources.push(source_path.to_path_buf());
                                    }
                                    Err(e) => eprintln!(
                                        "warning: failed to parse state_machine! macro in {}: {}",
                                        source_path.display(),
                                        e,
                                    ),
                                }
                            }
                        }
                    },
                    ast::Struct(it) => {
                        if let Some(name) = it.name() {
                            let struct_name = name.text().to_string();
                            let mut fields = HashMap::new();
                            if let Some(field_list) = it.field_list() {
                                match field_list {
                                    ast::FieldList::RecordFieldList(list) => {
                                        for field in list.fields() {
                                            if let (Some(f_name), Some(f_type)) =
                                                (field.name(), field.ty())
                                            {
                                                fields.insert(
                                                    f_name.text().to_string(),
                                                    canonical_type_text(&f_type),
                                                );
                                            }
                                        }
                                    }
                                    ast::FieldList::TupleFieldList(list) => {
                                        for (i, field) in list.fields().enumerate() {
                                            if let Some(f_type) = field.ty() {
                                                fields.insert(
                                                    i.to_string(),
                                                    canonical_type_text(&f_type),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            if self.found_structs.insert(struct_name.clone(), fields).is_some() {
                                self.ambiguous_structs.insert(struct_name);
                            }
                        }
                    },
                    ast::TypeAlias(it) => {
                        if let (Some(name), Some(ty)) = (it.name(), it.ty()) {
                            let alias = name.text().to_string();
                            if self
                                .found_aliases
                                .insert(alias.clone(), canonical_type_text(&ty))
                                .is_some()
                            {
                                self.ambiguous_aliases.insert(alias);
                            }
                        }
                    },
                    ast::Fn(it) => {
                        if let Some((name, info)) = analyze_function(&it) {
                            self.found_functions.record(name, info);
                        }
                    },
                    _ => ()
                }
            }
        }
    }

    fn resolve_type(&self, type_name: &str) -> String {
        let mut current = type_name.to_string();
        let mut seen = HashSet::new();
        while let Some(aliased) = self.found_aliases.get(&current) {
            if seen.contains(aliased) {
                break;
            } // prevent infinite loops
            seen.insert(aliased.clone());
            current = aliased.clone();
        }
        current
    }
}

/// Scan one file. A file that can't be read (missing permission, not UTF-8)
/// is skipped with a warning rather than stopping the run.
fn process_file(path: &Path, finder: &mut WorkspaceFinder) {
    match fs::read_to_string(path) {
        Ok(content) => {
            let parse = SourceFile::parse(&content, Edition::Edition2021);
            finder.scan_node(parse.tree().syntax().clone(), path);
        }
        Err(e) => eprintln!("warning: skipping {}: {}", path.display(), e),
    }
}

/// The manifest file in the output directory. Its first line names the
/// scan that owns the directory, as a path relative to the output directory
/// (`scan ../src`), so it stays valid when the repository moves. The other
/// lines list what that scan generated: `f <path>` for a file, `d <path>` for
/// a directory, relative to the output directory.
///
/// The manifest is also the lock. A run holds an exclusive OS lock on it from
/// start to finish, so a second run on the same output directory fails right
/// away instead of deleting files the first one is writing. The OS releases
/// the lock when the process exits, even if it crashes, so there is never a
/// stale lock to remove. The file is never deleted or replaced, and all
/// writes go through the locked handle, since a lock belongs to one open file.
const MANIFEST: &str = ".fsm-gen-manifest";

/// The output directory, owned by one scan. On creation it removes exactly
/// the files and directories the previous run recorded in its manifest, and
/// never anything else: not files it didn't create, and nothing reached
/// through a symlink. A different scan can't use the directory unless
/// `force` is set, so two scans never delete each other's diagrams. It records what this run creates as it goes, saving
/// the manifest after each step, so an interrupted run can still be cleaned
/// up by the next one.
struct Output {
    root: PathBuf,
    manifest: PathBuf,
    /// The open, locked manifest.
    lock: fs::File,
    /// The owning scan, relative to `root`.
    scan: String,
    files: BTreeSet<PathBuf>,
    dirs: BTreeSet<PathBuf>,
}

impl Output {
    fn new(root: &Path, scan: &Path, force: bool) -> anyhow::Result<Self> {
        fs::create_dir_all(root)?;
        // Canonical, so `tests`, `./tests/` and its absolute path all name
        // the same scan.
        let scan = relative_path(&fs::canonicalize(scan)?, &fs::canonicalize(root)?);
        let manifest = root.join(MANIFEST);
        let mut lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&manifest)
            .with_context(|| format!("opening {}", manifest.display()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => anyhow::bail!(
                "another fsm-gen run is using {} (it holds a lock on {}); \
                 wait for it to finish",
                root.display(),
                manifest.display(),
            ),
            Err(fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", manifest.display()))
            }
        }
        let mut content = String::new();
        lock.read_to_string(&mut content)
            .with_context(|| format!("reading {}", manifest.display()))?;

        let mut output = Self {
            root: root.to_path_buf(),
            manifest,
            lock,
            scan: scan.display().to_string(),
            files: BTreeSet::new(),
            dirs: BTreeSet::new(),
        };

        if !content.is_empty() {
            let owner = content.lines().find_map(|l| l.strip_prefix("scan "));
            if let Some(owner) = owner.filter(|o| *o != output.scan) {
                if !force {
                    anyhow::bail!(
                        "{} holds diagrams generated from scan `{}` (a path relative to {}, \
                         recorded in {}); use a different --output, or pass --force \
                         to replace them",
                        root.display(),
                        owner,
                        root.display(),
                        output.manifest.display(),
                    );
                }
                println!("Replacing diagrams generated from scan `{}`", owner);
            }
            println!(
                "Removing diagrams from the previous run under: {}",
                root.display()
            );
            let mut dirs = Vec::new();
            for line in content.lines() {
                let Some((kind, rel)) = line.split_once(' ') else {
                    continue;
                };
                let Some(rel) = safe_relative(rel) else {
                    continue;
                };
                if output.through_symlink(&rel) {
                    eprintln!(
                        "warning: not removing {}: it is behind a symlink",
                        root.join(&rel).display()
                    );
                    continue;
                }
                match kind {
                    "f" => match fs::remove_file(root.join(&rel)) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                            eprintln!(
                                "warning: could not remove {}: {}",
                                root.join(&rel).display(),
                                e
                            );
                            // Still ours; try again next run.
                            output.files.insert(rel);
                        }
                        _ => {}
                    },
                    "d" => dirs.push(rel),
                    _ => {}
                }
            }
            // Deepest first; `remove_dir` leaves any directory that still
            // holds something the user put there. Those stay in the
            // manifest, so they go once they are empty.
            dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
            for dir in dirs {
                if fs::remove_dir(root.join(&dir)).is_err() && root.join(&dir).is_dir() {
                    output.dirs.insert(dir);
                }
            }
        }
        output.save()?;
        Ok(output)
    }

    /// Whether `rel`, or any directory on the way to it, is a symlink.
    fn through_symlink(&self, rel: &Path) -> bool {
        rel.ancestors()
            .filter(|a| !a.as_os_str().is_empty())
            .any(|a| {
                fs::symlink_metadata(self.root.join(a)).is_ok_and(|m| m.file_type().is_symlink())
            })
    }

    /// Create `rel` and any missing parents, recording the ones created.
    fn create_dir_all(&mut self, rel: &Path) -> anyhow::Result<()> {
        if self.through_symlink(rel) {
            anyhow::bail!(
                "refusing to write under {}: it is behind a symlink",
                self.root.join(rel).display()
            );
        }
        let mut missing: Vec<&Path> = rel
            .ancestors()
            .filter(|a| !a.as_os_str().is_empty() && !self.root.join(a).exists())
            .collect();
        missing.reverse();
        for dir in missing {
            fs::create_dir(self.root.join(dir))?;
            self.dirs.insert(dir.to_path_buf());
            self.save()?;
        }
        Ok(())
    }

    /// Write the file at `rel`, creating its parents, and record it.
    fn write(&mut self, rel: &Path, content: &str) -> anyhow::Result<PathBuf> {
        if let Some(parent) = rel.parent() {
            self.create_dir_all(parent)?;
        }
        if self.through_symlink(rel) {
            anyhow::bail!(
                "refusing to write {}: it is a symlink",
                self.root.join(rel).display()
            );
        }
        // Recorded before writing, so a write cut short is cleaned up too.
        self.files.insert(rel.to_path_buf());
        self.save()?;
        let path = self.root.join(rel);
        fs::write(&path, content)?;
        Ok(path)
    }

    /// Rewrite the manifest in place, through the locked handle.
    fn save(&self) -> anyhow::Result<()> {
        let mut manifest = format!("scan {}\n", self.scan);
        for file in &self.files {
            manifest.push_str(&format!("f {}\n", file.display()));
        }
        for dir in &self.dirs {
            manifest.push_str(&format!("d {}\n", dir.display()));
        }
        let mut file = &self.lock;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(manifest.as_bytes())
            .with_context(|| format!("writing {}", self.manifest.display()))?;
        Ok(())
    }

    fn finish(self) -> anyhow::Result<()> {
        self.save()
    }
}

/// `target` relative to `base`, both canonical: `/r/src` from `/r/out` is
/// `../src`.
fn relative_path(target: &Path, base: &Path) -> PathBuf {
    let target: Vec<_> = target.components().collect();
    let base: Vec<_> = base.components().collect();
    let common = target.iter().zip(&base).take_while(|(a, b)| a == b).count();
    let mut rel = PathBuf::new();
    for _ in common..base.len() {
        rel.push("..");
    }
    for part in &target[common..] {
        rel.push(part);
    }
    if rel.as_os_str().is_empty() {
        rel.push(".");
    }
    rel
}

/// A manifest path, if it stays inside the output directory.
fn safe_relative(rel: &str) -> Option<PathBuf> {
    use std::path::Component;
    let path = PathBuf::from(rel);
    let inside = !path.as_os_str().is_empty()
        && path.components().all(|c| matches!(c, Component::Normal(_)));
    inside.then_some(path)
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    // The default config file is optional; one passed with --config isn't.
    let config: Config = match &args.config {
        Some(path) => {
            let content = fs::read_to_string(path)
                .with_context(|| format!("reading config file `{}`", path))?;
            toml::from_str(&content).with_context(|| format!("parsing config file `{}`", path))?
        }
        None if Path::new(DEFAULT_CONFIG).exists() => {
            let content = fs::read_to_string(DEFAULT_CONFIG)?;
            toml::from_str(&content)
                .with_context(|| format!("parsing config file `{}`", DEFAULT_CONFIG))?
        }
        None => Config::default(),
    };

    let output_dir = args.output.unwrap_or(config.mermaid.output_dir.clone());
    let src_input = args.scan.unwrap_or(config.mermaid.scan_dir.clone());
    let include_guards = args.include_guards.unwrap_or(config.mermaid.include_guards);

    let src_path = Path::new(&src_input);
    if !src_path.exists() {
        anyhow::bail!("Error: Source path '{}' does not exist.", src_input);
    }

    println!(
        "Scanning {} for state_machine! macros and context structs...",
        src_input
    );
    let mut finder = WorkspaceFinder {
        found_fsms: vec![],
        fsm_sources: vec![],
        found_structs: HashMap::new(),
        found_functions: FunctionRegistry::new(),
        found_aliases: HashMap::new(),
        ambiguous_structs: BTreeSet::new(),
        ambiguous_aliases: BTreeSet::new(),
    };

    if src_path.is_file() {
        process_file(src_path, &mut finder);
    } else {
        // Sorted, so warnings and output don't depend on directory order.
        for entry in WalkDir::new(src_path).sort_by_file_name() {
            match entry {
                Ok(entry) if entry.path().extension().is_some_and(|ext| ext == "rs") => {
                    process_file(entry.path(), &mut finder)
                }
                Ok(_) => {}
                Err(e) => eprintln!("warning: skipping part of {}: {}", src_input, e),
            }
        }
    }

    for name in &finder.ambiguous_structs {
        eprintln!(
            "warning: struct `{}` is defined more than once; its fields are ignored",
            name
        );
        finder.found_structs.remove(name);
    }
    for name in &finder.ambiguous_aliases {
        eprintln!(
            "warning: type alias `{}` is defined more than once; it is ignored",
            name
        );
        finder.found_aliases.remove(name);
    }

    // Remove what the previous run generated, and nothing else.
    let mut output = Output::new(Path::new(&output_dir), src_path, args.force)?;

    if finder.found_fsms.is_empty() {
        println!("No state_machine! macros found in the specified source.");
        return output.finish();
    }

    println!(
        "Found {} FSM definitions, {} struct definitions, {} aliases, and {} functions.",
        finder.found_fsms.len(),
        finder.found_structs.len(),
        finder.found_aliases.len(),
        finder.found_functions.len()
    );

    // FSMs are referenced by bare name, so a name defined more than once
    // can't be resolved. Those are never nested; each one is drawn as its
    // own root diagram instead, in a directory named after its source file.
    let mut definitions_by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, fsm) in finder.found_fsms.iter().enumerate() {
        definitions_by_name.entry(&fsm.name).or_default().push(i);
    }
    for (name, indices) in &definitions_by_name {
        if indices.len() > 1 {
            let files: Vec<String> = indices
                .iter()
                .map(|&i| finder.fsm_sources[i].display().to_string())
                .collect();
            eprintln!(
                "warning: FSM name `{}` is defined {} times ({}); it is drawn separately for each and never nested",
                name,
                indices.len(),
                files.join(", "),
            );
        }
    }
    for (fsm, file) in finder.found_fsms.iter().zip(&finder.fsm_sources) {
        for w in transition_warnings(fsm, &finder.found_functions) {
            eprintln!("warning: {}: FSM `{}`, {}", file.display(), fsm.name, w);
        }
    }
    let fsm_map: HashMap<String, &FsmDefinition> = definitions_by_name
        .values()
        .filter(|indices| indices.len() == 1)
        .map(|indices| {
            let fsm = &finder.found_fsms[indices[0]];
            (fsm.name.clone(), fsm)
        })
        .collect();

    let resolve = |t: &str| finder.resolve_type(t);

    // Roots are the FSMs no other FSM nests.
    let mut all_children = HashSet::new();
    for fsm in &finder.found_fsms {
        all_children.extend(
            collect_referenced_fsms(fsm, &finder.found_structs, resolve)
                .into_iter()
                .filter(|child| child != &fsm.name && fsm_map.contains_key(child)),
        );
    }
    let mut root_indices: Vec<usize> = (0..finder.found_fsms.len())
        .filter(|&i| !all_children.contains(&finder.found_fsms[i].name))
        .collect();

    // FSMs that only nest each other in a cycle have no root above them.
    // Promote one per cycle, alphabetically, so none is left out.
    let mut covered = BTreeSet::new();
    for &i in &root_indices {
        let fsm = &finder.found_fsms[i];
        covered.insert(fsm.name.clone());
        collect_all_subfsms(fsm, &fsm_map, &finder.found_structs, &mut covered, resolve);
    }
    for (name, fsm) in fsm_map.iter().collect::<BTreeMap<_, _>>() {
        if covered.insert(name.clone()) {
            collect_all_subfsms(fsm, &fsm_map, &finder.found_structs, &mut covered, resolve);
            root_indices.push(definitions_by_name[name.as_str()][0]);
        }
    }

    println!(
        "Identified {} root FSM(s) for organization.",
        root_indices.len()
    );

    let mut used_dirs = HashSet::new();
    for i in root_indices {
        let fsm = &finder.found_fsms[i];
        let name = fsm.name.to_string();
        let mut dir_name = name.clone();
        if definitions_by_name[name.as_str()].len() > 1 {
            let source = &finder.fsm_sources[i];
            // Relative to the scanned directory; a scanned file strips to "".
            let relative = match source.strip_prefix(src_path) {
                Ok(rel) if !rel.as_os_str().is_empty() => rel,
                _ => Path::new(source.file_name().unwrap_or_default()),
            };
            let stem = relative.with_extension("").display().to_string();
            dir_name = format!("{}-{}", name, stem.replace(['/', '\\'], "-"));
        }
        let base = dir_name.clone();
        let mut n = 2;
        while !used_dirs.insert(dir_name.clone()) {
            dir_name = format!("{}-{}", base, n);
            n += 1;
        }
        let fsm_output_dir = PathBuf::from(&dir_name);

        let content = match config.mermaid.mode {
            DiagramMode::Simple => {
                generate_mermaid_simple(fsm, include_guards, &finder.found_functions)?
            }
            DiagramMode::Hierarchical => generate_mermaid_hierarchical(
                fsm,
                &fsm_map,
                &finder.found_structs,
                include_guards,
                &finder.found_functions,
                resolve,
            )?,
        };

        let path = output.write(&fsm_output_dir.join(format!("{}.mermaid", name)), &content)?;
        println!("Generated root: {}", path.display());

        let breakdown_context = BreakdownContext {
            all_fsms: &fsm_map,
            struct_map: &finder.found_structs,
            fsm_output_dir: &fsm_output_dir,
            include_guards,
            function_registry: &finder.found_functions,
            resolve_type: resolve,
        };

        let out = &mut output;
        match config.mermaid.breakdown {
            BreakdownMode::Flat => {
                save_breakdown(fsm, &breakdown_context, out, "breakdown", false)?
            }
            BreakdownMode::Nested => {
                save_breakdown(fsm, &breakdown_context, out, "breakdown", true)?
            }
            BreakdownMode::Both => {
                save_breakdown(fsm, &breakdown_context, out, "breakdown_flat", false)?;
                save_breakdown(fsm, &breakdown_context, out, "breakdown_nested", true)?;
            }
            BreakdownMode::None => {}
        }
    }

    output.finish()
}

struct BreakdownContext<'a, F>
where
    F: Fn(&str) -> String + Copy,
{
    all_fsms: &'a HashMap<String, &'a FsmDefinition>,
    struct_map: &'a HashMap<String, HashMap<String, String>>,
    fsm_output_dir: &'a Path,
    include_guards: bool,
    function_registry: &'a FunctionRegistry,
    resolve_type: F,
}

fn save_breakdown<F>(
    fsm: &FsmDefinition,
    context: &BreakdownContext<'_, F>,
    output: &mut Output,
    sub_dir: &str,
    nested: bool,
) -> anyhow::Result<()>
where
    F: Fn(&str) -> String + Copy,
{
    let mut discovered = BTreeSet::new();
    collect_all_subfsms(
        fsm,
        context.all_fsms,
        context.struct_map,
        &mut discovered,
        context.resolve_type,
    );

    // In a cycle the root can be reached from its own sub-FSMs.
    discovered.remove(&fsm.name);

    if discovered.is_empty() {
        return Ok(());
    }

    let target_dir = context.fsm_output_dir.join(sub_dir);

    for sub_name in discovered {
        if let Some(sub_fsm) = context.all_fsms.get(&sub_name) {
            let content = if nested {
                generate_mermaid_hierarchical(
                    sub_fsm,
                    context.all_fsms,
                    context.struct_map,
                    context.include_guards,
                    context.function_registry,
                    context.resolve_type,
                )?
            } else {
                generate_mermaid_simple(sub_fsm, context.include_guards, context.function_registry)?
            };
            output.write(&target_dir.join(format!("{}.mermaid", sub_name)), &content)?;
        }
    }
    Ok(())
}

fn collect_all_subfsms<F>(
    fsm: &FsmDefinition,
    all_fsms: &HashMap<String, &FsmDefinition>,
    struct_map: &HashMap<String, HashMap<String, String>>,
    discovered: &mut BTreeSet<String>,
    resolve_type: F,
) where
    F: Fn(&str) -> String + Copy,
{
    let referenced = collect_referenced_fsms(fsm, struct_map, resolve_type);

    for sub_name in referenced {
        if all_fsms.contains_key(&sub_name) && !discovered.contains(&sub_name) {
            discovered.insert(sub_name.clone());
            if let Some(sub_fsm) = all_fsms.get(&sub_name) {
                collect_all_subfsms(sub_fsm, all_fsms, struct_map, discovered, resolve_type);
            }
        }
    }
}
