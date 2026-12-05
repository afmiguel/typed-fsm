use mermaid_builder::prelude::*;
use ra_ap_syntax::{
    ast::{self, AstNode, HasArgList, HasGenericArgs, HasLoopBody, HasName},
    match_ast, Edition, SourceFile, SyntaxKind, SyntaxNode, SyntaxToken, T,
};
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Debug)]
pub struct FsmDefinition {
    pub name: String,
    pub context_type: Option<String>,
    pub states: Vec<StateDefinition>,
}

#[derive(Debug)]
pub struct StateDefinition {
    pub name: String,
    pub fields: Vec<(String, String)>,
    pub entry_block: Option<String>,
    pub process_block: String,
    pub exit_block: Option<String>,
}

/// Errors produced by [`parse_macro_body`] when a `state_machine!` invocation
/// is malformed or incomplete enough that no useful diagram can be generated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// The macro body had no `Name:` field.
    MissingName,
    /// The macro produced no usable states. Either the `States:` block was
    /// missing, empty, or every state inside it was malformed.
    EmptyStates,
    /// A state was declared (its name and optional fields were parsed) but
    /// no `process:` block was found inside its body.
    StateMissingProcessBlock(String),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingName => {
                write!(f, "state_machine! macro is missing the `Name:` field")
            }
            Self::EmptyStates => write!(
                f,
                "state_machine! macro has no states (missing or empty `States:` block)"
            ),
            Self::StateMissingProcessBlock(s) => {
                write!(f, "state `{}` has no `process:` block", s)
            }
        }
    }
}

impl std::error::Error for ParseError {}

/// Errors surfaced while building a Mermaid diagram from a [`FsmDefinition`].
/// Wraps the underlying `mermaid-builder` error as a string so callers don't
/// need to depend on its concrete error type.
#[derive(Debug, Clone)]
pub enum DiagramError {
    Build(String),
}

impl std::fmt::Display for DiagramError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Build(s) => write!(f, "diagram builder error: {}", s),
        }
    }
}

impl std::error::Error for DiagramError {}

/// Convert any displayable error into a [`DiagramError::Build`].
fn build_err<E: std::fmt::Display>(e: E) -> DiagramError {
    DiagramError::Build(e.to_string())
}

/// Canonicalize a snippet of Rust source — collapse whitespace and tighten
/// punctuation. Logical operators are left alone: [`label_text`] turns them
/// into `and`/`or` on the syntax tree, where a closure's `||` can be told
/// apart from a logical or.
///
/// Presentation concerns live elsewhere: line breaks in
/// [`format_label_for_mermaid`], Mermaid escapes in `mermaid-builder`.
pub fn normalize_source(s: String) -> String {
    let mut res = s.replace(['\n', '\r'], " ");

    // comparison operators
    res = res
        .replace("==", " == ")
        .replace("!=", " != ")
        .replace(">=", " >= ")
        .replace("<=", " <= ");

    // Ensure mashed punctuation is separated
    res = res
        .replace("{", " { ")
        .replace("}", " } ")
        .replace(",", " , ");

    // Normalize spaces
    let tokens: Vec<_> = res.split_whitespace().collect();
    let mut res = tokens.join(" ");

    // Tighten the canonical form.
    res = res
        .replace(" : : ", "::")
        .replace(" :: ", "::")
        .replace(" : ", ":")
        .replace(" ( ", "(")
        .replace(" (", "(")
        .replace("( ", "(")
        .replace(" ) ", ")")
        .replace(" )", ")")
        .replace(" , ", ", ")
        .replace(", }", " }")
        .replace(" . ", ".")
        .replace(" .", ".")
        .replace(". ", ".")
        .replace("! ", "!");

    res.trim().to_string()
}

/// Label text for a syntax node: logical `&&`/`||` operators become
/// `and`/`or`, comments are dropped, then [`normalize_source`] tidies the
/// spacing. Only operator tokens of a binary expression are replaced, so
/// closure pipes (`|x|`, `|| x`) and double references (`&&x`) are kept as
/// written.
pub fn label_text(node: &SyntaxNode) -> String {
    let mut out = String::new();
    for token in node
        .descendants_with_tokens()
        .filter_map(|e| e.into_token())
    {
        let is_operator = token.parent().and_then(ast::BinExpr::cast).is_some();
        match token.kind() {
            T![&&] if is_operator => out.push_str(" and "),
            T![||] if is_operator => out.push_str(" or "),
            SyntaxKind::COMMENT => out.push(' '),
            _ => out.push_str(token.text()),
        }
    }
    normalize_source(out)
}

/// A transition's label as two structured lists. Built up during extraction,
/// rendered to Mermaid (or some other backend) at the end.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct TransitionLabel {
    /// Event-side fragments — patterns like `Event::Press`, `Idle`, or
    /// `let Event::X = evt`. Joined with a single space at render time.
    pub events: Vec<String>,
    /// Guard-side fragments — boolean conditions like `ctx.ready` or `n > 0`.
    /// Joined with ` and ` at render time and wrapped in `[ if … ]`.
    pub guards: Vec<String>,
}

impl TransitionLabel {
    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.guards.is_empty()
    }

    fn push_event(&mut self, s: String) {
        if !s.is_empty() {
            self.events.push(s);
        }
    }

    fn push_guard(&mut self, s: String) {
        if !s.is_empty() {
            self.guards.push(s);
        }
    }
}

/// Render a [`TransitionLabel`] for a Mermaid edge. Joins the guard list and
/// puts guards and brace-destructured patterns on their own line.
///
/// The result is plain text: `mermaid-builder` escapes reserved characters and
/// writes `\n` as `<br>`, so escaping here would double-escape the label.
pub fn format_label_for_mermaid(label: &TransitionLabel) -> String {
    if label.is_empty() {
        // Mermaid requires *some* label text on an edge; use `*` as the
        // "no specific trigger" marker — matches the prior render behavior.
        return "*".to_string();
    }

    let events = label.events.join(" ");
    let combined = if label.guards.is_empty() {
        events
    } else {
        // Joined with `and`, so a guard with a top-level `or` needs
        // parentheses to keep its meaning.
        let guards = if label.guards.len() > 1 {
            label
                .guards
                .iter()
                .map(|g| {
                    if has_top_level_or(g) {
                        format!("({})", g)
                    } else {
                        g.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(" and ")
        } else {
            label.guards.join(" and ")
        };
        if events.is_empty() {
            format!("[ if {} ]", guards)
        } else {
            format!("{}\n[ if {} ]", events, guards)
        }
    };

    // Visual: put destructured-field braces on their own line.
    combined.replace(" {", "\n{")
}

/// Split a condition on its top-level `&&`s: `a && let P = x && b` →
/// `[a, let P = x, b]`. A condition without `&&` is returned whole.
fn and_chain(expr: ast::Expr) -> Vec<ast::Expr> {
    if let ast::Expr::BinExpr(bin) = &expr {
        if bin.op_kind() == Some(ast::BinaryOp::LogicOp(ast::LogicOp::And)) {
            if let (Some(lhs), Some(rhs)) = (bin.lhs(), bin.rhs()) {
                let mut parts = and_chain(lhs);
                parts.extend(and_chain(rhs));
                return parts;
            }
        }
    }
    vec![expr]
}

/// Whether a normalized guard has an ` or ` outside any brackets.
fn has_top_level_or(guard: &str) -> bool {
    let mut depth = 0i32;
    for (i, c) in guard.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ' ' if depth == 0 && guard[i..].starts_with(" or ") => return true,
            _ => {}
        }
    }
    false
}

/// Negate an `if` condition for its `else` side: `a` → `!a`, `!a` → `a`,
/// and anything with an operator → `!(…)`. Decided on the syntax tree, since
/// the normalized text doesn't always space operators (`ctx.n>1`).
fn negate_condition(cond: &ast::Expr) -> String {
    let text = |e: &ast::Expr| label_text(e.syntax());
    match cond {
        ast::Expr::PrefixExpr(p) if p.op_kind() == Some(ast::UnaryOp::Not) => {
            p.expr().map(|inner| text(&inner)).unwrap_or_default()
        }
        ast::Expr::PathExpr(_)
        | ast::Expr::FieldExpr(_)
        | ast::Expr::MethodCallExpr(_)
        | ast::Expr::CallExpr(_)
        | ast::Expr::IndexExpr(_)
        | ast::Expr::ParenExpr(_)
        | ast::Expr::Literal(_) => format!("!{}", text(cond)),
        _ => format!("!({})", text(cond)),
    }
}

/// Parse a hook closure such as `|ctx, evt| { … }`. On its own it isn't a
/// valid source file, and the parser's error recovery would lose the
/// structure of its body, so it is parsed as an expression inside a function.
fn parse_hook(hook: &str) -> ra_ap_syntax::Parse<SourceFile> {
    SourceFile::parse(
        &format!("fn _f() {{ let _ = {hook}; }}"),
        Edition::Edition2021,
    )
}

/// Whether a block always leaves the function, as in `{ return x; }` or
/// `{ log(); panic!(); }`.
fn block_diverges(block: &ast::BlockExpr) -> bool {
    let Some(list) = block.stmt_list() else {
        return false;
    };
    let last = list.tail_expr().or_else(|| {
        list.statements().last().and_then(|s| match s {
            ast::Stmt::ExprStmt(e) => e.expr(),
            _ => None,
        })
    });
    match last {
        Some(ast::Expr::ReturnExpr(_)) => true,
        Some(ast::Expr::MacroExpr(m)) => m
            .macro_call()
            .and_then(|c| c.path())
            .and_then(|p| p.segment())
            .and_then(|s| s.name_ref())
            .is_some_and(|n| {
                matches!(
                    n.text().as_str(),
                    "panic" | "unreachable" | "todo" | "unimplemented"
                )
            }),
        Some(ast::Expr::BlockExpr(b)) => block_diverges(&b),
        _ => false,
    }
}

/// The value of local `name` as seen at `at`: the initializer of the nearest
/// earlier `let name = …;` in an enclosing block. Fails, saying why, when
/// that isn't a single known value.
fn binding_value(name: &str, at: &SyntaxNode) -> Result<ast::Expr, &'static str> {
    use ra_ap_syntax::ast::HasName;
    let start = at.text_range().start();
    for scope in at.ancestors() {
        if let Some(list) = ast::StmtList::cast(scope.clone()) {
            let earlier = list
                .statements()
                .filter(|s| s.syntax().text_range().end() <= start)
                .collect::<Vec<_>>();
            for stmt in earlier.into_iter().rev() {
                let ast::Stmt::LetStmt(l) = stmt else {
                    continue;
                };
                let Some(pat) = l.pat() else { continue };
                let binds = pat
                    .syntax()
                    .descendants()
                    .filter_map(ast::IdentPat::cast)
                    .any(|p| p.name().is_some_and(|n| n.text() == name));
                if !binds {
                    continue;
                }
                return match pat {
                    ast::Pat::IdentPat(p) if p.mut_token().is_some() => Err("is mutable"),
                    ast::Pat::IdentPat(_) if l.let_else().is_none() => {
                        l.initializer().ok_or("is assigned later")
                    }
                    _ => Err("comes from a pattern"),
                };
            }
        }
        // Bound by a closure or `fn` parameter, a `match` arm, an `if let` or
        // `while let` condition, or a `for` loop: a value only known at
        // runtime.
        let inside = |n: Option<SyntaxNode>| {
            n.is_some_and(|n| n.text_range().contains_range(at.text_range()))
        };
        let binders: Option<SyntaxNode> = match_ast! {
            match scope {
                ast::ClosureExpr(it) => it.param_list().map(|l| l.syntax().clone()),
                ast::Fn(it) => it.param_list().map(|l| l.syntax().clone()),
                ast::MatchArm(it) => it.pat().map(|p| p.syntax().clone()),
                ast::IfExpr(it) => it
                    .condition()
                    .filter(|_| inside(it.then_branch().map(|b| b.syntax().clone())))
                    .map(|c| c.syntax().clone()),
                ast::WhileExpr(it) => it
                    .condition()
                    .filter(|_| inside(it.loop_body().map(|b| b.syntax().clone())))
                    .map(|c| c.syntax().clone()),
                ast::ForExpr(it) => it.pat().map(|p| p.syntax().clone()),
                _ => None,
            }
        };
        let binds_here = binders.is_some_and(|n| {
            n.descendants()
                .filter_map(ast::IdentPat::cast)
                .any(|p| p.name().is_some_and(|n| n.text() == name))
        });
        if binds_here {
            return Err("is a parameter or pattern binding");
        }
    }
    Err("isn't set by a `let` in scope")
}

