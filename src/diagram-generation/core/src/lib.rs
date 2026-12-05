//! Reads `state_machine!` invocations, and the code they call, without
//! compiling it, and draws them as Mermaid state diagrams.

mod grammar;

pub use grammar::{Field, Fsm, Hook, State};
use mermaid_builder::prelude::*;
use mermaid_builder::Error;
use proc_macro2::{Delimiter, LineColumn, TokenStream, TokenTree};
use quote::ToTokens;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use syn::visit::{self, Visit};
/// An error parsing a source file or a `state_machine!`.
pub use syn::Error as ParseError;
use syn::{
    Arm, BinOp, Block, Expr, ExprAssign, ExprCall, ExprClosure, ExprField, ExprForLoop, ExprIf,
    ExprWhile, Ident, ImplItemFn, ItemFn, ItemImpl, ItemStruct, ItemType, Local, Pat, PatIdent,
    Path, PathSegment, ReturnType, Signature, Stmt, TraitItemFn, Type, UnOp,
};

/// Definitions by name. A name defined more than once is ambiguous, and
/// lookups refuse to pick one: guessing the wrong one gives wrong diagrams.
pub struct Definitions<T>(HashMap<String, Vec<T>>);

impl<T> Default for Definitions<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<T> Definitions<T> {
    fn record(&mut self, name: String, definition: T) {
        self.0.entry(name).or_default().push(definition);
    }

    /// Every definition of `name`.
    fn all(&self, name: &str) -> &[T] {
        self.0.get(name).map_or(&[], Vec::as_slice)
    }

    /// The definition of `name`, if there is exactly one.
    fn unique(&self, name: &str) -> Option<&T> {
        match self.all(name) {
            [only] => Some(only),
            _ => None,
        }
    }

    /// The number of names defined.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn ambiguous(&self) -> BTreeSet<&str> {
        self.0
            .iter()
            .filter(|(_, definitions)| definitions.len() > 1)
            .map(|(name, _)| name.as_str())
            .collect()
    }
}

/// What we know about a function that might return a transition.
pub struct FunctionInfo {
    /// Whether its return type mentions `Transition`. Other functions can't
    /// make a state change, so they aren't followed.
    returns_transition: bool,
    params: Vec<Pat>,
    /// Walked at each call site like a `process` block, so the function's
    /// own conditions end up on its edges.
    body: Block,
    /// The type of the `impl` block the function is in, if any. Its `Self::X`
    /// targets are that type's states.
    impl_type: Option<String>,
}

impl FunctionInfo {
    fn new(sig: &Signature, body: &Block, impl_type: Option<String>) -> Self {
        let returns_transition = match &sig.output {
            ReturnType::Type(_, ty) => type_names(ty).iter().any(|n| n == "Transition"),
            ReturnType::Default => false,
        };
        let params = sig
            .inputs
            .iter()
            .filter_map(|arg| match arg {
                syn::FnArg::Typed(p) => Some((*p.pat).clone()),
                syn::FnArg::Receiver(_) => None,
            })
            .collect();
        Self {
            returns_transition,
            params,
            body: body.clone(),
            impl_type,
        }
    }
}

/// The structs, type aliases and functions in the scanned source files.
#[derive(Default)]
pub struct Workspace {
    /// Struct fields by struct name: tuple struct fields are named `0`, `1`, ….
    pub structs: Definitions<HashMap<String, Type>>,
    pub aliases: Definitions<Type>,
    pub functions: Definitions<FunctionInfo>,
}

impl Workspace {
    /// Record the structs, type aliases and functions in `source`, a Rust
    /// source file, and return its `state_machine!` invocations. Fails if
    /// the file isn't valid Rust.
    pub fn scan(&mut self, source: &str) -> syn::Result<Vec<syn::Result<Fsm>>> {
        let file = syn::parse_file(source)?;
        let mut scanner = Scanner {
            workspace: self,
            impl_types: Vec::new(),
            fsms: Vec::new(),
        };
        scanner.visit_file(&file);
        Ok(scanner.fsms)
    }

    /// Definitions ignored because their names are defined more than once.
    pub fn warnings(&self) -> Vec<String> {
        let structs = self.structs.ambiguous().into_iter().map(|name| {
            format!("struct `{name}` is defined more than once; its fields are ignored")
        });
        let aliases =
            self.aliases.ambiguous().into_iter().map(|name| {
                format!("type alias `{name}` is defined more than once; it is ignored")
            });
        structs.chain(aliases).collect()
    }

    /// Add the name of each type `ty` mentions to `found`, following type
    /// aliases: `Option<Box<crate::m::Vol>>` adds `Option`, `Box` and `Vol`.
    fn add_type_names(&self, found: &mut BTreeSet<String>, ty: &Type) {
        for name in type_names(ty) {
            self.add_type_name(found, &name, &mut Vec::new());
        }
    }

    /// Add `name` to `found`, or what it names if it is a type alias.
    /// `following` holds the aliases being followed, so a cycle of aliases
    /// ends at the alias that repeats.
    fn add_type_name(&self, found: &mut BTreeSet<String>, name: &str, following: &mut Vec<String>) {
        match self.aliases.unique(name) {
            Some(ty) if !following.iter().any(|f| f == name) => {
                following.push(name.to_string());
                for name in type_names(ty) {
                    self.add_type_name(found, &name, following);
                }
                following.pop();
            }
            _ => {
                found.insert(name.to_string());
            }
        }
    }
}

struct Scanner<'a> {
    workspace: &'a mut Workspace,
    /// The types of the `impl` blocks being visited, innermost last.
    impl_types: Vec<Option<String>>,
    fsms: Vec<syn::Result<Fsm>>,
}

impl Scanner<'_> {
    fn record_function(&mut self, sig: &Signature, body: &Block) {
        let impl_type = self.impl_types.last().cloned().flatten();
        self.workspace.functions.record(
            sig.ident.to_string(),
            FunctionInfo::new(sig, body, impl_type),
        );
    }
}

impl<'ast> Visit<'ast> for Scanner<'_> {
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        // Matched by the last segment, so `typed_fsm::state_machine!` counts.
        if mac
            .path
            .segments
            .last()
            .is_some_and(|s| s.ident == "state_machine")
        {
            self.fsms.push(mac.parse_body());
        }
    }

    fn visit_item_struct(&mut self, item: &'ast ItemStruct) {
        let fields = item
            .fields
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let name = f.ident.as_ref().map_or(i.to_string(), Ident::to_string);
                (name, f.ty.clone())
            })
            .collect();
        self.workspace
            .structs
            .record(item.ident.to_string(), fields);
        visit::visit_item_struct(self, item);
    }

    fn visit_item_type(&mut self, item: &'ast ItemType) {
        self.workspace
            .aliases
            .record(item.ident.to_string(), (*item.ty).clone());
        visit::visit_item_type(self, item);
    }

    fn visit_item_impl(&mut self, item: &'ast ItemImpl) {
        self.impl_types
            .push(type_names(&item.self_ty).into_iter().next());
        visit::visit_item_impl(self, item);
        self.impl_types.pop();
    }

    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        self.record_function(&item.sig, &item.block);
        visit::visit_item_fn(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast ImplItemFn) {
        self.record_function(&item.sig, &item.block);
        visit::visit_impl_item_fn(self, item);
    }

    fn visit_trait_item_fn(&mut self, item: &'ast TraitItemFn) {
        if let Some(body) = &item.default {
            self.record_function(&item.sig, body);
        }
        visit::visit_trait_item_fn(self, item);
    }
}

/// The names of the types `ty` mentions, outermost first: the CamelCase
/// path segments, since module segments are lowercase.
fn type_names(ty: &Type) -> Vec<String> {
    struct Names(Vec<String>);
    impl<'ast> Visit<'ast> for Names {
        fn visit_path_segment(&mut self, segment: &'ast PathSegment) {
            let name = segment.ident.to_string();
            if name.starts_with(char::is_uppercase) && name != "Self" {
                self.0.push(name);
            }
            visit::visit_path_segment(self, segment);
        }
    }
    let mut names = Names(Vec::new());
    names.visit_type(ty);
    names.0
}

/// Label text for `node` as it is written in the source. Comments are left
/// out, a gap or line break between tokens becomes one space, a `{` after a
/// gap starts a new line, and trailing commas are dropped. A token starting
/// at a position in `words` (the first character of `&&` or `||`) is written
/// as that word, in place of both characters.
fn source_text(node: &impl ToTokens, words: &HashMap<LineColumn, &str>) -> String {
    struct Writer<'a> {
        out: String,
        end: Option<LineColumn>,
        words: &'a HashMap<LineColumn, &'a str>,
        skip_next: bool,
        space_next: bool,
    }
    impl Writer<'_> {
        fn push(&mut self, start: LineColumn, end: LineColumn, text: &str, separator: char) {
            if self.space_next || self.end.is_some_and(|e| e != start) {
                self.out.push(separator);
            }
            self.space_next = false;
            self.out.push_str(text);
            self.end = Some(end);
        }

        fn write(&mut self, tokens: TokenStream) {
            let tokens: Vec<TokenTree> = tokens.into_iter().collect();
            let trailing_comma =
                matches!(tokens.last(), Some(TokenTree::Punct(p)) if p.as_char() == ',');
            let count = tokens.len() - usize::from(trailing_comma);
            for token in tokens.into_iter().take(count) {
                let span = token.span();
                match token {
                    TokenTree::Group(group) => {
                        let (open, close, separator) = match group.delimiter() {
                            Delimiter::Parenthesis => ("(", ")", ' '),
                            Delimiter::Brace => ("{", "}", '\n'),
                            Delimiter::Bracket => ("[", "]", ' '),
                            Delimiter::None => ("", "", ' '),
                        };
                        let (o, c) = (group.span_open(), group.span_close());
                        self.push(o.start(), o.end(), open, separator);
                        self.write(group.stream());
                        self.push(c.start(), c.end(), close, ' ');
                    }
                    _ if self.skip_next => {
                        self.skip_next = false;
                        self.end = Some(span.end());
                    }
                    token => match self.words.get(&span.start()) {
                        Some(word) => {
                            self.out.push(' ');
                            self.out.push_str(word);
                            self.skip_next = true;
                            self.space_next = true;
                        }
                        None => self.push(span.start(), span.end(), &token.to_string(), ' '),
                    },
                }
            }
        }
    }
    let mut writer = Writer {
        out: String::new(),
        end: None,
        words,
        skip_next: false,
        space_next: false,
    };
    writer.write(node.to_token_stream());
    writer.out
}

