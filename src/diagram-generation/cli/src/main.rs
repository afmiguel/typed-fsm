use anyhow::Context as _;
use clap::Parser;
use ra_ap_syntax::{
    ast::{self, AstNode, HasName},
    match_ast, Edition, SourceFile,
};
use relative_path::{Component, RelativePath, RelativePathBuf};
use serde::{Deserialize, Serialize};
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
#[command(author, version, about, long_about = None)]
struct Args {
    /// File or directory to scan for state_machine! macros (overrides
    /// `scan_path` in the config)
    scan_path: Option<PathBuf>,

    /// Path to the configuration file
    #[arg(long)]
    config: Option<PathBuf>,

    /// Directory for the generated diagrams (overrides `output_dir` in the
    /// config)
    #[arg(long)]
    output_dir: Option<PathBuf>,

    /// Include guards in the generated diagrams
    #[arg(
        long,
        num_args = 0..=1,
        // `--include-guards=false`, so `--include-guards src/` leaves the
        // scan path alone.
        require_equals = true,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    include_guards: Option<bool>,

    /// Take over an output directory that holds diagrams from a different
    /// scan path, removing them
    #[arg(long)]
    force: bool,
}

// Unknown keys are an error, so a misspelling such as `include-guards`
// (the CLI flag's spelling) isn't silently ignored.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default = "default_scan_path")]
    scan_path: PathBuf,
    #[serde(default = "default_output_dir")]
    output_dir: PathBuf,
    #[serde(default)]
    mermaid: MermaidConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            scan_path: default_scan_path(),
            output_dir: default_output_dir(),
            mermaid: MermaidConfig::default(),
        }
    }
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
            mode: default_mode(),
            breakdown: default_breakdown(),
            include_guards: default_include_guards(),
        }
    }
}

