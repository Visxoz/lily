//! Cuts YouTube's player down to its URL unscrambling code, so QuickJS loads a
//! few hundred KB instead of several MB. Follows yt-dlp's solver
//! (github.com/yt-dlp/ejs): the scrambler is the top-level function calling
//! `X.y("alr", "yes")`. Parsed with oxc, as the solver's own JS parser is far
//! too slow under QuickJS.

use std::collections::{HashMap, HashSet};

use oxc_allocator::Allocator;
use oxc_ast::{AstKind, ast::*};
use oxc_ast_visit::{VisitJs, walk_js};
use oxc_parser::{ParseOptions, Parser};
use oxc_span::{GetSpan, SourceType, Span};

/// Browser globals the player expects, as yt-dlp's solver stubs them.
const SETUP: &str = r#"if (typeof globalThis.XMLHttpRequest === "undefined") { globalThis.XMLHttpRequest = { prototype: {} }; }
if (typeof URL === "undefined") { globalThis.location = { hash: "", host: "www.youtube.com", hostname: "www.youtube.com", href: "https://www.youtube.com/watch?v=yt-dlp-wins", origin: "https://www.youtube.com", password: "", pathname: "/watch", port: "", protocol: "https:", search: "?v=yt-dlp-wins", username: "" }; } else { globalThis.location = new URL("https://www.youtube.com/watch?v=yt-dlp-wins"); }
if (typeof globalThis.document === "undefined") { globalThis.document = Object.create(null); }
if (typeof globalThis.navigator === "undefined") { globalThis.navigator = Object.create(null); }
if (typeof globalThis.self === "undefined") { globalThis.self = globalThis; }
if (typeof globalThis.window === "undefined") { globalThis.window = globalThis; }
"#;

// What a top-level statement defines or depends on.
#[derive(Hash, PartialEq, Eq, Clone, Copy)]
enum Key<'a> {
    Top(&'a str),
    // A property of the player's namespace parameter, `g.X`.
    Namespace(&'a str),
}

fn collect_pattern_names<'a, F: FnMut(&'a str)>(pattern: &BindingPattern<'a>, out: &mut F) {
    match pattern {
        BindingPattern::BindingIdentifier(id) => out(id.name.as_str()),
        BindingPattern::AssignmentPattern(assign) => collect_pattern_names(&assign.left, out),
        BindingPattern::ArrayPattern(arr) => {
            for elem in arr.elements.iter().flatten() {
                collect_pattern_names(elem, out);
            }
            if let Some(rest) = &arr.rest {
                collect_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_pattern_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_pattern_names(&rest.argument, out);
            }
        }
    }
}

fn collect_var_decls<'a, F: FnMut(&'a str)>(v: &VariableDeclaration<'a>, out: &mut F) {
    for decl in &v.declarations {
        collect_pattern_names(&decl.id, out);
    }
}

fn collect_param_names<'a, F: FnMut(&'a str)>(params: &FormalParameters<'a>, out: &mut F) {
    for item in &params.items {
        collect_pattern_names(&item.pattern, out);
    }
    if let Some(rest) = &params.rest {
        collect_pattern_names(&rest.rest.argument, out);
    }
}

fn collect_direct_lexical<'a, F: FnMut(&'a str)>(stmts: &[Statement<'a>], out: &mut F) {
    for stmt in stmts {
        match stmt {
            Statement::VariableDeclaration(v) if v.kind.is_lexical() => collect_var_decls(v, out),
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    out(id.name.as_str());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    out(id.name.as_str());
                }
            }
            _ => {}
        }
    }
}