/// Label text for an expression, with the logical operators `&&` and `||`
/// written `and` and `or`. Closure pipes (`|x|`, `|| x`) and double
/// references (`&&x`) aren't operators, so they are kept.
fn label_text(expr: &Expr) -> String {
    struct Logical(HashMap<LineColumn, &'static str>);
    impl<'ast> Visit<'ast> for Logical {
        fn visit_bin_op(&mut self, op: &'ast BinOp) {
            match op {
                BinOp::And(t) => self.0.insert(t.spans[0].start(), "and"),
                BinOp::Or(t) => self.0.insert(t.spans[0].start(), "or"),
                _ => None,
            };
        }
    }
    let mut logical = Logical(HashMap::new());
    logical.visit_expr(expr);
    source_text(expr, &logical.0)
}

/// Label text for a pattern.
fn pattern_text(pat: &Pat) -> String {
    source_text(pat, &HashMap::new())
}

/// A guard: a condition an edge is taken under.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Guard {
    text: String,
    /// Whether the condition is an `||`, which needs parentheses when it is
    /// joined with other guards.
    is_or: bool,
}

impl Guard {
    fn new(cond: &Expr) -> Self {
        Self {
            text: label_text(cond),
            is_or: matches!(cond, Expr::Binary(b) if matches!(b.op, BinOp::Or(_))),
        }
    }
}

/// A transition's label as two structured lists. Built up during extraction,
/// rendered to Mermaid at the end.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
struct TransitionLabel {
    /// Event-side fragments: patterns like `Event::Press`, `Idle`, or
    /// `let Event::X = evt`. Joined with a single space at render time.
    events: Vec<String>,
    /// Joined with ` and ` at render time and wrapped in `[ if … ]`.
    guards: Vec<Guard>,
}

impl TransitionLabel {
    fn is_empty(&self) -> bool {
        self.events.is_empty() && self.guards.is_empty()
    }

    fn push_event(&mut self, s: String) {
        if !s.is_empty() {
            self.events.push(s);
        }
    }
}

/// Render a [`TransitionLabel`] for a Mermaid edge, with its guards on their
/// own line.
///
/// The result is plain text: `mermaid-builder` escapes reserved characters and
/// writes `\n` as `<br>`, so escaping here would double-escape the label.
fn format_label_for_mermaid(label: &TransitionLabel) -> String {
    if label.is_empty() {
        // Mermaid requires *some* label text on an edge; use `*` as the
        // "no specific trigger" marker.
        return "*".to_string();
    }
    let events = label.events.join(" ");
    if label.guards.is_empty() {
        return events;
    }
    let several = label.guards.len() > 1;
    let guards: Vec<String> = label
        .guards
        .iter()
        .map(|g| match several && g.is_or {
            true => format!("({})", g.text),
            false => g.text.clone(),
        })
        .collect();
    let guards = guards.join(" and ");
    if events.is_empty() {
        format!("[ if {guards} ]")
    } else {
        format!("{events}\n[ if {guards} ]")
    }
}

/// Split a condition on its top-level `&&`s: `a && let P = x && b` →
/// `[a, let P = x, b]`. A condition without `&&` is returned whole.
fn and_chain(expr: &Expr) -> Vec<&Expr> {
    match expr {
        Expr::Binary(bin) if matches!(bin.op, BinOp::And(_)) => {
            let mut parts = and_chain(&bin.left);
            parts.extend(and_chain(&bin.right));
            parts
        }
        _ => vec![expr],
    }
}

/// Negate an `if` condition for its `else` side: `a` → `!a`, `!a` → `a`,
/// and anything with an operator → `!(…)`.
fn negate_condition(cond: &Expr) -> Guard {
    let text = match cond {
        Expr::Unary(u) if matches!(u.op, UnOp::Not(_)) => label_text(&u.expr),
        Expr::Path(_)
        | Expr::Field(_)
        | Expr::MethodCall(_)
        | Expr::Call(_)
        | Expr::Index(_)
        | Expr::Paren(_)
        | Expr::Lit(_) => format!("!{}", label_text(cond)),
        _ => format!("!({})", label_text(cond)),
    };
    Guard { text, is_or: false }
}

/// Whether a block always leaves the function, as in `{ return x; }` or
/// `{ log(); panic!(); }`.
fn block_diverges(block: &Block) -> bool {
    let is_panic = |path: &Path| {
        path.segments.last().is_some_and(|s| {
            ["panic", "unreachable", "todo", "unimplemented"]
                .iter()
                .any(|m| s.ident == m)
        })
    };
    match block.stmts.last() {
        Some(Stmt::Expr(Expr::Return(_), _)) => true,
        Some(Stmt::Expr(Expr::Macro(m), _)) => is_panic(&m.mac.path),
        Some(Stmt::Macro(m)) => is_panic(&m.mac.path),
        Some(Stmt::Expr(Expr::Block(b), _)) => block_diverges(&b.block),
        _ => false,
    }
}

/// The names a pattern binds.
fn bound_names(pat: &Pat) -> Vec<String> {
    struct Names(Vec<String>);
    impl<'ast> Visit<'ast> for Names {
        fn visit_pat_ident(&mut self, p: &'ast PatIdent) {
            self.0.push(p.ident.to_string());
            visit::visit_pat_ident(self, p);
        }
    }
    let mut names = Names(Vec::new());
    names.visit_pat(pat);
    names.0
}

const PATTERN_BINDING: &str = "is a parameter or pattern binding";

/// What a local variable is known to hold.
#[derive(Clone)]
enum Binding {
    /// Set by `let` to `value`, which refers to the first `scope` locals.
    Value { value: Box<Expr>, scope: usize },
    /// Not a single known value, and why.
    Unknown(&'static str),
}

/// Where the code being walked sits.
#[derive(Clone, Copy)]
enum Mode {
    /// Ordinary code: transitions can be anywhere in it.
    Code,
    /// The argument of `Transition::To`: each value it can evaluate to is
    /// a target.
    Target,
}

struct TransitionInfo {
    source: String,
    target: String,
    label: TransitionLabel,
}

/// Works out the transitions of one state's `process` hook.
struct TransitionExtractor<'a> {
    fsm_name: String,
    source_state: String,
    include_guards: bool,
    functions: &'a Definitions<FunctionInfo>,
    /// The label of edges found at the current point of the walk.
    label: TransitionLabel,
    /// Local variables in scope, innermost last.
    locals: Vec<(String, Binding)>,
    /// Functions being walked, innermost last, with the type of their `impl`.
    following: Vec<(String, Option<String>)>,
    transitions: Vec<TransitionInfo>,
    /// Edges that had to be left out, and why.
    warnings: Vec<String>,
}

impl<'a> TransitionExtractor<'a> {
    fn new(fsm: &Fsm, state: &State, include_guards: bool, workspace: &'a Workspace) -> Self {
        let mut extractor = Self {
            fsm_name: fsm.name.to_string(),
            source_state: state.name.to_string(),
            include_guards,
            functions: &workspace.functions,
            label: TransitionLabel::default(),
            locals: Vec::new(),
            following: Vec::new(),
            transitions: Vec::new(),
            warnings: Vec::new(),
        };
        for param in &state.process.params {
            extractor
                .locals
                .push((param.to_string(), Binding::Unknown(PATTERN_BINDING)));
        }
        extractor.visit_block(&state.process.body);
        extractor
    }

    /// Run `walk`, then restore the label and the locals in scope.
    fn scoped(&mut self, walk: impl FnOnce(&mut Self)) {
        let (label, scope) = (self.label.clone(), self.locals.len());
        walk(self);
        self.label = label;
        self.locals.truncate(scope);
    }