fn default_scan_path() -> PathBuf {
    PathBuf::from("src")
}
fn default_output_dir() -> PathBuf {
    PathBuf::from("target/docs/diagrams")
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
                    // Associated types (`type Output = …;` in an `impl` or
                    // trait) aren't aliases.
                    ast::TypeAlias(it) => {
                        let associated = it.syntax().parent().and_then(ast::AssocItemList::cast).is_some();
                        if let (false, Some(name), Some(ty)) = (associated, it.name(), it.ty()) {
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

/// The manifest file in the output directory: a [`Manifest`] as TOML.
///
/// The manifest is also the lock. A run holds an exclusive OS lock on it from
/// start to finish, so a second run on the same output directory fails right
/// away instead of deleting files the first one is writing. The OS releases
/// the lock when the process exits, even if it crashes, so there is never a
/// stale lock to remove. The file is never deleted or replaced, and all
/// writes go through the locked handle, since a lock belongs to one open file.
const MANIFEST: &str = ".fsm-gen-manifest";

/// The extension of every diagram file, and of the only files cleanup removes.
const DIAGRAM_EXTENSION: &str = "mermaid";

/// The manifest format version. Read before anything else in the file, so a
/// later format can change the fields and an older `fsm-gen` still says why
/// it can't read it.
const MANIFEST_VERSION: u32 = 1;

/// Written above the manifest's contents.
const MANIFEST_HEADER: &str = "\
# Generated by fsm-gen: the diagrams it wrote in this directory, which its
# next run replaces. Commit it along with them; don't edit it by hand.
";

/// What `fsm-gen` generated in an output directory. Paths are relative to
/// it and always use `/`, so a committed manifest works on every platform.
#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    /// The scanned file or directory that owns the output directory, relative
    /// to it (`../src`), so the manifest stays valid when the repository moves.
    scan_path: RelativePathBuf,
    /// Diagrams `fsm-gen` wrote.
    files: BTreeSet<RelativePathBuf>,
}

impl Manifest {
    fn new(scan_path: RelativePathBuf) -> Self {
        Self {
            version: MANIFEST_VERSION,
            scan_path,
            files: BTreeSet::new(),
        }
    }

    fn parse(content: &str) -> anyhow::Result<Self> {
        let version = content
            .parse::<toml::Table>()?
            .get("version")
            .and_then(toml::Value::as_integer);
        match version {
            Some(v) if v == i64::from(MANIFEST_VERSION) => Ok(toml::from_str(content)?),
            Some(v) if v > i64::from(MANIFEST_VERSION) => {
                anyhow::bail!("it was written by a newer fsm-gen (format version {v})")
            }
            _ => anyhow::bail!("it has no supported format version"),
        }
    }
}

/// The output directory, owned by one scan. On creation it removes the
/// diagrams the previous run recorded in its manifest, and the directories
/// they leave empty, except
/// any reached through a symlink. A different scan can use the directory only
/// with `force`, so two scans never delete each other's diagrams. It records
/// what this run creates as it goes, saving the manifest after each step, so
/// the next run can clean up after an interrupted one.
struct Output {
    root: PathBuf,
    manifest_path: PathBuf,
    /// The open, locked manifest.
    lock: fs::File,
    /// What this run has created so far.
    manifest: Manifest,
}

impl Output {
    fn new(root: &Path, scan: &Path, force: bool) -> anyhow::Result<Self> {
        fs::create_dir_all(root)?;
        // Canonical, so `tests`, `./tests/` and its absolute path all name
        // the same scan.
        let scan = relative_path(&fs::canonicalize(scan)?, &fs::canonicalize(root)?);
        let scan = portable(&scan)?;
        let manifest_path = root.join(MANIFEST);
        let mut lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&manifest_path)
            .with_context(|| format!("opening {}", manifest_path.display()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => anyhow::bail!(
                "another fsm-gen run is using {} (it holds a lock on {}); \
                 wait for it to finish",
                root.display(),
                manifest_path.display(),
            ),
            Err(fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", manifest_path.display()))
            }
        }
        let mut content = String::new();
        lock.read_to_string(&mut content)
            .with_context(|| format!("reading {}", manifest_path.display()))?;
        // Empty when the file was just created.
        let previous = (!content.is_empty())
            .then(|| Manifest::parse(&content))
            .transpose()
            .with_context(|| {
                format!(
                    "can't read {}; delete it and the diagrams it lists, then run again",
                    manifest_path.display()
                )
            })?;

        let mut output = Self {
            root: root.to_path_buf(),
            manifest_path,
            lock,
            manifest: Manifest::new(scan),
        };

        if let Some(previous) = previous {
            if previous.scan_path != output.manifest.scan_path {
                if !force {
                    anyhow::bail!(
                        "{} holds diagrams generated from scan `{}` (a path relative to {}, \
                         recorded in {}); use a different --output-dir, or pass --force \
                         to replace them",
                        root.display(),
                        previous.scan_path,
                        root.display(),
                        output.manifest_path.display(),
                    );
                }
                println!(
                    "Replacing diagrams generated from scan `{}`",
                    previous.scan_path
                );
            }
            println!(
                "Removing diagrams from the previous run under: {}",
                root.display()
            );
            // Remove only diagrams at plain relative paths that don't pass
            // through a symlink, so a hand-edited manifest can't delete
            // anything else.
            let usable = |rel: &RelativePath| {
                let ok = rel.components().next().is_some()
                    && rel.components().all(|c| matches!(c, Component::Normal(_)))
                    && !through_symlink(root, &rel.to_path(""));
                if !ok {
                    eprintln!("warning: not removing {}", rel.to_path(root).display());
                }
                ok
            };
            let files = previous
                .files
                .iter()
                .filter(|f| f.extension() == Some(DIAGRAM_EXTENSION))
                .filter(|f| usable(f));
            for rel in files {
                let path = rel.to_path(root);
                match fs::remove_file(&path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        eprintln!("warning: could not remove {}: {}", path.display(), e);
                        // Still ours; try again next run.
                        output.manifest.files.insert(rel.clone());
                    }
                    // Then the directories it leaves empty, up to the output
                    // directory. `remove_dir` stops at one that isn't empty.
                    _ => {
                        let mut dir = rel.parent();
                        while let Some(d) = dir.filter(|d| !d.as_str().is_empty()) {
                            if fs::remove_dir(d.to_path(root)).is_err() {
                                break;
                            }
                            dir = d.parent();
                        }
                    }
                }
            }
        }
        output.save()?;
        Ok(output)
    }

    /// Write the file at `rel`, creating its parents, and record it.
    fn write(&mut self, rel: &Path, content: &str) -> anyhow::Result<PathBuf> {
        if through_symlink(&self.root, rel) {
            anyhow::bail!(
                "refusing to write {}: it is behind a symlink",
                self.root.join(rel).display()
            );
        }
        if let Some(parent) = rel.parent() {
            fs::create_dir_all(self.root.join(parent))?;
        }
        // Recorded before writing, so a write cut short is cleaned up too.
        self.manifest.files.insert(portable(rel)?);
        self.save()?;
        let path = self.root.join(rel);
        fs::write(&path, content)?;
        Ok(path)
    }

    /// Rewrite the manifest in place, through the locked handle.
    fn save(&self) -> anyhow::Result<()> {
        let manifest = format!(
            "{}{}",
            MANIFEST_HEADER,
            toml::to_string_pretty(&self.manifest)?
        );
        let mut file = &self.lock;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(manifest.as_bytes())
            .with_context(|| format!("writing {}", self.manifest_path.display()))?;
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

/// Whether `rel`, or any directory on the way to it from `root`, is a symlink.
fn through_symlink(root: &Path, rel: &Path) -> bool {
    rel.ancestors()
        .filter(|a| !a.as_os_str().is_empty())
        .any(|a| fs::symlink_metadata(root.join(a)).is_ok_and(|m| m.file_type().is_symlink()))
}

/// `rel` as a manifest path, with `/` on every platform.
fn portable(rel: &Path) -> anyhow::Result<RelativePathBuf> {
    RelativePathBuf::from_path(rel)
        .with_context(|| format!("{} can't be recorded in the manifest", rel.display()))
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    // The default config file is optional; one passed with --config isn't.
    let config: Config = match &args.config {
        Some(path) => {
            let content = fs::read_to_string(path)
                .with_context(|| format!("reading config file `{}`", path.display()))?;
            toml::from_str(&content)
                .with_context(|| format!("parsing config file `{}`", path.display()))?
        }
        None if Path::new(DEFAULT_CONFIG).exists() => {
            let content = fs::read_to_string(DEFAULT_CONFIG)?;
            toml::from_str(&content)
                .with_context(|| format!("parsing config file `{}`", DEFAULT_CONFIG))?
        }
        None => Config::default(),
    };

    let output_dir = args.output_dir.unwrap_or(config.output_dir);
    let scan_path = args.scan_path.unwrap_or(config.scan_path);
    let include_guards = args.include_guards.unwrap_or(config.mermaid.include_guards);

    let src_path = scan_path.as_path();
    if !src_path.exists() {
        anyhow::bail!("scan path `{}` does not exist", src_path.display());
    }

    println!(
        "Scanning {} for state_machine! macros and context structs...",
        src_path.display()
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
                Err(e) => eprintln!("warning: skipping part of {}: {}", src_path.display(), e),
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

    // Remove what the previous run generated.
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

        let path = output.write(
            &fsm_output_dir.join(name).with_extension(DIAGRAM_EXTENSION),
            &content,
        )?;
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
            output.write(
                &target_dir.join(sub_name).with_extension(DIAGRAM_EXTENSION),
                &content,
            )?;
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