/// Problems found while working out `fsm`'s transitions, as messages: each
/// one is an edge its diagrams leave out.
pub fn transition_warnings(
    fsm: &FsmDefinition,
    function_registry: &FunctionRegistry,
) -> Vec<String> {
    let states: HashSet<&str> = fsm.states.iter().map(|s| s.name.as_str()).collect();
    let mut warnings = Vec::new();
    for state in &fsm.states {
        let mut extractor = TransitionExtractor::new(
            fsm.name.clone(),
            state.name.clone(),
            false,
            function_registry,
        );
        let parse = parse_hook(&state.process_block);
        extractor.extract(parse.tree().syntax());
        for w in extractor.warnings {
            warnings.push(format!("state `{}`: {}", state.name, w));
        }
        for t in extractor.transitions {
            if !states.contains(t.target.as_str()) {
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

pub struct TransitionInfo {
    pub source: String,
    pub target: String,
    pub label: TransitionLabel,
}

/// What we know about one function definition that might be worth following
/// when building a state diagram.
#[derive(Debug, Clone, Default)]
pub struct FunctionInfo {
    /// True if the function's declared return type syntactically mentions
    /// `Transition`. Helpers that don't return `Transition<...>` can't
    /// possibly drive a state change, so we don't follow them.
    pub returns_transition: bool,
    /// The function's body. A call site walks it like a `process` block,
    /// so the helper's own `if`/`match` conditions end up on its edges.
    pub body: Option<ast::BlockExpr>,
    /// The type of the `impl` block the function is in, if any. `Self::X`
    /// targets mean that type's states, not those of whichever FSM calls it.
    pub impl_type: Option<String>,
}

/// Registry of every function definition the scanner saw, keyed by short
/// name. When the same name appears twice (different modules, different
/// impls), the lookup deliberately refuses to disambiguate — guessing the
/// wrong one produces phantom edges in the diagram.
#[derive(Debug, Default)]
pub struct FunctionRegistry {
    by_name: HashMap<String, Vec<FunctionInfo>>,
}

impl FunctionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, name: String, info: FunctionInfo) {
        self.by_name.entry(name).or_default().push(info);
    }

    /// Look up a function by name. Returns `Some` only if exactly one
    /// definition matches — collisions return `None` so the caller can
    /// safely skip rather than picking arbitrarily.
    pub fn lookup_unambiguous(&self, name: &str) -> Option<&FunctionInfo> {
        match self.lookup(name) {
            [single] => Some(single),
            _ => None,
        }
    }

    /// Every definition recorded under `name`.
    pub fn lookup(&self, name: &str) -> &[FunctionInfo] {
        self.by_name.get(name).map_or(&[], Vec::as_slice)
    }

    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }
}

/// Recursively check whether `ty` syntactically mentions a path segment named
/// `Transition`. Walks through generic args (so `Result<Transition<Self>>`
/// matches), references (`&Transition<Self>`), tuples, slices, and arrays.
///
/// Substring matching on the type text used to do this — but it fired on
/// types like `MyTransition` too. This structural version only matches the
/// exact segment name.
fn type_mentions_transition(ty: &ast::Type) -> bool {
    match ty {
        ast::Type::PathType(p) => {
            let Some(path) = p.path() else { return false };
            for segment in path.segments() {
                if segment.name_ref().is_some_and(|n| n.text() == "Transition") {
                    return true;
                }
                if let Some(args) = segment.generic_arg_list() {
                    for arg in args.generic_args() {
                        if let ast::GenericArg::TypeArg(t) = arg {
                            if let Some(inner) = t.ty() {
                                if type_mentions_transition(&inner) {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
            false
        }
        ast::Type::TupleType(t) => t.fields().any(|f| type_mentions_transition(&f)),
        ast::Type::RefType(r) => r.ty().is_some_and(|t| type_mentions_transition(&t)),
        ast::Type::ParenType(p) => p.ty().is_some_and(|t| type_mentions_transition(&t)),
        ast::Type::ArrayType(a) => a.ty().is_some_and(|t| type_mentions_transition(&t)),
        ast::Type::SliceType(s) => s.ty().is_some_and(|t| type_mentions_transition(&t)),
        _ => false,
    }
}

/// Produce a canonical, whitespace-free text for `ty`, suitable for use in
/// alias / struct-field registries and the `resolve_type` chain.
///
/// Generic arguments are kept (`Option<MyFsm>`), since a sub-FSM is often
/// held as `Option<_>` or `Box<_>`; [`type_names`] pulls the names out.
///
/// Reference wrappers are preserved (`&Foo` → `&Foo`) so aliases written
/// with `&` semantics still match. For anything unusual the fallback is the
/// raw whitespace-stripped source text.
pub fn canonical_type_text(ty: &ast::Type) -> String {
    match ty {
        ast::Type::PathType(_) => ty
            .syntax()
            .text()
            .to_string()
            .replace(char::is_whitespace, ""),
        ast::Type::RefType(r) => {
            let inner = r.ty().map(|t| canonical_type_text(&t)).unwrap_or_default();
            format!("&{}", inner)
        }
        ast::Type::ParenType(p) => p.ty().map(|t| canonical_type_text(&t)).unwrap_or_default(),
        _ => ty.syntax().text().to_string().replace(' ', ""),
    }
}

/// Returns true if `call`'s callee is a path whose last two segments are
/// `Transition::To` (allowing any prefix — `crate::Transition::To`,
/// `mod::Transition::To`, plain `Transition::To` all match).
fn is_transition_to_call(call: &ast::CallExpr) -> bool {
    let Some(ast::Expr::PathExpr(p)) = call.expr() else {
        return false;
    };
    let Some(path) = p.path() else { return false };
    let segments: Vec<String> = path
        .segments()
        .filter_map(|s| s.name_ref().map(|n| n.text().to_string()))
        .collect();
    let n = segments.len();
    n >= 2 && segments[n - 2] == "Transition" && segments[n - 1] == "To"
}

/// Inspect a function AST node and extract whatever's relevant for transition
/// follow-through: its name, whether it returns `Transition<...>`, and its
/// body. Returns `None` if the function has no name.
pub fn analyze_function(func: &ast::Fn) -> Option<(String, FunctionInfo)> {
    use ra_ap_syntax::ast::HasName;
    let name = func.name()?.text().to_string();

    let returns_transition = func
        .ret_type()
        .and_then(|rt| rt.ty())
        .as_ref()
        .is_some_and(type_mentions_transition);

    let impl_type = func
        .syntax()
        .ancestors()
        .find_map(ast::Impl::cast)
        .and_then(|i| i.self_ty())
        .and_then(|t| {
            type_names(&canonical_type_text(&t))
                .next()
                .map(str::to_string)
        });

    Some((
        name,
        FunctionInfo {
            returns_transition,
            body: func.body(),
            impl_type,
        },
    ))
}

pub struct TransitionExtractor<'a> {
    pub fsm_name: String,
    pub source_state: String,
    pub current_label: TransitionLabel,
    pub transitions: Vec<TransitionInfo>,
    pub include_guards: bool,
    pub function_registry: &'a FunctionRegistry,
    /// Edges that had to be left out, and why.
    pub warnings: Vec<String>,
    /// Helpers being walked, innermost last, with the type of their `impl`.
    following: Vec<(String, Option<String>)>,
}

impl<'a> TransitionExtractor<'a> {
    pub fn new(
        fsm_name: String,
        source_state: String,
        include_guards: bool,
        function_registry: &'a FunctionRegistry,
    ) -> Self {
        Self {
            fsm_name,
            source_state,
            current_label: TransitionLabel::default(),
            transitions: Vec::new(),
            include_guards,
            function_registry,
            warnings: Vec::new(),
            following: Vec::new(),
        }
    }

    pub fn extract(&mut self, node: &SyntaxNode) {
        match_ast! {
            match node {
                ast::MatchArm(it) => self.walk_match_arm(&it, Self::extract),
                ast::IfExpr(it) => self.walk_if(&it, Self::extract),
                ast::StmtList(it) => self.walk_stmt_list(&it),
                ast::CallExpr(it) => {
                    if is_transition_to_call(&it) {
                        if let Some(arg) = it.arg_list().and_then(|a| a.args().next()) {
                            self.emit_targets(arg.syntax());
                        }
                    } else if let Some(path) = it.expr().and_then(|e| match e {
                        ast::Expr::PathExpr(p) => p.path(),
                        _ => None,
                    }) {
                        // Free-function call. The follow site re-resolves
                        // via the registry, by name and by the type the
                        // call is qualified with: `Vec::<u8>::new()` is
                        // `new` in an `impl Vec`, `helper::<T>(ctx)` and
                        // `module::helper(ctx)` are free functions.
                        let func_name = path
                            .segment()
                            .and_then(|s| s.name_ref())
                            .map(|n| n.text().to_string());
                        let owner = path
                            .qualifier()
                            .and_then(|q| q.segment())
                            .and_then(|s| s.name_ref())
                            .map(|n| n.text().to_string())
                            .filter(|n| n.starts_with(char::is_uppercase))
                            .map(|n| if n == "Self" { self.fsm_name.clone() } else { n });
                        if let Some(func_name) = func_name {
                            self.follow_function(&func_name, owner.as_deref());
                        }
                    }
                    for child in node.children() {
                        self.extract(&child);
                    }
                },
                // Method calls used to be followed by name alone — that
                // conflates every `.process()` / `.handle()` across the
                // codebase. Without resolving the receiver's type we can't
                // know which method is meant. Just recurse children.
                _ => {
                    for child in node.children() {
                        self.extract(&child);
                    }
                }
            }
        }
    }

    /// Visit a match arm's body with its pattern pushed as an event and its
    /// guard as a guard.
    fn walk_match_arm(&mut self, it: &ast::MatchArm, visit: fn(&mut Self, &SyntaxNode)) {
        let saved = self.current_label.clone();
        if let Some(pat) = it.pat() {
            self.current_label.push_event(label_text(pat.syntax()));
        }

        if self.include_guards {
            // The guard node includes its `if` keyword; take only the
            // condition so the label doesn't read `if if`.
            if let Some(cond) = it.guard().and_then(|g| g.condition()) {
                self.current_label.push_guard(label_text(cond.syntax()));
            }
        }

        if let Some(expr) = it.expr() {
            visit(self, expr.syntax());
        }
        self.current_label = saved;
    }

    /// Visit a block's statements in order. After an early exit such as
    /// `if !ok { return Transition::None; }`, the rest of the block only runs
    /// when the condition is false, so its transitions get that as a guard.
    fn walk_stmt_list(&mut self, list: &ast::StmtList) {
        let saved = self.current_label.clone();
        for stmt in list.statements() {
            self.extract(stmt.syntax());
            let ast::Stmt::ExprStmt(es) = stmt else {
                continue;
            };
            let Some(ast::Expr::IfExpr(it)) = es.expr() else {
                continue;
            };
            if !self.include_guards || it.else_branch().is_some() {
                continue;
            }
            let Some(cond) = it.condition() else { continue };
            let has_let = and_chain(cond.clone())
                .iter()
                .any(|p| matches!(p, ast::Expr::LetExpr(_)));
            if !has_let && it.then_branch().is_some_and(|b| block_diverges(&b)) {
                self.current_label.push_guard(negate_condition(&cond));
            }
        }
        if let Some(tail) = list.tail_expr() {
            self.extract(tail.syntax());
        }
        self.current_label = saved;
    }

    /// Visit an `if`'s branches: the then-branch under its condition, the
    /// else-branch under the negated condition.
    fn walk_if(&mut self, it: &ast::IfExpr, visit: fn(&mut Self, &SyntaxNode)) {
        let cond = it.condition();

        // A helper called in the condition can supply the transition, as in
        // `if let Some(t) = check(ctx) { return t; }`.
        if let Some(cond) = &cond {
            self.extract(cond.syntax());
        }

        // A `let` (`if let P = x`, or a let-chain `if let P = x && c`) is an
        // event, like a match-arm pattern, kept regardless of
        // `include_guards`. Any other condition is a guard.
        let parts = cond.clone().map(and_chain).unwrap_or_default();
        let (lets, guards): (Vec<_>, Vec<_>) = parts
            .into_iter()
            .partition(|p| matches!(p, ast::Expr::LetExpr(_)));

        let saved = self.current_label.clone();
        for part in &lets {
            self.current_label.push_event(label_text(part.syntax()));
        }
        if self.include_guards {
            if lets.is_empty() {
                // The whole condition, so it keeps its own `and`/`or`.
                if let Some(cond) = &cond {
                    self.current_label.push_guard(label_text(cond.syntax()));
                }
            } else {
                for part in &guards {
                    self.current_label.push_guard(label_text(part.syntax()));
                }
            }
        }
        // The else branch runs when the condition is false. That can be
        // stated only for a plain condition; a `let` that didn't match adds
        // nothing.
        let negated = (lets.is_empty() && self.include_guards)
            .then(|| cond.as_ref().map(negate_condition))
            .flatten();

        if let Some(block) = it.then_branch() {
            visit(self, block.syntax());
        }
        self.current_label = saved.clone();

        if let Some(else_branch) = it.else_branch() {
            if let Some(negated) = negated {
                self.current_label.push_guard(negated);
            }
            match else_branch {
                ast::ElseBranch::Block(b) => visit(self, b.syntax()),
                ast::ElseBranch::IfExpr(e) => visit(self, e.syntax()),
            }
        }
        self.current_label = saved;
    }

    /// Emit an edge for each state the argument of `Transition::To` can
    /// evaluate to, including `if`/`match`/block expressions such as
    /// `Transition::To(if ok { F::Done } else { F::Fail })`.
    fn emit_targets(&mut self, node: &SyntaxNode) {
        let Some(expr) = ast::Expr::cast(node.clone()) else {
            return;
        };
        match expr {
            ast::Expr::IfExpr(it) => self.walk_if(&it, Self::emit_targets),
            ast::Expr::MatchExpr(it) => {
                for arm in it.match_arm_list().into_iter().flat_map(|l| l.arms()) {
                    self.walk_match_arm(&arm, Self::emit_targets);
                }
            }
            ast::Expr::BlockExpr(b) => {
                if let Some(tail) = b.stmt_list().and_then(|l| l.tail_expr()) {
                    self.emit_targets(tail.syntax());
                }
            }
            ast::Expr::ParenExpr(p) => {
                if let Some(inner) = p.expr() {
                    self.emit_targets(inner.syntax());
                }
            }
            _ => {
                if let Some(target) = self.extract_target_state(node) {
                    self.transitions.push(TransitionInfo {
                        source: self.source_state.clone(),
                        target,
                        label: self.current_label.clone(),
                    });
                    return;
                }
                let local = match &expr {
                    ast::Expr::PathExpr(p) => p
                        .path()
                        .filter(|p| p.qualifier().is_none())
                        .and_then(|p| p.segment())
                        .and_then(|s| s.name_ref())
                        .map(|n| n.text().to_string())
                        .filter(|n| n.starts_with(|c: char| c.is_lowercase() || c == '_')),
                    _ => None,
                };
                match local.map(|name| (binding_value(&name, node), name)) {
                    Some((Ok(value), _)) => self.emit_targets(value.syntax()),
                    Some((Err(why), name)) => self.warn(format!(
                        "can't tell which state `Transition::To({})` goes to: `{}` {}; edge omitted",
                        name, name, why
                    )),
                    None => {
                        if self.owns(node) {
                            self.warn(format!(
                                "can't tell which state `Transition::To({})` goes to; edge omitted",
                                label_text(node)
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
    fn owns(&self, node: &SyntaxNode) -> bool {
        self.following.is_empty() || self.path_owner_ok(node).unwrap_or(true)
    }

    /// For a variant path inside a helper, whether it names this FSM's
    /// states (`Fsm::X`, or `Self::X` in `impl Fsm`). `None` when `node`
    /// isn't a path, or has no qualifier to judge by.
    fn path_owner_ok(&self, node: &SyntaxNode) -> Option<bool> {
        let path = match ast::Expr::cast(node.clone())? {
            ast::Expr::PathExpr(p) => p.path()?,
            ast::Expr::CallExpr(c) => match c.expr()? {
                ast::Expr::PathExpr(p) => p.path()?,
                _ => return None,
            },
            ast::Expr::RecordExpr(r) => r.path()?,
            _ => return None,
        };
        let owner = path.qualifier()?.segment()?.name_ref()?.text().to_string();
        let impl_type = self.following.last().and_then(|(_, t)| t.as_deref());
        Some(owner == self.fsm_name || (owner == "Self" && impl_type == Some(&self.fsm_name)))
    }

    /// Follow a free-function call into its body and walk it like a
    /// `process` block, so the helper's own conditions become guards. The
    /// follow is *sound* only when:
    ///
    /// 1. The function name resolves to **exactly one** definition in the
    ///    registry. A name defined several times is skipped, with a warning
    ///    if any of them returns `Transition`; guessing gives phantom edges.
    /// 2. The function's declared return type is `Transition<...>`. Helpers
    ///    that don't return Transition can't drive a state change.
    /// 3. Each `Transition::To(...)` target names this FSM (`Fsm::X`, or
    ///    `Self::X` in `impl Fsm`); others belong to another FSM.
    ///
    /// Every call site is followed, so a helper called from two match arms
    /// yields an edge per arm. A helper already being followed (recursion)
    /// is not entered again.
    fn follow_function(&mut self, func_name: &str, owner: Option<&str>) {
        let candidates: Vec<&FunctionInfo> = self
            .function_registry
            .lookup(func_name)
            .iter()
            .filter(|f| f.impl_type.as_deref() == owner)
            .collect();
        let info = match candidates.as_slice() {
            [] => return,
            [single] => *single,
            several => {
                if several.iter().any(|f| f.returns_transition) {
                    self.warn(format!(
                        "helper `{}` is defined {} times, so its transitions are omitted",
                        func_name,
                        several.len()
                    ));
                }
                return;
            }
        };
        if !info.returns_transition || self.following.iter().any(|(f, _)| f == func_name) {
            return;
        }
        let Some(body) = info.body.clone() else {
            return;
        };

        let saved = self.current_label.clone();
        if self.current_label.is_empty() {
            self.current_label
                .push_event(format!("(via {})", func_name));
        }
        self.following
            .push((func_name.to_string(), info.impl_type.clone()));
        self.extract(body.syntax());
        self.following.pop();
        self.current_label = saved;
    }

    /// Pull a state name out of the argument expression in
    /// `Transition::To(<arg>)`. Handles the three shapes a state variant can
    /// take:
    ///
    /// - `Self::Idle`               → PathExpr
    /// - `Self::Running(0)`         → CallExpr  (tuple variant constructor)
    /// - `Self::Running { speed }`  → RecordExpr (struct variant constructor)
    ///
    /// Anything else (function calls like `helper()`, method calls like
    /// `self.next()`, control-flow expressions) returns `None` — we don't
    /// emit a phantom edge from a name we can't structurally identify as a
    /// state variant.
    fn extract_target_state(&self, node: &SyntaxNode) -> Option<String> {
        let path = match ast::Expr::cast(node.clone())? {
            ast::Expr::PathExpr(p) => p.path()?,
            ast::Expr::CallExpr(c) => match c.expr()? {
                // The callee of `Self::Running(x)` is the variant path
                // `Self::Running`. A bare `helper()` would land here too,
                // but its last segment starts lowercase and is rejected below.
                ast::Expr::PathExpr(p) => p.path()?,
                _ => return None,
            },
            ast::Expr::RecordExpr(r) => r.path()?,
            _ => return None,
        };

        let last = path.segments().last()?.name_ref()?.text().to_string();

        // Variant identifiers start uppercase by convention; calls/locals
        // start lowercase. Filters out `Transition::To(make_idle())` and
        // similar function-call-shaped arguments.
        if !last.chars().next().is_some_and(|c| c.is_uppercase()) {
            return None;
        }

        if last == self.fsm_name || last == "Self" {
            return None;
        }
        if !self.following.is_empty() && self.path_owner_ok(node) == Some(false) {
            return None;
        }
        Some(last)
    }
}

/// `e` without surrounding parentheses, `*` and `&`: `(*ctx)` → `ctx`.
fn strip_derefs(e: ast::Expr) -> ast::Expr {
    let inner = match &e {
        ast::Expr::ParenExpr(p) => p.expr(),
        ast::Expr::PrefixExpr(p) if p.op_kind() == Some(ast::UnaryOp::Deref) => p.expr(),
        ast::Expr::RefExpr(r) => r.expr(),
        _ => None,
    };
    inner.map_or(e, strip_derefs)
}

pub struct SubFsmExtractor {
    pub fsm_name: String,
    pub discovered: HashSet<String>,
    pub context_fields: HashSet<String>,
    /// Name of the hook's context parameter (`ctx` in `|ctx, evt|`). Only
    /// fields read on it are context fields; `evt.child` is not. `None`
    /// accepts any receiver.
    pub ctx_param: Option<String>,
}

impl SubFsmExtractor {
    pub fn new(fsm_name: String) -> Self {
        Self {
            fsm_name,
            discovered: HashSet::new(),
            context_fields: HashSet::new(),
            ctx_param: None,
        }
    }

    pub fn extract(&mut self, node: &SyntaxNode) {
        for child in node.descendants() {
            match_ast! {
                match child {
                    ast::Path(path) => {
                        // Collect *any* CamelCase path root that isn't the owning
                        // FSM, `Self`, or a known std/library prefix. The decision
                        // of "is this a known FSM?" belongs at the call site
                        // where the registry lives — baking suffix heuristics
                        // (`ends_with("Event")`, `"Fsm"`, etc.) in here causes
                        // false negatives for FSMs that happen to share those
                        // suffixes (e.g. an FSM literally named `OrderState`).
                        //
                        // Only multi-segment paths qualify: a bare `Idle` is
                        // most often a variant pattern, not a type reference.
                        //
                        // Every CamelCase segment counts, not just the root,
                        // so module-qualified paths (`sub::ChildFsm::Idle`,
                        // `crate::child::ChildFsm`) are found. A final segment
                        // that follows a CamelCase one is the variant in
                        // `Type::Variant`, so it is skipped.
                        let segments: Vec<String> = path
                            .segments()
                            .filter_map(|s| s.name_ref().map(|n| n.text().to_string()))
                            .collect();
                        if segments.len() < 2 {
                            continue;
                        }
                        let is_camel = |s: &str| s.chars().next().is_some_and(|c| c.is_uppercase());
                        for (i, segment) in segments.iter().enumerate() {
                            let is_variant = i + 1 == segments.len() && is_camel(&segments[i - 1]);
                            if is_camel(segment)
                                && !is_variant
                                && segment != "Self"
                                && segment != &self.fsm_name
                                && !matches!(
                                    segment.as_str(),
                                    "Transition" | "Option" | "Result" | "String"
                                )
                            {
                                self.discovered.insert(segment.clone());
                            }
                        }
                    },
                    ast::FieldExpr(it) => {
                        // Assigning a field (`ctx.child = None;`) doesn't run
                        // the sub-FSM it holds, so it isn't a use.
                        let is_assigned = it
                            .syntax()
                            .parent()
                            .and_then(ast::BinExpr::cast)
                            .is_some_and(|bin| {
                                matches!(
                                    bin.op_kind(),
                                    Some(ast::BinaryOp::Assignment { op: None })
                                ) && bin.lhs().is_some_and(|lhs| lhs.syntax() == it.syntax())
                            });
                        let on_ctx = match (&self.ctx_param, it.expr().map(strip_derefs)) {
                            (None, _) => true,
                            (Some(param), Some(ast::Expr::PathExpr(receiver))) => {
                                receiver.syntax().text().to_string() == *param
                            }
                            _ => false,
                        };
                        if let (false, true, Some(name)) = (is_assigned, on_ctx, it.name_ref()) {
                            self.context_fields.insert(name.text().to_string());
                        }
                    },
                    _ => {}
                }
            }
        }
    }
}

/// Tiny token-by-token cursor over a flat slice. Encapsulates the manual
/// `i += 1`, bounds-check and `tokens[i].kind()` patterns that infected
/// `parse_macro_body` — making the surrounding control flow much easier to
/// audit for off-by-ones and missed advances.
struct Cursor<'a> {
    tokens: &'a [SyntaxToken],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(tokens: &'a [SyntaxToken]) -> Self {
        Self { tokens, pos: 0 }
    }

    fn at_end(&self) -> bool {
        self.pos >= self.tokens.len()
    }

    fn peek(&self) -> Option<&'a SyntaxToken> {
        self.tokens.get(self.pos)
    }

    fn peek_kind(&self) -> Option<SyntaxKind> {
        self.peek().map(|t| t.kind())
    }

    fn peek_text(&self) -> Option<&'a str> {
        self.peek().map(|t| t.text())
    }

    fn peek_kind_at(&self, offset: usize) -> Option<SyntaxKind> {
        self.tokens.get(self.pos + offset).map(|t| t.kind())
    }

    fn advance(&mut self) {
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
    }

    /// Consume the next token if it has `kind`; return whether we did.
    fn eat(&mut self, kind: SyntaxKind) -> bool {
        if self.peek_kind() == Some(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    /// Consume `=>`, tolerating both the single-punct form and the `=` `>`
    /// pair some token streams produce.
    fn eat_fat_arrow(&mut self) -> bool {
        if self.eat(T![=>]) {
            return true;
        }
        if self.peek_kind() == Some(T![=]) && self.peek_kind_at(1) == Some(T![>]) {
            self.advance();
            self.advance();
            return true;
        }
        false
    }
}

/// The original source text spanning `tokens`, comments and spacing
/// included. Rejoining tokens instead can change the code: dropping the
/// space in `_ if` or `/ *` turns them into `_if` or a `/*` comment.
fn source_text(tokens: &[SyntaxToken], tree_text: &str, tree_start: usize) -> String {
    let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else {
        return String::new();
    };
    let start = usize::from(first.text_range().start()) - tree_start;
    let end = usize::from(last.text_range().end()) - tree_start;
    tree_text[start..end].to_string()
}

/// Consume a balanced `{ … }` span from the cursor and return the
/// `(start, end_exclusive)` token indices that cover it. Cursor ends up just
/// past the closing brace on success. Returns `None` if the next token isn't
/// `{` or if the braces are unbalanced.
fn consume_balanced_braces(c: &mut Cursor) -> Option<(usize, usize)> {
    if c.peek_kind() != Some(T!['{']) {
        return None;
    }
    let start = c.pos;
    let mut depth: i32 = 0;
    while !c.at_end() {
        match c.peek_kind() {
            Some(T!['{']) => depth += 1,
            Some(T!['}']) => {
                depth -= 1;
                c.advance();
                if depth == 0 {
                    return Some((start, c.pos));
                }
                continue;
            }
            _ => {}
        }
        c.advance();
    }
    None
}

/// Lifecycle blocks extracted from a single state's body.
#[derive(Default)]
struct StateHooks {
    entry: Option<String>,
    process: Option<String>,
    exit: Option<String>,
}

/// Structurally parse a state body `{ entry: … process: … exit: … }` by
/// wrapping its tokens in a synthetic struct-literal expression, handing it
/// to ra_ap_syntax, and walking the resulting `RecordExpr`. Each closure
/// hook is returned as its full source text (`|args| { body }`).
///
/// Replaces the old `j`-index lifecycle loop. The wrap is `let _ = _S { … };`
/// inside a dummy `fn _f() { … }` so the macro body's struct-literal-shaped
/// syntax becomes a real `ast::RecordExpr` we can walk.
fn parse_state_body_hooks(body_text: &str) -> StateHooks {
    let mut hooks = StateHooks::default();
    let wrapped = format!("fn _f() {{ let _ = _S {}; }}", body_text);
    let parse = SourceFile::parse(&wrapped, Edition::Edition2021);
    let Some(record) = parse
        .tree()
        .syntax()
        .descendants()
        .find_map(ast::RecordExpr::cast)
    else {
        return hooks;
    };
    let Some(field_list) = record.record_expr_field_list() else {
        return hooks;
    };
    for field in field_list.fields() {
        let Some(name_ref) = field.field_name() else {
            continue;
        };
        let Some(expr) = field.expr() else { continue };
        let value_text = expr.syntax().text().to_string();
        match name_ref.text().as_str() {
            "entry" => hooks.entry = Some(value_text),
            "process" => hooks.process = Some(value_text),
            "exit" => hooks.exit = Some(value_text),
            _ => {}
        }
    }
    hooks
}

/// Structurally parse a state's `{ field: type, … }` field list by wrapping
/// its tokens in a synthetic struct declaration and walking the resulting
/// `RecordFieldList`. Field types pass through `canonical_type_text` so
/// downstream alias and registry lookups see the same canonical form.
fn parse_state_fields(fields_text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let wrapped = format!("struct _S {};", fields_text);
    let parse = SourceFile::parse(&wrapped, Edition::Edition2021);
    let Some(s) = parse
        .tree()
        .syntax()
        .descendants()
        .find_map(ast::Struct::cast)
    else {
        return out;
    };
    let Some(ast::FieldList::RecordFieldList(list)) = s.field_list() else {
        return out;
    };
    for field in list.fields() {
        let Some(name) = field.name() else { continue };
        let Some(ty) = field.ty() else { continue };
        out.push((name.text().to_string(), canonical_type_text(&ty)));
    }
    out
}

pub fn parse_macro_body(token_tree: ast::TokenTree) -> Result<FsmDefinition, ParseError> {
    let mut name: Option<String> = None;
    let mut context_type = None;
    let mut states = Vec::new();
    let mut first_state_error: Option<ParseError> = None;

    let tokens: Vec<SyntaxToken> = token_tree
        .syntax()
        .descendants_with_tokens()
        .filter_map(|it| it.into_token())
        .filter(|t| t.kind() != SyntaxKind::WHITESPACE && t.kind() != SyntaxKind::COMMENT)
        .collect();

    let tree_text = token_tree.syntax().text().to_string();
    let tree_start = usize::from(token_tree.syntax().text_range().start());
    let source = |range: &[SyntaxToken]| source_text(range, &tree_text, tree_start);

    let mut c = Cursor::new(&tokens);
    c.eat(T!['{']);

    while !c.at_end() && c.peek_kind() != Some(T!['}']) {
        let Some(text) = c.peek_text() else { break };

        if text == "Name" {
            c.advance();
            if c.eat(T![:]) {
                if let Some(tok) = c.peek() {
                    name = Some(tok.text().to_string());
                    c.advance();
                }
            }
        } else if text == "Context" {
            c.advance();
            if c.eat(T![:]) {
                let mut ty = String::new();
                while !c.at_end()
                    && c.peek_kind() != Some(T![,])
                    && c.peek_text() != Some("Event")
                    && c.peek_text() != Some("States")
                {
                    ty.push_str(c.peek_text().unwrap_or(""));
                    c.advance();
                }
                context_type = Some(ty);
            }
        } else if text == "States" {
            c.advance();
            if c.eat(T![:]) && c.eat(T!['{']) {
                while !c.at_end() && c.peek_kind() != Some(T!['}']) {
                    let state_name = c.peek_text().unwrap_or("").to_string();
                    c.advance();

                    // Optional `{ field: type, … }` field list — structural
                    // parse via a synthetic `struct _S { … };` wrapper.
                    let fields = if let Some((fs, fe)) = consume_balanced_braces(&mut c) {
                        parse_state_fields(&source(&tokens[fs..fe]))
                    } else {
                        Vec::new()
                    };

                    c.eat_fat_arrow();

                    // State body `{ entry: … process: … exit: … }` —
                    // structural parse via a synthetic `let _ = _S { … };`
                    // wrapper.
                    if let Some((bs, be)) = consume_balanced_braces(&mut c) {
                        let hooks = parse_state_body_hooks(&source(&tokens[bs..be]));
                        if let Some(process_block) = hooks.process {
                            states.push(StateDefinition {
                                name: state_name,
                                fields,
                                entry_block: hooks.entry,
                                process_block,
                                exit_block: hooks.exit,
                            });
                        } else if first_state_error.is_none() {
                            first_state_error =
                                Some(ParseError::StateMissingProcessBlock(state_name));
                        }
                    }

                    c.eat(T![,]);
                }
                c.eat(T!['}']);
            }
        } else {
            // Unknown token at the top level — eat it (covers stray `,`,
            // unfamiliar keys we don't know about yet, etc.).
            c.advance();
        }
    }

    let name = name.ok_or(ParseError::MissingName)?;

    if states.is_empty() {
        // Prefer a per-state error so the user sees *which* state is broken
        // rather than just "no states".
        return Err(first_state_error.unwrap_or(ParseError::EmptyStates));
    }

    Ok(FsmDefinition {
        name,
        context_type,
        states,
    })
}

pub fn generate_mermaid_simple(
    fsm: &FsmDefinition,
    include_guards: bool,
    function_registry: &FunctionRegistry,
) -> Result<String, DiagramError> {
    let mut builder = StateDiagramBuilder::default();
    let mut nodes = HashMap::new();
    let mut all_edges = Vec::new();

    for state in &fsm.states {
        let state_name = state.name.clone();
        let node_builder = StateNodeBuilder::default()
            .label(&state_name)
            .map_err(build_err)?;
        let node = builder.node(node_builder).map_err(build_err)?;
        nodes.insert(state_name.clone(), node);

        let mut extractor = TransitionExtractor::new(
            fsm.name.clone(),
            state_name,
            include_guards,
            function_registry,
        );
        let parse = parse_hook(&state.process_block);
        extractor.extract(parse.tree().syntax());

        for trans in extractor.transitions {
            all_edges.push(trans);
        }
    }

    for trans in all_edges {
        if let (Some(src), Some(dst)) = (nodes.get(&trans.source), nodes.get(&trans.target)) {
            let label = format_label_for_mermaid(&trans.label);
            let edge = StateEdgeBuilder::default()
                .source(src.clone())
                .map_err(build_err)?
                .destination(dst.clone())
                .map_err(build_err)?
                .label(&label)
                .map_err(build_err)?;
            builder.edge(edge).map_err(build_err)?;
        }
    }

    Ok(StateDiagram::from(builder)
        .to_string()
        .replace("\r\n", "\n")
        .replace("    direction LR\n", ""))
}

/// Collect every FSM-like name referenced by a single state — both via
/// explicit type paths in its blocks and via the FSM's context-struct fields
/// that the state's code touches. The result is NOT filtered by any known-FSM
/// registry; callers do that themselves (e.g. by intersecting with
/// `all_fsms.contains_key(...)`).
pub fn collect_referenced_fsms_in_state<F>(
    fsm_name: &str,
    fsm_context_type: Option<&str>,
    state: &StateDefinition,
    context_struct_map: &HashMap<String, HashMap<String, String>>,
    resolve_type: F,
) -> BTreeSet<String>
where
    F: Fn(&str) -> String + Copy,
{
    let mut extractor = SubFsmExtractor::new(fsm_name.to_string());

    let hooks = [
        state.entry_block.as_deref(),
        Some(state.process_block.as_str()),
        state.exit_block.as_deref(),
    ];
    for hook in hooks.into_iter().flatten() {
        // Parsed as a closure expression, so its parameters are available.
        let parse = SourceFile::parse(
            &format!("fn _f() {{ let _ = {hook}; }}"),
            Edition::Edition2021,
        );
        let root = parse.tree().syntax().clone();
        extractor.ctx_param = root
            .descendants()
            .find_map(ast::ClosureExpr::cast)
            .and_then(|c| c.param_list()?.params().next()?.pat())
            .and_then(|p| match p {
                ast::Pat::IdentPat(ident) => ident.name().map(|n| n.text().to_string()),
                _ => None,
            });
        extractor.extract(&root);
    }
    let mut found = BTreeSet::new();

    // State fields: `Running { child: ChildFsm }` holds a sub-FSM directly.
    for (_, f_type) in &state.fields {
        add_type_names(&mut found, f_type, resolve_type);
    }

    // Explicit: any CamelCase path roots inside the macro body, resolved
    // through type aliases (`type V = crate::audio::Vol;` → `Vol`).
    for child in &extractor.discovered {
        add_type_names(&mut found, child, resolve_type);
    }

    // Contextual: types of context-struct fields the FSM's code touches.
    // The `Context:` type itself may be qualified, generic or an alias.
    if let Some(ctx_type) = fsm_context_type {
        let mut ctx_names = BTreeSet::new();
        add_type_names(&mut ctx_names, ctx_type, resolve_type);
        for fields in ctx_names.iter().filter_map(|n| context_struct_map.get(n)) {
            for field_name in &extractor.context_fields {
                if let Some(type_name) = fields.get(field_name) {
                    add_type_names(&mut found, type_name, resolve_type);
                }
            }
        }
    }

    found
}

/// Add the bare name of every type in the type text `ty` to `found`,
/// following type aliases: `Option<Box<crate::m::Vol>>` adds `Option`,
/// `Box` and `Vol`. Callers keep only the names of known FSMs or structs.
fn add_type_names<F>(found: &mut BTreeSet<String>, ty: &str, resolve_type: F)
where
    F: Fn(&str) -> String + Copy,
{
    fn walk<F: Fn(&str) -> String>(found: &mut BTreeSet<String>, ty: &str, resolve: &F, depth: u8) {
        for name in type_names(ty) {
            let resolved = resolve(name);
            if resolved == name || depth >= 8 {
                found.insert(name.to_string());
            } else {
                walk(found, &resolved, resolve, depth + 1);
            }
        }
    }
    walk(found, ty, &resolve_type, 0);
}

/// The CamelCase identifiers in a type's text, which are the type names;
/// module segments and lifetimes are lowercase.
fn type_names(ty: &str) -> impl Iterator<Item = &str> {
    ty.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|s| s.chars().next().is_some_and(char::is_uppercase) && *s != "Self")
}

/// Collect every FSM-like name referenced anywhere across all states of `fsm`.
/// Convenience aggregator on top of [`collect_referenced_fsms_in_state`].
pub fn collect_referenced_fsms<F>(
    fsm: &FsmDefinition,
    context_struct_map: &HashMap<String, HashMap<String, String>>,
    resolve_type: F,
) -> BTreeSet<String>
where
    F: Fn(&str) -> String + Copy,
{
    let mut found = BTreeSet::new();
    for state in &fsm.states {
        found.extend(collect_referenced_fsms_in_state(
            &fsm.name,
            fsm.context_type.as_deref(),
            state,
            context_struct_map,
            resolve_type,
        ));
    }
    found
}

fn populate_builder_hierarchical<F>(
    fsm: &FsmDefinition,
    all_fsms: &HashMap<String, &FsmDefinition>,
    context_struct_map: &HashMap<String, HashMap<String, String>>,
    include_guards: bool,
    function_registry: &FunctionRegistry,
    resolve_type: F,
    ancestors: &mut Vec<String>,
) -> Result<StateDiagramBuilder, DiagramError>
where
    F: Fn(&str) -> String + Copy,
{
    let mut builder = StateDiagramBuilder::default();
    let mut nodes = HashMap::new();
    let mut all_edges = Vec::new();

    for state in &fsm.states {
        let state_name = state.name.clone();
        let mut node_builder = StateNodeBuilder::default()
            .label(&state_name)
            .map_err(build_err)?;

        let referenced = collect_referenced_fsms_in_state(
            &fsm.name,
            fsm.context_type.as_deref(),
            state,
            context_struct_map,
            resolve_type,
        );

        // Skip FSMs already on the path from the root: FSMs that refer to
        // each other would otherwise recurse until the stack overflows.
        let mut inner = Vec::new();
        for sub_name in referenced {
            if ancestors.contains(&sub_name) {
                continue;
            }
            if let Some(sub_fsm) = all_fsms.get(&sub_name) {
                ancestors.push(sub_name.clone());
                let sub_builder = populate_builder_hierarchical(
                    sub_fsm,
                    all_fsms,
                    context_struct_map,
                    include_guards,
                    function_registry,
                    resolve_type,
                    ancestors,
                );
                ancestors.pop();
                inner.push((sub_name, StateDiagram::from(sub_builder?)));
            }
        }

        // A state holds one inner diagram. With several sub-FSMs, nest each
        // in its own state named after the FSM.
        let inner_diagram = if inner.len() > 1 {
            let mut wrapper = StateDiagramBuilder::default();
            for (sub_name, diagram) in inner {
                let sub_node = StateNodeBuilder::default()
                    .label(&sub_name)
                    .map_err(build_err)?
                    .inner_diagram(diagram)
                    .map_err(build_err)?;
                wrapper.node(sub_node).map_err(build_err)?;
            }
            Some(StateDiagram::from(wrapper))
        } else {
            inner.pop().map(|(_, diagram)| diagram)
        };
        if let Some(diagram) = inner_diagram {
            node_builder = node_builder.inner_diagram(diagram).map_err(build_err)?;
        }

        let node = builder.node(node_builder).map_err(build_err)?;
        nodes.insert(state_name.clone(), node);

        let mut trans_extractor = TransitionExtractor::new(
            fsm.name.clone(),
            state_name,
            include_guards,
            function_registry,
        );
        let parse = parse_hook(&state.process_block);
        trans_extractor.extract(parse.tree().syntax());

        for trans in trans_extractor.transitions {
            all_edges.push(trans);
        }
    }

    for trans in all_edges {
        if let (Some(src), Some(dst)) = (nodes.get(&trans.source), nodes.get(&trans.target)) {
            let label = format_label_for_mermaid(&trans.label);
            let edge = StateEdgeBuilder::default()
                .source(src.clone())
                .map_err(build_err)?
                .destination(dst.clone())
                .map_err(build_err)?
                .label(&label)
                .map_err(build_err)?;
            builder.edge(edge).map_err(build_err)?;
        }
    }

    Ok(builder)
}

pub fn generate_mermaid_hierarchical<F>(
    fsm: &FsmDefinition,
    all_fsms: &HashMap<String, &FsmDefinition>,
    context_struct_map: &HashMap<String, HashMap<String, String>>,
    include_guards: bool,
    function_registry: &FunctionRegistry,
    resolve_type: F,
) -> Result<String, DiagramError>
where
    F: Fn(&str) -> String + Copy,
{
    let builder = populate_builder_hierarchical(
        fsm,
        all_fsms,
        context_struct_map,
        include_guards,
        function_registry,
        resolve_type,
        &mut vec![fsm.name.clone()],
    )?;
    Ok(StateDiagram::from(builder)
        .to_string()
        .lines()
        // Nested diagrams emit the line at their own indentation.
        .filter(|line| line.trim() != "direction LR")
        .map(|line| format!("{line}\n"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_source() {
        // Source normalization MUST NOT leak Mermaid-presentation tokens
        // (line breaks, entity codes).
        let input = "ctx . timer . is_expired ( )".to_string();
        assert_eq!(normalize_source(input), "ctx.timer.is_expired()");

        let input = "ButtonEvent :: Press".to_string();
        assert_eq!(normalize_source(input), "ButtonEvent::Press");

        let input = "if ! ctx . is_active ( )".to_string();
        assert_eq!(normalize_source(input), "if !ctx.is_active()");

        let input = "ctx.tick_count>=3".to_string();
        assert_eq!(normalize_source(input), "ctx.tick_count >= 3");

        let input = "MyEvent :: Variant { field_a , field_b , field_c , }".to_string();
        assert_eq!(
            normalize_source(input),
            "MyEvent::Variant { field_a, field_b, field_c }",
        );

        let input = "Event :: A | Event :: B".to_string();
        assert_eq!(normalize_source(input), "Event::A | Event::B");

        let input = "Foo{a,b,}".to_string();
        assert_eq!(normalize_source(input), "Foo { a, b }");

        let input = "MyEvent::Variant{field_a,field_b,field_c,}".to_string();
        assert_eq!(
            normalize_source(input),
            "MyEvent::Variant { field_a, field_b, field_c }",
        );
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
            guards: vec!["a > 0".to_string()],
        };
        assert_eq!(format_label_for_mermaid(&label), "Press\n[ if a > 0 ]");
    }

    #[test]
    fn format_label_multiple_guards_joined_with_and() {
        let label = TransitionLabel {
            events: vec!["Press".to_string()],
            guards: vec!["a > 0".to_string(), "b < 5".to_string()],
        };
        assert_eq!(
            format_label_for_mermaid(&label),
            "Press\n[ if a > 0 and b < 5 ]",
        );
    }

    #[test]
    fn format_label_breaks_line_before_destructured_brace() {
        let label = TransitionLabel {
            events: vec!["Apply { a, b }".to_string()],
            guards: vec![],
        };
        assert_eq!(format_label_for_mermaid(&label), "Apply\n{ a, b }");
    }

    #[test]
    fn format_label_guard_only_no_event_part() {
        let label = TransitionLabel {
            events: vec![],
            guards: vec!["x == 1".to_string()],
        };
        assert_eq!(format_label_for_mermaid(&label), "[ if x == 1 ]");
    }

    #[test]
    fn rendered_labels_are_escaped_exactly_once() {
        let fsm = parse_for_test(
            r#"
            state_machine! {
                Name: MyFsm,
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
        )
        .expect("macro should parse");

        let out = generate_mermaid_simple(&fsm, true, &FunctionRegistry::new())
            .expect("diagram should build");
        assert!(
            out.contains("MyEvent#58;#58;Set<br>{ x }<br>[ if ctx.limit"),
            "unexpected label rendering:\n{out}",
        );
        assert!(
            out.contains("MyEvent#58;#58;Reset<br>[ if ctx.armed ]"),
            "match-arm guard should render without a doubled `if`:\n{out}",
        );
    }

    /// Parse `state_machine! { … }` source and run it through `parse_macro_body`.
    fn parse_for_test(src: &str) -> Result<FsmDefinition, ParseError> {
        let parse = SourceFile::parse(src, Edition::Edition2021);
        let token_tree = parse
            .tree()
            .syntax()
            .descendants()
            .find_map(ast::MacroCall::cast)
            .and_then(|m| m.token_tree())
            .expect("test fixture must contain a state_machine! invocation");
        parse_macro_body(token_tree)
    }

    #[test]
    fn parse_macro_body_happy_path() {
        let src = r#"
            state_machine! {
                Name: MiniFsm,
                Context: MiniCtx,
                States: {
                    Idle => {
                        process: |_ctx, _evt| { Transition::None }
                    },
                    Running { speed: u32 } => {
                        entry: |_ctx| {}
                        process: |_ctx, _evt| { Transition::To(Self::Idle) }
                        exit: |_ctx| {}
                    }
                }
            }
        "#;
        let fsm = parse_for_test(src).expect("valid macro should parse");
        assert_eq!(fsm.name, "MiniFsm");
        assert_eq!(
            fsm.states
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Idle", "Running"],
        );
        assert!(fsm.states[1].entry_block.is_some());
        assert!(fsm.states[1].exit_block.is_some());
        // Running has one field
        assert_eq!(fsm.states[1].fields.len(), 1);
        assert_eq!(fsm.states[1].fields[0].0, "speed");
    }

    #[test]
    fn parse_macro_body_missing_name_errors() {
        let src = r#"
            state_machine! {
                States: {
                    Idle => { process: |_ctx, _evt| { Transition::None } }
                }
            }
        "#;
        assert_eq!(parse_for_test(src).unwrap_err(), ParseError::MissingName);
    }

    #[test]
    fn parse_macro_body_empty_states_errors() {
        // No States: block at all.
        let src = r#"
            state_machine! {
                Name: NoStates,
                Context: SomeCtx
            }
        "#;
        assert_eq!(parse_for_test(src).unwrap_err(), ParseError::EmptyStates);

        // Empty States: block.
        let src = r#"
            state_machine! {
                Name: EmptyStates,
                States: {}
            }
        "#;
        assert_eq!(parse_for_test(src).unwrap_err(), ParseError::EmptyStates);
    }

    #[test]
    fn parse_macro_body_state_missing_process_block_errors() {
        // `Broken` has only an `entry:` block, no `process:`.
        let src = r#"
            state_machine! {
                Name: Partial,
                States: {
                    Broken => {
                        entry: |_ctx| {}
                    }
                }
            }
        "#;
        assert_eq!(
            parse_for_test(src).unwrap_err(),
            ParseError::StateMissingProcessBlock("Broken".to_string()),
        );
    }

    /// Parse Rust source and return the first function definition found.
    fn parse_first_fn(src: &str) -> ast::Fn {
        let parse = SourceFile::parse(src, Edition::Edition2021);
        parse
            .tree()
            .syntax()
            .descendants()
            .find_map(ast::Fn::cast)
            .expect("test fixture must contain a function")
    }

    #[test]
    fn analyze_function_records_return_type_and_body() {
        let src = r#"
            fn handle(ctx: &mut Ctx) -> Transition<MyFsm> {
                if ctx.flag {
                    Transition::To(Self::Ready)
                } else {
                    Transition::To(MyFsm::Idle)
                }
            }
        "#;
        let f = parse_first_fn(src);
        let (name, info) = analyze_function(&f).expect("function should analyze");
        assert_eq!(name, "handle");
        assert!(info.returns_transition);
        assert!(info.body.is_some());
    }

    /// Parse a `let x: Ty = …;` and return the `Ty` AST node — handy for
    /// canonical_type_text tests since `ast::Type` doesn't have a top-level
    /// parser entry point.
    fn parse_type(ty_src: &str) -> ast::Type {
        let src = format!("fn _f() {{ let _x: {} = todo!(); }}", ty_src);
        let parse = SourceFile::parse(&src, Edition::Edition2021);
        parse
            .tree()
            .syntax()
            .descendants()
            .find_map(ast::LetStmt::cast)
            .and_then(|s| s.ty())
            .expect("test fixture must declare a typed local")
    }

    #[test]
    fn canonical_type_text_keeps_generics() {
        // A sub-FSM is often held as `Option<_>` or `Box<_>`, so generic
        // arguments must survive for `type_names` to find it.
        assert_eq!(canonical_type_text(&parse_type("Vec<MyFsm>")), "Vec<MyFsm>");
        assert_eq!(
            canonical_type_text(&parse_type("Result<Transition<Self>, Err>")),
            "Result<Transition<Self>,Err>",
        );
    }

    #[test]
    fn canonical_type_text_preserves_path_segments() {
        assert_eq!(
            canonical_type_text(&parse_type("Foo::Bar::Baz")),
            "Foo::Bar::Baz"
        );
        assert_eq!(canonical_type_text(&parse_type("MyFsm")), "MyFsm");
    }

    #[test]
    fn canonical_type_text_preserves_reference_marker() {
        // Refs aren't dereferenced — the marker has to survive so an alias
        // written `type Foo = &MyFsm;` still keys the same way.
        assert_eq!(canonical_type_text(&parse_type("&MyFsm")), "&MyFsm");
    }

    #[test]
    fn canonical_type_text_unwraps_parentheses() {
        assert_eq!(canonical_type_text(&parse_type("(MyFsm)")), "MyFsm");
    }

    #[test]
    fn analyze_function_does_not_match_substring_named_types() {
        // The old substring check fired on `MyTransition` too — fixed by
        // segment-name matching.
        let src = r#"
            fn helper(ctx: &Ctx) -> MyTransition { todo!() }
        "#;
        let f = parse_first_fn(src);
        let (_, info) = analyze_function(&f).expect("should analyze");
        assert!(
            !info.returns_transition,
            "MyTransition should not be classified as Transition",
        );
    }

    #[test]
    fn analyze_function_finds_transition_inside_generic_args() {
        // `Result<Transition<Self>, Err>` — the outer type isn't Transition
        // but its generic arg is.
        let src = r#"
            fn try_step() -> Result<Transition<Self>, MyErr> { todo!() }
        "#;
        let f = parse_first_fn(src);
        let (_, info) = analyze_function(&f).expect("should analyze");
        assert!(info.returns_transition);
    }

    #[test]
    fn analyze_function_skips_helpers_not_returning_transition() {
        let src = r#"
            fn helper(ctx: &mut Ctx) -> u32 {
                Transition::To(Self::Ready);
                42
            }
        "#;
        let f = parse_first_fn(src);
        let (_, info) = analyze_function(&f).expect("function should analyze");
        // Body still mentions Transition::To, but returns_transition gates
        // whether the follow-site will use it at all.
        assert!(!info.returns_transition);
    }

    #[test]
    fn function_registry_returns_none_on_collision() {
        let mut reg = FunctionRegistry::new();
        reg.record(
            "shared_name".to_string(),
            FunctionInfo {
                returns_transition: true,
                ..FunctionInfo::default()
            },
        );
        reg.record(
            "shared_name".to_string(),
            FunctionInfo {
                returns_transition: true,
                ..FunctionInfo::default()
            },
        );
        // Two definitions with the same short name — the registry refuses to
        // pick one. The follow site will skip rather than emit phantom edges.
        assert!(reg.lookup_unambiguous("shared_name").is_none());
        assert!(reg.lookup_unambiguous("never_seen").is_none());
    }

    #[test]
    fn function_registry_resolves_unique_name() {
        let mut reg = FunctionRegistry::new();
        reg.record(
            "unique".to_string(),
            FunctionInfo {
                returns_transition: true,
                ..FunctionInfo::default()
            },
        );
        let info = reg.lookup_unambiguous("unique").expect("should resolve");
        assert!(info.returns_transition);
    }

    #[test]
    fn parse_macro_body_handles_closure_with_pipe_in_body() {
        // Match alternation `|` inside the closure body must NOT confuse the
        // pipe-counter that delimits the closure's arg list. The body's `|`s
        // are inside the `{...}` block, so `inner_depth > 0` short-circuits
        // the break check entirely.
        let src = r#"
            state_machine! {
                Name: AltFsm,
                States: {
                    Active => {
                        process: |_ctx, evt| {
                            match evt {
                                Event::A | Event::B => Transition::To(Self::Done),
                                _ => Transition::None,
                            }
                        }
                    },
                    Done => {
                        process: |_ctx, _evt| { Transition::None }
                    }
                }
            }
        "#;
        let fsm = parse_for_test(src).expect("alternation in pattern should parse");
        assert_eq!(fsm.name, "AltFsm");
        assert_eq!(fsm.states.len(), 2);
    }

    #[test]
    fn parse_macro_body_handles_multiple_lifecycle_hooks_per_state() {
        // entry, process, exit all present, written as `state_machine!`
        // takes them (no commas between hooks), plus another state after —
        // the lifecycle parser must terminate each block at the right point.
        let src = r#"
            state_machine! {
                Name: TriHook,
                States: {
                    Loaded => {
                        entry: |_ctx| { let _x = 1; }
                        process: |_ctx, _evt| { Transition::To(Self::Empty) }
                        exit: |_ctx| { let _y = 2; }
                    },
                    Empty => {
                        process: |_ctx, _evt| { Transition::None }
                    }
                }
            }
        "#;
        let fsm = parse_for_test(src).expect("multi-hook state should parse");
        let loaded = &fsm.states[0];
        assert_eq!(loaded.name, "Loaded");
        assert!(loaded
            .entry_block
            .as_deref()
            .is_some_and(|b| b.contains("_x = 1")));
        assert!(loaded.process_block.contains("Self::Empty"));
        assert!(loaded
            .exit_block
            .as_deref()
            .is_some_and(|b| b.contains("_y = 2")));
        assert_eq!(fsm.states[1].name, "Empty");
    }

    /// Build a TransitionExtractor and feed it a `process` body fragment.
    /// Returns the list of (target_state, label_events) pairs it produced.
    fn extract_transitions(
        fsm_name: &str,
        source_state: &str,
        body: &str,
    ) -> Vec<(String, Vec<String>)> {
        let registry = FunctionRegistry::new();
        let mut ex = TransitionExtractor::new(
            fsm_name.to_string(),
            source_state.to_string(),
            true,
            &registry,
        );
        let parse = SourceFile::parse(body, Edition::Edition2021);
        ex.extract(parse.tree().syntax());
        ex.transitions
            .into_iter()
            .map(|t| (t.target, t.label.events))
            .collect()
    }

    #[test]
    fn destructured_pattern_gets_line_break_and_spaces_end_to_end() {
        // Regression: destructured match patterns must render with a
        // line break before the brace and a single space between fields. The
        // old `clean_tokens` pipeline produced the dense form
        // (`Foo{a,b,c,}`); the new normalize_source + format_label_for_mermaid
        // pipeline must produce `Foo\n{ a, b, c }`. End-to-end through
        // parse_macro_body → TransitionExtractor → format_label_for_mermaid.
        let src = r#"
            state_machine! {
                Name: MyFsm,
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
        "#;
        let fsm = parse_for_test(src).expect("macro should parse");
        let active = fsm
            .states
            .iter()
            .find(|s| s.name == "Active")
            .expect("Active state");

        let registry = FunctionRegistry::new();
        let mut ex =
            TransitionExtractor::new("MyFsm".to_string(), "Active".to_string(), true, &registry);
        let parse = SourceFile::parse(&active.process_block, Edition::Edition2021);
        ex.extract(parse.tree().syntax());

        let labels: Vec<String> = ex
            .transitions
            .iter()
            .map(|t| format_label_for_mermaid(&t.label))
            .collect();

        let expected_single = "MyEvent::Single\n{ x }";
        let expected_multi = "MyEvent::Multi\n{ a, b, c, d, e, f, g, h }";

        assert!(
            labels.iter().any(|l| l == expected_single),
            "missing properly-rendered single-field destructure\n  \
             expected: {}\n  got: {:#?}",
            expected_single,
            labels,
        );
        assert!(
            labels.iter().any(|l| l == expected_multi),
            "missing properly-rendered multi-field destructure\n  \
             expected: {}\n  got: {:#?}",
            expected_multi,
            labels,
        );
    }

    #[test]
    fn extract_target_state_handles_all_three_variant_shapes() {
        // Path: Self::A, Call: Self::B(0), Record: Self::C { x: 0 }
        let body = r#"
            fn _f() {
                Transition::To(Self::A);
                Transition::To(Self::B(0));
                Transition::To(Self::C { x: 0 });
            }
        "#;
        let mut targets: Vec<String> = extract_transitions("Fsm", "Start", body)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
        targets.sort();
        assert_eq!(
            targets,
            vec!["A".to_string(), "B".to_string(), "C".to_string()]
        );
    }

    #[test]
    fn extract_target_state_rejects_function_call_arguments() {
        // `Transition::To(make_idle())` — `make_idle` starts lowercase so the
        // structural check correctly refuses to emit "make_idle" as a state.
        // (The function-following pass handles indirect transitions instead.)
        let body = r#"
            fn _f() {
                Transition::To(make_idle());
            }
        "#;
        let targets = extract_transitions("Fsm", "Start", body);
        assert!(
            targets.is_empty(),
            "expected no direct target from a function-call arg, got {:?}",
            targets,
        );
    }

    #[test]
    fn extract_target_state_rejects_method_call_argument() {
        // `Transition::To(self.next())` — MethodCallExpr isn't a variant
        // constructor; emit nothing rather than guessing.
        let body = r#"
            fn _f() {
                Transition::To(self.next());
            }
        "#;
        let targets = extract_transitions("Fsm", "Start", body);
        assert!(
            targets.is_empty(),
            "method-call arg should not become a target"
        );
    }

    #[test]
    fn parse_macro_body_handles_no_arg_closure() {
        // `|| { body }` — empty args. The pipe-counter version could mis-count
        // these because the two `|`s are adjacent.
        let src = r#"
            state_machine! {
                Name: NoArgs,
                States: {
                    Only => {
                        entry: || { let _z = 0; }
                        process: |_c, _e| { Transition::None }
                    }
                }
            }
        "#;
        let fsm = parse_for_test(src).expect("no-arg closure should parse");
        assert!(fsm.states[0].entry_block.is_some());
    }

    #[test]
    fn parse_macro_body_handles_bitwise_or_in_closure_body() {
        // `flags | OTHER_FLAG` inside the body must not affect closure
        // boundaries — the body is inside `{...}` so depth tracking covers it.
        let src = r#"
            state_machine! {
                Name: BitOr,
                States: {
                    Active => {
                        process: |ctx, _evt| {
                            let _mask = ctx.flags | 0b1010;
                            Transition::None
                        }
                    }
                }
            }
        "#;
        let fsm = parse_for_test(src).expect("bitwise-or in body should parse");
        assert_eq!(fsm.states[0].name, "Active");
        // The process block text should contain the body's bitwise-or expression.
        assert!(fsm.states[0].process_block.contains("flags"));
    }

    #[test]
    fn parse_macro_body_handles_state_with_no_fields() {
        // No `{ field: ty }` between state name and `=>`.
        let src = r#"
            state_machine! {
                Name: NoFields,
                States: {
                    Alpha => { process: |_c, _e| { Transition::None } },
                    Beta => { process: |_c, _e| { Transition::None } }
                }
            }
        "#;
        let fsm = parse_for_test(src).expect("fieldless states should parse");
        assert_eq!(fsm.states.len(), 2);
        assert!(fsm.states.iter().all(|s| s.fields.is_empty()));
    }

    #[test]
    fn parse_macro_body_reports_first_broken_state_when_others_also_broken() {
        // If multiple states are malformed, surface the FIRST one — enough
        // signal for the user to start fixing without overwhelming them.
        let src = r#"
            state_machine! {
                Name: Multi,
                States: {
                    First => {
                        entry: |_ctx| {}
                    },
                    Second => {
                        exit: |_ctx| {}
                    }
                }
            }
        "#;
        assert_eq!(
            parse_for_test(src).unwrap_err(),
            ParseError::StateMissingProcessBlock("First".to_string()),
        );
    }

    /// Render `src` (one `state_machine!`) as a simple diagram.
    fn simple_diagram(src: &str, registry: &FunctionRegistry) -> String {
        let fsm = parse_for_test(src).expect("macro should parse");
        generate_mermaid_simple(&fsm, true, registry).expect("diagram should build")
    }

    /// Parse every `state_machine!` in `src`.
    fn parse_all_for_test(src: &str) -> Vec<FsmDefinition> {
        SourceFile::parse(src, Edition::Edition2021)
            .tree()
            .syntax()
            .descendants()
            .filter_map(ast::MacroCall::cast)
            .filter_map(|m| m.token_tree())
            .map(|tt| parse_macro_body(tt).expect("macro should parse"))
            .collect()
    }

    /// Render the first FSM in `fsms` as a hierarchical diagram, with no
    /// context structs or aliases.
    fn hierarchical_diagram(fsms: &[FsmDefinition]) -> String {
        let all: HashMap<String, &FsmDefinition> =
            fsms.iter().map(|f| (f.name.clone(), f)).collect();
        generate_mermaid_hierarchical(
            &fsms[0],
            &all,
            &HashMap::new(),
            true,
            &FunctionRegistry::new(),
            |t: &str| t.to_string(),
        )
        .expect("diagram should build")
    }

    #[test]
    fn else_branch_gets_the_negated_condition() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, States: {
                Idle => { process: |ctx, evt| {
                    if ctx.ready { Transition::To(Self::Run) } else { Transition::To(Self::Wait) }
                } },
                Run => { process: |_c, _e| { Transition::None } },
                Wait => { process: |_c, _e| { Transition::None } },
            } }"#,
            &FunctionRegistry::new(),
        );
        assert!(out.contains("S0 --> S1 : [ if ctx.ready ]\n"), "{out}");
        assert!(out.contains("S0 --> S2 : [ if !ctx.ready ]\n"), "{out}");
    }

    #[test]
    fn else_if_chain_negates_each_earlier_condition() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, States: {
                Idle => { process: |ctx, evt| {
                    if ctx.a { Transition::To(Self::A) }
                    else if ctx.n > 1 { Transition::To(Self::B) }
                    else { Transition::To(Self::C) }
                } },
                A => { process: |_c, _e| { Transition::None } },
                B => { process: |_c, _e| { Transition::None } },
                C => { process: |_c, _e| { Transition::None } },
            } }"#,
            &FunctionRegistry::new(),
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
        let negate = |src: &str| {
            let file = SourceFile::parse(
                &format!("fn _f() {{ let _ = {src}; }}"),
                Edition::Edition2021,
            );
            let init = file
                .tree()
                .syntax()
                .descendants()
                .find_map(ast::LetStmt::cast)
                .and_then(|l| l.initializer())
                .expect("fixture has an initializer");
            negate_condition(&init)
        };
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
        let fsm = parse_for_test(
            r#"state_machine! { Name: F, States: {
                Idle => { process: |ctx, evt| {
                    if let E::Start = evt { Transition::To(Self::Run) } else { Transition::None }
                } },
                Run => { process: |_c, _e| { Transition::None } },
            } }"#,
        )
        .expect("macro should parse");
        let out = generate_mermaid_simple(&fsm, false, &FunctionRegistry::new())
            .expect("diagram should build");
        assert!(out.contains("S0 --> S1 : let E#58;#58;Start"), "{out}");
    }

    #[test]
    fn helper_called_from_two_arms_yields_an_edge_per_arm() {
        let helper = SourceFile::parse(
            "fn handle(ctx: &mut C) -> Transition<F> { Transition::To(F::Done) }",
            Edition::Edition2021,
        )
        .tree()
        .syntax()
        .descendants()
        .find_map(ast::Fn::cast)
        .expect("fixture has a fn");
        let mut registry = FunctionRegistry::new();
        let (name, info) = analyze_function(&helper).expect("fn has a name");
        registry.record(name, info);

        let out = simple_diagram(
            r#"state_machine! { Name: F, States: {
                Idle => { process: |ctx, evt| {
                    match evt {
                        E::A => handle(ctx),
                        E::B if ctx.x => handle(ctx),
                        _ => Transition::None,
                    }
                } },
                Done => { process: |_c, _e| { Transition::None } },
            } }"#,
            &registry,
        );
        assert!(out.contains("S0 --> S1 : E#58;#58;A\n"), "{out}");
        assert!(
            out.contains("S0 --> S1 : E#58;#58;B<br>[ if ctx.x ]\n"),
            "{out}"
        );
    }

    #[test]
    fn mutually_referencing_fsms_do_not_recurse_forever() {
        let fsms = parse_all_for_test(
            r#"
            state_machine! { Name: Root, States: {
                R => { process: |c, e| { let _ = Parent::A; Transition::None } } } }
            state_machine! { Name: Parent, States: {
                A => { process: |c, e| { let _ = Child::X; Transition::None } } } }
            state_machine! { Name: Child, States: {
                X => { process: |c, e| { let _ = Parent::A; Transition::None } } } }
            "#,
        );
        let out = hierarchical_diagram(&fsms);
        assert!(out.contains("state \"A\" as S0_0\n"), "{out}");
        assert!(out.contains("state \"X\" as S0_0_0\n"), "{out}");
        assert!(
            !out.contains("S0_0_0_0"),
            "Parent nested inside Child again:\n{out}"
        );
    }

    #[test]
    fn state_using_two_sub_fsms_nests_both_in_a_stable_order() {
        let fsms = parse_all_for_test(
            r#"
            state_machine! { Name: Top, States: {
                Running => { process: |c, e| {
                    let _ = SensorFsm::S1;
                    let _ = MotorFsm::M1;
                    Transition::None
                } } } }
            state_machine! { Name: MotorFsm, States: { M1 => { process: |c, e| { Transition::None } } } }
            state_machine! { Name: SensorFsm, States: { S1 => { process: |c, e| { Transition::None } } } }
            "#,
        );
        let out = hierarchical_diagram(&fsms);
        let motor = out.find("state \"MotorFsm\" as S0_0\n");
        let sensor = out.find("state \"SensorFsm\" as S0_1\n");
        assert!(motor.is_some() && sensor.is_some(), "{out}");
        assert!(out.contains("state \"M1\" as S0_0_0\n"), "{out}");
        assert!(out.contains("state \"S1\" as S0_1_0\n"), "{out}");
    }

    #[test]
    fn sub_fsms_in_state_fields_and_module_paths_are_found() {
        let fsms = parse_all_for_test(
            r#"
            state_machine! { Name: Top, States: {
                Holding { child: ChildFsm } => { process: |c, e| { Transition::None } },
                Pathed => { process: |c, e| { let _ = sub::OtherFsm::K; Transition::None } },
            } }
            state_machine! { Name: ChildFsm, States: { C1 => { process: |c, e| { Transition::None } } } }
            state_machine! { Name: OtherFsm, States: { K => { process: |c, e| { Transition::None } } } }
            "#,
        );
        let refs = collect_referenced_fsms(&fsms[0], &HashMap::new(), |t: &str| t.to_string());
        assert!(refs.contains("ChildFsm"), "{refs:?}");
        assert!(refs.contains("OtherFsm"), "{refs:?}");
        assert!(!refs.contains("K"), "variant taken for a type: {refs:?}");

        let out = hierarchical_diagram(&fsms);
        assert!(out.contains("state \"C1\" as S0_0\n"), "{out}");
        assert!(out.contains("state \"K\" as S1_0\n"), "{out}");
    }

    /// Referenced FSM names for the first FSM in `src`, given context
    /// structs as `(name, [(field, type)])` and aliases as `(alias, type)`.
    fn referenced_with(
        src: &str,
        structs: &[(&str, &[(&str, &str)])],
        aliases: &[(&str, &str)],
    ) -> BTreeSet<String> {
        let fsms = parse_all_for_test(src);
        let structs: HashMap<String, HashMap<String, String>> = structs
            .iter()
            .map(|(name, fields)| {
                let fields = fields
                    .iter()
                    .map(|(f, ty)| (f.to_string(), canonical_type_text(&parse_type(ty))))
                    .collect();
                (name.to_string(), fields)
            })
            .collect();
        let aliases: HashMap<String, String> = aliases
            .iter()
            .map(|(a, ty)| (a.to_string(), canonical_type_text(&parse_type(ty))))
            .collect();
        let resolve = |t: &str| aliases.get(t).cloned().unwrap_or_else(|| t.to_string());
        collect_referenced_fsms(&fsms[0], &structs, resolve)
    }

    #[test]
    fn wildcard_guard_and_division_by_deref_survive_parsing() {
        // Rejoining tokens used to produce `_if` and a `/*` comment.
        let out = simple_diagram(
            r#"state_machine! { Name: F, States: {
                Idle => { process: |ctx, evt| {
                    let r = ctx.x / *ctx.d;
                    match evt {
                        _ if ctx.armed => Transition::To(F::Done),
                    }
                } },
                Done => { process: |_c, _e| { Transition::None } },
            } }"#,
            &FunctionRegistry::new(),
        );
        assert!(out.contains("S0 --> S1 : _<br>[ if ctx.armed ]\n"), "{out}");
    }

    #[test]
    fn sub_fsm_inside_option_box_or_qualified_context_is_found() {
        let src = r#"state_machine! { Name: Player, Context: crate::ctx::PCtx<'static>, States: {
            Playing => { process: |ctx, evt| {
                if let Some(v) = ctx.volume.as_mut() { v.dispatch(&mut (), evt); }
                ctx.eq.dispatch(&mut (), evt);
                Transition::None
            } },
        } }"#;
        let refs = referenced_with(
            src,
            &[(
                "PCtx",
                &[("volume", "Option<Vol>"), ("eq", "Box<crate::audio::Eq>")],
            )],
            &[],
        );
        assert!(refs.contains("Vol"), "{refs:?}");
        assert!(refs.contains("Eq"), "{refs:?}");
    }

    #[test]
    fn clearing_a_sub_fsm_field_is_not_a_use() {
        let fields: &[(&str, &str)] = &[("volume", "Option<Vol>")];
        let refs = referenced_with(
            r#"state_machine! { Name: Player, Context: PCtx, States: {
                Stopped => {
                    entry: |ctx| { ctx.volume = None; }
                    process: |c, e| { Transition::None }
                },
            } }"#,
            &[("PCtx", fields)],
            &[],
        );
        assert!(!refs.contains("Vol"), "{refs:?}");
    }

    #[test]
    fn sub_fsm_inside_option_state_field_is_found() {
        let refs = referenced_with(
            r#"state_machine! { Name: Top, States: {
                Holding { child: Option<ChildFsm> } => { process: |c, e| { Transition::None } },
            } }"#,
            &[],
            &[],
        );
        assert!(refs.contains("ChildFsm"), "{refs:?}");
    }

    #[test]
    fn alias_to_qualified_path_resolves_to_the_fsm() {
        let refs = referenced_with(
            r#"state_machine! { Name: Top, States: {
                Running => { process: |c, e| { let _ = V::Mid; Transition::None } },
            } }"#,
            &[],
            &[("V", "crate::audio::Vol")],
        );
        assert!(refs.contains("Vol"), "{refs:?}");
        assert!(!refs.contains("crate::audio::Vol"), "{refs:?}");
    }

    #[test]
    fn transition_to_if_or_match_emits_an_edge_per_branch() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, States: {
                Idle => { process: |ctx, evt| {
                    match evt {
                        E::Go => Transition::To(if ctx.ok { F::Done } else { F::Fail }),
                        E::Pick => Transition::To(match ctx.n { 0 => F::Done, _ => F::Fail }),
                    }
                } },
                Done => { process: |_c, _e| { Transition::None } },
                Fail => { process: |_c, _e| { Transition::None } },
            } }"#,
            &FunctionRegistry::new(),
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
        let helper = parse_first_fn(
            "fn check(c: &C) -> Option<Transition<F>> { Some(Transition::To(F::Done)) }",
        );
        let mut registry = FunctionRegistry::new();
        let (name, info) = analyze_function(&helper).expect("fn has a name");
        registry.record(name, info);

        let out = simple_diagram(
            r#"state_machine! { Name: F, States: {
                Idle => { process: |ctx, evt| {
                    if let Some(t) = check(ctx) { return t; }
                    Transition::None
                } },
                Done => { process: |_c, _e| { Transition::None } },
            } }"#,
            &registry,
        );
        assert!(out.contains("S0 --> S1 : (via check)\n"), "{out}");
    }

    #[test]
    fn compound_guards_keep_their_meaning_when_joined() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, States: {
                Idle => { process: |ctx, evt| {
                    if ctx.a || ctx.b { if ctx.c { return Transition::To(F::Done); } }
                    Transition::None
                } },
                Done => { process: |_c, _e| { Transition::None } },
            } }"#,
            &FunctionRegistry::new(),
        );
        assert!(out.contains("[ if (ctx.a or ctx.b) and ctx.c ]"), "{out}");
    }

    #[test]
    fn has_top_level_or_ignores_bracketed_or() {
        assert!(has_top_level_or("a or b"));
        assert!(!has_top_level_or("!(a or b)"));
        assert!(!has_top_level_or("f(a or b)"));
        assert!(!has_top_level_or("ctx.order"));
    }

    /// Registry holding every `fn` in `src`.
    fn registry_for(src: &str) -> FunctionRegistry {
        let mut registry = FunctionRegistry::new();
        for func in SourceFile::parse(src, Edition::Edition2021)
            .tree()
            .syntax()
            .descendants()
            .filter_map(ast::Fn::cast)
        {
            let (name, info) = analyze_function(&func).expect("fn has a name");
            registry.record(name, info);
        }
        registry
    }

    #[test]
    fn self_targets_count_only_from_the_fsms_own_impl() {
        let registry = registry_for(
            r#"
            impl Other { fn check(c: &C) -> Transition<Self> { Transition::To(Self::Gone) } }
            impl Parent { fn own(c: &C) -> Transition<Self> { Transition::To(Self::Run) } }
            "#,
        );
        let out = simple_diagram(
            r#"state_machine! { Name: Parent, States: {
                Idle => { process: |ctx, evt| {
                    let _ = Other::check(ctx);
                    Parent::own(ctx)
                } },
                Run => { process: |_c, _e| { Transition::None } },
                Gone => { process: |_c, _e| { Transition::None } },
            } }"#,
            &registry,
        );
        assert!(out.contains("S0 --> S1 : (via own)\n"), "{out}");
        assert!(!out.contains("S0 --> S2"), "phantom edge to Gone:\n{out}");
    }

    #[test]
    fn let_chain_splits_into_event_and_guard() {
        let src = r#"state_machine! { Name: F, States: {
            Idle => { process: |ctx, evt| {
                if let Some(x) = foo() && ctx.ok { Transition::To(F::Gone) } else { Transition::To(F::Run) }
            } },
            Run => { process: |_c, _e| { Transition::None } },
            Gone => { process: |_c, _e| { Transition::None } },
        } }"#;
        let out = simple_diagram(src, &FunctionRegistry::new());
        assert!(
            out.contains("S0 --> S2 : let Some(x) = foo()<br>[ if ctx.ok ]\n"),
            "{out}"
        );
        // A failed `let` can't be stated as a guard.
        assert!(out.contains("S0 --> S1 : *\n"), "{out}");

        let fsm = parse_for_test(src).expect("macro should parse");
        let out = generate_mermaid_simple(&fsm, false, &FunctionRegistry::new())
            .expect("diagram should build");
        assert!(out.contains("S0 --> S2 : let Some(x) = foo()\n"), "{out}");
    }

    #[test]
    fn only_fields_of_the_ctx_parameter_count() {
        let fields: &[(&str, &str)] = &[("child", "Option<ChildFsm>")];
        let refs = referenced_with(
            r#"state_machine! { Name: Top, Context: Ctx, States: {
                A => { process: |c, evt| { let _ = evt.child; Transition::None } },
            } }"#,
            &[("Ctx", fields)],
            &[],
        );
        assert!(!refs.contains("ChildFsm"), "{refs:?}");

        let refs = referenced_with(
            r#"state_machine! { Name: Top, Context: Ctx, States: {
                A => { process: |c, evt| { c.child.as_mut(); Transition::None } },
            } }"#,
            &[("Ctx", fields)],
            &[],
        );
        assert!(refs.contains("ChildFsm"), "{refs:?}");
    }

    #[test]
    fn turbofish_helper_call_is_followed() {
        let registry =
            registry_for("fn decide<T>(c: &C) -> Transition<F> { Transition::To(F::Run) }");
        let out = simple_diagram(
            r#"state_machine! { Name: F, States: {
                Idle => { process: |ctx, evt| { decide::<Cfg>(ctx) } },
                Run => { process: |_c, _e| { Transition::None } },
            } }"#,
            &registry,
        );
        assert!(out.contains("S0 --> S1 : (via decide)\n"), "{out}");
    }

    #[test]
    fn label_text_keeps_closure_pipes() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, States: {
                Idle => { process: |ctx, evt| {
                    if ctx.items.iter().any(|x| *x > 0) || ctx.force {
                        return Transition::To(F::Run);
                    }
                    Transition::None
                } },
                Run => { process: |_c, _e| { Transition::None } },
            } }"#,
            &FunctionRegistry::new(),
        );
        assert!(
            out.contains("[ if ctx.items.iter().any(|x| *x #62; 0) or ctx.force ]"),
            "{out}"
        );
    }

    #[test]
    fn early_return_adds_negated_guard_to_the_rest_of_the_block() {
        let out = simple_diagram(
            r#"state_machine! { Name: F, States: {
                A => { process: |ctx, evt| {
                    if !ctx.ready { return Transition::None; }
                    if ctx.broken { panic!("broken"); }
                    if let Some(x) = ctx.opt { return Transition::None; }
                    if ctx.skip { log(); }
                    Transition::To(F::B)
                } }
                B => { process: |_c, _e| { Transition::None } }
            } }"#,
            &FunctionRegistry::new(),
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
            r#"state_machine! { Name: F, States: {
                A => { process: |ctx, evt| {
                    let next = if ctx.n > 3 { F::B } else { F::C };
                    let same = next;
                    Transition::To(same)
                } }
                B => { process: |_c, _e| { Transition::None } }
                C => { process: |_c, _e| { Transition::None } }
            } }"#,
            &FunctionRegistry::new(),
        );
        assert!(out.contains("S0 --> S1 : [ if ctx.n #62; 3 ]\n"), "{out}");
        assert!(
            out.contains("S0 --> S2 : [ if !(ctx.n #62; 3) ]\n"),
            "{out}"
        );
    }

    #[test]
    fn helper_guards_appear_on_its_edges() {
        let registry = registry_for(
            r#"fn decide(c: &C) -> Transition<F> {
                if c.ok { Transition::To(F::B) } else { Transition::None }
            }"#,
        );
        let out = simple_diagram(
            r#"state_machine! { Name: F, States: {
                A => { process: |ctx, evt| { match evt { Ev::Go => decide(ctx), _ => Transition::None } } }
                B => { process: |_c, _e| { decide(_c) } }
            } }"#,
            &registry,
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
        let registry = registry_for(
            r#"fn again(c: &C) -> Transition<F> {
                if c.more { again(c) } else { Transition::To(F::B) }
            }"#,
        );
        let out = simple_diagram(
            r#"state_machine! { Name: F, States: {
                A => { process: |ctx, evt| { again(ctx) } }
                B => { process: |_c, _e| { Transition::None } }
            } }"#,
            &registry,
        );
        assert!(
            out.contains("S0 --> S1 : (via again)<br>[ if !c.more ]\n"),
            "{out}"
        );
    }

    #[test]
    fn omitted_edges_are_reported() {
        let registry = registry_for(
            r#"
            mod a { fn twice() -> Transition<F> { Transition::To(F::B) } }
            mod b { fn twice() -> Transition<F> { Transition::To(F::A) } }
            fn pick(c: &C) -> Option<F> { None }
            "#,
        );
        let fsm = parse_for_test(
            r#"state_machine! { Name: F, States: {
                A => { process: |ctx, evt| {
                    if let Some(s) = pick(ctx) { return Transition::To(s); }
                    let mut m = F::A;
                    if ctx.x { return Transition::To(m); }
                    if ctx.y { return twice(); }
                    if ctx.z { return Transition::To(F::Missing); }
                    match evt { Ev::Go(t) => Transition::To(t), _ => Transition::To(ctx.next()) }
                } }
                B => { process: |_c, _e| { Transition::None } }
            } }"#,
        )
        .expect("macro should parse");
        let warnings = transition_warnings(&fsm, &registry);
        let expected = [
            "state `A`: can't tell which state `Transition::To(s)` goes to: `s` is a parameter or pattern binding; edge omitted",
            "state `A`: can't tell which state `Transition::To(m)` goes to: `m` is mutable; edge omitted",
            "state `A`: helper `twice` is defined 2 times, so its transitions are omitted",
            "state `A`: can't tell which state `Transition::To(t)` goes to: `t` is a parameter or pattern binding; edge omitted",
            "state `A`: can't tell which state `Transition::To(ctx.next())` goes to; edge omitted",
            "state `A`: `Missing` is not a state of `F`; edge omitted",
        ];
        assert_eq!(warnings, expected);
    }

    #[test]
    fn repo_style_fsms_have_no_warnings() {
        let fsm = parse_for_test(
            r#"state_machine! { Name: F, States: {
                A => { process: |ctx, evt| {
                    match evt {
                        Ev::Go => Transition::To(F::B { n: 1 }),
                        Ev::Stop => Transition::To(Self::A),
                        _ => Transition::None,
                    }
                } }
                B { n: u32 } => { process: |_c, _e| { Transition::To(F::A) } }
            } }"#,
        )
        .expect("macro should parse");
        assert!(transition_warnings(&fsm, &FunctionRegistry::new()).is_empty());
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
            &FunctionRegistry::new(),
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
        let fsm = parse_for_test(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                A => { process: |ctx, evt| {
                    let next = F::B;
                    if let Some(next) = ctx.pending { return Transition::To(next); }
                    for next in ctx.list { return Transition::To(next); }
                    while let Some(next) = ctx.it.next() { return Transition::To(next); }
                    Transition::None
                } },
                B => { process: |ctx, evt| {
                    let next = F::A;
                    if let Some(x) = ctx.pending { return Transition::To(next); }
                    Transition::None
                } },
            } }"#,
        )
        .expect("macro should parse");
        let registry = FunctionRegistry::new();
        assert_eq!(
            transition_warnings(&fsm, &registry),
            ["state `A`: can't tell which state `Transition::To(next)` goes to: `next` is a parameter or pattern binding; edge omitted"]
        );
        let out = generate_mermaid_simple(&fsm, false, &registry).expect("diagram should build");
        // Only B's edge: `x` doesn't shadow `next`.
        assert!(!out.contains("S0 -->"), "{out}");
        assert!(out.contains("S1 --> S0"), "{out}");
    }

    #[test]
    fn context_receiver_counts_through_parens_and_derefs() {
        let fsms = parse_all_for_test(
            r#"
            state_machine! { Name: P, Context: PCtx, Event: E, States: {
                On => { process: |ctx, evt| { (*ctx).volume.dispatch(&mut (), evt); Transition::None } },
            } }
            state_machine! { Name: Vol, Context: (), Event: E, States: {
                Lo => { process: |c, e| { Transition::None } },
            } }
            "#,
        );
        let all: HashMap<String, &FsmDefinition> =
            fsms.iter().map(|f| (f.name.clone(), f)).collect();
        let structs = HashMap::from([(
            "PCtx".to_string(),
            HashMap::from([("volume".to_string(), "Vol".to_string())]),
        )]);
        let out = generate_mermaid_hierarchical(
            &fsms[0],
            &all,
            &structs,
            true,
            &FunctionRegistry::new(),
            |t: &str| t.to_string(),
        )
        .expect("diagram should build");
        assert!(out.contains("\"Lo\""), "Vol not nested:\n{out}");
    }

    #[test]
    fn qualified_calls_only_match_functions_of_that_type() {
        let registry = registry_for(
            r#"
            impl X { fn new() -> Transition<F> { Transition::To(F::B) } }
            impl Y { fn new() -> Self { Y } }
            "#,
        );
        let fsm = parse_for_test(
            r#"state_machine! { Name: F, Context: C, Event: E, States: {
                A => { process: |ctx, evt| { let v = Vec::<u8>::new(); X::new() } },
                B => { process: |_c, _e| { Transition::None } },
            } }"#,
        )
        .expect("macro should parse");
        assert!(transition_warnings(&fsm, &registry).is_empty());
        let out = generate_mermaid_simple(&fsm, true, &registry).expect("diagram should build");
        assert!(out.contains("S0 --> S1 : (via new)\n"), "{out}");
    }
}