    /// Run `walk` in a function with parameters `params`: the caller's locals
    /// aren't in scope there.
    fn in_function<'p>(
        &mut self,
        params: impl IntoIterator<Item = &'p Pat>,
        walk: impl FnOnce(&mut Self),
    ) {
        let caller_locals = std::mem::take(&mut self.locals);
        for param in params {
            self.bind_pattern(param);
        }
        walk(self);
        self.locals = caller_locals;
    }

    fn bind_pattern(&mut self, pat: &Pat) {
        for name in bound_names(pat) {
            self.locals.push((name, Binding::Unknown(PATTERN_BINDING)));
        }
    }

    fn bind_local(&mut self, local: &Local) {
        let pat = match &local.pat {
            Pat::Type(p) => &*p.pat,
            pat => pat,
        };
        let binding = match (pat, &local.init) {
            (Pat::Ident(p), _) if p.mutability.is_some() => Binding::Unknown("is mutable"),
            (Pat::Ident(_), None) => Binding::Unknown("is assigned later"),
            (Pat::Ident(_), Some(init)) if init.diverge.is_none() => Binding::Value {
                value: init.expr.clone(),
                scope: self.locals.len(),
            },
            _ => Binding::Unknown("comes from a pattern"),
        };
        for name in bound_names(pat) {
            self.locals.push((name, binding.clone()));
        }
    }

    fn lookup(&self, name: &str) -> Binding {
        self.locals.iter().rev().find(|(n, _)| n == name).map_or(
            Binding::Unknown("isn't set by a `let` in scope"),
            |(_, b)| b.clone(),
        )
    }

    fn descend(&mut self, mode: Mode, expr: &Expr) {
        match mode {
            Mode::Code => self.visit_expr(expr),
            Mode::Target => self.emit_targets(expr),
        }
    }

    /// Visit a block's statements in order. After an early exit such as
    /// `if !ok { return Transition::None; }`, the rest of the block only runs
    /// when the condition is false, so its transitions get that as a guard.
    fn walk_block(&mut self, block: &Block) {
        self.scoped(|this| {
            for stmt in &block.stmts {
                this.visit_stmt(stmt);
                let Stmt::Expr(Expr::If(it), _) = stmt else {
                    continue;
                };
                let has_let = and_chain(&it.cond)
                    .iter()
                    .any(|p| matches!(p, Expr::Let(_)));
                if this.include_guards
                    && it.else_branch.is_none()
                    && !has_let
                    && block_diverges(&it.then_branch)
                {
                    this.label.guards.push(negate_condition(&it.cond));
                }
            }
        });
    }

    /// Visit a match arm's body with its pattern pushed as an event and its
    /// guard as a guard.
    fn walk_arm(&mut self, arm: &Arm, mode: Mode) {
        let (pat, guard) = match &arm.pat {
            Pat::Guard(g) => (&*g.pat, Some(&*g.guard)),
            pat => (pat, None),
        };
        self.scoped(|this| {
            this.label.push_event(pattern_text(pat));
            if let (true, Some(guard)) = (this.include_guards, guard) {
                this.label.guards.push(Guard::new(guard));
            }
            this.bind_pattern(pat);
            this.descend(mode, &arm.body);
        });
    }

    /// Visit an `if`'s branches: the then-branch under its condition, the
    /// else-branch under the negated condition.
    fn walk_if(&mut self, it: &ExprIf, mode: Mode) {
        // A function called in the condition can supply the transition, as
        // in `if let Some(t) = check(ctx) { return t; }`.
        self.visit_expr(&it.cond);

        // A `let` (`if let P = x`, or a let-chain `if let P = x && c`) is an
        // event, like a match-arm pattern, kept regardless of
        // `include_guards`. Any other condition is a guard.
        let (lets, guards): (Vec<&Expr>, Vec<&Expr>) = and_chain(&it.cond)
            .into_iter()
            .partition(|p| matches!(p, Expr::Let(_)));

        self.scoped(|this| {
            for part in &lets {
                this.label.push_event(label_text(part));
            }
            if this.include_guards {
                if lets.is_empty() {
                    // The whole condition, so it keeps its own `and`/`or`.
                    this.label.guards.push(Guard::new(&it.cond));
                } else {
                    for part in &guards {
                        this.label.guards.push(Guard::new(part));
                    }
                }
            }
            for part in &lets {
                if let Expr::Let(l) = part {
                    this.bind_pattern(&l.pat);
                }
            }
            match mode {
                Mode::Code => this.visit_block(&it.then_branch),
                Mode::Target => this.emit_block(&it.then_branch),
            }
        });

        // The else branch runs when the condition is false. That can be
        // stated only for a plain condition; a `let` that didn't match adds
        // nothing.
        if let Some((_, else_branch)) = &it.else_branch {
            self.scoped(|this| {
                if lets.is_empty() && this.include_guards {
                    this.label.guards.push(negate_condition(&it.cond));
                }
                this.descend(mode, else_branch);
            });
        }
    }

    /// Emit the targets of a block in a `Transition::To` argument: those of
    /// its final expression.
    fn emit_block(&mut self, block: &Block) {
        self.scoped(|this| {
            for stmt in &block.stmts {
                match stmt {
                    Stmt::Local(local) => this.bind_local(local),
                    Stmt::Expr(tail, None) => this.emit_targets(tail),
                    _ => {}
                }
            }
        });
    }

    /// Emit an edge for each state the argument of `Transition::To` can
    /// evaluate to, including `if`/`match`/block expressions such as
    /// `Transition::To(if ok { F::Done } else { F::Fail })`.
    fn emit_targets(&mut self, expr: &Expr) {
        match expr {
            Expr::If(it) => self.walk_if(it, Mode::Target),
            Expr::Match(it) => {
                for arm in &it.arms {
                    self.walk_arm(arm, Mode::Target);
                }
            }
            Expr::Block(b) => self.emit_block(&b.block),
            Expr::Paren(p) => self.emit_targets(&p.expr),
            _ => {
                if let Some(target) = self.target_state(expr) {
                    self.transitions.push(TransitionInfo {
                        source: self.source_state.clone(),
                        target,
                        label: self.label.clone(),
                    });
                    return;
                }
                let local = match expr {
                    Expr::Path(p) => p
                        .path
                        .get_ident()
                        .map(Ident::to_string)
                        .filter(|n| n.starts_with(|c: char| c.is_lowercase() || c == '_')),
                    _ => None,
                };
                match local.map(|name| (self.lookup(&name), name)) {
                    Some((Binding::Value { value, scope }, _)) => {
                        // Worked out with the locals in scope where it was set.
                        let inner = self.locals.split_off(scope);
                        self.emit_targets(&value);
                        self.locals.extend(inner);
                    }
                    Some((Binding::Unknown(why), name)) => self.warn(format!(
                        "can't tell which state `Transition::To({name})` goes to: `{name}` {why}; edge omitted"
                    )),
                    None => {
                        if self.owns(expr) {
                            self.warn(format!(
                                "can't tell which state `Transition::To({})` goes to; edge omitted",
                                label_text(expr)
                            ))
                        }
                    }
                }
            }
        }
    }

    fn warn(&mut self, message: String) {
        let message = match self.following.last() {
            Some((helper, _)) => format!("in helper `{}`: {}", helper, message),
            None => message,
        };
        if !self.warnings.contains(&message) {
            self.warnings.push(message);
        }
    }

    /// Whether a `Transition::To` argument that isn't a plain local could be
    /// one of this FSM's states: inside a helper, paths naming another type's
    /// states belong to another FSM and are skipped silently.
    fn owns(&self, expr: &Expr) -> bool {
        self.following.is_empty() || self.path_owner_ok(expr).unwrap_or(true)
    }

    /// For a variant path inside a helper, whether it names this FSM's
    /// states (`Fsm::X`, or `Self::X` in `impl Fsm`). `None` when `expr`
    /// isn't a path, or has no qualifier to judge by.
    fn path_owner_ok(&self, expr: &Expr) -> Option<bool> {
        let segments = &variant_path(expr)?.segments;
        let owner = &segments.iter().nth_back(1)?.ident;
        let impl_type = self.following.last().and_then(|(_, t)| t.as_deref());
        Some(
            *owner == self.fsm_name
                || (owner == "Self" && impl_type == Some(self.fsm_name.as_str())),
        )
    }

    /// The state a `Transition::To` argument names, as in `Self::Idle`,
    /// `Self::Running(0)` or `Self::Running { speed }`. Anything else, such
    /// as `helper()` or `self.next()`, names no state.
    fn target_state(&self, expr: &Expr) -> Option<String> {
        let last = variant_path(expr)?.segments.last()?.ident.to_string();
        // Variants start uppercase; functions and locals lowercase.
        if !last.starts_with(char::is_uppercase) || last == self.fsm_name || last == "Self" {
            return None;
        }
        if !self.following.is_empty() && self.path_owner_ok(expr) == Some(false) {
            return None;
        }
        Some(last)
    }

    /// Follow a function call into the function's body, and walk it like a
    /// `process` block, so its own conditions become guards. The function
    /// is followed only when:
    ///
    /// 1. The name resolves to **exactly one** definition of the type the
    ///    call is qualified with. A name defined several times is skipped,
    ///    with a warning if any of them returns `Transition`; guessing gives
    ///    phantom edges.
    /// 2. It returns `Transition<...>`. Other functions can't make a state
    ///    change.
    ///
    /// Every call site is followed, so a helper called from two match arms
    /// yields an edge per arm. A helper already being followed (recursion)
    /// is not entered again.
    fn follow_function(&mut self, name: &str, owner: Option<&str>) {
        let functions = self.functions;
        let candidates: Vec<&'a FunctionInfo> = functions
            .all(name)
            .iter()
            .filter(|f| f.impl_type.as_deref() == owner)
            .collect();
        let info = match candidates.as_slice() {
            [] => return,
            [only] => *only,
            several => {
                if several.iter().any(|f| f.returns_transition) {
                    self.warn(format!(
                        "helper `{}` is defined {} times, so its transitions are omitted",
                        name,
                        several.len()
                    ));
                }
                return;
            }
        };
        if !info.returns_transition || self.following.iter().any(|(f, _)| f == name) {
            return;
        }

        self.following
            .push((name.to_string(), info.impl_type.clone()));
        self.scoped(|this| {
            if this.label.is_empty() {
                this.label.push_event(format!("(via {})", name));
            }
            this.in_function(&info.params, |this| this.visit_block(&info.body));
        });
        self.following.pop();
    }
}

impl<'ast> Visit<'ast> for TransitionExtractor<'_> {
    fn visit_block(&mut self, block: &'ast Block) {
        self.walk_block(block);
    }

    fn visit_local(&mut self, local: &'ast Local) {
        if let Some(init) = &local.init {
            self.visit_expr(&init.expr);
            if let Some((_, diverge)) = &init.diverge {
                self.visit_expr(diverge);
            }
        }
        self.bind_local(local);
    }

    fn visit_arm(&mut self, arm: &'ast Arm) {
        self.walk_arm(arm, Mode::Code);
    }

    fn visit_expr_if(&mut self, it: &'ast ExprIf) {
        self.walk_if(it, Mode::Code);
    }

    fn visit_expr_closure(&mut self, closure: &'ast ExprClosure) {
        self.scoped(|this| {
            for param in &closure.inputs {
                this.bind_pattern(param);
            }
            this.visit_expr(&closure.body);
        });
    }

    fn visit_expr_for_loop(&mut self, it: &'ast ExprForLoop) {
        self.visit_expr(&it.expr);
        self.scoped(|this| {
            this.bind_pattern(&it.pat);
            this.visit_block(&it.body);
        });
    }

    fn visit_expr_while(&mut self, it: &'ast ExprWhile) {
        self.visit_expr(&it.cond);
        self.scoped(|this| {
            for part in and_chain(&it.cond) {
                if let Expr::Let(l) = part {
                    this.bind_pattern(&l.pat);
                }
            }
            this.visit_block(&it.body);
        });
    }

    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        // A nested function doesn't see the enclosing locals.
        self.in_function([], |this| visit::visit_item_fn(this, item));
    }

    fn visit_expr_call(&mut self, call: &'ast ExprCall) {
        if let Expr::Path(p) = &*call.func {
            let segments: Vec<String> = p
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            match segments.as_slice() {
                [.., a, b] if a == "Transition" && b == "To" => {
                    if let Some(arg) = call.args.first() {
                        self.emit_targets(arg);
                    }
                }
                [.., name] => {
                    // `X::new()` is `new` in an `impl X`; `helper::<T>(ctx)`
                    // and `module::helper(ctx)` are free functions.
                    let owner = segments
                        .iter()
                        .nth_back(1)
                        .filter(|n| n.starts_with(char::is_uppercase))
                        .map(|n| if n == "Self" { &self.fsm_name } else { n })
                        .cloned();
                    self.follow_function(name, owner.as_deref());
                }
                [] => {}
            }
        }
        visit::visit_expr_call(self, call);
    }
}