// Walks statements for hoisted `var` bindings without descending into nested functions or classes.
fn collect_hoisted_vars<'a, F: FnMut(&'a str)>(stmt: &Statement<'a>, out: &mut F) {
    match stmt {
        Statement::VariableDeclaration(v) if v.kind.is_var() => collect_var_decls(v, out),
        Statement::BlockStatement(b) => {
            for s in &b.body {
                collect_hoisted_vars(s, out);
            }
        }
        Statement::IfStatement(s) => {
            collect_hoisted_vars(&s.consequent, out);
            if let Some(alt) = &s.alternate {
                collect_hoisted_vars(alt, out);
            }
        }
        Statement::ForStatement(s) => {
            if let Some(ForStatementInit::VariableDeclaration(v)) = &s.init
                && v.kind.is_var()
            {
                collect_var_decls(v, out);
            }
            collect_hoisted_vars(&s.body, out);
        }
        Statement::ForInStatement(s) => {
            if let ForStatementLeft::VariableDeclaration(v) = &s.left
                && v.kind.is_var()
            {
                collect_var_decls(v, out);
            }
            collect_hoisted_vars(&s.body, out);
        }
        Statement::ForOfStatement(s) => {
            if let ForStatementLeft::VariableDeclaration(v) = &s.left
                && v.kind.is_var()
            {
                collect_var_decls(v, out);
            }
            collect_hoisted_vars(&s.body, out);
        }
        Statement::WhileStatement(s) => collect_hoisted_vars(&s.body, out),
        Statement::DoWhileStatement(s) => collect_hoisted_vars(&s.body, out),
        Statement::LabeledStatement(s) => collect_hoisted_vars(&s.body, out),
        Statement::WithStatement(s) => collect_hoisted_vars(&s.body, out),
        Statement::SwitchStatement(s) => {
            for case in &s.cases {
                for st in &case.consequent {
                    collect_hoisted_vars(st, out);
                }
            }
        }
        Statement::TryStatement(s) => {
            for st in &s.block.body {
                collect_hoisted_vars(st, out);
            }
            if let Some(handler) = &s.handler {
                for st in &handler.body.body {
                    collect_hoisted_vars(st, out);
                }
            }
            if let Some(fin) = &s.finalizer {
                for st in &fin.body {
                    collect_hoisted_vars(st, out);
                }
            }
        }
        _ => {}
    }
}

struct Resolver<'a> {
    top_bindings: HashSet<&'a str>,
    namespace: &'a str,
}