/// The path of a variant, as in `F::Idle`, `F::Running(0)` or
/// `F::Running { speed }`.
fn variant_path(expr: &Expr) -> Option<&Path> {
    match expr {
        Expr::Path(p) => Some(&p.path),
        Expr::Call(c) => match &*c.func {
            Expr::Path(p) => Some(&p.path),
            _ => None,
        },
        Expr::Struct(s) => Some(&s.path),
        _ => None,
    }
}

/// Problems found while working out `fsm`'s transitions, as messages: each
/// one is an edge its diagrams leave out.
pub fn transition_warnings(fsm: &Fsm, workspace: &Workspace) -> Vec<String> {
    let states: HashSet<String> = fsm.states.iter().map(|s| s.name.to_string()).collect();
    let mut warnings = Vec::new();
    for state in &fsm.states {
        let extractor = TransitionExtractor::new(fsm, state, false, workspace);
        for w in extractor.warnings {
            warnings.push(format!("state `{}`: {}", state.name, w));
        }
        for t in extractor.transitions {
            if !states.contains(&t.target) {
                let w = format!(
                    "state `{}`: `{}` is not a state of `{}`; edge omitted",
                    state.name, t.target, fsm.name
                );
                if !warnings.contains(&w) {
                    warnings.push(w);
                }
            }
        }
    }
    warnings
}

/// `e` without surrounding parentheses, `*` and `&`: `(*ctx)` → `ctx`.
fn strip_derefs(e: &Expr) -> &Expr {
    match e {
        Expr::Paren(p) => strip_derefs(&p.expr),
        Expr::Unary(u) if matches!(u.op, UnOp::Deref(_)) => strip_derefs(&u.expr),
        Expr::Reference(r) => strip_derefs(&r.expr),
        _ => e,
    }
}

/// The types a hook names in paths, and the fields of its context parameter
/// it uses: the sub-FSMs it may run.
struct HookUses<'a> {
    ctx: &'a Ident,
    types: BTreeSet<String>,
    context_fields: BTreeSet<String>,
}

impl<'ast> Visit<'ast> for HookUses<'_> {
    fn visit_path(&mut self, path: &'ast Path) {
        // Every CamelCase segment of a path with a qualifier counts, so
        // module-qualified paths (`sub::ChildFsm::Idle`) are found. A final
        // segment after a CamelCase one is the variant in `Type::Variant`.
        // A bare `Idle` is most often a variant pattern, so it doesn't count.
        // Whether a name is a known FSM is decided by the caller.
        let segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        let is_camel = |s: &str| s.starts_with(char::is_uppercase);
        if segments.len() > 1 {
            for (i, segment) in segments.iter().enumerate() {
                let is_variant = i + 1 == segments.len() && is_camel(&segments[i - 1]);
                if is_camel(segment) && !is_variant {
                    self.types.insert(segment.clone());
                }
            }
        }
        visit::visit_path(self, path);
    }

    fn visit_expr_field(&mut self, field: &'ast ExprField) {
        if let Expr::Path(receiver) = strip_derefs(&field.base) {
            if receiver.path.is_ident(self.ctx) {
                let name = match &field.member {
                    syn::Member::Named(ident) => ident.to_string(),
                    syn::Member::Unnamed(index) => index.index.to_string(),
                };
                self.context_fields.insert(name);
            }
        }
        visit::visit_expr_field(self, field);
    }

    fn visit_expr_assign(&mut self, assign: &'ast ExprAssign) {
        // Assigning a field (`ctx.child = None;`) doesn't run the sub-FSM it
        // holds, so it isn't a use.
        match &*assign.left {
            Expr::Field(field) => self.visit_expr(&field.base),
            left => self.visit_expr(left),
        }
        self.visit_expr(&assign.right);
    }
}

/// Every type name a state refers to: the types of its fields, types named
/// in its hooks, and the types of the context fields its hooks use. Callers
/// keep the names of known FSMs.
fn referenced_in_state(fsm: &Fsm, state: &State, workspace: &Workspace) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for field in &state.fields {
        workspace.add_type_names(&mut found, &field.ty);
    }
    let mut context_types = BTreeSet::new();
    workspace.add_type_names(&mut context_types, &fsm.context);
    for hook in state.hooks() {
        let mut uses = HookUses {
            ctx: &hook.params[0],
            types: BTreeSet::new(),
            context_fields: BTreeSet::new(),
        };
        uses.visit_block(&hook.body);
        for name in &uses.types {
            workspace.add_type_name(&mut found, name, &mut Vec::new());
        }
        let context_structs = context_types
            .iter()
            .filter_map(|name| workspace.structs.unique(name));
        for fields in context_structs {
            for ty in uses.context_fields.iter().filter_map(|f| fields.get(f)) {
                workspace.add_type_names(&mut found, ty);
            }
        }
    }
    found
}

/// Every type name `fsm` refers to, in any state. See [`referenced_in_state`].
fn collect_referenced_fsms(fsm: &Fsm, workspace: &Workspace) -> BTreeSet<String> {
    fsm.states
        .iter()
        .flat_map(|state| referenced_in_state(fsm, state, workspace))
        .collect()
}

/// How the FSMs found nest in each other.
pub struct Hierarchy<'a> {
    workspace: &'a Workspace,
    /// The FSMs whose names are defined once. FSMs are referenced by bare
    /// name, so an FSM whose name is defined more than once can't be
    /// resolved: it is never nested, and drawn as a root of its own.
    pub unique: HashMap<String, &'a Fsm>,
    /// Names defined more than once, with the indices of their FSMs.
    pub duplicates: BTreeMap<String, Vec<usize>>,
    /// Indices of the FSMs to draw as diagrams of their own: those no other
    /// FSM nests, then one FSM per cycle of FSMs that only nest each other,
    /// the first by name, so none is left out.
    pub roots: Vec<usize>,
}

impl<'a> Hierarchy<'a> {
    pub fn new(fsms: &'a [Fsm], workspace: &'a Workspace) -> Self {
        let mut by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (i, fsm) in fsms.iter().enumerate() {
            by_name.entry(fsm.name.to_string()).or_default().push(i);
        }
        let (unique, duplicates): (BTreeMap<_, _>, BTreeMap<_, _>) = by_name
            .into_iter()
            .partition(|(_, indices)| indices.len() == 1);
        let mut hierarchy = Self {
            workspace,
            unique: unique
                .iter()
                .map(|(name, indices)| (name.clone(), &fsms[indices[0]]))
                .collect(),
            duplicates,
            roots: Vec::new(),
        };

        let nested: HashSet<String> = fsms
            .iter()
            .flat_map(|fsm| hierarchy.sub_fsms(fsm))
            .collect();
        hierarchy.roots = (0..fsms.len())
            .filter(|&i| !nested.contains(&fsms[i].name.to_string()))
            .collect();

        let mut drawn = BTreeSet::new();
        for &i in &hierarchy.roots {
            drawn.insert(fsms[i].name.to_string());
            drawn.extend(hierarchy.sub_fsms(&fsms[i]));
        }
        for (name, indices) in &unique {
            if drawn.insert(name.clone()) {
                drawn.extend(hierarchy.sub_fsms(&fsms[indices[0]]));
                hierarchy.roots.push(indices[0]);
            }
        }
        hierarchy
    }

    /// The names of the FSMs nested in `fsm`, at any depth, other than `fsm`.
    pub fn sub_fsms(&self, fsm: &Fsm) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut pending = vec![fsm];
        while let Some(fsm) = pending.pop() {
            for name in collect_referenced_fsms(fsm, self.workspace) {
                if let Some(sub) = self.unique.get(&name) {
                    if found.insert(name) {
                        pending.push(sub);
                    }
                }
            }
        }
        found.remove(&fsm.name.to_string());
        found
    }
}

/// For nesting sub-FSMs: every FSM by name, and the FSMs on the path from
/// the root diagram, which aren't nested again.
struct Nesting<'a, 'b> {
    fsms: &'a HashMap<String, &'a Fsm>,
    ancestors: &'b mut Vec<String>,
}

fn build_diagram(
    fsm: &Fsm,
    mut nesting: Option<&mut Nesting>,
    include_guards: bool,
    workspace: &Workspace,
) -> Result<StateDiagramBuilder, Error> {
    let mut builder = diagram_builder()?;
    let mut nodes = HashMap::new();
    let mut edges = Vec::new();

    for state in &fsm.states {
        let name = state.name.to_string();
        let mut node = StateNodeBuilder::default().label(&name)?;
        if let Some(nesting) = nesting.as_deref_mut() {
            let inner = nested_diagram(fsm, state, nesting, include_guards, workspace)?;
            if let Some(inner) = inner {
                node = node.inner_diagram(inner)?;
            }
        }
        nodes.insert(name, builder.node(node)?);
        edges.extend(TransitionExtractor::new(fsm, state, include_guards, workspace).transitions);
    }

    for edge in edges {
        if let (Some(src), Some(dst)) = (nodes.get(&edge.source), nodes.get(&edge.target)) {
            builder.edge(
                StateEdgeBuilder::default()
                    .source(src.clone())?
                    .destination(dst.clone())?
                    .label(format_label_for_mermaid(&edge.label))?,
            )?;
        }
    }
    Ok(builder)
}

/// The diagram drawn inside `state`: the sub-FSMs it runs.
fn nested_diagram(
    fsm: &Fsm,
    state: &State,
    nesting: &mut Nesting,
    include_guards: bool,
    workspace: &Workspace,
) -> Result<Option<StateDiagram>, Error> {
    let mut inner = Vec::new();
    for name in referenced_in_state(fsm, state, workspace) {
        // FSMs that refer to each other would otherwise recurse forever.
        if nesting.ancestors.contains(&name) {
            continue;
        }
        if let Some(sub) = nesting.fsms.get(&name) {
            nesting.ancestors.push(name.clone());
            let diagram = build_diagram(sub, Some(&mut *nesting), include_guards, workspace);
            nesting.ancestors.pop();
            inner.push((name, StateDiagram::from(diagram?)));
        }
    }

    // A state holds one inner diagram. With several sub-FSMs, nest each in
    // its own state named after the FSM.
    if inner.len() < 2 {
        return Ok(inner.pop().map(|(_, diagram)| diagram));
    }
    let mut wrapper = diagram_builder()?;
    for (name, diagram) in inner {
        wrapper.node(
            StateNodeBuilder::default()
                .label(&name)?
                .inner_diagram(diagram)?,
        )?;
    }
    Ok(Some(StateDiagram::from(wrapper)))
}

/// A diagram drawn top to bottom, Mermaid's default for state diagrams.
/// `mermaid-builder` writes the direction of every diagram, nested ones
/// included.
fn diagram_builder() -> Result<StateDiagramBuilder, Error> {
    StateDiagramBuilder::default().configuration(
        StateDiagramConfigurationBuilder::default().direction(Direction::TopToBottom),
    )
}

fn render(builder: StateDiagramBuilder) -> String {
    StateDiagram::from(builder).to_string()
}

/// `fsm` as a Mermaid state diagram, without sub-FSMs.
pub fn generate_mermaid_simple(
    fsm: &Fsm,
    include_guards: bool,
    workspace: &Workspace,
) -> Result<String, Error> {
    Ok(render(build_diagram(fsm, None, include_guards, workspace)?))
}

/// `fsm` as a Mermaid state diagram, with the FSMs in `fsms` that its states
/// run drawn inside them.
pub fn generate_mermaid_hierarchical(
    fsm: &Fsm,
    fsms: &HashMap<String, &Fsm>,
    include_guards: bool,
    workspace: &Workspace,
) -> Result<String, Error> {
    let mut nesting = Nesting {
        fsms,
        ancestors: &mut vec![fsm.name.to_string()],
    };
    Ok(render(build_diagram(
        fsm,
        Some(&mut nesting),
        include_guards,
        workspace,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    /// The workspace `src` makes, and its `state_machine!`s.
    fn scan(src: &str) -> (Workspace, Vec<Fsm>) {
        let mut workspace = Workspace::default();
        let fsms = workspace
            .scan(src)
            .expect("fixture should be valid Rust")
            .into_iter()
            .map(|fsm| fsm.expect("macro should parse"))
            .collect();
        (workspace, fsms)
    }

    /// The first `state_machine!` in `src`.
    fn fsm(src: &str) -> Fsm {
        scan(src).1.remove(0)
    }

    /// The workspace made from `src`, for the functions and types it defines.
    fn workspace(src: &str) -> Workspace {
        scan(src).0
    }

    /// The error parsing the `state_machine!` in `src`.
    fn parse_error(src: &str) -> String {
        match Workspace::default()
            .scan(src)
            .expect("fixture should be valid Rust")
            .remove(0)
        {
            Ok(_) => panic!("macro should not parse"),
            Err(e) => e.to_string(),
        }
    }

    /// The first FSM in `src` as a simple diagram, with guards.
    fn simple_diagram(src: &str, workspace: &Workspace) -> String {
        generate_mermaid_simple(&fsm(src), true, workspace).expect("diagram should build")
    }

    /// The first FSM in `src` as a hierarchical diagram, with the other FSMs
    /// and the types in `src`.
    fn hierarchical_diagram(src: &str) -> String {
        let (workspace, fsms) = scan(src);
        let all: HashMap<String, &Fsm> = fsms.iter().map(|f| (f.name.to_string(), f)).collect();
        generate_mermaid_hierarchical(&fsms[0], &all, true, &workspace)
            .expect("diagram should build")
    }

    /// The type names the first FSM in `src` refers to, with the types in `src`.
    fn referenced(src: &str) -> BTreeSet<String> {
        let (workspace, fsms) = scan(src);
        collect_referenced_fsms(&fsms[0], &workspace)
    }

    /// The transitions of state `Start` of an FSM `Fsm`, whose `process`
    /// hook has the body `body`: (target, label events).
    fn transitions(body: &str) -> Vec<(String, Vec<String>)> {
        let fsm = fsm(&format!(
            "state_machine! {{ Name: Fsm, Context: C, Event: E, States: {{
                Start => {{ process: |ctx, evt| {{ {body} }} }},
            }} }}"
        ));
        let workspace = Workspace::default();
        TransitionExtractor::new(&fsm, &fsm.states[0], true, &workspace)
            .transitions
            .into_iter()
            .map(|t| (t.target, t.label.events))
            .collect()
    }

    #[test]
    fn labels_are_written_as_in_the_source() {
        let text = |src: &str| label_text(&syn::parse_str(src).expect("valid expression"));
        assert_eq!(
            text("ctx . timer.is_expired( )"),
            "ctx . timer.is_expired( )"
        );
        assert_eq!(text("ctx.n>=3"), "ctx.n>=3");
        // Line breaks become spaces; comments and trailing commas are left out.
        assert_eq!(
            text("matches!(\n    evt, // why\n    E::A,\n)"),
            "matches!( evt, E::A )"
        );
        // Logical operators become words, spaced even without spaces around them.
        assert_eq!(text("a&&b||c"), "a and b or c");
        // A `{` after a gap starts a new line.
        let pattern = |src: &str| {
            use syn::parse::Parser;
            pattern_text(&Pat::parse_multi.parse_str(src).expect("valid pattern"))
        };
        assert_eq!(
            pattern("E::Multi {\n    a,\n    b,\n}"),
            "E::Multi\n{ a, b }"
        );
        assert_eq!(pattern("E::Tight{a}"), "E::Tight{a}");
    }

    #[test]
    fn format_label_empty_renders_star() {
        let label = TransitionLabel::default();
        assert_eq!(format_label_for_mermaid(&label), "*");
    }

    #[test]
    fn format_label_event_only_is_left_unescaped() {
        let label = TransitionLabel {
            events: vec!["Event::Press".to_string()],
            guards: vec![],
        };
        assert_eq!(format_label_for_mermaid(&label), "Event::Press");
    }

    #[test]
    fn format_label_with_single_guard() {
        let label = TransitionLabel {
            events: vec!["Press".to_string()],
            guards: vec![Guard {
                text: "a > 0".to_string(),
                is_or: false,
            }],
        };
        assert_eq!(format_label_for_mermaid(&label), "Press\n[ if a > 0 ]");
    }

    #[test]
    fn format_label_multiple_guards_joined_with_and() {
        let label = TransitionLabel {
            events: vec!["Press".to_string()],
            guards: vec![
                Guard {
                    text: "a > 0".to_string(),
                    is_or: false,
                },
                Guard {
                    text: "b < 5".to_string(),
                    is_or: false,
                },
            ],
        };
        assert_eq!(
            format_label_for_mermaid(&label),
            "Press\n[ if a > 0 and b < 5 ]",
        );
    }

    #[test]
    fn format_label_guard_only_no_event_part() {
        let label = TransitionLabel {
            events: vec![],
            guards: vec![Guard {
                text: "x == 1".to_string(),
                is_or: false,
            }],
        };
        assert_eq!(format_label_for_mermaid(&label), "[ if x == 1 ]");
    }

    #[test]
    fn rendered_labels_are_escaped_exactly_once() {
        let out = simple_diagram(
            r#"
            state_machine! {
                Name: MyFsm,
                Context: C,
                Event: MyEvent,
                States: {
                    Idle => {
                        process: |ctx, evt| {
                            match evt {
                                MyEvent::Set { x } => {
                                    if ctx.limit > 5 {
                                        Transition::To(Self::Done)
                                    } else {
                                        Transition::None
                                    }
                                }
                                MyEvent::Reset if ctx.armed => Transition::To(Self::Done),
                                _ => Transition::None,
                            }
                        }
                    },
                    Done => { process: |_c, _e| { Transition::None } },
                }
            }
        "#,
            &Workspace::default(),
        );
        assert!(
            out.contains("MyEvent#58;#58;Set<br>{ x }<br>[ if ctx.limit"),
            "unexpected label rendering:\n{out}",
        );
        assert!(
            out.contains("MyEvent#58;#58;Reset<br>[ if ctx.armed ]"),
            "match-arm guard should render without a doubled `if`:\n{out}",
        );
    }

    #[test]
    fn macro_input_is_parsed() {
        let fsm = fsm(r#"
            state_machine! {
                Name: MiniFsm,
                Context: MiniCtx,
                Event: E,
                States: {
                    Idle => {
                        process: |_ctx, evt| {
                            match evt {
                                E::A | E::B => Transition::To(Self::Running { speed: 1 }),
                                _ => Transition::None,
                            }
                        }
                    },
                    Running { speed: u32 } => {
                        entry: |_ctx| { let _x = 1; }
                        process: |ctx, _evt| { let _m = ctx.flags | 0b1010; Transition::To(Self::Idle) }
                        exit: |_ctx| {}
                    }
                }
            }
        "#);
        assert_eq!(fsm.name, "MiniFsm");
        let names: Vec<String> = fsm.states.iter().map(|s| s.name.to_string()).collect();
        assert_eq!(names, ["Idle", "Running"]);
        assert!(fsm.states[0].fields.is_empty());
        assert!(fsm.states[0].entry.is_none());
        assert!(fsm.states[1].entry.is_some());
        assert!(fsm.states[1].exit.is_some());
        assert_eq!(fsm.states[1].fields.len(), 1);
        assert_eq!(fsm.states[1].fields[0].name, "speed");
        assert_eq!(fsm.states[1].process.params.len(), 2);
    }

    #[test]
    fn keys_of_macros_that_wrap_state_machine_are_skipped() {
        let fsm = fsm(r#"
            state_machine! {
                Name: Wrapped,
                State: WrappedState,
                Context: Ctx<'static>,
                Event: Ev<u8, u16>,
                QueueCapacity: 16,
                States: {
                    Idle => { process: |_c, _e| { Transition::None } },
                },
                StateObserver: |id| { publish(Id::Wrapped, id); }
            }
        "#);
        assert_eq!(fsm.name, "Wrapped");
        assert_eq!(fsm.states.len(), 1);
    }

    #[test]
    fn malformed_macros_are_errors() {
        let missing_name = parse_error(
            "state_machine! { Context: C, Event: E, States: { A => { process: |c, e| { Transition::None } } } }",
        );
        assert!(missing_name.contains("`Name:`"), "{missing_name}");
        let missing_context = parse_error(
            "state_machine! { Name: F, Event: E, States: { A => { process: |c, e| { Transition::None } } } }",
        );
        assert!(missing_context.contains("`Context:`"), "{missing_context}");
        let missing_process = parse_error(
            "state_machine! { Name: F, Context: C, Event: E, States: { A => { entry: |c| {} } } }",
        );
        assert!(missing_process.contains("`process`"), "{missing_process}");
        // Hooks take the parameters the macro gives them.
        let no_params = parse_error(
            "state_machine! { Name: F, Context: C, Event: E, States: { A => { entry: || {} process: |c, e| { Transition::None } } } }",
        );
        assert!(!no_params.is_empty());
    }

    #[test]
    fn invalid_rust_is_an_error() {
        assert!(Workspace::default().scan("fn broken( {").is_err());
    }

    /// What the workspace made from `src` knows about function `name`.
    fn function(src: &str, name: &str) -> FunctionInfo {
        let mut workspace = workspace(src);
        let mut infos = workspace
            .functions
            .0
            .remove(name)
            .expect("fixture defines the function");
        assert_eq!(infos.len(), 1);
        infos.remove(0)
    }

    #[test]
    fn functions_returning_transition_are_recognized() {
        let returns = |src| function(src, "f").returns_transition;
        assert!(returns(
            "fn f(ctx: &mut Ctx) -> Transition<MyFsm> { todo!() }"
        ));
        // Inside generic arguments too.
        assert!(returns(
            "fn f() -> Result<Transition<Self>, MyErr> { todo!() }"
        ));
        // Only the exact name.
        assert!(!returns("fn f(ctx: &Ctx) -> MyTransition { todo!() }"));
        // A body that mentions `Transition::To` doesn't count.
        assert!(!returns(
            "fn f() -> u32 { Transition::To(Self::Ready); 42 }"
        ));
    }

    #[test]
    fn functions_know_their_impl_type() {
        let src = "impl<T> Holder<T> { fn f() {} } trait Tr { fn g() {} } fn h() {}";
        assert_eq!(function(src, "f").impl_type.as_deref(), Some("Holder"));
        assert_eq!(function(src, "g").impl_type, None);
        assert_eq!(function(src, "h").impl_type, None);
    }

    #[test]
    fn type_names_are_the_camel_case_path_segments() {
        let ty: Type = parse_quote!(Option<Box<crate::audio::Vol>>);
        assert_eq!(type_names(&ty), ["Option", "Box", "Vol"]);
        let ty: Type = parse_quote!(&'a mut (Foo<Self>, [Bar; N]));
        assert_eq!(type_names(&ty), ["Foo", "Bar", "N"]);
    }

    #[test]
    fn names_defined_more_than_once_are_ambiguous() {
        let mut definitions = Definitions::default();
        definitions.record("shared".to_string(), 1);
        definitions.record("shared".to_string(), 2);
        definitions.record("unique".to_string(), 3);
        assert_eq!(definitions.unique("shared"), None);
        assert_eq!(definitions.unique("unique"), Some(&3));
        assert_eq!(definitions.unique("never_seen"), None);
        assert_eq!(definitions.all("shared"), [1, 2]);
        assert_eq!(definitions.ambiguous(), BTreeSet::from(["shared"]));
    }

    #[test]
    fn ambiguous_structs_and_aliases_are_reported() {
        let workspace = workspace(
            "mod a { struct S; type T = u8; } mod b { struct S; type T = u8; } struct U;",
        );
        assert_eq!(
            workspace.warnings(),
            [
                "struct `S` is defined more than once; its fields are ignored",
                "type alias `T` is defined more than once; it is ignored",
            ]
        );
    }

    #[test]
    fn associated_types_are_not_aliases() {
        let workspace = workspace("impl X { type Output = u8; } trait Y { type Item = u8; }");
        assert!(workspace.aliases.is_empty());
    }

    #[test]
    fn destructured_pattern_gets_line_break_and_spaces_end_to_end() {
        // Destructured match patterns render with a line break before the
        // brace and a single space between fields.
        let fsm = fsm(r#"
            state_machine! {
                Name: MyFsm,
                Context: C,
                Event: MyEvent,
                States: {
                    Active => {
                        process: |_ctx, evt| {
                            match evt {
                                MyEvent::Single { x } => Transition::To(Self::Done),
                                MyEvent::Multi {
                                    a,
                                    b,
                                    c,
                                    d,
                                    e,
                                    f,
                                    g,
                                    h,
                                } => Transition::To(Self::Done),
                                _ => Transition::None,
                            }
                        }
                    },
                    Done => { process: |_c, _e| { Transition::None } },
                }
            }
        "#);
        let workspace = Workspace::default();
        let labels: Vec<String> = TransitionExtractor::new(&fsm, &fsm.states[0], true, &workspace)
            .transitions
            .iter()
            .map(|t| format_label_for_mermaid(&t.label))
            .collect();
        assert_eq!(
            labels,
            [
                "MyEvent::Single\n{ x }",
                "MyEvent::Multi\n{ a, b, c, d, e, f, g, h }"
            ]
        );
    }

    #[test]
    fn target_state_handles_all_three_variant_shapes() {
        let targets: Vec<String> = transitions(
            r#"
            Transition::To(Self::A);
            Transition::To(Self::B(0));
            Transition::To(Self::C { x: 0 });
            Transition::None
            "#,
        )
        .into_iter()
        .map(|(t, _)| t)
        .collect();
        assert_eq!(targets, ["A", "B", "C"]);
    }

    #[test]
    fn function_call_and_method_call_arguments_name_no_state() {
        assert!(transitions("Transition::To(make_idle())").is_empty());
        assert!(transitions("Transition::To(self.next())").is_empty());
    }

    #[test]
    fn else_branch_gets_the_negated_condition() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                Idle => { process: |ctx, evt| {
                    if ctx.ready { Transition::To(Self::Run) } else { Transition::To(Self::Wait) }
                } },
                Run => { process: |_c, _e| { Transition::None } },
                Wait => { process: |_c, _e| { Transition::None } },
            } }"#,
            &Workspace::default(),
        );
        assert!(out.contains("S0 --> S1 : [ if ctx.ready ]\n"), "{out}");
        assert!(out.contains("S0 --> S2 : [ if !ctx.ready ]\n"), "{out}");
    }

    #[test]
    fn else_if_chain_negates_each_earlier_condition() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                Idle => { process: |ctx, evt| {
                    if ctx.a { Transition::To(Self::A) }
                    else if ctx.n > 1 { Transition::To(Self::B) }
                    else { Transition::To(Self::C) }
                } },
                A => { process: |_c, _e| { Transition::None } },
                B => { process: |_c, _e| { Transition::None } },
                C => { process: |_c, _e| { Transition::None } },
            } }"#,
            &Workspace::default(),
        );
        assert!(out.contains("S0 --> S1 : [ if ctx.a ]\n"), "{out}");
        assert!(
            out.contains("S0 --> S2 : [ if !ctx.a and ctx.n #62; 1 ]\n"),
            "{out}"
        );
        assert!(
            out.contains("S0 --> S3 : [ if !ctx.a and !(ctx.n #62; 1) ]\n"),
            "{out}"
        );
    }

    #[test]
    fn negate_condition_forms() {
        let negate =
            |src: &str| negate_condition(&syn::parse_str(src).expect("valid expression")).text;
        assert_eq!(negate("ctx.ready"), "!ctx.ready");
        assert_eq!(negate("!ctx.ready"), "ctx.ready");
        assert_eq!(
            negate("ctx.users.contains(name)"),
            "!ctx.users.contains(name)"
        );
        assert_eq!(negate("ctx.n>1"), "!(ctx.n>1)");
        assert_eq!(negate("a && b"), "!(a and b)");
    }

    #[test]
    fn if_let_event_is_kept_without_guards() {
        let fsm = fsm(r#"state_machine! { Name: F, Context: C, Event: E, States: {
            Idle => { process: |ctx, evt| {
                if let E::Start = evt { Transition::To(Self::Run) } else { Transition::None }
            } },
            Run => { process: |_c, _e| { Transition::None } },
        } }"#);
        let out = generate_mermaid_simple(&fsm, false, &Workspace::default())
            .expect("diagram should build");
        assert!(out.contains("S0 --> S1 : let E#58;#58;Start"), "{out}");
    }

    #[test]
    fn helper_called_from_two_arms_yields_an_edge_per_arm() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                Idle => { process: |ctx, evt| {
                    match evt {
                        E::A => handle(ctx),
                        E::B if ctx.x => handle(ctx),
                        _ => Transition::None,
                    }
                } },
                Done => { process: |_c, _e| { Transition::None } },
            } }"#,
            &workspace("fn handle(ctx: &mut C) -> Transition<F> { Transition::To(F::Done) }"),
        );
        assert!(out.contains("S0 --> S1 : E#58;#58;A\n"), "{out}");
        assert!(
            out.contains("S0 --> S1 : E#58;#58;B<br>[ if ctx.x ]\n"),
            "{out}"
        );
    }

    #[test]
    fn mutually_referencing_fsms_do_not_recurse_forever() {
        let out = hierarchical_diagram(
            r#"
            state_machine! { Name: Root, Context: C, Event: E, States: {
                R => { process: |c, e| { let _ = Parent::A; Transition::None } } } }
            state_machine! { Name: Parent, Context: C, Event: E, States: {
                A => { process: |c, e| { let _ = Child::X; Transition::None } } } }
            state_machine! { Name: Child, Context: C, Event: E, States: {
                X => { process: |c, e| { let _ = Parent::A; Transition::None } } } }
            "#,
        );
        assert!(out.contains("state \"A\" as S0_0\n"), "{out}");
        assert!(out.contains("state \"X\" as S0_0_0\n"), "{out}");
        assert!(
            !out.contains("S0_0_0_0"),
            "Parent nested inside Child again:\n{out}"
        );
    }

    #[test]
    fn state_using_two_sub_fsms_nests_both_in_a_stable_order() {
        let out = hierarchical_diagram(
            r#"
            state_machine! { Name: Top, Context: C, Event: E, States: {
                Running => { process: |c, e| {
                    let _ = SensorFsm::S1;
                    let _ = MotorFsm::M1;
                    Transition::None
                } } } }
            state_machine! { Name: MotorFsm, Context: C, Event: E, States: { M1 => { process: |c, e| { Transition::None } } } }
            state_machine! { Name: SensorFsm, Context: C, Event: E, States: { S1 => { process: |c, e| { Transition::None } } } }
            "#,
        );
        let motor = out.find("state \"MotorFsm\" as S0_0\n");
        let sensor = out.find("state \"SensorFsm\" as S0_1\n");
        assert!(motor.is_some() && sensor.is_some(), "{out}");
        assert!(out.contains("state \"M1\" as S0_0_0\n"), "{out}");
        assert!(out.contains("state \"S1\" as S0_1_0\n"), "{out}");
    }

    #[test]
    fn sub_fsms_in_state_fields_and_module_paths_are_found() {
        let src = r#"
            state_machine! { Name: Top, Context: C, Event: E, States: {
                Holding { child: ChildFsm } => { process: |c, e| { Transition::None } },
                Pathed => { process: |c, e| { let _ = sub::OtherFsm::K; Transition::None } },
            } }
            state_machine! { Name: ChildFsm, Context: C, Event: E, States: { C1 => { process: |c, e| { Transition::None } } } }
            state_machine! { Name: OtherFsm, Context: C, Event: E, States: { K => { process: |c, e| { Transition::None } } } }
            "#;
        let refs = referenced(src);
        assert!(refs.contains("ChildFsm"), "{refs:?}");
        assert!(refs.contains("OtherFsm"), "{refs:?}");
        assert!(!refs.contains("K"), "variant taken for a type: {refs:?}");

        let out = hierarchical_diagram(src);
        assert!(out.contains("state \"C1\" as S0_0\n"), "{out}");
        assert!(out.contains("state \"K\" as S1_0\n"), "{out}");
    }

    #[test]
    fn wildcard_guard_and_division_by_deref_survive_parsing() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                Idle => { process: |ctx, evt| {
                    let r = ctx.x / *ctx.d;
                    match evt {
                        _ if ctx.armed => Transition::To(F::Done),
                    }
                } },
                Done => { process: |_c, _e| { Transition::None } },
            } }"#,
            &Workspace::default(),
        );
        assert!(out.contains("S0 --> S1 : _<br>[ if ctx.armed ]\n"), "{out}");
    }

    #[test]
    fn sub_fsm_inside_option_box_or_qualified_context_is_found() {
        let refs = referenced(
            r#"
            struct PCtx<'a> { volume: Option<Vol>, eq: Box<crate::audio::Eq>, _p: &'a () }
            state_machine! { Name: Player, Context: crate::ctx::PCtx<'static>, Event: E, States: {
                Playing => { process: |ctx, evt| {
                    if let Some(v) = ctx.volume.as_mut() { v.dispatch(&mut (), evt); }
                    ctx.eq.dispatch(&mut (), evt);
                    Transition::None
                } },
            } }"#,
        );
        assert!(refs.contains("Vol"), "{refs:?}");
        assert!(refs.contains("Eq"), "{refs:?}");
    }

    #[test]
    fn clearing_a_sub_fsm_field_is_not_a_use() {
        let refs = referenced(
            r#"
            struct PCtx { volume: Option<Vol> }
            state_machine! { Name: Player, Context: PCtx, Event: E, States: {
                Stopped => {
                    entry: |ctx| { ctx.volume = None; }
                    process: |c, e| { Transition::None }
                },
            } }"#,
        );
        assert!(!refs.contains("Vol"), "{refs:?}");
    }

    #[test]
    fn sub_fsm_inside_option_state_field_is_found() {
        let refs = referenced(
            r#"state_machine! { Name: Top, Context: C, Event: E, States: {
                Holding { child: Option<ChildFsm> } => { process: |c, e| { Transition::None } },
            } }"#,
        );
        assert!(refs.contains("ChildFsm"), "{refs:?}");
    }

    #[test]
    fn alias_to_qualified_path_resolves_to_the_fsm() {
        let refs = referenced(
            r#"
            type V = crate::audio::Vol;
            state_machine! { Name: Top, Context: C, Event: E, States: {
                Running => { process: |c, e| { let _ = V::Mid; Transition::None } },
            } }"#,
        );
        assert!(refs.contains("Vol"), "{refs:?}");
        assert!(!refs.contains("V"), "{refs:?}");
    }

    #[test]
    fn aliases_are_followed_each_time_and_cycles_end() {
        let refs = referenced(
            r#"
            type V = Vol;
            type A = B;
            type B = A;
            state_machine! { Name: Top, Context: C, Event: E, States: {
                Running { pair: (V, V), loop_: A } => { process: |c, e| { Transition::None } },
            } }"#,
        );
        // `V` resolves both times it appears; the cycle ends at `A`.
        assert!(refs.contains("Vol") && refs.contains("A"), "{refs:?}");
        assert!(!refs.contains("V") && !refs.contains("B"), "{refs:?}");
    }

    #[test]
    fn roots_are_the_fsms_nothing_nests_then_one_per_cycle() {
        let (workspace, fsms) = scan(
            r#"
            state_machine! { Name: Top, Context: C, Event: E, States: {
                A => { process: |c, e| { let _ = Mid::X; Transition::None } } } }
            state_machine! { Name: Mid, Context: C, Event: E, States: {
                X => { process: |c, e| { let _ = Leaf::Y; Transition::None } } } }
            state_machine! { Name: Leaf, Context: C, Event: E, States: {
                Y => { process: |c, e| { Transition::None } } } }
            state_machine! { Name: Ping, Context: C, Event: E, States: {
                P => { process: |c, e| { let _ = Pong::Q; Transition::None } } } }
            state_machine! { Name: Pong, Context: C, Event: E, States: {
                Q => { process: |c, e| { let _ = Ping::P; Transition::None } } } }
            mod other {
                state_machine! { Name: Leaf, Context: C, Event: E, States: {
                    Z => { process: |c, e| { Transition::None } } } }
            }
            "#,
        );
        let hierarchy = Hierarchy::new(&fsms, &workspace);
        // `Leaf` is defined twice, so it can't be nested: each is a root.
        assert_eq!(hierarchy.roots, [0, 2, 5, 3]);
        assert_eq!(hierarchy.duplicates["Leaf"], [2, 5]);
        assert_eq!(
            hierarchy.sub_fsms(&fsms[0]),
            BTreeSet::from(["Mid".to_string()])
        );
        assert_eq!(
            hierarchy.sub_fsms(&fsms[3]),
            BTreeSet::from(["Pong".to_string()])
        );
    }

    #[test]
    fn transition_to_if_or_match_emits_an_edge_per_branch() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                Idle => { process: |ctx, evt| {
                    match evt {
                        E::Go => Transition::To(if ctx.ok { F::Done } else { F::Fail }),
                        E::Pick => Transition::To(match ctx.n { 0 => F::Done, _ => F::Fail }),
                    }
                } },
                Done => { process: |_c, _e| { Transition::None } },
                Fail => { process: |_c, _e| { Transition::None } },
            } }"#,
            &Workspace::default(),
        );
        assert!(
            out.contains("S0 --> S1 : E#58;#58;Go<br>[ if ctx.ok ]\n"),
            "{out}"
        );
        assert!(
            out.contains("S0 --> S2 : E#58;#58;Go<br>[ if !ctx.ok ]\n"),
            "{out}"
        );
        assert!(out.contains("S0 --> S1 : E#58;#58;Pick 0\n"), "{out}");
        assert!(out.contains("S0 --> S2 : E#58;#58;Pick _\n"), "{out}");
    }

    #[test]
    fn helper_called_in_an_if_condition_is_followed() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                Idle => { process: |ctx, evt| {
                    if let Some(t) = check(ctx) { return t; }
                    Transition::None
                } },
                Done => { process: |_c, _e| { Transition::None } },
            } }"#,
            &workspace(
                "fn check(c: &C) -> Option<Transition<F>> { Some(Transition::To(F::Done)) }",
            ),
        );
        assert!(out.contains("S0 --> S1 : (via check)\n"), "{out}");
    }

    #[test]
    fn compound_guards_keep_their_meaning_when_joined() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                Idle => { process: |ctx, evt| {
                    if ctx.a || ctx.b { if ctx.c { return Transition::To(F::Done); } }
                    Transition::None
                } },
                Done => { process: |_c, _e| { Transition::None } },
            } }"#,
            &Workspace::default(),
        );
        assert!(out.contains("[ if (ctx.a or ctx.b) and ctx.c ]"), "{out}");
    }

    #[test]
    fn only_a_top_level_or_is_parenthesized() {
        let guard = |src: &str| Guard::new(&syn::parse_str(src).expect("valid expression"));
        assert!(guard("a || b").is_or);
        assert!(!guard("(a || b)").is_or);
        assert!(!guard("f(a || b)").is_or);
        assert!(!guard("a && b").is_or);
        let label = TransitionLabel {
            events: vec![],
            guards: vec![guard("a || b")],
        };
        assert_eq!(format_label_for_mermaid(&label), "[ if a or b ]");
    }

    #[test]
    fn self_targets_count_only_from_the_fsms_own_impl() {
        let out = simple_diagram(
            r#"state_machine! { Name: Parent, Context: C, Event: E, States: {
                Idle => { process: |ctx, evt| {
                    let _ = Other::check(ctx);
                    Parent::own(ctx)
                } },
                Run => { process: |_c, _e| { Transition::None } },
                Gone => { process: |_c, _e| { Transition::None } },
            } }"#,
            &workspace(
                r#"
                impl Other { fn check(c: &C) -> Transition<Self> { Transition::To(Self::Gone) } }
                impl Parent { fn own(c: &C) -> Transition<Self> { Transition::To(Self::Run) } }
                "#,
            ),
        );
        assert!(out.contains("S0 --> S1 : (via own)\n"), "{out}");
        assert!(!out.contains("S0 --> S2"), "phantom edge to Gone:\n{out}");
    }

    #[test]
    fn let_chain_splits_into_event_and_guard() {
        let src = r#"state_machine! { Name: F, Context: C, Event: E, States: {
            Idle => { process: |ctx, evt| {
                if let Some(x) = foo() && ctx.ok { Transition::To(F::Gone) } else { Transition::To(F::Run) }
            } },
            Run => { process: |_c, _e| { Transition::None } },
            Gone => { process: |_c, _e| { Transition::None } },
        } }"#;
        let out = simple_diagram(src, &Workspace::default());
        assert!(
            out.contains("S0 --> S2 : let Some(x) = foo()<br>[ if ctx.ok ]\n"),
            "{out}"
        );
        // A failed `let` can't be stated as a guard.
        assert!(out.contains("S0 --> S1 : *\n"), "{out}");

        let out = generate_mermaid_simple(&fsm(src), false, &Workspace::default())
            .expect("diagram should build");
        assert!(out.contains("S0 --> S2 : let Some(x) = foo()\n"), "{out}");
    }

    #[test]
    fn only_fields_of_the_ctx_parameter_count() {
        let refs = referenced(
            r#"
            struct Ctx { child: Option<ChildFsm> }
            state_machine! { Name: Top, Context: Ctx, Event: E, States: {
                A => { process: |c, evt| { let _ = evt.child; Transition::None } },
            } }"#,
        );
        assert!(!refs.contains("ChildFsm"), "{refs:?}");

        let refs = referenced(
            r#"
            struct Ctx { child: Option<ChildFsm> }
            state_machine! { Name: Top, Context: Ctx, Event: E, States: {
                A => { process: |c, evt| { c.child.as_mut(); Transition::None } },
            } }"#,
        );
        assert!(refs.contains("ChildFsm"), "{refs:?}");
    }

    #[test]
    fn turbofish_helper_call_is_followed() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                Idle => { process: |ctx, evt| { decide::<Cfg>(ctx) } },
                Run => { process: |_c, _e| { Transition::None } },
            } }"#,
            &workspace("fn decide<T>(c: &C) -> Transition<F> { Transition::To(F::Run) }"),
        );
        assert!(out.contains("S0 --> S1 : (via decide)\n"), "{out}");
    }

    #[test]
    fn label_text_keeps_closure_pipes() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                Idle => { process: |ctx, evt| {
                    if ctx.items.iter().any(|x| *x > 0) || ctx.force {
                        return Transition::To(F::Run);
                    }
                    Transition::None
                } },
                Run => { process: |_c, _e| { Transition::None } },
            } }"#,
            &Workspace::default(),
        );
        assert!(
            out.contains("[ if ctx.items.iter().any(|x| *x #62; 0) or ctx.force ]"),
            "{out}"
        );
    }

    #[test]
    fn early_return_adds_negated_guard_to_the_rest_of_the_block() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                A => { process: |ctx, evt| {
                    if !ctx.ready { return Transition::None; }
                    if ctx.broken { panic!("broken"); }
                    if let Some(x) = ctx.opt { return Transition::None; }
                    if ctx.skip { log(); }
                    Transition::To(F::B)
                } },
                B => { process: |_c, _e| { Transition::None } },
            } }"#,
            &Workspace::default(),
        );
        // `if let` and a branch that doesn't exit add nothing.
        assert!(
            out.contains("S0 --> S1 : [ if ctx.ready and !ctx.broken ]\n"),
            "{out}"
        );
    }

    #[test]
    fn local_variable_targets_resolve_through_lets() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                A => { process: |ctx, evt| {
                    let next = if ctx.n > 3 { F::B } else { F::C };
                    let same: F = next;
                    Transition::To(same)
                } },
                B => { process: |_c, _e| { Transition::None } },
                C => { process: |_c, _e| { Transition::None } },
            } }"#,
            &Workspace::default(),
        );
        assert!(out.contains("S0 --> S1 : [ if ctx.n #62; 3 ]\n"), "{out}");
        assert!(
            out.contains("S0 --> S2 : [ if !(ctx.n #62; 3) ]\n"),
            "{out}"
        );
    }

    #[test]
    fn a_let_value_uses_the_locals_in_scope_where_it_is_set() {
        let targets = transitions(
            r#"
            let a = Fsm::A;
            let b = a;
            let a = Fsm::B;
            { let b = Fsm::C; }
            Transition::To(b)
            "#,
        );
        assert_eq!(targets, [("A".to_string(), vec![])]);
    }

    #[test]
    fn helper_guards_appear_on_its_edges() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                A => { process: |ctx, evt| { match evt { Ev::Go => decide(ctx), _ => Transition::None } } },
                B => { process: |_c, _e| { decide(_c) } },
            } }"#,
            &workspace(
                r#"fn decide(c: &C) -> Transition<F> {
                    if c.ok { Transition::To(F::B) } else { Transition::None }
                }"#,
            ),
        );
        assert!(
            out.contains("S0 --> S1 : Ev#58;#58;Go<br>[ if c.ok ]\n"),
            "{out}"
        );
        // No event at the call site: the helper's name stands in for it.
        assert!(
            out.contains("S1 --> S1 : (via decide)<br>[ if c.ok ]\n"),
            "{out}"
        );
    }

    #[test]
    fn recursive_helper_terminates() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                A => { process: |ctx, evt| { again(ctx) } },
                B => { process: |_c, _e| { Transition::None } },
            } }"#,
            &workspace(
                r#"fn again(c: &C) -> Transition<F> {
                    if c.more { again(c) } else { Transition::To(F::B) }
                }"#,
            ),
        );
        assert!(
            out.contains("S0 --> S1 : (via again)<br>[ if !c.more ]\n"),
            "{out}"
        );
    }

    #[test]
    fn omitted_edges_are_reported() {
        let workspace = workspace(
            r#"
            mod a { fn twice() -> Transition<F> { Transition::To(F::B) } }
            mod b { fn twice() -> Transition<F> { Transition::To(F::A) } }
            fn pick(c: &C) -> Option<F> { None }
            fn outer(c: &C) -> Transition<F> { Transition::To(next) }
            "#,
        );
        let fsm = fsm(r#"state_machine! { Name: F, Context: C, Event: E, States: {
            A => { process: |ctx, evt| {
                if let Some(s) = pick(ctx) { return Transition::To(s); }
                let mut m = F::A;
                if ctx.x { return Transition::To(m); }
                if ctx.y { return twice(); }
                if ctx.z { return Transition::To(F::Missing); }
                let next = F::B;
                if ctx.w { return outer(ctx); }
                match evt { Ev::Go(t) => Transition::To(t), _ => Transition::To(ctx.next()) }
            } },
            B => { process: |_c, _e| { Transition::None } },
        } }"#);
        let warnings = transition_warnings(&fsm, &workspace);
        let expected = [
            "state `A`: can't tell which state `Transition::To(s)` goes to: `s` is a parameter or pattern binding; edge omitted",
            "state `A`: can't tell which state `Transition::To(m)` goes to: `m` is mutable; edge omitted",
            "state `A`: helper `twice` is defined 2 times, so its transitions are omitted",
            // The caller's locals aren't in scope in a helper.
            "state `A`: in helper `outer`: can't tell which state `Transition::To(next)` goes to: `next` isn't set by a `let` in scope; edge omitted",
            "state `A`: can't tell which state `Transition::To(t)` goes to: `t` is a parameter or pattern binding; edge omitted",
            "state `A`: can't tell which state `Transition::To(ctx.next())` goes to; edge omitted",
            "state `A`: `Missing` is not a state of `F`; edge omitted",
        ];
        assert_eq!(warnings, expected);
    }

    #[test]
    fn repo_style_fsms_have_no_warnings() {
        let fsm = fsm(r#"state_machine! { Name: F, Context: C, Event: E, States: {
            A => { process: |ctx, evt| {
                match evt {
                    Ev::Go => Transition::To(F::B { n: 1 }),
                    Ev::Stop => Transition::To(Self::A),
                    _ => Transition::None,
                }
            } },
            B { n: u32 } => { process: |_c, _e| { Transition::To(F::A) } },
        } }"#);
        assert!(transition_warnings(&fsm, &Workspace::default()).is_empty());
    }

    #[test]
    fn comments_are_left_out_of_labels() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                A => { process: |ctx, evt| {
                    match evt {
                        E::A // first
                        | E::B => Transition::To(F::B),
                        _ => if ctx.a // why a
                            && ctx.b /* why b */ { Transition::To(F::C) } else { Transition::None },
                    }
                } },
                B => { process: |_c, _e| { Transition::None } },
                C => { process: |_c, _e| { Transition::None } },
            } }"#,
            &Workspace::default(),
        );
        assert!(
            out.contains("S0 --> S1 : E#58;#58;A | E#58;#58;B\n"),
            "{out}"
        );
        assert!(
            out.contains("S0 --> S2 : _<br>[ if ctx.a and ctx.b ]\n"),
            "{out}"
        );
    }

    #[test]
    fn locals_shadowed_by_patterns_are_not_resolved() {
        let fsm = fsm(r#"state_machine! { Name: F, Context: C, Event: E, States: {
            A => { process: |ctx, evt| {
                let next = F::B;
                if let Some(next) = ctx.pending { return Transition::To(next); }
                for next in ctx.list { return Transition::To(next); }
                while let Some(next) = ctx.it.next() { return Transition::To(next); }
                ctx.list.iter().map(|next| Transition::To(next));
                Transition::None
            } },
            B => { process: |ctx, evt| {
                let next = F::A;
                if let Some(x) = ctx.pending { return Transition::To(next); }
                Transition::None
            } },
        } }"#);
        let workspace = Workspace::default();
        assert_eq!(
            transition_warnings(&fsm, &workspace),
            ["state `A`: can't tell which state `Transition::To(next)` goes to: `next` is a parameter or pattern binding; edge omitted"]
        );
        let out = generate_mermaid_simple(&fsm, false, &workspace).expect("diagram should build");
        // Only B's edge: `x` doesn't shadow `next`.
        assert!(!out.contains("S0 -->"), "{out}");
        assert!(out.contains("S1 --> S0"), "{out}");
    }

    #[test]
    fn context_receiver_counts_through_parens_and_derefs() {
        let out = hierarchical_diagram(
            r#"
            state_machine! { Name: P, Context: PCtx, Event: E, States: {
                On => { process: |ctx, evt| { (*ctx).volume.dispatch(&mut (), evt); Transition::None } },
            } }
            state_machine! { Name: Vol, Context: (), Event: E, States: {
                Lo => { process: |c, e| { Transition::None } },
            } }
            struct PCtx { volume: Vol }
            "#,
        );
        assert!(out.contains("\"Lo\""), "Vol not nested:\n{out}");
    }

    #[test]
    fn qualified_calls_only_match_functions_of_that_type() {
        let workspace = workspace(
            r#"
            impl X { fn new() -> Transition<F> { Transition::To(F::B) } }
            impl Y { fn new() -> Self { Y } }
            "#,
        );
        let fsm = fsm(r#"state_machine! { Name: F, Context: C, Event: E, States: {
            A => { process: |ctx, evt| { let v = Vec::<u8>::new(); X::new() } },
            B => { process: |_c, _e| { Transition::None } },
        } }"#);
        assert!(transition_warnings(&fsm, &workspace).is_empty());
        let out = generate_mermaid_simple(&fsm, true, &workspace).expect("diagram should build");
        assert!(out.contains("S0 --> S1 : (via new)\n"), "{out}");
    }
}