impl<'a> Resolver<'a> {
    fn top(&self, name: &'a str) -> Option<&'a str> {
        self.top_bindings.contains(name).then_some(name)
    }

    fn namespace_property(&self, member: &StaticMemberExpression<'a>) -> Option<Key<'a>> {
        match &member.object {
            Expression::Identifier(object) if object.name.as_str() == self.namespace => {
                Some(Key::Namespace(member.property.name.as_str()))
            }
            _ => None,
        }
    }

    // Resolves the top-level key an assignment defines: `a`, `a` for `a.b.c`, or `g.X`.
    fn assigned(&self, target: &AssignmentTarget<'a>) -> Option<Key<'a>> {
        let mut object = match target {
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                return self.top(id.name.as_str()).map(Key::Top);
            }
            AssignmentTarget::StaticMemberExpression(m) => {
                if let Some(key) = self.namespace_property(m) {
                    return Some(key);
                }
                &m.object
            }
            AssignmentTarget::ComputedMemberExpression(m) => &m.object,
            _ => return None,
        };
        loop {
            match object {
                Expression::Identifier(id) => return self.top(id.name.as_str()).map(Key::Top),
                Expression::StaticMemberExpression(m) => {
                    if let Some(key) = self.namespace_property(m) {
                        return Some(key);
                    }
                    object = &m.object;
                }
                Expression::ComputedMemberExpression(m) => object = &m.object,
                _ => return None,
            }
        }
    }
}

struct References<'a, 'r> {
    resolver: &'r Resolver<'a>,
    found: HashSet<Key<'a>>,
    shadowed: Vec<&'a str>,
    fn_marks: Vec<usize>,
}

impl<'a> References<'a, '_> {
    fn is_shadowed(&self, name: &str) -> bool {
        self.shadowed.contains(&name)
    }

    fn push_shadow(&mut self, name: &'a str) {
        if self.resolver.top_bindings.contains(name) && !self.is_shadowed(name) {
            self.shadowed.push(name);
        }
    }

    fn push_var_scope(&mut self, stmts: &[Statement<'a>]) {
        collect_direct_lexical(stmts, &mut |name| self.push_shadow(name));
        for stmt in stmts {
            collect_hoisted_vars(stmt, &mut |name| self.push_shadow(name));
        }
    }

    fn push_for_left_lexical(&mut self, left: &ForStatementLeft<'a>) {
        if let ForStatementLeft::VariableDeclaration(v) = left
            && v.kind.is_lexical()
        {
            collect_var_decls(v, &mut |name| self.push_shadow(name));
        }
    }
}

impl<'a> VisitJs<'a> for References<'a, '_> {
    fn enter_node(&mut self, kind: AstKind<'a>) {
        if let AstKind::Function(f) = kind {
            self.fn_marks.push(self.shadowed.len());
            if f.r#type == FunctionType::FunctionExpression
                && let Some(id) = &f.id
            {
                self.push_shadow(id.name.as_str());
            }
            collect_param_names(&f.params, &mut |name| self.push_shadow(name));
        }
    }

    fn leave_node(&mut self, kind: AstKind<'a>) {
        if matches!(kind, AstKind::Function(_))
            && let Some(mark) = self.fn_marks.pop()
        {
            self.shadowed.truncate(mark);
        }
    }

    fn visit_function_body(&mut self, it: &FunctionBody<'a>) {
        let mark = self.shadowed.len();
        self.push_var_scope(&it.statements);
        walk_js::walk_function_body(self, it);
        self.shadowed.truncate(mark);
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        let mark = self.shadowed.len();
        collect_param_names(&it.params, &mut |name| self.push_shadow(name));
        walk_js::walk_arrow_function_expression(self, it);
        self.shadowed.truncate(mark);
    }

    fn visit_catch_clause(&mut self, it: &CatchClause<'a>) {
        let mark = self.shadowed.len();
        if let Some(param) = &it.param {
            collect_pattern_names(&param.pattern, &mut |name| self.push_shadow(name));
        }
        walk_js::walk_catch_clause(self, it);
        self.shadowed.truncate(mark);
    }

    fn visit_block_statement(&mut self, it: &BlockStatement<'a>) {
        let mark = self.shadowed.len();
        collect_direct_lexical(&it.body, &mut |name| self.push_shadow(name));
        walk_js::walk_block_statement(self, it);
        self.shadowed.truncate(mark);
    }

    fn visit_for_statement(&mut self, it: &ForStatement<'a>) {
        let mark = self.shadowed.len();
        if let Some(ForStatementInit::VariableDeclaration(v)) = &it.init
            && v.kind.is_lexical()
        {
            collect_var_decls(v, &mut |name| self.push_shadow(name));
        }
        walk_js::walk_for_statement(self, it);
        self.shadowed.truncate(mark);
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        let mark = self.shadowed.len();
        self.push_for_left_lexical(&it.left);
        walk_js::walk_for_in_statement(self, it);
        self.shadowed.truncate(mark);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        let mark = self.shadowed.len();
        self.push_for_left_lexical(&it.left);
        walk_js::walk_for_of_statement(self, it);
        self.shadowed.truncate(mark);
    }

    fn visit_switch_statement(&mut self, it: &SwitchStatement<'a>) {
        self.visit_expression(&it.discriminant);
        let mark = self.shadowed.len();
        for case in &it.cases {
            collect_direct_lexical(&case.consequent, &mut |name| self.push_shadow(name));
        }
        self.visit_switch_cases(&it.cases);
        self.shadowed.truncate(mark);
    }

    fn visit_class(&mut self, it: &Class<'a>) {
        let mark = self.shadowed.len();
        if it.r#type == ClassType::ClassExpression
            && let Some(id) = &it.id
        {
            self.push_shadow(id.name.as_str());
        }
        walk_js::walk_class(self, it);
        self.shadowed.truncate(mark);
    }

    fn visit_static_block(&mut self, it: &StaticBlock<'a>) {
        let mark = self.shadowed.len();
        self.push_var_scope(&it.body);
        walk_js::walk_static_block(self, it);
        self.shadowed.truncate(mark);
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        let name = it.name.as_str();
        if !self.is_shadowed(name) && self.resolver.top_bindings.contains(name) {
            self.found.insert(Key::Top(name));
        }
    }

    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        // `g.X` depends on whatever defines `g.X`, not on all of `g`.
        if !self.is_shadowed(self.resolver.namespace)
            && let Some(key) = self.resolver.namespace_property(it)
        {
            self.found.insert(key);
            return;
        }
        walk_js::walk_static_member_expression(self, it);
    }
}

fn is_marker(statement: &Statement) -> bool {
    let Statement::ExpressionStatement(s) = statement else {
        return false;
    };
    let Expression::CallExpression(call) = &s.expression else {
        return false;
    };
    let Expression::StaticMemberExpression(callee) = &call.callee else {
        return false;
    };
    matches!(callee.object, Expression::Identifier(_))
        && call.arguments.len() == 2
        && matches!(
            (&call.arguments[0], &call.arguments[1]),
            (Argument::StringLiteral(a), Argument::StringLiteral(b)) if a.value == "alr" && b.value == "yes"
        )
}

fn is_scrambler(function: &Function) -> bool {
    !function.r#async
        && function
            .body
            .as_ref()
            .is_some_and(|body| body.statements.iter().any(is_marker))
}

fn text(source: &str, span: Span) -> &str {
    &source[span.start as usize..span.end as usize]
}

/// Returns a script that, run as `Function("_result", script)(obj)`, sets
/// `obj.n` and `obj.sig` to functions that unscramble those URL parameters.
pub fn trim(source: &str) -> Result<String, String> {
    let allocator = Allocator::with_capacity(source.len().saturating_mul(6).max(1 << 20));
    let parsed = Parser::new(&allocator, source, SourceType::cjs())
        .with_options(ParseOptions {
            preserve_parens: false,
            ..ParseOptions::default()
        })
        .parse();
    if let Some(error) = parsed.diagnostics.first() {
        return Err(format!("could not parse the player: {error}"));
    }
    let program = parsed.program;

    // var _yt_player={};(function(g){ ... })(_yt_player);
    let layout = || "unexpected player layout".to_owned();
    let Some(Statement::ExpressionStatement(wrapper)) = program.body.get(1) else {
        return Err(layout());
    };
    let Expression::CallExpression(call) = &wrapper.expression else {
        return Err(layout());
    };
    let Expression::FunctionExpression(function) = &call.callee else {
        return Err(layout());
    };
    let body = function.body.as_ref().ok_or_else(layout)?;
    let namespace = function
        .params
        .items
        .first()
        .and_then(|p| p.pattern.get_binding_identifier())
        .map(|id| id.name.as_str())
        .ok_or_else(layout)?;

    // Collect every binding declared in the player wrapper's own scope.
    let mut top_bindings = HashSet::with_capacity(body.statements.len());
    collect_param_names(&function.params, &mut |name| {
        top_bindings.insert(name);
    });
    if let Some(id) = &function.id {
        top_bindings.insert(id.name.as_str());
    }
    collect_direct_lexical(&body.statements, &mut |name| {
        top_bindings.insert(name);
    });
    for stmt in &body.statements {
        collect_hoisted_vars(stmt, &mut |name| {
            top_bindings.insert(name);
        });
    }
    let resolver = Resolver {
        top_bindings,
        namespace,
    };

    // The first statement is `var window=this;`, which the stubs replace.
    let statements = body.statements.get(1..).unwrap_or_default();
    let mut defined_by: HashMap<Key<'_>, Vec<usize>> = HashMap::new();
    let mut scramblers: Vec<(usize, Span)> = Vec::new();

    for (index, statement) in statements.iter().enumerate() {
        match statement {
            Statement::FunctionDeclaration(f) => {
                if let Some(id) = &f.id {
                    defined_by
                        .entry(Key::Top(id.name.as_str()))
                        .or_default()
                        .push(index);
                    if is_scrambler(f) {
                        scramblers.push((index, id.span));
                    }
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(id) = &c.id {
                    defined_by
                        .entry(Key::Top(id.name.as_str()))
                        .or_default()
                        .push(index);
                }
            }
            Statement::VariableDeclaration(v) => {
                for declarator in &v.declarations {
                    collect_pattern_names(&declarator.id, &mut |name| {
                        defined_by.entry(Key::Top(name)).or_default().push(index);
                    });
                    if let Some(id) = declarator.id.get_binding_identifier()
                        && let Some(Expression::FunctionExpression(f)) = &declarator.init
                        && is_scrambler(f)
                    {
                        scramblers.push((index, id.span));
                    }
                }
            }
            Statement::ExpressionStatement(e) => {
                if let Expression::AssignmentExpression(a) = &e.expression {
                    if let Some(key) = resolver.assigned(&a.left) {
                        defined_by.entry(key).or_default().push(index);
                    }
                    if a.operator == AssignmentOperator::Assign
                        && let Expression::FunctionExpression(f) = &a.right
                        && is_scrambler(f)
                    {
                        scramblers.push((index, a.left.span()));
                    }
                }
            }
            _ => {}
        }
    }
    if scramblers.is_empty() {
        return Err("could not find the URL scrambler in the player".into());
    }

    // Walk only statements reachable from the scramblers using one reused visitor.
    let mut keep = vec![false; statements.len()];
    let mut pending: Vec<usize> = scramblers.iter().map(|(i, _)| *i).collect();
    let mut references = References {
        resolver: &resolver,
        found: HashSet::new(),
        shadowed: Vec::new(),
        fn_marks: Vec::new(),
    };
    while let Some(index) = pending.pop() {
        if std::mem::replace(&mut keep[index], true) {
            continue;
        }
        references.found.clear();
        references.shadowed.clear();
        references.fn_marks.clear();
        references.visit_statement(&statements[index]);
        debug_assert!(references.shadowed.is_empty() && references.fn_marks.is_empty());
        for key in &references.found {
            for &other in defined_by.get(key).into_iter().flatten() {
                if !keep[other] {
                    pending.push(other);
                }
            }
        }
    }

    let mut out = String::with_capacity(256 * 1024);
    out.push_str(SETUP);
    // `var _yt_player={};(function(g){`
    out.push_str(&source[program.body[0].span().start as usize..body.span.start as usize + 1]);
    out.push('\n');
    for (statement, _) in statements.iter().zip(&keep).filter(|(_, k)| **k) {
        out.push_str(text(source, statement.span()));
        out.push('\n');
    }
    let solvers: Vec<String> = scramblers
        .iter()
        .map(|(_, span)| solver(text(source, *span)))
        .collect();
    out.push_str(&format!(
        "_result.n = {};\n_result.sig = {};\n",
        multi_try(&solvers, "n"),
        multi_try(&solvers, "sig")
    ));
    // `})(_yt_player);`
    out.push_str(&source[body.span.end as usize - 1..wrapper.span.end as usize]);
    Ok(out)
}

/// Drives the scrambler as yt-dlp's solver does: build a URL object with the
/// challenge, run its unscrambling method, and read the result back.
fn solver(name: &str) -> String {
    format!(
        r#"(({{sig, n}}) => {{ const url = ({name})("https://youtube.com/watch?v=yt-dlp-wins", "s", sig ? encodeURIComponent(sig) : undefined); url.set("n", n); const proto = Object.getPrototypeOf(url); const keys = Object.keys(proto).concat(Object.getOwnPropertyNames(proto)); for (const key of keys) {{ if (!["constructor", "set", "get", "clone"].includes(key)) {{ url[key](); break; }} }} const s = url.get("s"); return {{ sig: s ? decodeURIComponent(s) : null, n: url.get("n") ?? null }}; }})"#
    )
}

/// Tries every candidate and insists they agree.
fn multi_try(solvers: &[String], field: &str) -> String {
    let candidates: Vec<String> = solvers
        .iter()
        .map(|s| format!("({field}) => {s}({{{field}}}).{field}"))
        .collect();
    format!(
        "(_input) => {{ const _results = new Set(); const errors = []; for (const _try of [{}]) {{ try {{ _results.add(_try(_input)); }} catch (e) {{ errors.push(e); }} }} if (!_results.size) throw `no solutions: ${{errors.join(\", \")}}`; if (_results.size !== 1) throw \"conflicting solutions\"; return _results.values().next().value; }}",
        candidates.join(", ")
    )
}

/// A miniature player with the same shape as YouTube's, with code the
/// scrambler does not need.
#[cfg(test)]
pub(super) const TEST_PLAYER: &str = r#"var _yt_player={};(function(g){var window=this;
var helper = function(x) { return x.split("").reverse().join(""); };
var unused = function() { return 42; };
function Url(base) { this.params = {}; }
Url.prototype.set = function(k, v) { this.params[k] = v; };
Url.prototype.get = function(k) { return this.params[k]; };
Url.prototype.clone = function() { return this; };
Url.prototype.unscramble = function() { if (this.params.n) this.params.n = helper(this.params.n); if (this.params.s) this.params.s = encodeURIComponent(helper(decodeURIComponent(this.params.s))); };
var marker = { mark: function() {} };
g.make = function(base, key, value) { marker.mark("alr", "yes"); var u = new Url(base); if (value !== undefined) u.set(key, value); return u; };
g.other = function() { return unused(); };
init();
})(_yt_player);"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_what_the_scrambler_needs() {
        let script = trim(TEST_PLAYER).unwrap();
        assert!(script.contains("var helper"));
        assert!(script.contains("Url.prototype.unscramble"));
        assert!(script.contains("g.make"));
        assert!(!script.contains("var unused"), "unrelated code is dropped");
        assert!(
            !script.contains("g.other"),
            "unrelated namespace members are dropped"
        );
        assert!(!script.contains("init()"), "top-level calls are dropped");
    }

    #[test]
    fn rejects_players_without_a_scrambler() {
        let player =
            "var _yt_player={};(function(g){var window=this;g.a=function(){};})(_yt_player);";
        assert!(trim(player).is_err());
        assert!(trim("not a player").is_err());
    }

    #[test]
    fn respects_lexical_shadowing_destructuring_and_hoisted_vars() {
        let player = r#"var _yt_player={};(function(g){var window=this;
var dropParam = 1;
var dropHoist = 2;
var dropBlock = 3;
var dropCatch = 4;
var dropFor = 5;
var dropNestedFn = 6;
var dropNamedExpr = 7;
var dropArrow = 8;
var [keepDestruct, unusedPair] = [10, 20];
var keepAfterBlock = 11;
var keepDefaultParam = 12;
g.unusedProp = function() { return 99; };
g.keptProp = function() { return keepDestruct; };
function Boxed(v) { m.k("alr", "yes"); return Boxed.wrap(v); }
Boxed.wrap = function(v) { return v; };
var m = { k: function() {} };
g.entry = function(dropParam) {
    m.k("alr", "yes");
    var a = (function(g) { return g.unusedProp(); })({ unusedProp: function() { return 0; } });
    var b = (function() { var g = { unusedProp: function() { return 0; } }; return g.unusedProp(); })();
    var c = (function() { return dropHoist; var dropHoist = 0; })();
    { let dropBlock = 0; a += dropBlock; }
    { let keepAfterBlock = 0; a += keepAfterBlock; }
    a += keepAfterBlock;
    try {} catch (dropCatch) { a += dropCatch; }
    for (let dropFor = 0; dropFor < 1; dropFor++) { a += dropFor; }
    function inner() { function dropNestedFn() { return 0; } return dropNestedFn(); }
    var expr = function dropNamedExpr() { return dropNamedExpr; };
    var arr = ({ dropArrow }) => dropArrow;
    var def = function(x = keepDefaultParam) { var keepDefaultParam = 0; return x + keepDefaultParam; };
    return a + b + c + dropParam + inner() + (expr ? 1 : 0) + arr({ dropArrow: 0 }) + def() + g.keptProp();
};
})(_yt_player);"#;
        let script = trim(player).unwrap();
        for dropped in [
            "var dropParam = 1",
            "var dropHoist = 2",
            "var dropBlock = 3",
            "var dropCatch = 4",
            "var dropFor = 5",
            "var dropNestedFn = 6",
            "var dropNamedExpr = 7",
            "var dropArrow = 8",
            "g.unusedProp = function()",
        ] {
            assert!(!script.contains(dropped), "should drop {dropped}");
        }
        for kept in [
            "var [keepDestruct, unusedPair]",
            "var keepAfterBlock",
            "var keepDefaultParam",
            "g.keptProp",
            "function Boxed",
            "Boxed.wrap",
            "g.entry",
        ] {
            assert!(script.contains(kept), "should keep {kept}");
        }
    }
}
