//! Parses with oxc, resolves bindings with oxc_semantic, rejects syntax outside the subset, and emits bytecode.

use std::sync::Arc;

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::{ParseOptions, Parser, ParserReturn};
use oxc_semantic::{AstNodes, Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType};
use oxc_syntax::operator::{
    AssignmentOperator, BinaryOperator, LogicalOperator, UnaryOperator, UpdateOperator,
};
use oxc_syntax::scope::ScopeId;
use oxc_syntax::symbol::{SymbolFlags, SymbolId};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::DiagnosticKind;
use crate::bytecode::{
    Arith, CLASS_BASE, CLASS_DERIVED, Capture, DELEGATE_ASYNC, DELEGATE_NO_ARG, FuncProto,
    ITER_DELEGATE, ITER_DESTRUCTURE, ITER_FOR_AWAIT, ITER_FOR_OF, Op, PosTable, Program, ProtoMeta,
    TemplateSite, assign_ic_slots,
};
use crate::run::CompileError;
use crate::strings::{Atom, Strings};
use crate::value::{Slot, Value, num_to_string};
use crate::vm::{REQ_NEXT, REQ_RETURN, REQ_THROW};

type R<T> = Result<T, CompileError>;

/// Deepest syntactic nesting a program may have; it bounds the recursion of analysis and compilation.
const MAX_NESTING: u32 = 2_000;

pub fn compile(source: &str, typescript: bool, atoms: &mut Strings) -> R<Program> {
    compile_as(source, typescript, atoms, false, false)
}

/// Compiles a synchronous named module: top-level `return` yields the module value directly and
/// top-level `await` / `for await` are rejected.
pub(crate) fn compile_module(source: &str, typescript: bool, atoms: &mut Strings) -> R<Program> {
    compile_as(source, typescript, atoms, false, true)
}

/// Compiles a built-in the reference writes in its bytecode prelude, from the reference's source: its `$Call(f,
/// thisArg, ...args)` is a call of `f` with that receiver and `$ArraySet(array, index, value)` an element write, as
/// the reference lowers them; any other `$` helper is a global the caller binds.
#[cfg(test)]
pub(crate) fn compile_internal(source: &str, atoms: &mut Strings) -> R<Program> {
    compile_as(source, false, atoms, true, false)
}

/// The offset of the first token after a class element's leading modifiers (`static`, TS access/override modifiers).
fn skip_method_modifiers(source: &str, start: u32, key_start: u32) -> u32 {
    let bytes = source.as_bytes();
    let limit = (key_start as usize).min(bytes.len());
    let mut at = (start as usize).min(limit);
    while at < limit {
        while at < limit && source[at..limit].starts_with(char::is_whitespace) {
            at += source[at..limit].chars().next().map_or(1, char::len_utf8);
        }
        let word_start = at;
        while at < limit && bytes[at].is_ascii_lowercase() {
            at += 1;
        }
        if at == word_start
            || (at < bytes.len()
                && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_' || bytes[at] == b'$'))
        {
            return word_start as u32;
        }
        let word = &source[word_start..at];
        if !matches!(
            word,
            "static"
                | "public"
                | "private"
                | "protected"
                | "override"
                | "readonly"
                | "abstract"
                | "declare"
        ) {
            return word_start as u32;
        }
        while at < limit && source[at..limit].starts_with(char::is_whitespace) {
            at += source[at..limit].chars().next().map_or(1, char::len_utf8);
        }
    }
    at as u32
}

/// The most a thread's parse arena keeps between compiles: a larger one, grown by a large program, is let go.
const ARENA_KEEP_BYTES: usize = 256 * 1024;

thread_local! {
    /// The arena the parser and the analysis allocate in, kept from one compile to the next on the thread:
    /// a short program's compile then allocates no arena of its own.
    static ARENA: std::cell::RefCell<Allocator> = std::cell::RefCell::new(Allocator::default());
}

/// Releases the cached thread-local Oxc parser/analysis bump arena (called by `crate::trim_thread_caches`).
pub(crate) fn trim_arena() {
    let _ = ARENA.try_with(|arena| {
        if let Ok(mut arena) = arena.try_borrow_mut() {
            *arena = Allocator::default();
        }
    });
}

#[cfg(test)]
pub(crate) fn arena_capacity() -> usize {
    ARENA
        .try_with(|arena| arena.try_borrow().map_or(0, |a| a.capacity()))
        .unwrap_or(0)
}

fn compile_as(
    source: &str,
    typescript: bool,
    atoms: &mut Strings,
    internal: bool,
    sync_module: bool,
) -> R<Program> {
    ARENA.with(|arena| match arena.try_borrow_mut() {
        Ok(mut arena) => {
            let r = compile_in(&arena, source, typescript, atoms, internal, sync_module);
            match arena.capacity() > ARENA_KEEP_BYTES {
                true => *arena = Allocator::default(),
                false => arena.reset(),
            }
            r
        }
        // A compile within a compile on one thread: none is, but it would only cost an arena.
        Err(_) => compile_in(
            &Allocator::default(),
            source,
            typescript,
            atoms,
            internal,
            sync_module,
        ),
    })
}

fn compile_in(
    allocator: &Allocator,
    source: &str,
    typescript: bool,
    atoms: &mut Strings,
    internal: bool,
    sync_module: bool,
) -> R<Program> {
    if source.trim().is_empty() {
        return Err(CompileError {
            kind: DiagnosticKind::ParseError,
            message: "Code cannot be empty.".into(),
            offset: None,
        });
    }
    // `SourceType::ts()` alone is a script unless the file has an import or export, where a top-level `for await`
    // does not parse.
    let module_st = if typescript {
        SourceType::ts().with_module(true)
    } else {
        SourceType::mjs()
    };
    let script_st = if typescript {
        SourceType::ts().with_script(true)
    } else {
        SourceType::script()
    };
    let renamed: String;
    let mut await_alias = None;
    let mut parsed = parse(allocator, source, module_st);
    // The reference parses a script that allows top-level `await`: `await` is a plain name there, read as the
    // operator only where an expression starts with it. A program whose first error is naming something `await` is
    // parsed again as a script, unless it also uses `await` as an expression at the top level; then the names are
    // renamed for the parse instead, keeping the expressions.
    if parsed
        .diagnostics
        .errors()
        .next()
        .is_some_and(|d| names_await(source, d))
    {
        let script = parse(allocator, source, script_st);
        if script.diagnostics.errors().next().is_none()
            && !script.fatal_error
            && !TopLevelAwait::uses(&script.program)
        {
            parsed = script;
        } else if let Some((text, alias)) = rename_await_names(source, module_st) {
            renamed = text;
            parsed = parse(allocator, &renamed, module_st);
            await_alias = Some(alias);
        }
    }
    if let Some(d) = parsed
        .diagnostics
        .errors()
        .find(|d| !accepted_by_reference(d))
    {
        return Err(parse_error(source, &parsed.program, d));
    }
    if parsed.fatal_error {
        return Err(CompileError {
            kind: DiagnosticKind::ParseError,
            message: parse_message("Unexpected token"),
            offset: None,
        });
    }
    // A BigInt literal past the size cap fails to parse, at its start, as the reference's parser refuses it.
    struct BigLiterals(Option<u32>);
    impl<'a> Visit<'a> for BigLiterals {
        fn visit_big_int_literal(&mut self, it: &BigIntLiteral<'a>) {
            if self.0.is_none_or(|at| it.span.start < at)
                && !crate::builtins::bigint::fits(
                    &num_bigint::BigInt::parse_bytes(it.value.as_bytes(), 10).unwrap_or_default(),
                )
            {
                self.0 = Some(it.span.start);
            }
        }
    }
    let mut big = BigLiterals(None);
    big.visit_program(&parsed.program);
    if let Some(at) = big.0 {
        return Err(CompileError {
            kind: DiagnosticKind::ParseError,
            message: format!("RangeError: {}", crate::builtins::bigint::TOO_BIG),
            offset: Some(at),
        });
    }
    // Parsed as a module for top-level `await`, but bound as a script, like the reference: top-level functions and
    // `var`s share one scope, so redeclaring one as the other is allowed.
    parsed.program.source_type = script_st;
    let program = &parsed.program;
    if typescript {
        check_unsupported_ts(program)?;
    }
    if let Some(export) = program.body.iter().find(|s| {
        s.is_module_declaration()
            && !matches!(s, Statement::ImportDeclaration(_))
            && !(typescript && is_erased_stmt(s))
    }) {
        return Err(CompileError {
            kind: DiagnosticKind::ParseError,
            message: "SyntaxError: Exports aren't available. Return the result instead.".into(),
            offset: Some(export.span().start),
        });
    }
    if !typescript {
        // Acorn does not read decorators in JS mode: the first `@` is an unexpected character.
        struct Decorators(Option<u32>);
        impl<'a> Visit<'a> for Decorators {
            fn visit_decorator(&mut self, it: &Decorator<'a>) {
                if self.0.is_none_or(|at| it.span.start < at) {
                    self.0 = Some(it.span.start);
                }
            }
        }
        let mut decorators = Decorators(None);
        decorators.visit_program(program);
        if let Some(at) = decorators.0 {
            return Err(CompileError {
                kind: DiagnosticKind::ParseError,
                message: parse_message("Unexpected character '@'"),
                offset: Some(at),
            });
        }
    }
    let mut depth = DepthCheck {
        depth: 0,
        deepest: None,
    };
    depth.visit_program(program);
    if let Some(offset) = depth.deepest {
        return Err(CompileError {
            kind: DiagnosticKind::ParseError,
            message: format!("SyntaxError: Program is nested more than {MAX_NESTING} levels deep."),
            offset: Some(offset),
        });
    }
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .with_build_nodes(true)
        .build(program);
    if let Some(d) = semantic.diagnostics.errors().next() {
        return Err(parse_error(source, program, d));
    }
    let scoping = semantic.semantic.scoping();
    let mut c = Compiler::new(scoping, semantic.semantic.nodes(), atoms);
    c.await_alias = await_alias;
    c.internal = internal;
    c.sync_module = sync_module;
    c.typescript = typescript;
    c.source = program.source_text;
    c.find_unbound(program);
    c.find_field_values(program);
    c.compute_captured();
    c.compile_program(program)?;
    Ok(Program {
        protos: c.protos.into_iter().map(Arc::new).collect(),
        consts: c.consts,
        bigints: c.bigints,
        globals: c.globals,
        templates: c.templates,
        names_constructor: c.names_constructor,
    })
}

fn parse<'a>(allocator: &'a Allocator, text: &'a str, source_type: SourceType) -> ParserReturn<'a> {
    let options = ParseOptions {
        allow_return_outside_function: true,
        preserve_parens: false,
        ..ParseOptions::default()
    };
    Parser::new(allocator, text, source_type)
        .with_options(options)
        .parse()
}

/// The source with each `await` the reference reads as a name replaced by the returned five-letter identifier, which
/// the source does not contain, padded with spaces to keep every offset (an escaped `await` is longer); `await`
/// expressions stay. `None` when the module parse fails for another reason.
fn rename_await_names(source: &str, module_st: SourceType) -> Option<(String, String)> {
    let alias = (0..100)
        .map(|i| format!("$aw{i:02}"))
        .find(|p| !source.contains(p.as_str()))?;
    let mut text = source.to_owned();
    for _ in 0..256 {
        let allocator = Allocator::default();
        let parsed = parse(&allocator, &text, module_st);
        let first = parsed.diagnostics.errors().next();
        // After an escaped `await` label, its `break` reports a plain unexpected token.
        let escaped_await = |d: &oxc_diagnostics::OxcDiagnostic| {
            d.labels.first().is_some_and(|l| {
                text.get(l.offset() as usize..(l.offset() + l.len()) as usize)
                    .is_some_and(|w| w != "await" && unescape_identifier(w) == "await")
            })
        };
        if first
            .is_some_and(|d| !names_await(&text, d) && !(parsed.fatal_error && escaped_await(d)))
        {
            return None;
        }
        let spans: Vec<(usize, usize)> = match first {
            // An escaped `await` stops the parse where it is: rename it and parse again.
            Some(d) if parsed.fatal_error => d
                .labels
                .first()
                .map(|l| (l.offset() as usize, l.offset() as usize + l.len() as usize))
                .into_iter()
                .collect(),
            _ => {
                let mut names = AwaitNames {
                    source: &text,
                    alias: &alias,
                    asyncs: Vec::new(),
                    arrow_params: false,
                    spans: Vec::new(),
                    invalid: false,
                };
                names.visit_program(&parsed.program);
                if names.invalid {
                    return None;
                }
                names.spans
            }
        };
        if spans.is_empty() {
            return first.is_none().then_some((text, alias));
        }
        for (start, end) in spans {
            let word = text.get(start..end)?;
            if word.len() < alias.len() || !word.is_ascii() || word.starts_with(alias.as_str()) {
                return None;
            }
            let name = format!("{alias}{}", " ".repeat(word.len() - alias.len()));
            text.replace_range(start..end, &name);
        }
    }
    None
}

/// The `await`s the reference reads as names. Outside every function, a plain `await` starts an `await` expression
/// unless it declares something; inside a function, every `await` is a name; inside an async function's parameters
/// or body, none is. An arrow's parameters belong to the code around it, read as an expression first, and a function
/// declaration's name too.
struct AwaitNames<'s> {
    source: &'s str,
    alias: &'s str,
    /// Whether each enclosing function, innermost last, is async.
    asyncs: Vec<bool>,
    /// In an arrow's parameters, where declarations are read like references.
    arrow_params: bool,
    spans: Vec<(usize, usize)>,
    /// An escaped `await` renamed earlier turned out to be in an async function, where the reference rejects it.
    invalid: bool,
}

impl AwaitNames<'_> {
    fn note(&mut self, name: &str, span: oxc_span::Span, declares: bool) {
        let in_async = self.asyncs.last() == Some(&true);
        if name == self.alias {
            self.invalid |= in_async;
            return;
        }
        if name != "await" || in_async {
            return;
        }
        let escaped = self.source.get(span.start as usize..span.end as usize) != Some("await");
        if !self.asyncs.is_empty() || (declares && !self.arrow_params) || escaped {
            self.spans.push((span.start as usize, span.end as usize));
        }
    }
}

impl<'a> Visit<'a> for AwaitNames<'_> {
    fn visit_function(&mut self, it: &Function<'a>, _flags: oxc_syntax::scope::ScopeFlags) {
        let declared = it.is_declaration();
        if declared && let Some(id) = &it.id {
            self.visit_binding_identifier(id);
        }
        let arrow_params = std::mem::replace(&mut self.arrow_params, false);
        self.asyncs.push(it.r#async);
        if !declared && let Some(id) = &it.id {
            self.visit_binding_identifier(id);
        }
        self.visit_formal_parameters(&it.params);
        if let Some(body) = &it.body {
            self.visit_function_body(body);
        }
        self.asyncs.pop();
        self.arrow_params = arrow_params;
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        let arrow_params = std::mem::replace(&mut self.arrow_params, true);
        if it.r#async {
            self.asyncs.push(true);
        }
        self.visit_formal_parameters(&it.params);
        if it.r#async {
            self.asyncs.pop();
        }
        self.arrow_params = false;
        self.asyncs.push(it.r#async);
        self.visit_arrow_function_body(&it.body);
        self.asyncs.pop();
        self.arrow_params = arrow_params;
    }

    fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
        self.note(it.name.as_str(), it.span, true);
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        self.note(it.name.as_str(), it.span, false);
    }

    fn visit_label_identifier(&mut self, it: &LabelIdentifier<'a>) {
        self.note(it.name.as_str(), it.span, false);
    }
}

/// Whether a parse error is only about `await` used as a name, which a module rejects and a script allows.
fn names_await(source: &str, d: &oxc_diagnostics::OxcDiagnostic) -> bool {
    if d.message == "Cannot use `await` as an identifier in an async context" {
        return true;
    }
    let Some(label) = d.labels.first() else {
        return false;
    };
    d.message == "Keywords cannot contain escape characters"
        && source
            .get(label.offset() as usize..(label.offset() + label.len()) as usize)
            .is_some_and(|word| unescape_identifier(word) == "await")
}

/// An identifier's text with its `\uXXXX` and `\u{X}` escapes decoded.
fn unescape_identifier(word: &str) -> String {
    let mut out = String::new();
    let mut rest = word;
    while let Some(at) = rest.find("\\u") {
        out.push_str(&rest[..at]);
        rest = &rest[at + 2..];
        let (hex, after) = match rest.strip_prefix('{') {
            Some(braced) => match braced.find('}') {
                Some(end) => (&braced[..end], &braced[end + 1..]),
                None => return word.to_owned(),
            },
            None if rest.len() >= 4 && rest.is_char_boundary(4) => (&rest[..4], &rest[4..]),
            None => return word.to_owned(),
        };
        match u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) {
            Some(c) => out.push(c),
            None => return word.to_owned(),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Finds `await` read as a name outside every function, where the reference reads it as the operator.
struct TopLevelAwait {
    functions: u32,
    /// In the parameters of an arrow outside every function.
    arrow_params: bool,
    found: bool,
}

impl TopLevelAwait {
    fn uses(program: &oxc_ast::ast::Program) -> bool {
        let mut v = TopLevelAwait {
            functions: 0,
            arrow_params: false,
            found: false,
        };
        v.visit_program(program);
        v.found
    }
}

impl<'a> Visit<'a> for TopLevelAwait {
    fn visit_function(&mut self, it: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        self.functions += 1;
        walk::walk_function(self, it, flags);
        self.functions -= 1;
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        // The parameters are read as an expression around the arrow first, where a plain `await` awaits.
        if self.functions == 0 {
            self.arrow_params = true;
            self.visit_formal_parameters(&it.params);
            self.arrow_params = false;
        }
        self.functions += 1;
        walk::walk_arrow_function_expression(self, it);
        self.functions -= 1;
    }

    fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
        if self.functions == 0 && self.arrow_params && it.name == "await" && it.span.size() == 5 {
            self.found = true;
        }
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        if self.functions == 0 && it.name == "await" {
            self.found = true;
        }
    }

    fn visit_label_identifier(&mut self, it: &LabelIdentifier<'a>) {
        if self.functions == 0 && it.name == "await" && it.span.size() == 5 {
            self.found = true;
        }
    }
}

/// Measures nesting without recursing past the limit.
struct DepthCheck {
    depth: u32,
    deepest: Option<u32>,
}

impl DepthCheck {
    fn enter(&mut self, offset: u32) -> bool {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            self.deepest.get_or_insert(offset);
            return false;
        }
        true
    }
}

impl<'a> Visit<'a> for DepthCheck {
    fn visit_expression(&mut self, it: &Expression<'a>) {
        if self.enter(it.span().start) {
            walk::walk_expression(self, it);
        }
        self.depth -= 1;
    }

    fn visit_statement(&mut self, it: &Statement<'a>) {
        if self.enter(it.span().start) {
            walk::walk_statement(self, it);
        }
        self.depth -= 1;
    }

    fn visit_binding_pattern(&mut self, it: &BindingPattern<'a>) {
        if self.enter(it.span().start) {
            walk::walk_binding_pattern(self, it);
        }
        self.depth -= 1;
    }

    fn visit_assignment_target(&mut self, it: &AssignmentTarget<'a>) {
        if self.enter(it.span().start) {
            walk::walk_assignment_target(self, it);
        }
        self.depth -= 1;
    }
}

/// A parse error as the reference reports it: acorn's wording and position for what oxc found, with the reference's
/// hint that the code must be a plain JavaScript program body.
fn parse_error(
    source: &str,
    program: &oxc_ast::ast::Program,
    d: &oxc_diagnostics::OxcDiagnostic,
) -> CompileError {
    let (reason, offset) = acorn_error(source, program, d);
    let reason = match offset {
        Some(at) if reason == "Unexpected token" => unexpected_token(source, at),
        _ => reason,
    };
    CompileError {
        kind: DiagnosticKind::ParseError,
        message: parse_message(&reason),
        offset,
    }
}

fn parse_message(reason: &str) -> String {
    // The reference names the class features it refuses.
    if reason == "Unexpected character '@'" {
        return "SyntaxError: Decorators are not supported.".to_owned();
    }
    if reason.starts_with("Private field '#") {
        return "SyntaxError: Private class members (#name) are not supported. Use a regular property instead."
            .to_owned();
    }
    let dot = if reason.ends_with('.') { "" } else { "." };
    format!("SyntaxError: {reason}{dot} Code must be plain JavaScript written as a program body.")
}

/// Names what acorn finds unexpected at byte `at` the way V8 does, so a reader can tell which token it means.
fn unexpected_token(source: &str, at: u32) -> String {
    const KEYWORDS: &str = "break case catch class const continue debugger default delete do else export extends false finally for function if import in instanceof new null return super switch this throw true try typeof var void while with";
    // Longest first, so the first match is the longest.
    const PUNCTUATORS: &[&str] = &[
        ">>>=", "...", "===", "!==", "**=", "<<=", ">>=", ">>>", "&&=", "||=", "??=", "=>", "==",
        "!=", "<=", ">=", "&&", "||", "??", "?.", "++", "--", "+=", "-=", "*=", "/=", "%=", "&=",
        "|=", "^=", "**", "<<", ">>", "{", "}", "(", ")", "[", "]", ";", ",", "<", ">", "+", "-",
        "*", "/", "%", "&", "|", "^", "!", "~", "?", ":", "=", ".", "#",
    ];
    if at as usize >= source.len() {
        return "Unexpected end of input".to_owned();
    }
    let Some(rest) = source.get(at as usize..) else {
        return "Unexpected token".to_owned();
    };
    let mut chars = rest.chars();
    match chars.next() {
        Some('"' | '\'') => "Unexpected string".to_owned(),
        Some('`') => "Unexpected template string".to_owned(),
        // Acorn reads no decorators, so an `@` is never a token to it, wherever it is.
        Some('@') => "Unexpected character '@'".to_owned(),
        Some('0'..='9') => "Unexpected number".to_owned(),
        Some('.') if chars.next().is_some_and(|c| c.is_ascii_digit()) => {
            "Unexpected number".to_owned()
        }
        Some(c) if c == '$' || c == '_' || c.is_alphabetic() => {
            let end = rest
                .find(|c: char| !(c == '$' || c == '_' || c.is_alphanumeric()))
                .unwrap_or(rest.len());
            let word = &rest[..end];
            match KEYWORDS.split(' ').any(|k| k == word) {
                true => format!("Unexpected token '{word}'"),
                false => format!("Unexpected identifier '{word}'"),
            }
        }
        _ => PUNCTUATORS
            .iter()
            .find(|p| rest.starts_with(**p))
            .map_or_else(
                || "Unexpected token".to_owned(),
                |p| format!("Unexpected token '{p}'"),
            ),
    }
}

/// oxc reports these where acorn, parsing a script that allows imports and exports anywhere, reads on: an import
/// below the top level is ignored or throws when it runs, and a nested export throws as unsupported syntax.
fn accepted_by_reference(d: &oxc_diagnostics::OxcDiagnostic) -> bool {
    d.message == "'import statement' declaration can only be used at the top level of a module"
        || d.message
            == "'export statement' declaration can only be used at the top level of a module"
}

/// Acorn's message and offset for an oxc diagnostic. Where acorn stops at a later token than oxc names, the offset
/// moves there; a diagnostic with no acorn counterpart keeps oxc's text.
fn acorn_error(
    source: &str,
    program: &oxc_ast::ast::Program,
    d: &oxc_diagnostics::OxcDiagnostic,
) -> (String, Option<u32>) {
    let msg: &str = &d.message;
    let label = |i: usize| d.labels.get(i).map(|l| (l.offset(), l.len()));
    let Some((at, len)) = label(0) else {
        return (msg.to_owned(), None);
    };
    let second = label(1).map_or(at, |l| l.0);
    let text = |a: u32, b: u32| source.get(a as usize..b as usize).unwrap_or("");
    let before = |a: u32| source.get(..a as usize).unwrap_or("");
    let unexpected = |o: u32| ("Unexpected token".to_owned(), Some(o));
    let named = |m: &str| -> Option<String> {
        let rest = msg.strip_prefix(m)?;
        Some(rest.split('`').next().unwrap_or("").to_owned())
    };
    let same = |o: u32| (msg.trim_end_matches('.').to_owned(), Some(o));
    let r = |m: &str, o: u32| (m.to_owned(), Some(o));
    match msg {
        "Unexpected token" if text(at, at + 4) == "enum" => r("The keyword 'enum' is reserved", at),
        "Unexpected token"
        | "Invalid function declaration"
        | "Invalid class declaration"
        | "Expected function name"
        | "Invalid rest element target in destructuring pattern"
        | "Argument of dynamic import cannot be a spread element."
        | "Unexpected JSX expression" => unexpected(at),
        "Type assertion expressions can only be used in TypeScript files." => {
            unexpected(next_token(source, word_end(source, at)))
        }
        "The left-hand side of a `for...of` statement may not start with `let`" => r(
            "The left-hand side of a for-of loop may not start with 'let'.",
            at,
        ),
        "The left-hand side of a `for...of` statement may not be `async`" => {
            let of = next_token(source, at + len);
            unexpected(next_token(source, word_end(source, of)))
        }
        "Lexical declaration cannot appear in a single-statement context" => {
            let decl = text(at, at + len);
            if decl.starts_with("using") || decl.starts_with("await") {
                r(
                    "Using declaration cannot appear in the top level when source type is `script` or in the bare case statement",
                    at,
                )
            } else {
                unexpected(at)
            }
        }
        "Invalid escape sequence" => {
            let esc = text(at, (at + len.max(2) + 16).min(source.len() as u32));
            let reason = match esc.get(1..3) {
                Some("u{") => {
                    let body = &esc[3..];
                    let hex = body.split('}').next().unwrap_or("");
                    let closed = body.len() > hex.len();
                    if closed && !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                        ("Code point out of bounds", at + 3)
                    } else {
                        ("Bad character escape sequence", at + 3)
                    }
                }
                _ => ("Bad character escape sequence", at + 2),
            };
            r(reason.0, reason.1)
        }
        "Expected a semicolon or an implicit semicolon after a statement, but found none" => {
            unexpected(next_token(source, at))
        }
        "Only a single declaration is allowed in a `for...of` statement" => {
            unexpected(next_token(source, at + len))
        }
        "A 'yield' expression is only allowed in a generator body."
        | "`await` is only allowed within async functions and at the top levels of modules"
        | "A rest parameter cannot have an initializer." => {
            unexpected(next_token(source, word_end(source, at)))
        }
        "Generators can only be declared at the top level or inside a block" => {
            unexpected(next_token(source, word_end(source, at)))
        }
        "import() requires a specifier." => {
            let open = text(at, at + len)
                .find('(')
                .map_or(at, |i| at + i as u32 + 1);
            unexpected(next_token(source, open))
        }
        "Missing initializer in const declaration" => unexpected(at + len),
        "Using declarations must have an initializer." => {
            r("Missing initializer in using declaration", at + len)
        }
        "Missing initializer in destructuring declaration" => r(
            "Complex binding patterns require an initialization value",
            at + len,
        ),
        "`let` cannot be declared as a variable name inside of a `let` declaration" => {
            r("let is disallowed as a lexically bound name", at)
        }
        "Delete of an unqualified identifier in strict mode." => r(
            "Deleting local variable in strict mode",
            keyword_before(before(at), "delete"),
        ),
        "The operand of a 'delete' operator cannot be a private identifier." => r(
            "Private fields can not be deleted",
            keyword_before(before(at), "delete"),
        ),
        "'0'-prefixed octal literals and octal escape sequences are deprecated" => {
            if text(at, at + 1) == "\"" || text(at, at + 1) == "'" {
                let slash = text(at, at + len).find('\\').map_or(at, |i| at + i as u32);
                r("Octal literal in strict mode", slash)
            } else {
                r("Invalid number", at)
            }
        }
        "Cannot use `await` as an identifier in an async context" => r(
            "Cannot use 'await' as identifier inside an async function",
            at,
        ),
        "Cannot use `yield` as an identifier in a generator context" => {
            r("Cannot use 'yield' as identifier inside a generator", at)
        }
        "Unterminated string" => match text(at, at + 1) {
            "`" => r("Unterminated template", at + 1),
            _ => r("Unterminated string constant", at),
        },
        "Unterminated multiline comment" => r("Unterminated comment", at),
        "Numeric separators must appear between digits" => {
            if text(at + 1, at + 2) == "_" {
                r("Numeric separator must be exactly one underscore", at + 1)
            } else if before(at).ends_with(|c: char| c.is_ascii_alphanumeric()) {
                r("Numeric separator is not allowed at the last of digits", at)
            } else {
                r(
                    "Numeric separator is not allowed at the first of digits",
                    at + 1,
                )
            }
        }
        "Unexpected end of file" | "Invalid characters after number" => {
            let prefix = before(at);
            let radix = |p: &str| {
                let lower = p.to_ascii_lowercase();
                [("0x", 16), ("0o", 8), ("0b", 2)]
                    .into_iter()
                    .find(|(k, _)| lower.ends_with(k))
                    .map(|(_, n)| n)
            };
            if msg == "Invalid characters after number" && text(at, at + 1) == "_" {
                r(
                    "Numeric separator is not allowed at the first of digits",
                    at,
                )
            } else if msg == "Invalid characters after number" {
                r("Identifier directly after number", at)
            } else if let Some(n) = radix(prefix) {
                (format!("Expected number in radix {n}"), Some(at))
            } else if prefix.ends_with(['e', 'E', '.', '+', '-']) {
                r("Invalid number", number_start(prefix))
            } else {
                unexpected(at)
            }
        }
        "Invalid assignment in object literal" => {
            let eq = text(at, at + len).find('=').map_or(at, |i| at + i as u32);
            r(
                "Shorthand property assignments are valid only in destructuring patterns",
                eq,
            )
        }
        "A 'get' accessor must not have any formal parameters." => {
            r("getter should have no params", at)
        }
        "A 'set' accessor must have exactly one parameter." => {
            r("setter should have exactly one param", at)
        }
        "A 'set' accessor cannot have rest parameter." => r("Setter cannot use rest params", at),
        "Logical expressions and coalesce expressions cannot be mixed" => {
            let span = text(at, at + len);
            let op = span
                .match_indices("??")
                .chain(span.match_indices("||"))
                .chain(span.match_indices("&&"))
                .map(|(i, _)| i)
                .filter(|i| *i > 0)
                .max()
                .map_or(at, |i| at + i as u32);
            r(
                "Logical expressions and coalesce expressions cannot be mixed. Wrap either by parentheses",
                op,
            )
        }
        "Missing catch or finally clause" => r(msg, keyword_before(before(at), "try")),
        "A 'default' clause cannot appear more than once in a 'switch' statement." => {
            r("Multiple default clauses", second)
        }
        "Illegal break statement" => r("Unsyntactic break", at),
        "Illegal continue statement: no surrounding iteration statement" => {
            r("Unsyntactic continue", at)
        }
        "Use of undefined label" => {
            let b = before(at).rfind("break");
            let c = before(at).rfind("continue");
            let (word, o) = match (b, c) {
                (Some(b), Some(c)) if c > b => ("continue", c),
                (Some(b), _) => ("break", b),
                (None, c) => ("continue", c.unwrap_or(at as usize)),
            };
            (format!("Unsyntactic {word}"), Some(o as u32))
        }
        "A `continue` statement can only jump to a label of an enclosing `for`, `while` or `do while` statement." => {
            r(
                "Unsyntactic continue",
                keyword_before(before(second), "continue"),
            )
        }
        "Invalid optional chain from new expression." => r(
            "Optional chaining cannot appear in the callee of new expressions",
            at,
        ),
        "Tagged template expressions are not permitted in an optional chain" => r(
            "Optional chaining cannot appear in the tag of tagged template expressions",
            at,
        ),
        "The only valid property accesses on import are `import.meta`, `import.source()`, and `import.defer()`" => {
            r(
                "The only valid meta property for import is 'import.meta'",
                after_dot(source, at),
            )
        }
        "The only valid meta property for new is new.target" => r(
            "The only valid meta property for new is 'new.target'",
            after_dot(source, at),
        ),
        "Unexpected new.target expression" => r(
            "'new.target' can only be used in functions and class static block",
            at,
        ),
        "'super' can only be referenced in members of derived classes or object literal expressions." => {
            r("'super' keyword outside a method", at)
        }
        "Super calls are not permitted outside constructors or in nested functions inside constructors." => {
            if in_method(program, at) {
                r("super() call outside constructor of a subclass", at)
            } else {
                r("'super' keyword outside a method", at)
            }
        }
        "'super' can only be referenced in a derived class." => {
            r("super() call outside constructor of a subclass", at)
        }
        "A rest parameter or binding pattern may not have a trailing comma." => {
            r("Comma is not permitted after the rest element", at)
        }
        "Illegal 'use strict' directive in function with non-simple parameter list" => {
            r(msg, enclosing_function(program, at).unwrap_or(at))
        }
        "Cannot assign to this expression" => {
            if text(at, at + len).contains("?.") {
                r("Optional chaining cannot appear in left-hand side", at)
            } else {
                r("Assigning to rvalue", at)
            }
        }
        "'with' statements are not allowed" => r("'with' in strict mode", at),
        "'using' declarations are not allowed at the top level of a script"
        | "'using' declaration cannot appear in the bare case statement." => r(
            "Using declaration cannot appear in the top level when source type is `script` or in the bare case statement",
            at,
        ),
        "Multiple constructor implementations are not allowed." => {
            r("Duplicate constructor in the same class", second)
        }
        "Classes may not have a static property named 'prototype'" => {
            r("Classes can't have a static field named 'prototype'", at)
        }
        "A 'return' statement cannot be used inside a class static block." => {
            r("'return' outside of function", at)
        }
        "Flag g is mentioned twice in regular expression literal" => r(
            "Duplicate regular expression flag",
            regex_start(before(at)) + 1,
        ),
        _ => {
            if let Some(name) = named("Identifier `") {
                return if name == "__proto__" {
                    r("Redefinition of __proto__ property", second)
                } else if label(1).is_some_and(|l| params_hold(program, at, l.0)) {
                    r("Argument name clash", second)
                } else {
                    (
                        format!("Identifier '{name}' has already been declared"),
                        Some(second),
                    )
                };
            }
            if let Some(name) = named("Label `") {
                return (format!("Label '{name}' is already declared"), Some(second));
            }
            if msg.starts_with("Expected `") && msg.contains("` but found `") {
                return unexpected(at);
            }
            if let Some(flag) = msg
                .strip_prefix("Flag ")
                .and_then(|m| m.strip_suffix(" is mentioned twice in regular expression literal"))
                && !flag.is_empty()
            {
                return r(
                    "Duplicate regular expression flag",
                    regex_start(before(at)) + 1,
                );
            }
            if msg.starts_with("Unexpected flag ")
                && msg.ends_with(" in regular expression literal")
            {
                return r(
                    "Invalid regular expression flag",
                    regex_start(before(at)) + 1,
                );
            }
            if let Some(name) = msg
                .strip_prefix("Cannot assign to '")
                .and_then(|m| m.strip_suffix("' in strict mode"))
            {
                let how = if binds_at(program, at) {
                    "Binding"
                } else {
                    "Assigning to"
                };
                return (format!("{how} {name} in strict mode"), Some(at));
            }
            if let Some(word) = msg
                .strip_prefix("Identifier expected. '")
                .and_then(|m| m.strip_suffix("' is a reserved word that cannot be used here."))
            {
                let reserved = matches!(
                    word,
                    "enum"
                        | "implements"
                        | "interface"
                        | "let"
                        | "package"
                        | "private"
                        | "protected"
                        | "public"
                        | "static"
                        | "yield"
                        | "await"
                );
                return if reserved {
                    (format!("The keyword '{word}' is reserved"), Some(at))
                } else {
                    (format!("Unexpected keyword '{word}'"), Some(at))
                };
            }
            if let Some(c) = msg
                .strip_prefix("Invalid Character `")
                .and_then(|m| m.strip_suffix('`'))
            {
                let lower = before(at).to_ascii_lowercase();
                return match [("0x", 16), ("0o", 8), ("0b", 2)]
                    .into_iter()
                    .find(|(k, _)| lower.ends_with(k))
                {
                    Some(_) if c == "_" => r(
                        "Numeric separator is not allowed at the first of digits",
                        at,
                    ),
                    Some((_, n)) => (format!("Expected number in radix {n}"), Some(at)),
                    None => (format!("Unexpected character '{c}'"), Some(at)),
                };
            }
            if let Some(name) = msg
                .strip_prefix("Private identifier '")
                .and_then(|m| m.strip_suffix("' is not allowed outside class bodies"))
            {
                return (
                    format!("Private field '{name}' must be declared in an enclosing class"),
                    Some(at),
                );
            }
            same(at)
        }
    }
}

/// Acorn's reason for a regular expression literal that the engine's syntax check (worded as the reference's host
/// words `new RegExp` failures) refuses.
fn acorn_regex_reason(reason: &str) -> &str {
    match reason {
        "missing )" => "Unterminated group",
        "unmatched parentheses" => "Unmatched ')'",
        "nothing to repeat" => "Nothing to repeat",
        "range out of order in character class" => "Range out of order in character class",
        "missing terminating ] for character class" => "Unterminated character class",
        "duplicate group specifier name" => "Duplicate capture group name",
        "invalid group specifier name" => "Invalid capture group name",
        "invalid property expression" => "Invalid property name",
        "invalid \\k<> named backreference" => "Invalid named capture referenced",
        "invalid escaped character for Unicode pattern" => "Invalid escape",
        "invalid Unicode \\u escape" => "Invalid unicode escape",
        "invalid class set character" | "invalid operation in class set" => {
            "Invalid character in character class"
        }
        "invalid range in character class for Unicode pattern" => "Invalid character class",
        "unmatched ] or } bracket for Unicode pattern" => "Lone quantifier brackets",
        "incomplete {} quantifier for Unicode pattern" => "Incomplete quantifier",
        "negated class set may contain strings" => "Negated character class may contain strings",
        "unrecognized character after (?" => "Invalid group",
        "invalid regular expression modifier" => "Invalid regular expression modifiers",
        other => other,
    }
}

/// Where the next token after `from` starts, past whitespace and comments.
fn next_token(source: &str, from: u32) -> u32 {
    let bytes = source.as_bytes();
    let mut i = from as usize;
    loop {
        match bytes.get(i) {
            Some(b' ' | b'\t' | b'\n' | b'\r') => i += 1,
            Some(b'/') if bytes.get(i + 1) == Some(&b'/') => {
                while bytes.get(i).is_some_and(|b| *b != b'\n') {
                    i += 1;
                }
            }
            Some(b'/') if bytes.get(i + 1) == Some(&b'*') => {
                match source.get(i + 2..).and_then(|r| r.find("*/")) {
                    Some(end) => i += end + 4,
                    None => return i as u32,
                }
            }
            Some(_) if source.get(i..).is_some_and(|r| r.starts_with('\u{a0}')) => i += 2,
            _ => return i as u32,
        }
    }
}

/// The end of the word that starts at `at`.
fn word_end(source: &str, at: u32) -> u32 {
    let rest = source.get(at as usize..).unwrap_or("");
    let n = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .unwrap_or(rest.len());
    at + n as u32
}

/// The start of the last `word` in `before`, or its end when there is none.
fn keyword_before(before: &str, word: &str) -> u32 {
    before.rfind(word).unwrap_or(before.len()) as u32
}

/// The offset of the property after `new.` or `import.` at `at`.
fn after_dot(source: &str, at: u32) -> u32 {
    let rest = source.get(at as usize..).unwrap_or("");
    match rest.find('.') {
        Some(i) => next_token(source, at + i as u32 + 1),
        None => at,
    }
}

/// Where the number literal that `before` ends in starts.
fn number_start(before: &str) -> u32 {
    let n = before
        .bytes()
        .rev()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
        .count();
    let start = before.len() - n;
    // A sign belongs to the number only after an exponent.
    let digits = before[start..].trim_start_matches(['+', '-']);
    (before.len() - digits.len()) as u32
}

/// Where the regular expression literal whose flags `before` ends inside starts: the `/` that opens it.
fn regex_start(before: &str) -> u32 {
    let close = before.rfind('/').unwrap_or(0);
    let bytes = before.as_bytes();
    let mut i = close;
    while i > 0 {
        i -= 1;
        if bytes[i] == b'/' && (i == 0 || bytes[i - 1] != b'\\') {
            return i as u32;
        }
    }
    close as u32
}

/// Whether one parameter list holds both offsets: a duplicate parameter, which acorn calls a clash.
fn params_hold(program: &oxc_ast::ast::Program, a: u32, b: u32) -> bool {
    struct Find(u32, u32, bool);
    impl<'a> Visit<'a> for Find {
        fn visit_formal_parameters(&mut self, it: &FormalParameters<'a>) {
            if it.span.start <= self.0.min(self.1) && self.0.max(self.1) < it.span.end {
                self.2 = true;
            }
            walk::walk_formal_parameters(self, it);
        }
    }
    let mut f = Find(a, b, false);
    f.visit_program(program);
    f.2
}

/// Whether a name is declared, not assigned, at `at`.
fn binds_at(program: &oxc_ast::ast::Program, at: u32) -> bool {
    struct Find(u32, bool);
    impl<'a> Visit<'a> for Find {
        fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
            self.1 |= it.span.start == self.0;
        }
    }
    let mut f = Find(at, false);
    f.visit_program(program);
    f.1
}

/// Where the innermost function around `at` starts, with any `async` or `function` keyword before it.
fn enclosing_function(program: &oxc_ast::ast::Program, at: u32) -> Option<u32> {
    struct Find(u32, Option<oxc_span::Span>);
    impl Find {
        fn see(&mut self, span: oxc_span::Span) {
            if span.start <= self.0
                && self.0 < span.end
                && self.1.is_none_or(|s| span.size() < s.size())
            {
                self.1 = Some(span);
            }
        }
    }
    impl<'a> Visit<'a> for Find {
        fn visit_function(&mut self, it: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
            self.see(it.span);
            walk::walk_function(self, it, flags);
        }
        fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
            self.see(it.span);
            walk::walk_arrow_function_expression(self, it);
        }
    }
    let mut f = Find(at, None);
    f.visit_program(program);
    f.1.map(|s| s.start)
}

/// Whether the innermost non-arrow function around `at` is a method, where acorn allows `super` but not `super()`.
fn in_method(program: &oxc_ast::ast::Program, at: u32) -> bool {
    struct Find {
        at: u32,
        methods: FxHashSet<u32>,
        inner: Option<oxc_span::Span>,
    }
    impl<'a> Visit<'a> for Find {
        fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
            if it.method || it.kind != PropertyKind::Init {
                self.methods.insert(it.value.span().start);
            }
            walk::walk_object_property(self, it);
        }
        fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
            self.methods.insert(it.value.span.start);
            walk::walk_method_definition(self, it);
        }
        fn visit_function(&mut self, it: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
            let s = it.span;
            if s.start <= self.at
                && self.at < s.end
                && self.inner.is_none_or(|i| s.size() < i.size())
            {
                self.inner = Some(s);
            }
            walk::walk_function(self, it, flags);
        }
    }
    let mut f = Find {
        at,
        methods: FxHashSet::default(),
        inner: None,
    };
    f.visit_program(program);
    f.inner.is_some_and(|s| f.methods.contains(&s.start))
}

fn unsupported(what: &str, span: oxc_span::Span) -> CompileError {
    CompileError {
        kind: DiagnosticKind::UnsupportedSyntax,
        message: format!(
            "{what} is not supported. This is a restricted JavaScript-like language: use plain functions and data objects instead."
        ),
        offset: Some(span.start),
    }
}

#[derive(Clone, Copy)]
enum ConstPrim {
    Num(f64),
    Bool(bool),
    Null,
    Undef,
}

impl ConstPrim {
    fn num(n: f64) -> Self {
        // Canonicalize NaN bit patterns so bytecode and module bytes match across architectures.
        ConstPrim::Num(if n.is_nan() { f64::NAN } else { n })
    }
}

/// Recursion and node-visit caps for compile-time constant folding.
const MAX_CONST_FOLD_DEPTH: u8 = 64;
const MAX_CONST_FOLD_NODES: u16 = 256;
/// Bounds hoisted-function reachability analysis per statement list on adversarial inputs.
const MAX_HOIST_GRAPH_FNS: usize = 512;

#[derive(Clone, Copy)]
enum Store {
    Local(u32),
    Cell(u32),
}

#[derive(Clone, Copy)]
struct SymInfo {
    depth: usize,
    store: Store,
    tdz: bool,
    is_const: bool,
    decl_end: u32,
    switch_scoped: bool,
    name: Atom,
}

enum Control<'a> {
    Loop {
        labels: Vec<&'a str>,
        breaks: Vec<usize>,
        continues: Vec<usize>,
        /// The iterator slot of a `for...of`, and whether it is a `for await`.
        iter: Option<(u32, bool)>,
    },
    Label {
        label: &'a str,
        breaks: Vec<usize>,
    },
    Switch {
        labels: Vec<&'a str>,
        breaks: Vec<usize>,
    },
    Try,
    /// Array destructuring, guarded by a handler that closes its iterator.
    Iter(u32),
    Finally {
        body: &'a BlockStatement<'a>,
    },
}

struct FnState<'a> {
    code: Vec<Op>,
    pos: Vec<u32>,
    nlocals: u32,
    captures: Vec<Capture>,
    upval_of: FxHashMap<SymbolId, u32>,
    /// Where this function keeps its `arguments` object, made once at entry.
    args_store: Option<Store>,
    /// The upvalue an arrow reads its enclosing function's `arguments` through.
    args_upval: Option<u32>,
    controls: Vec<Control<'a>>,
    is_arrow: bool,
    is_async: bool,
    is_generator: bool,
    needs_extra: bool,
    callees: Vec<(u32, Box<str>)>,
    sites: Vec<(u32, [u32; 2])>,
    /// The instruction index a jump may land on; no instruction fuses across it.
    barrier: usize,
    /// A class constructor: `CLASS_BASE` or `CLASS_DERIVED`.
    class: u8,
    /// Whether its class has instance fields.
    fields: bool,
    /// A method, which `super.x` may appear in.
    method: bool,
    /// A derived constructor's `this` binding, unbound until `super()`, and its new target's local.
    this_store: Option<Store>,
    this_upval: Option<u32>,
    new_target: u32,
    /// A method whose `super` reads its home object, or an arrow that takes it from its method.
    home: bool,
    /// Conservative lower bound on the source offset in the immediate parent function at which
    /// this closure can first be created or reached (for TDZ-sound outer `const` propagation).
    min_call_pos: u32,
}

struct Compiler<'a, 's> {
    scoping: &'s Scoping,
    nodes: &'s AstNodes<'a>,
    atoms: &'s mut Strings,
    fns: Vec<FnState<'a>>,
    syms: FxHashMap<SymbolId, SymInfo>,
    const_vals: FxHashMap<SymbolId, ConstPrim>,
    captured: FxHashSet<SymbolId>,
    protos: Vec<FuncProto>,
    consts: Vec<Slot>,
    str_consts: FxHashMap<String, u32>,
    num_consts: FxHashMap<u64, u32>,
    /// BigInt literals' constants, by decimal text, made when the program loads (see `Program::bigints`).
    big_consts: FxHashMap<String, u32>,
    bigints: Vec<(u32, num_bigint::BigInt)>,
    globals: Vec<Atom>,
    global_of: FxHashMap<Atom, u32>,
    templates: Vec<TemplateSite>,
    pos: u32,
    chains: Vec<Vec<usize>>,
    switch_scopes: FxHashSet<ScopeId>,
    /// Bindings that assignment cannot change: a named function expression's own name.
    readonly: FxHashSet<SymbolId>,
    /// The name `await` names were renamed to for parsing (see `rename_await_names`), which compiles as `await`.
    await_alias: Option<String>,
    /// The program names `constructor` as a key or a binding (`Program::names_constructor`). Its strings start as
    /// the image's, which hold the name already, so they do not say.
    names_constructor: bool,
    /// Parameters of a function with parameter expressions, which are in their TDZ until bound in order.
    param_tdz: FxHashSet<SymbolId>,
    /// Function scopes whose `arguments` is read, and whether an arrow inside reads it.
    args_owner: FxHashMap<ScopeId, bool>,
    /// `var`s declared only inside a `with` body, which never runs, so the reference never binds them.
    unbound: FxHashSet<SymbolId>,
    /// The spans of class field initializers, which run in a function of their own (see `compile_class`).
    field_values: Vec<oxc_span::Span>,
    /// While a class is compiled, its name's symbol to its inner binding.
    class_inner: FxHashMap<SymbolId, SymbolId>,
    /// A computed field's key binding, by the field's start.
    field_keys: FxHashMap<u32, SymbolId>,
    /// Bindings the compiler makes, numbered after the program's symbols.
    pseudo: usize,
    /// Whether the function compiled last uses its home object (`super`).
    last_home: bool,
    /// Compiling a prelude built-in (see `compile_internal`).
    internal: bool,
    /// Compiling a synchronous named module (`is_async = false; is_program = false`).
    sync_module: bool,
    /// Compiling a TypeScript source with type-only syntax erased.
    typescript: bool,
    /// The text the program was parsed from, which spans index.
    source: &'a str,
}

#[derive(Clone, Copy, PartialEq)]
enum BindMode {
    /// A declaration's initialization: no TDZ check, `const` allowed.
    Init,
    /// A plain assignment.
    Assign,
}

impl<'a, 's> Compiler<'a, 's> {
    fn new(scoping: &'s Scoping, nodes: &'s AstNodes<'a>, atoms: &'s mut Strings) -> Self {
        Compiler {
            scoping,
            nodes,
            atoms,
            fns: Vec::new(),
            syms: FxHashMap::default(),
            const_vals: FxHashMap::default(),
            captured: FxHashSet::default(),
            protos: Vec::new(),
            consts: Vec::new(),
            str_consts: FxHashMap::default(),
            num_consts: FxHashMap::default(),
            big_consts: FxHashMap::default(),
            bigints: Vec::new(),
            globals: Vec::new(),
            global_of: FxHashMap::default(),
            templates: Vec::new(),
            pos: 0,
            chains: Vec::new(),
            switch_scopes: FxHashSet::default(),
            readonly: FxHashSet::default(),
            await_alias: None,
            names_constructor: false,
            param_tdz: FxHashSet::default(),
            args_owner: FxHashMap::default(),
            unbound: FxHashSet::default(),
            field_values: Vec::new(),
            class_inner: FxHashMap::default(),
            field_keys: FxHashMap::default(),
            pseudo: 0,
            last_home: false,
            internal: false,
            sync_module: false,
            typescript: false,
            source: "",
        }
    }

    fn fn_scope_of(&self, mut scope: ScopeId) -> ScopeId {
        loop {
            let flags = self.scoping.scope_flags(scope);
            if flags.is_function() || flags.is_top() {
                return scope;
            }
            match self.scoping.scope_parent_id(scope) {
                Some(p) => scope = p,
                None => return scope,
            }
        }
    }

    /// A binding is captured when any reference to it sits in a different function than its declaration.
    fn compute_captured(&mut self) {
        // `arguments` belongs to the nearest enclosing function that is not an arrow.
        if let Some(refs) = self.scoping.root_unresolved_references().get("arguments") {
            for rid in refs {
                let mut scope = self.scoping.get_reference(*rid).scope_id();
                let mut through_arrow = false;
                loop {
                    let flags = self.scoping.scope_flags(scope);
                    if flags.is_top() {
                        break;
                    }
                    if flags.is_function() && !flags.is_arrow() {
                        *self.args_owner.entry(scope).or_insert(false) |= through_arrow;
                        break;
                    }
                    if flags.is_arrow() {
                        through_arrow = true;
                    }
                    match self.scoping.scope_parent_id(scope) {
                        Some(p) => scope = p,
                        None => break,
                    }
                }
            }
        }
        let mut memo: FxHashMap<ScopeId, ScopeId> = FxHashMap::default();
        for sym in self.scoping.symbol_ids() {
            let decl_scope = self.scoping.symbol_scope_id(sym);
            let decl_fn = *memo
                .entry(decl_scope)
                .or_insert_with(|| self.fn_scope_of(decl_scope));
            for rid in self.scoping.get_resolved_reference_ids(sym) {
                let rs = self.scoping.get_reference(*rid).scope_id();
                let ref_fn = match memo.get(&rs) {
                    Some(f) => *f,
                    None => {
                        let f = self.fn_scope_of(rs);
                        memo.insert(rs, f);
                        f
                    }
                };
                let at = self
                    .nodes
                    .kind(self.scoping.get_reference(*rid).node_id())
                    .span()
                    .start;
                if ref_fn != decl_fn || self.in_other_field(at, self.scoping.symbol_span(sym).start)
                {
                    self.captured.insert(sym);
                    break;
                }
            }
        }
    }

    // ---------- emission helpers ----------

    fn f(&mut self) -> &mut FnState<'a> {
        self.fns.last_mut().expect("function state")
    }

    fn emit(&mut self, op: Op) -> usize {
        let pos = self.pos;
        let f = self.f();
        // Peephole fusion with the previous instructions, unless a jump lands between them.
        if let Op::JumpIfFalse(t) = op {
            let n = f.code.len();
            if n >= 2
                && f.barrier + 2 <= n
                && let Op::GetLocal2(a, b) = f.code[n - 2]
                && let (Ok(a), Ok(b)) = (u16::try_from(a), u16::try_from(b))
            {
                let ab = (a as u32) | ((b as u32) << 16);
                let fused = match f.code[n - 1] {
                    Op::Lt => Some(Op::JumpIfFalseLtLocal(ab, t)),
                    Op::Le => Some(Op::JumpIfFalseLeLocal(ab, t)),
                    _ => None,
                };
                if let Some(fused) = fused {
                    let cmp_pos = f.pos[n - 1];
                    f.code.truncate(n - 1);
                    f.pos.truncate(n - 1);
                    f.code[n - 2] = fused;
                    f.pos[n - 2] = cmp_pos;
                    return n - 2;
                }
            }
        }
        if f.barrier != f.code.len()
            && let Some(prev) = f.code.last_mut()
        {
            let fused = match (*prev, op) {
                // The operator raises any error, so the fused instruction is at the operator.
                (Op::Int(k), op) => Arith::of(op).map(|a| {
                    if let Some(p) = f.pos.last_mut() {
                        *p = pos;
                    }
                    match a {
                        Arith::Add => Op::AddI(k),
                        Arith::Sub => Op::SubI(k),
                        Arith::Mul => Op::MulI(k),
                        Arith::Div => Op::DivI(k),
                        _ => Op::ArithI(a, k),
                    }
                }),
                (Op::GetLocal(a), Op::GetLocal(b)) => Some(Op::GetLocal2(a, b)),
                // The member read raises any error, so the fused instruction is at the member expression.
                (Op::GetLocal(i), Op::GetProp(a, _)) if i <= u16::MAX as u32 => {
                    if let Some(p) = f.pos.last_mut() {
                        *p = pos;
                    }
                    Some(Op::GetPropLocal(i, a))
                }
                (Op::ArithI(a, k), Op::JumpIfFalse(t)) if a.is_comparison() => {
                    Some(Op::JumpUnlessI(a, k, t))
                }
                (Op::ArithLocals(Arith::Lt, a, b), Op::JumpIfFalse(t)) => {
                    if let (Ok(a), Ok(b)) = (u16::try_from(a), u16::try_from(b)) {
                        Some(Op::JumpIfFalseLtLocal((a as u32) | ((b as u32) << 16), t))
                    } else {
                        None
                    }
                }
                (Op::ArithLocals(Arith::Le, a, b), Op::JumpIfFalse(t)) => {
                    if let (Ok(a), Ok(b)) = (u16::try_from(a), u16::try_from(b)) {
                        Some(Op::JumpIfFalseLeLocal((a as u32) | ((b as u32) << 16), t))
                    } else {
                        None
                    }
                }
                (prev, Op::JumpIfFalse(t)) => Arith::of(prev)
                    .filter(|a| a.is_comparison())
                    .map(|a| Op::JumpUnless(a, t)),
                _ => None,
            };
            if let Some(fused) = fused {
                *prev = fused;
                return f.code.len() - 1;
            }
            // Split `GetLocal2(a, b) + GetProp(k)` into `GetLocal(a) + GetPropLocal(b, k)` so
            // `i < arr.length`, `sum += o.x`, `f(a, b.c)`, and `x * o.y` skip pushing `b`.
            if let (Op::GetLocal2(a, b), Op::GetProp(k, _)) = (*prev, op)
                && b <= u16::MAX as u32
            {
                *prev = Op::GetLocal(a);
                f.code.push(Op::GetPropLocal(b, k));
                f.pos.push(pos);
                return f.code.len() - 1;
            }
            // A binding's TDZ marker that its initialization overwrites at once is dead.
            let n = f.code.len();
            if let Op::SetLocal(l) = op
                && n >= 2
                && f.barrier + 2 <= n
                && f.code[n - 2] == Op::Uninit
                && f.code[n - 1] == Op::SetLocal(l)
            {
                f.code.truncate(n - 2);
                f.pos.truncate(n - 2);
            }
        }
        f.code.push(op);
        f.pos.push(pos);
        f.code.len() - 1
    }

    /// Emits a member instruction, recording where its object and key are when an error from it may point at them
    /// (see [`Site`]): the reference's object node has no parentheses, and its key is the computed key's expression.
    fn emit_member(&mut self, op: Op, object: &Expression, key: Option<&Expression>) -> usize {
        let at = self.emit(op);
        let pos = self.pos;
        let object = object.without_parentheses().span().start;
        let key = key.map_or(pos, |k| k.without_parentheses().span().start);
        if object != pos || key != pos {
            self.f().sites.push((at as u32, [object, key]));
        }
        at
    }

    fn emit_at(&mut self, pos: u32, op: Op) -> usize {
        let saved = std::mem::replace(&mut self.pos, pos);
        let at = self.emit(op);
        self.pos = saved;
        at
    }

    fn here(&mut self) -> u32 {
        let f = self.f();
        f.barrier = f.code.len();
        f.code.len() as u32
    }

    fn patch(&mut self, at: usize) {
        let target = self.here();
        let op = &mut self.f().code[at];
        *op = match *op {
            Op::Jump(_) => Op::Jump(target),
            Op::JumpIfFalse(_) => Op::JumpIfFalse(target),
            Op::JumpIfTrue(_) => Op::JumpIfTrue(target),
            Op::JumpUnless(a, _) => Op::JumpUnless(a, target),
            Op::JumpUnlessI(a, k, _) => Op::JumpUnlessI(a, k, target),
            Op::JumpIfFalseLtLocal(ab, _) => Op::JumpIfFalseLtLocal(ab, target),
            Op::JumpIfFalseLeLocal(ab, _) => Op::JumpIfFalseLeLocal(ab, target),
            Op::JumpIfFalseKeep(_) => Op::JumpIfFalseKeep(target),
            Op::JumpIfTrueKeep(_) => Op::JumpIfTrueKeep(target),
            Op::JumpIfNotNullishKeep(_) => Op::JumpIfNotNullishKeep(target),
            Op::JumpIfNotUndef(_) => Op::JumpIfNotUndef(target),
            Op::OptChain(_) => Op::OptChain(target),
            Op::OptCall(_) => Op::OptCall(target),
            Op::PushCatch(_) => Op::PushCatch(target),
            Op::PushFinally(_) => Op::PushFinally(target),
            Op::IterNext(s, _) => Op::IterNext(s, target),
            Op::Yield(_) => Op::Yield(target),
            Op::YieldDrop(_) => Op::YieldDrop(target),
            Op::YieldStar(_) => Op::YieldStar(target),
            Op::DelegateCall(s, k, _) => Op::DelegateCall(s, k, target),
            Op::DelegateResult(_, k) => Op::DelegateResult(target, k),
            Op::AsyncClose(s, _) => Op::AsyncClose(s, target),
            other => other,
        };
    }

    /// Two locals for an open iterator: the iterator, then its `next` method, read once when it opens.
    fn iter_slot(&mut self) -> u32 {
        let slot = self.new_local();
        self.new_local();
        slot
    }

    fn new_local(&mut self) -> u32 {
        let f = self.f();
        f.nlocals += 1;
        f.nlocals - 1
    }

    /// A local slot that holds a closure cell's index.
    fn new_cell(&mut self) -> u32 {
        self.new_local()
    }

    fn atom(&mut self, s: &str) -> Atom {
        let s = self.real_name(s);
        self.names_constructor |= s == "constructor";
        self.atoms.intern(s)
    }

    /// A name as the program wrote it: `await` for a name renamed for parsing.
    fn real_name<'n>(&self, s: &'n str) -> &'n str {
        match &self.await_alias {
            Some(alias) if s == alias => "await",
            _ => s,
        }
    }

    /// Compiles syntax the language does not support, named by its ESTree node type, to a throw at the node: as in
    /// the reference, it fails only when it runs.
    fn throw_syntax(&mut self, kind: &str, span: oxc_span::Span) -> R<()> {
        let k = self.str_const(kind);
        self.emit_at(span.start, Op::ThrowUnsupported(k));
        Ok(())
    }

    fn str_const(&mut self, s: &str) -> u32 {
        if let Some(i) = self.str_consts.get(s) {
            return *i;
        }
        let i = self.consts.len() as u32;
        let id = self.atoms.alloc(s.to_owned());
        self.consts.push(Slot::pack(Value::Str(id)));
        self.str_consts.insert(s.to_owned(), i);
        i
    }

    fn push_num(&mut self, n: f64) {
        if n.fract() == 0.0 && n.abs() <= i32::MAX as f64 && !(n == 0.0 && n.is_sign_negative()) {
            self.emit(Op::Int(n as i32));
            return;
        }
        let bits = n.to_bits();
        let i = match self.num_consts.get(&bits) {
            Some(i) => *i,
            None => {
                let i = self.consts.len() as u32;
                self.consts.push(Slot::num(n));
                self.num_consts.insert(bits, i);
                i
            }
        };
        self.emit(Op::Const(i));
    }

    fn push_const_prim(&mut self, val: ConstPrim) {
        match val {
            ConstPrim::Num(n) => self.push_num(n),
            ConstPrim::Bool(b) => {
                self.emit(if b { Op::True } else { Op::False });
            }
            ConstPrim::Null => {
                self.emit(Op::Null);
            }
            ConstPrim::Undef => {
                self.emit(Op::Undef);
            }
        }
    }

    /// A BigInt literal, from its decimal digits; past the size cap, the RangeError where it stands.
    fn push_bigint(&mut self, digits: &str) {
        if let Some(i) = self.big_consts.get(digits) {
            self.emit(Op::Const(*i));
            return;
        }
        let n = num_bigint::BigInt::parse_bytes(digits.as_bytes(), 10).unwrap_or_default();
        if !crate::builtins::bigint::fits(&n) {
            let msg = self.str_const(crate::builtins::bigint::TOO_BIG);
            self.emit(Op::ThrowRange(msg));
            return;
        }
        let i = self.consts.len() as u32;
        self.consts.push(Slot::UNDEF);
        self.bigints.push((i, n));
        self.big_consts.insert(digits.to_owned(), i);
        self.emit(Op::Const(i));
    }

    fn push_str(&mut self, s: &str) {
        let i = self.str_const(s);
        self.emit(Op::Const(i));
    }

    fn global_slot(&mut self, name: &str) -> u32 {
        let a = self.atom(name);
        if let Some(s) = self.global_of.get(&a) {
            return *s;
        }
        let s = self.globals.len() as u32;
        self.globals.push(a);
        self.global_of.insert(a, s);
        s
    }

    fn depth(&self) -> usize {
        self.fns.len() - 1
    }

    // ---------- scopes and bindings ----------

    /// Allocates storage for a scope's bindings and returns them in declaration order.
    fn declare_scope(&mut self, scope: ScopeId) -> Vec<SymbolId> {
        let mut syms: Vec<SymbolId> = self.scoping.get_bindings(scope).values().copied().collect();
        syms.sort();
        let switch_scoped = self.switch_scopes.contains(&scope);
        syms.retain(|s| self.is_bound(*s));
        for s in &syms {
            if self.syms.contains_key(s) {
                continue;
            }
            self.declare_symbol(*s, None, switch_scoped);
        }
        syms
    }

    fn declare_symbol(&mut self, s: SymbolId, param_slot: Option<u32>, switch_scoped: bool) {
        let flags = self.scoping.symbol_flags(s);
        let store = if self.captured.contains(&s) {
            Store::Cell(self.new_cell())
        } else {
            Store::Local(param_slot.unwrap_or_else(|| self.new_local()))
        };
        let tdz = (flags.intersects(SymbolFlags::BlockScopedVariable | SymbolFlags::ConstVariable)
            && !flags.contains(SymbolFlags::Function))
            || flags.is_class()
            || self.param_tdz.contains(&s);
        let decl_end = self.decl_end(s);
        let name = self.atom(self.scoping.symbol_name(s));
        self.syms.insert(
            s,
            SymInfo {
                depth: self.depth(),
                store,
                tdz,
                is_const: flags.contains(SymbolFlags::ConstVariable),
                decl_end,
                switch_scoped,
                name,
            },
        );
    }

    fn decl_end(&self, s: SymbolId) -> u32 {
        // The end of the whole declaration, so references from inside the initializer stay checked.
        let mut end = self
            .nodes
            .kind(self.scoping.symbol_declaration(s))
            .span()
            .end;
        for r in self.scoping.symbol_redeclarations(s) {
            end = end.max(self.nodes.kind(r.declaration).span().end);
        }
        end
    }

    /// Emits a scope's entry: fresh cells, TDZ markers, `var` initial values.
    fn init_scope(&mut self, syms: &[SymbolId]) {
        for s in syms {
            let Some(info) = self.syms.get(s).copied() else {
                continue;
            };
            if info.depth != self.depth() {
                continue;
            }
            let flags = self.scoping.symbol_flags(*s);
            if flags.contains(SymbolFlags::CatchVariable) {
                continue;
            }
            match info.store {
                Store::Cell(c) => {
                    self.emit(Op::NewCell(c));
                    if !info.tdz && !flags.contains(SymbolFlags::Function) {
                        self.emit(Op::Undef);
                        self.emit(Op::SetCell(c));
                    }
                }
                Store::Local(l) => {
                    if info.tdz {
                        self.emit(Op::Uninit);
                        self.emit(Op::SetLocal(l));
                    }
                }
            }
        }
    }

    /// Binds every `import` before the body runs, loading each module through the host's `%import(specifier,
    /// kind, name)` global: kind 0 a default import, 1 a namespace, 2 a named export, 3 a bare import.
    fn imports(&mut self, stmts: &'a [Statement<'a>]) -> R<()> {
        for st in stmts {
            if self.typescript && is_erased_stmt(st) {
                continue;
            }
            let Statement::ImportDeclaration(d) = st else {
                continue;
            };
            if d.import_kind.is_type() || d.phase.is_some() {
                return Err(unsupported("This form of `import`", d.span));
            }
            let source = js_str(&d.source.value);
            let source = source.as_str();
            let Some(specifiers) = &d.specifiers else {
                self.import_call(
                    d.span.start,
                    |c| {
                        c.push_str(source);
                        Ok(())
                    },
                    3,
                    None,
                )?;
                self.emit(Op::Pop);
                continue;
            };
            if specifiers.is_empty() {
                self.import_call(
                    d.span.start,
                    |c| {
                        c.push_str(source);
                        Ok(())
                    },
                    3,
                    None,
                )?;
                self.emit(Op::Pop);
                continue;
            }
            for spec in specifiers {
                let (kind, name, local, pos) = match spec {
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(x) => {
                        (0, None, &x.local, x.span.start)
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(x) => {
                        (1, None, &x.local, x.span.start)
                    }
                    ImportDeclarationSpecifier::ImportSpecifier(x) => {
                        if self.typescript && x.import_kind.is_type() {
                            continue;
                        }
                        (2, Some(x.imported.name().as_str()), &x.local, x.span.start)
                    }
                };
                self.import_call(
                    pos,
                    |c| {
                        c.push_str(source);
                        Ok(())
                    },
                    kind,
                    name,
                )?;
                match local.symbol_id.get() {
                    Some(s) => self.store_symbol(s, BindMode::Init, pos)?,
                    None => {
                        self.emit(Op::Pop);
                    }
                }
            }
        }
        Ok(())
    }

    /// `%import(<specifier>, kind, name)`, leaving its result on the stack.
    fn import_call(
        &mut self,
        pos: u32,
        specifier: impl FnOnce(&mut Self) -> R<()>,
        kind: u8,
        name: Option<&str>,
    ) -> R<()> {
        let g = self.global_slot(crate::host::IMPORT_GLOBAL);
        self.emit(Op::GetGlobal(g));
        self.emit(Op::Undef);
        specifier(self)?;
        self.push_num(f64::from(kind));
        let argc = match name {
            Some(name) => {
                self.push_str(name);
                3
            }
            None => 2,
        };
        self.pos = pos;
        self.emit(Op::Call(argc));
        Ok(())
    }

    /// Records pure primitive `const` initializers declared directly in a non-`switch` statement list
    /// before hoisting sibling functions, so safe reads inside those functions can fold them.
    fn scan_const_decls(&mut self, stmts: &'a [Statement<'a>]) {
        for st in stmts {
            let Statement::VariableDeclaration(d) = st else {
                continue;
            };
            if self.typescript && d.declare {
                continue;
            }
            if d.kind != VariableDeclarationKind::Const {
                continue;
            }
            for decl in &d.declarations {
                let (BindingPattern::BindingIdentifier(id), Some(init)) = (&decl.id, &decl.init)
                else {
                    continue;
                };
                let Some(sym) = id.symbol_id.get() else {
                    continue;
                };
                let sym = self.class_inner.get(&sym).copied().unwrap_or(sym);
                let Some(info) = self.syms.get(&sym).copied() else {
                    continue;
                };
                if !info.is_const || info.switch_scoped || info.depth != self.depth() {
                    continue;
                }
                if let Some(val) = self.eval_const_expr(init) {
                    self.const_vals.insert(sym, val);
                }
            }
        }
    }

    /// Returns a conservative lower bound on the source offset inside the current function from
    /// which each direct `FunctionDeclaration` in `decls` can first be transitively reached.
    fn compute_hoist_call_pos(
        &self,
        decls: &[&'a Function<'a>],
        scope: Option<ScopeId>,
        block_span: oxc_span::Span,
    ) -> Vec<u32> {
        let Some(scope) = scope else {
            return vec![0; decls.len()];
        };
        if decls.len() > MAX_HOIST_GRAPH_FNS {
            return vec![0; decls.len()];
        }
        let enclosing_fn = |pos: u32| -> Option<usize> {
            let k = decls.partition_point(|d| d.span.start <= pos);
            let j = k.checked_sub(1)?;
            (pos < decls[j].span.end).then_some(j)
        };
        let mut early = vec![u32::MAX; decls.len()];
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); decls.len()];
        for (i, f) in decls.iter().enumerate() {
            let Some(sym) = f.id.as_ref().and_then(|id| id.symbol_id.get()) else {
                early[i] = 0;
                continue;
            };
            if !self.is_bound(sym)
                || self.scoping.symbol_scope_id(sym) != scope
                || !self.scoping.symbol_redeclarations(sym).is_empty()
            {
                early[i] = 0;
                continue;
            }
            for &rid in self.scoping.get_resolved_reference_ids(sym) {
                let pos = self
                    .nodes
                    .kind(self.scoping.get_reference(rid).node_id())
                    .span()
                    .start;
                if pos < block_span.start {
                    early[i] = early[i].min(pos);
                } else if pos >= block_span.end {
                    early[i] = early[i].min(block_span.start);
                } else if let Some(j) = enclosing_fn(pos) {
                    if j != i {
                        adj[j].push(i);
                    }
                } else {
                    early[i] = early[i].min(pos);
                }
            }
        }
        let mut heap = std::collections::BinaryHeap::new();
        for (i, &e) in early.iter().enumerate() {
            if e < u32::MAX {
                heap.push(std::cmp::Reverse((e, i)));
            }
        }
        while let Some(std::cmp::Reverse((e, u))) = heap.pop() {
            if e != early[u] {
                continue;
            }
            for &v in &adj[u] {
                if e < early[v] {
                    early[v] = e;
                    heap.push(std::cmp::Reverse((e, v)));
                }
            }
        }
        early
    }

    fn hoist_functions(
        &mut self,
        stmts: &'a [Statement<'a>],
        scope: Option<ScopeId>,
        block_span: oxc_span::Span,
    ) -> R<()> {
        let decls: Vec<&'a Function<'a>> = stmts
            .iter()
            .filter_map(|st| match st {
                Statement::FunctionDeclaration(f)
                    if !(self.typescript && (f.declare || f.body.is_none())) =>
                {
                    Some(f.as_ref())
                }
                _ => None,
            })
            .collect();
        if decls.is_empty() {
            return Ok(());
        }
        let early = self.compute_hoist_call_pos(&decls, scope, block_span);
        for (f, min_call_pos) in decls.into_iter().zip(early) {
            self.closure_for_function_at(f, None, min_call_pos)?;
            let id = f.id.as_ref().and_then(|id| id.symbol_id.get());
            match id {
                Some(s) => self.store_symbol(s, BindMode::Init, f.span.start)?,
                None => {
                    self.emit(Op::Pop);
                }
            }
        }
        Ok(())
    }

    fn hoist_functions_at(&mut self, stmts: &'a [Statement<'a>], min_call_pos: u32) -> R<()> {
        for st in stmts {
            if let Statement::FunctionDeclaration(f) = st {
                if self.typescript && (f.declare || f.body.is_none()) {
                    continue;
                }
                self.closure_for_function_at(f, None, min_call_pos)?;
                let id = f.id.as_ref().and_then(|id| id.symbol_id.get());
                match id {
                    Some(s) => self.store_symbol(s, BindMode::Init, f.span.start)?,
                    None => {
                        self.emit(Op::Pop);
                    }
                }
            }
        }
        Ok(())
    }

    /// Returns the known primitive value of `const` binding `s` if a read at `ref_pos` inside
    /// the current function is statically guaranteed to observe `s` initialized (never in TDZ).
    fn const_val_of(&self, s: SymbolId, ref_pos: u32) -> Option<ConstPrim> {
        let s = self.class_inner.get(&s).copied().unwrap_or(s);
        let val = *self.const_vals.get(&s)?;
        let info = self.syms.get(&s)?;
        if !info.is_const || info.switch_scoped {
            return None;
        }
        if info.depth == self.depth() {
            (!self.needs_check(info, ref_pos)).then_some(val)
        } else if info.depth < self.depth() {
            // Any descendant closure at depth > info.depth can run only after the direct child
            // closure at `info.depth + 1` has been created or reached inside `info.depth`.
            (self.fns[info.depth + 1].min_call_pos >= info.decl_end).then_some(val)
        } else {
            None
        }
    }

    /// Evaluates a pure, non-throwing primitive constant expression with exact IEEE-754 semantics.
    fn eval_const_expr(&self, expr: &Expression<'_>) -> Option<ConstPrim> {
        let mut budget = MAX_CONST_FOLD_NODES;
        self.eval_const_expr_rec(expr, 0, &mut budget)
    }

    fn eval_const_expr_rec(
        &self,
        expr: &Expression<'_>,
        depth: u8,
        budget: &mut u16,
    ) -> Option<ConstPrim> {
        if depth >= MAX_CONST_FOLD_DEPTH || *budget == 0 {
            return None;
        }
        *budget -= 1;
        if self.typescript {
            match expr {
                Expression::TSAsExpression(t) => {
                    return self.eval_const_expr_rec(&t.expression, depth + 1, budget);
                }
                Expression::TSSatisfiesExpression(t) => {
                    return self.eval_const_expr_rec(&t.expression, depth + 1, budget);
                }
                Expression::TSNonNullExpression(t) => {
                    return self.eval_const_expr_rec(&t.expression, depth + 1, budget);
                }
                Expression::TSInstantiationExpression(t) => {
                    return self.eval_const_expr_rec(&t.expression, depth + 1, budget);
                }
                _ => {}
            }
        }
        match expr {
            Expression::NumericLiteral(n) => Some(ConstPrim::num(n.value)),
            Expression::BooleanLiteral(b) => Some(ConstPrim::Bool(b.value)),
            Expression::NullLiteral(_) => Some(ConstPrim::Null),
            Expression::ParenthesizedExpression(p) => {
                self.eval_const_expr_rec(&p.expression, depth + 1, budget)
            }
            Expression::Identifier(id) => match self.ident_symbol(id) {
                Some(s) => self.const_val_of(s, id.span.start),
                None if id.name == "undefined" => Some(ConstPrim::Undef),
                None => None,
            },
            Expression::UnaryExpression(u) => {
                let v = self.eval_const_expr_rec(&u.argument, depth + 1, budget)?;
                match (u.operator, v) {
                    (UnaryOperator::UnaryNegation, ConstPrim::Num(x)) => Some(ConstPrim::num(-x)),
                    (UnaryOperator::UnaryPlus, ConstPrim::Num(x)) => Some(ConstPrim::num(x)),
                    (UnaryOperator::BitwiseNot, ConstPrim::Num(x)) => {
                        Some(ConstPrim::num((!crate::value::to_int32(x)) as f64))
                    }
                    (UnaryOperator::LogicalNot, ConstPrim::Num(x)) => {
                        Some(ConstPrim::Bool(x == 0.0 || x.is_nan()))
                    }
                    (UnaryOperator::LogicalNot, ConstPrim::Bool(b)) => Some(ConstPrim::Bool(!b)),
                    (UnaryOperator::LogicalNot, ConstPrim::Null | ConstPrim::Undef) => {
                        Some(ConstPrim::Bool(true))
                    }
                    _ => None,
                }
            }
            Expression::BinaryExpression(b) => {
                let ConstPrim::Num(a) = self.eval_const_expr_rec(&b.left, depth + 1, budget)?
                else {
                    return None;
                };
                let ConstPrim::Num(c) = self.eval_const_expr_rec(&b.right, depth + 1, budget)?
                else {
                    return None;
                };
                match b.operator {
                    BinaryOperator::Addition => Some(ConstPrim::num(a + c)),
                    BinaryOperator::Subtraction => Some(ConstPrim::num(a - c)),
                    BinaryOperator::Multiplication => Some(ConstPrim::num(a * c)),
                    BinaryOperator::Division => Some(ConstPrim::num(a / c)),
                    BinaryOperator::Remainder => Some(ConstPrim::num(crate::vm::js_rem(a, c))),
                    BinaryOperator::BitwiseAnd => {
                        let (x, y) = (crate::value::to_int32(a), crate::value::to_int32(c));
                        Some(ConstPrim::num((x & y) as f64))
                    }
                    BinaryOperator::BitwiseOR => {
                        let (x, y) = (crate::value::to_int32(a), crate::value::to_int32(c));
                        Some(ConstPrim::num((x | y) as f64))
                    }
                    BinaryOperator::BitwiseXOR => {
                        let (x, y) = (crate::value::to_int32(a), crate::value::to_int32(c));
                        Some(ConstPrim::num((x ^ y) as f64))
                    }
                    BinaryOperator::ShiftLeft => {
                        let (x, y) = (crate::value::to_int32(a), crate::value::to_int32(c));
                        Some(ConstPrim::num(x.wrapping_shl(y as u32 & 31) as f64))
                    }
                    BinaryOperator::ShiftRight => {
                        let (x, y) = (crate::value::to_int32(a), crate::value::to_int32(c));
                        Some(ConstPrim::num((x >> (y as u32 & 31)) as f64))
                    }
                    BinaryOperator::ShiftRightZeroFill => {
                        let (x, y) = (crate::value::to_int32(a), crate::value::to_int32(c));
                        Some(ConstPrim::num(((x as u32) >> (y as u32 & 31)) as f64))
                    }
                    BinaryOperator::LessThan => Some(ConstPrim::Bool(a < c)),
                    BinaryOperator::LessEqualThan => Some(ConstPrim::Bool(a <= c)),
                    BinaryOperator::GreaterThan => Some(ConstPrim::Bool(a > c)),
                    BinaryOperator::GreaterEqualThan => Some(ConstPrim::Bool(a >= c)),
                    BinaryOperator::StrictEquality => Some(ConstPrim::Bool(a == c)),
                    BinaryOperator::StrictInequality => Some(ConstPrim::Bool(a != c)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Whether `expr` folds to a number that `push_num` emits as `Op::Int`.
    fn is_int_const(&self, expr: &Expression<'_>) -> bool {
        let Some(ConstPrim::Num(n)) = self.eval_const_expr(expr) else {
            return false;
        };
        n.fract() == 0.0 && n.abs() <= i32::MAX as f64 && !(n == 0.0 && n.is_sign_negative())
    }

    /// Exact constant integer in `1..=255` for fused `arr[idx + off]` element offsets.
    fn u8_pos_const(&self, expr: &Expression<'_>) -> Option<u8> {
        let ConstPrim::Num(v) = self.eval_const_expr(expr)? else {
            return None;
        };
        // Require off >= 1 so off == 0 unambiguously means plain `arr[idx]` with no `+`.
        (v.fract() == 0.0 && v >= 1.0 && v <= u8::MAX as f64).then_some(v as u8)
    }

    fn needs_check(&self, info: &SymInfo, ref_pos: u32) -> bool {
        info.tdz && (info.depth != self.depth() || info.switch_scoped || ref_pos < info.decl_end)
    }

    fn resolve_upval(&mut self, depth: usize, s: SymbolId) -> R<u32> {
        if let Some(i) = self.fns[depth].upval_of.get(&s) {
            return Ok(*i);
        }
        let info = self.syms[&s];
        let cap = if depth - 1 == info.depth {
            match info.store {
                Store::Cell(c) => Capture::Cell(c),
                Store::Local(_) => {
                    return Err(CompileError {
                        kind: DiagnosticKind::ExecutionFailure,
                        message: "internal: captured binding has no cell".into(),
                        offset: Some(self.pos),
                    });
                }
            }
        } else {
            Capture::Upval(self.resolve_upval(depth - 1, s)?)
        };
        let f = &mut self.fns[depth];
        f.captures.push(cap);
        let i = f.captures.len() as u32 - 1;
        f.upval_of.insert(s, i);
        Ok(i)
    }

    fn symbol_info(&self, s: SymbolId) -> R<SymInfo> {
        self.syms.get(&s).copied().ok_or_else(|| CompileError {
            kind: DiagnosticKind::UnsupportedSyntax,
            message: format!(
                "'{}' is used before its scope is entered.",
                self.scoping.symbol_name(s)
            ),
            offset: Some(self.pos),
        })
    }

    fn load_symbol(&mut self, s: SymbolId, ref_pos: u32) -> R<()> {
        let s = self.class_inner.get(&s).copied().unwrap_or(s);
        if let Some(val) = self.const_val_of(s, ref_pos) {
            self.push_const_prim(val);
            return Ok(());
        }
        let info = self.symbol_info(s)?;
        let chk = self.needs_check(&info, ref_pos);
        if info.depth == self.depth() {
            match (info.store, chk) {
                (Store::Local(l), false) => self.emit(Op::GetLocal(l)),
                (Store::Local(l), true) => self.emit(Op::GetLocalChk(l, info.name)),
                (Store::Cell(c), false) => self.emit(Op::GetCell(c)),
                (Store::Cell(c), true) => self.emit(Op::GetCellChk(c, info.name)),
            };
        } else {
            let u = self.resolve_upval(self.depth(), s)?;
            self.emit(if chk {
                Op::GetUpvalChk(u, info.name)
            } else {
                Op::GetUpval(u)
            });
        }
        Ok(())
    }

    /// Pops the top of the stack into the binding.
    fn store_symbol(&mut self, s: SymbolId, mode: BindMode, ref_pos: u32) -> R<()> {
        let s = self.class_inner.get(&s).copied().unwrap_or(s);
        let info = self.symbol_info(s)?;
        if mode == BindMode::Assign {
            if info.is_const || self.readonly.contains(&s) {
                self.emit(Op::Pop);
                self.emit(Op::ThrowConst(info.name));
                return Ok(());
            }
            if self.needs_check(&info, ref_pos) {
                self.load_symbol(s, ref_pos)?;
                self.emit(Op::Pop);
            }
        }
        if info.depth == self.depth() {
            match info.store {
                Store::Local(l) => self.emit(Op::SetLocal(l)),
                Store::Cell(c) => self.emit(Op::SetCell(c)),
            };
        } else {
            let u = self.resolve_upval(self.depth(), s)?;
            self.emit(Op::SetUpval(u));
        }
        Ok(())
    }

    /// The binding a name refers to; `None` for a global.
    fn ident_symbol(&self, id: &IdentifierReference) -> Option<SymbolId> {
        id.reference_id
            .get()
            .and_then(|r| self.scoping.get_reference(r).symbol_id())
            .filter(|s| self.is_bound(*s))
    }

    /// Whether the reference binds a declared name: not a class's name, nor a `var` that only syntax that never runs
    /// declares.
    fn is_bound(&self, s: SymbolId) -> bool {
        !self.unbound.contains(&s)
    }

    fn find_unbound(&mut self, program: &oxc_ast::ast::Program) {
        struct Erased {
            spans: Vec<oxc_span::Span>,
            typescript: bool,
        }
        impl<'a> Visit<'a> for Erased {
            fn visit_with_statement(&mut self, it: &WithStatement<'a>) {
                self.spans.push(it.body.span());
            }
            fn visit_statement(&mut self, it: &Statement<'a>) {
                if self.typescript && is_erased_stmt(it) {
                    self.spans.push(it.span());
                    return;
                }
                walk::walk_statement(self, it);
            }
            fn visit_import_specifier(&mut self, it: &ImportSpecifier<'a>) {
                if self.typescript && it.import_kind.is_type() {
                    self.spans.push(it.span);
                    return;
                }
                walk::walk_import_specifier(self, it);
            }
        }
        let mut erased = Erased {
            spans: Vec::new(),
            typescript: self.typescript,
        };
        erased.visit_program(program);
        if !self.typescript && erased.spans.is_empty() {
            return;
        }
        let inside = |span: oxc_span::Span| {
            erased
                .spans
                .iter()
                .any(|w| w.start <= span.start && span.end <= w.end)
        };
        for sym in self.scoping.symbol_ids() {
            let flags = self.scoping.symbol_flags(sym);
            if self.typescript && !flags.is_value() {
                self.unbound.insert(sym);
                continue;
            }
            if !erased.spans.is_empty()
                && inside(self.scoping.symbol_span(sym))
                && self
                    .scoping
                    .symbol_redeclarations(sym)
                    .iter()
                    .all(|r| inside(r.span))
            {
                self.unbound.insert(sym);
            }
        }
    }

    /// Reads a name, failing (unknown, or in its TDZ) at the name itself, as the reference locates it even when it is
    /// parenthesized or the target of an assignment.
    fn load_ident(&mut self, id: &IdentifierReference) -> R<()> {
        let saved = std::mem::replace(&mut self.pos, id.span.start);
        let r = self.load_ident_here(id);
        self.pos = saved;
        r
    }

    fn load_ident_here(&mut self, id: &IdentifierReference) -> R<()> {
        if let Some(s) = self.ident_symbol(id) {
            return self.load_symbol(s, id.span.start);
        }
        match id.name.as_str() {
            "undefined" => {
                self.emit(Op::Undef);
            }
            "arguments" if self.f().args_store.is_some() => match self.f().args_store {
                Some(Store::Cell(c)) => {
                    self.emit(Op::GetCell(c));
                }
                _ => {
                    let l = match self.f().args_store {
                        Some(Store::Local(l)) => l,
                        _ => 0,
                    };
                    self.emit(Op::GetLocal(l));
                }
            },
            "arguments" if self.f().is_arrow && self.args_depth().is_some() => {
                let u = self.resolve_args_upval(self.depth())?;
                self.emit(Op::GetUpval(u));
            }
            name => {
                let g = self.global_slot(name);
                self.emit(Op::GetGlobal(g));
            }
        }
        Ok(())
    }

    /// The depth of the function whose `arguments` an arrow at the current depth reads.
    fn args_depth(&self) -> Option<usize> {
        let d = self.fns.iter().rposition(|f| !f.is_arrow)?;
        self.fns[d].args_store.map(|_| d)
    }

    fn resolve_args_upval(&mut self, depth: usize) -> R<u32> {
        if let Some(u) = self.fns[depth].args_upval {
            return Ok(u);
        }
        let parent = depth - 1;
        let cap = if self.fns[parent].is_arrow {
            Capture::Upval(self.resolve_args_upval(parent)?)
        } else {
            match self.fns[parent].args_store {
                Some(Store::Cell(c)) => Capture::Cell(c),
                _ => {
                    return Err(CompileError {
                        kind: DiagnosticKind::ExecutionFailure,
                        message: "internal: captured arguments have no cell".into(),
                        offset: Some(self.pos),
                    });
                }
            }
        };
        let f = &mut self.fns[depth];
        f.captures.push(cap);
        let i = f.captures.len() as u32 - 1;
        f.args_upval = Some(i);
        Ok(i)
    }

    /// Pops the top of the stack into a name, failing at the name itself (see `load_ident`).
    fn store_ident(&mut self, id: &IdentifierReference) -> R<()> {
        let saved = std::mem::replace(&mut self.pos, id.span.start);
        let r = self.store_ident_here(id);
        self.pos = saved;
        r
    }

    fn store_ident_here(&mut self, id: &IdentifierReference) -> R<()> {
        match self.ident_symbol(id) {
            Some(s) => self.store_symbol(s, BindMode::Assign, id.span.start),
            // `arguments` is a mutable binding of its function.
            None if id.name == "arguments"
                && (self.f().args_store.is_some()
                    || (self.f().is_arrow && self.args_depth().is_some())) =>
            {
                match self.f().args_store {
                    Some(Store::Cell(c)) => self.emit(Op::SetCell(c)),
                    Some(Store::Local(l)) => self.emit(Op::SetLocal(l)),
                    None => {
                        let u = self.resolve_args_upval(self.depth())?;
                        self.emit(Op::SetUpval(u))
                    }
                };
                Ok(())
            }
            None => {
                let a = self.atom(id.name.as_str());
                self.emit(Op::Pop);
                if !is_builtin_global(id.name.as_str()) {
                    let g = self.global_slot(id.name.as_str());
                    self.emit(Op::GetGlobal(g));
                    self.emit(Op::Pop);
                }
                self.emit(Op::ThrowConst(a));
                Ok(())
            }
        }
    }

    /// A plain, mutable, initialized-for-sure local of the current function, for fused write instructions.
    fn plain_local(&self, id: &IdentifierReference) -> Option<u32> {
        let s = self.ident_symbol(id)?;
        let s = self.class_inner.get(&s).copied().unwrap_or(s);
        let info = self.syms.get(&s)?;
        if info.depth != self.depth()
            || info.is_const
            || self.readonly.contains(&s)
            || self.needs_check(info, id.span.start)
        {
            return None;
        }
        match info.store {
            Store::Local(l) => Some(l),
            Store::Cell(_) => None,
        }
    }

    /// A plain, initialized-for-sure local of the current function (including `const`), for fused reads.
    fn plain_local_read(&self, id: &IdentifierReference) -> Option<u32> {
        let s = self.ident_symbol(id)?;
        let s = self.class_inner.get(&s).copied().unwrap_or(s);
        let info = self.syms.get(&s)?;
        if info.depth != self.depth() || self.needs_check(info, id.span.start) {
            return None;
        }
        match info.store {
            Store::Local(l) => Some(l),
            Store::Cell(_) => None,
        }
    }

    /// A plain local of the current function (`< 256`) being initialized by a declaration (`var`/`let`/`const`).
    fn plain_local_init(&self, p: &BindingPattern) -> Option<u8> {
        let BindingPattern::BindingIdentifier(id) = p else {
            return None;
        };
        let s = id.symbol_id.get()?;
        let s = self.class_inner.get(&s).copied().unwrap_or(s);
        let info = self.syms.get(&s)?;
        if info.depth != self.depth() {
            return None;
        }
        match info.store {
            Store::Local(l) => u8::try_from(l).ok(),
            Store::Cell(_) => None,
        }
    }

    /// A plain, initialized-for-sure local of the current function (`< 256`) for reading (including `const`).
    fn plain_local_read_u8(&self, e: &Expression) -> Option<u8> {
        let Expression::Identifier(id) = e.without_parentheses() else {
            return None;
        };
        u8::try_from(self.plain_local_read(id)?).ok()
    }

    /// A plain, writable, initialized-for-sure local of the current function (`< 256`).
    fn plain_local_write(&self, id: &IdentifierReference) -> Option<u8> {
        let s = self.ident_symbol(id)?;
        let s = self.class_inner.get(&s).copied().unwrap_or(s);
        let info = self.syms.get(&s)?;
        if info.depth != self.depth()
            || info.is_const
            || self.readonly.contains(&s)
            || self.needs_check(info, id.span.start)
        {
            return None;
        }
        match info.store {
            Store::Local(l) => u8::try_from(l).ok(),
            Store::Cell(_) => None,
        }
    }

    /// Emits a register-destination superinstruction (`Op::LocalStore`) writing directly into plain
    /// local `dst` for 3-register binary `+`/`-`/`*`/`/` or `arr[idx]` / `arr[idx + off]`.
    fn try_emit_local_store(&mut self, dst: u8, rhs: &'a Expression<'a>) -> bool {
        let rhs = rhs.without_parentheses();
        match rhs {
            Expression::BinaryExpression(b) => {
                let Some(a) = self.plain_local_read_u8(&b.left) else {
                    return false;
                };
                let Some(c) = self.plain_local_read_u8(&b.right) else {
                    return false;
                };
                let kind = match b.operator {
                    BinaryOperator::Addition => crate::bytecode::LOCAL_OP_ADD,
                    BinaryOperator::Subtraction => crate::bytecode::LOCAL_OP_SUB,
                    BinaryOperator::Multiplication => crate::bytecode::LOCAL_OP_MUL,
                    BinaryOperator::Division => crate::bytecode::LOCAL_OP_DIV,
                    _ => return false,
                };
                let dst_a = (dst as u32) | ((a as u32) << 16);
                self.emit_at(b.span.start, Op::LocalStore(kind, dst_a, c as u32));
                true
            }
            Expression::ComputedMemberExpression(m) if !m.optional => {
                let Some(arr) = self.plain_local_read_u8(&m.object) else {
                    return false;
                };
                let key = m.expression.without_parentheses();
                let (idx, off) = if let Some(idx) = self.plain_local_read_u8(key) {
                    (idx, 0u8)
                } else if let Expression::BinaryExpression(b) = key
                    && b.operator == BinaryOperator::Addition
                    && let Some(idx) = self.plain_local_read_u8(&b.left)
                    && let Some(off) = self.u8_pos_const(&b.right)
                {
                    (idx, off)
                } else {
                    return false;
                };
                let saved = std::mem::replace(&mut self.pos, m.span.start);
                let dst_arr = (dst as u32) | ((arr as u32) << 16);
                let idx_off = (idx as u32) | ((off as u32) << 16);
                self.emit_member(
                    Op::LocalStore(crate::bytecode::LOCAL_OP_GET_ELEM, dst_arr, idx_off),
                    &m.object,
                    Some(&m.expression),
                );
                self.pos = saved;
                true
            }
            _ => false,
        }
    }

    /// A plain, initialized-for-sure local (including `const`) of the current function,
    /// for fused local-operand arithmetic instructions. Returns the original `oxc_semantic`
    /// `SymbolId` (valid for `scoping.get_resolved_reference_ids`) and slot index.
    fn plain_local_expr(&self, expr: &Expression<'a>) -> Option<(SymbolId, u32)> {
        let Expression::Identifier(id) = expr.without_parentheses() else {
            return None;
        };
        let orig = self.ident_symbol(id)?;
        let slot = self.plain_local_read(id)?;
        Some((orig, slot))
    }

    /// Whether `expr` contains any write reference to `target` (assignment, update, or
    /// destructuring target). Because `target` is a non-captured `Store::Local` of the current
    /// function, nested functions and calls/getters/`valueOf` cannot mutate it; scanning
    /// `scoping`'s precomputed references is O(1)-stack and avoids walking `expr`.
    fn expr_writes_symbol(&self, expr: &Expression<'a>, target: SymbolId) -> bool {
        let rhs = expr.span();
        self.scoping
            .get_resolved_reference_ids(target)
            .iter()
            .any(|rid| {
                let reference = self.scoping.get_reference(*rid);
                if !reference.is_write() {
                    return false;
                }
                let span = self.nodes.kind(reference.node_id()).span();
                span.start >= rhs.start && span.end <= rhs.end
            })
    }

    /// Emits a `LocalStore` local-immediate arithmetic op writing directly into `dst`, when `rhs` is a binary
    /// `+ / - / * / /` between a plain readable local (< 256) and an exact `i32` constant (excluding `-0.0`).
    fn try_emit_local_imm_to(&mut self, dst: u8, rhs: &'a Expression<'a>) -> bool {
        let Expression::BinaryExpression(b) = rhs.without_parentheses() else {
            return false;
        };
        let lhs = b.left.without_parentheses();
        let rhs = b.right.without_parentheses();
        let (kind, src, k) = match b.operator {
            BinaryOperator::Addition => {
                let Expression::Identifier(id) = lhs else {
                    return false;
                };
                let (Some(src), Some(k)) = (
                    self.plain_local_read(id).and_then(|l| u8::try_from(l).ok()),
                    self.i32_const(rhs),
                ) else {
                    return false;
                };
                (crate::bytecode::LOCAL_OP_ADD_I, src, k)
            }
            BinaryOperator::Subtraction => {
                if let (Expression::Identifier(id), Some(k)) = (lhs, self.i32_const(rhs)) {
                    let Some(src) = self.plain_local_read(id).and_then(|l| u8::try_from(l).ok())
                    else {
                        return false;
                    };
                    (crate::bytecode::LOCAL_OP_SUB_I, src, k)
                } else if let (Some(k), Expression::Identifier(id)) = (self.i32_const(lhs), rhs) {
                    let Some(src) = self.plain_local_read(id).and_then(|l| u8::try_from(l).ok())
                    else {
                        return false;
                    };
                    (crate::bytecode::LOCAL_OP_SUB_IMM, src, k)
                } else {
                    return false;
                }
            }
            BinaryOperator::Multiplication => {
                if let (Expression::Identifier(id), Some(k)) = (lhs, self.i32_const(rhs)) {
                    let Some(src) = self.plain_local_read(id).and_then(|l| u8::try_from(l).ok())
                    else {
                        return false;
                    };
                    (crate::bytecode::LOCAL_OP_MUL_I, src, k)
                } else if let (Some(k), Expression::Identifier(id)) = (self.i32_const(lhs), rhs) {
                    let Some(src) = self.plain_local_read(id).and_then(|l| u8::try_from(l).ok())
                    else {
                        return false;
                    };
                    (crate::bytecode::LOCAL_OP_MUL_I, src, k)
                } else {
                    return false;
                }
            }
            BinaryOperator::Division => {
                let Expression::Identifier(id) = lhs else {
                    return false;
                };
                let (Some(src), Some(k)) = (
                    self.plain_local_read(id).and_then(|l| u8::try_from(l).ok()),
                    self.i32_const(rhs),
                ) else {
                    return false;
                };
                (crate::bytecode::LOCAL_OP_DIV_I, src, k)
            }
            _ => return false,
        };
        let dst_src = (dst as u32) | ((src as u32) << 16);
        self.emit_at(b.span.start, Op::LocalStore(kind, dst_src, k as u32));
        true
    }

    fn is_numeric_literal(e: &Expression) -> bool {
        match e.without_parentheses() {
            Expression::NumericLiteral(_) => true,
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::UnaryNegation => {
                matches!(
                    u.argument.without_parentheses(),
                    Expression::NumericLiteral(_)
                )
            }
            _ => false,
        }
    }

    fn is_num_one(e: &Expression) -> bool {
        matches!(e.without_parentheses(), Expression::NumericLiteral(n) if n.value == 1.0)
    }

    /// Plain mutable local incremented by `1` in `for (...; i < lim; u)`: `i++`/`++i`, or
    /// `i += 1` / `i = i + 1` / `i = 1 + i` when `f.init` sets `i` to a numeric literal and
    /// `i` has no other write or redeclaration inside the remainder of the loop (so `i` stays
    /// a JS `Number` and `+ 1` is identical to `++`).
    fn for_loop_inc_local(&self, f: &ForStatement<'a>, u: &Expression<'a>) -> Option<u32> {
        match u.without_parentheses() {
            Expression::UpdateExpression(upd) if upd.operator == UpdateOperator::Increment => {
                let SimpleAssignmentTarget::AssignmentTargetIdentifier(upd_id) = &upd.argument
                else {
                    return None;
                };
                self.plain_local(upd_id)
            }
            Expression::AssignmentExpression(a) => {
                let AssignmentTarget::AssignmentTargetIdentifier(upd_id) = &a.left else {
                    return None;
                };
                let idx_u32 = self.plain_local(upd_id)?;
                let idx_sym = self.ident_symbol(upd_id)?;
                let upd_ref = upd_id.reference_id.get()?;
                match a.operator {
                    AssignmentOperator::Addition if Self::is_num_one(&a.right) => {}
                    AssignmentOperator::Assign => {
                        let Expression::BinaryExpression(bin) = a.right.without_parentheses()
                        else {
                            return None;
                        };
                        let is_idx = |e: &Expression| {
                            matches!(
                                e.without_parentheses(),
                                Expression::Identifier(id) if self.ident_symbol(id) == Some(idx_sym)
                            )
                        };
                        if bin.operator != BinaryOperator::Addition
                            || !((is_idx(&bin.left) && Self::is_num_one(&bin.right))
                                || (Self::is_num_one(&bin.left) && is_idx(&bin.right)))
                        {
                            return None;
                        }
                    }
                    _ => return None,
                }
                let init_end = match f.init.as_ref()? {
                    ForStatementInit::VariableDeclaration(d)
                        if matches!(
                            d.kind,
                            VariableDeclarationKind::Let | VariableDeclarationKind::Var
                        ) =>
                    {
                        let decl = d.declarations.iter().rev().find(|decl| {
                            matches!(
                                &decl.id,
                                BindingPattern::BindingIdentifier(bid)
                                    if bid.symbol_id.get() == Some(idx_sym)
                            )
                        })?;
                        decl.init.as_ref().filter(|e| Self::is_numeric_literal(e))?;
                        decl.span.end
                    }
                    other => {
                        let Expression::AssignmentExpression(init_a) =
                            other.as_expression()?.without_parentheses()
                        else {
                            return None;
                        };
                        let AssignmentTarget::AssignmentTargetIdentifier(init_id) = &init_a.left
                        else {
                            return None;
                        };
                        if init_a.operator != AssignmentOperator::Assign
                            || self.ident_symbol(init_id) != Some(idx_sym)
                            || !Self::is_numeric_literal(&init_a.right)
                        {
                            return None;
                        }
                        init_a.span.end
                    }
                };
                let loop_end = f.span.end;
                let in_tail = |span: oxc_span::Span| span.start >= init_end && span.end <= loop_end;
                if in_tail(self.scoping.symbol_span(idx_sym))
                    || self
                        .scoping
                        .symbol_redeclarations(idx_sym)
                        .iter()
                        .any(|r| in_tail(r.span))
                {
                    return None;
                }
                let has_other_write =
                    self.scoping
                        .get_resolved_reference_ids(idx_sym)
                        .iter()
                        .any(|rid| {
                            *rid != upd_ref && {
                                let r = self.scoping.get_reference(*rid);
                                r.is_write() && in_tail(self.nodes.kind(r.node_id()).span())
                            }
                        });
                (!has_other_write).then_some(idx_u32)
            }
            _ => None,
        }
    }

    /// Exact constant integer fitting in `i32` (excluding `-0.0`), for `AddLocalI`/`SubLocalI`/`LocalStore`.
    fn i32_const(&self, e: &Expression) -> Option<i32> {
        let ConstPrim::Num(v) = self.eval_const_expr(e)? else {
            return None;
        };
        if v.fract() == 0.0
            && v >= i32::MIN as f64
            && v <= i32::MAX as f64
            && !(v == 0.0 && v.is_sign_negative())
        {
            Some(v as i32)
        } else {
            None
        }
    }

    /// Recognizes `local_arr[local_idx]` (`off = 0`) or `local_arr[local_idx + off]` (`off` in `1..=255`).
    fn local_elem_target(&self, object: &Expression, key: &Expression) -> Option<(u8, u32, u32)> {
        let Expression::Identifier(arr_id) = object.without_parentheses() else {
            return None;
        };
        let arr_l = self.plain_local_read(arr_id)?;
        match key.without_parentheses() {
            Expression::Identifier(idx_id) => {
                let idx_l = self.plain_local_read(idx_id)?;
                Some((0, arr_l, idx_l))
            }
            Expression::BinaryExpression(bin) if bin.operator == BinaryOperator::Addition => {
                let Expression::Identifier(idx_id) = bin.left.without_parentheses() else {
                    return None;
                };
                let off = self.u8_pos_const(&bin.right)?;
                let idx_l = self.plain_local_read(idx_id)?;
                Some((off, arr_l, idx_l))
            }
            _ => None,
        }
    }

    /// Whether `e` is mathematically guaranteed never to invoke user code (`valueOf`/`toString`/getters)
    /// and never to throw, so evaluating `e` before reading `arr`/`idx` in `SetElemLocalOff` is
    /// completely unobservable.
    fn is_pure_set_elem_rhs(&self, e: &Expression) -> bool {
        if self.eval_const_expr(e).is_some() {
            return true;
        }
        match e.without_parentheses() {
            Expression::NumericLiteral(_)
            | Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::StringLiteral(_)
            | Expression::BigIntLiteral(_) => true,
            Expression::Identifier(id) => {
                self.plain_local_read(id).is_some()
                    || (self.ident_symbol(id).is_none() && id.name == "undefined")
            }
            Expression::UnaryExpression(u) => {
                matches!(
                    u.operator,
                    UnaryOperator::LogicalNot | UnaryOperator::Typeof | UnaryOperator::Void
                ) && self.is_pure_set_elem_rhs(&u.argument)
            }
            Expression::BinaryExpression(b) => {
                matches!(
                    b.operator,
                    BinaryOperator::StrictEquality | BinaryOperator::StrictInequality
                ) && self.is_pure_set_elem_rhs(&b.left)
                    && self.is_pure_set_elem_rhs(&b.right)
            }
            Expression::LogicalExpression(l) => {
                self.is_pure_set_elem_rhs(&l.left) && self.is_pure_set_elem_rhs(&l.right)
            }
            Expression::ConditionalExpression(c) => {
                self.is_pure_set_elem_rhs(&c.test)
                    && self.is_pure_set_elem_rhs(&c.consequent)
                    && self.is_pure_set_elem_rhs(&c.alternate)
            }
            _ => false,
        }
    }

    /// Two plain, initialized-for-sure local reads multiplied together (`a * b`).
    fn plain_local_mul(&self, e: &Expression) -> Option<(u8, u8)> {
        let Expression::BinaryExpression(b) = e.without_parentheses() else {
            return None;
        };
        if b.operator != BinaryOperator::Multiplication {
            return None;
        }
        Some((
            self.plain_local_read_u8(&b.left)?,
            self.plain_local_read_u8(&b.right)?,
        ))
    }

    /// Emits a fused 3- or 4-local linear-algebra op when `b` matches a plain-local multiply-add,
    /// multiply-sub, or 2-term dot-product pattern, recording inner-multiply source positions in
    /// `sites` so runtime errors report the exact same column as unfused bytecode.
    fn try_emit_linear_op(&mut self, b: &BinaryExpression<'a>) -> bool {
        let pos = self.pos;
        let (op, site0, site1) = match b.operator {
            BinaryOperator::Addition => {
                if let (Some((a, bl)), Some((c, d))) = (
                    self.plain_local_mul(&b.left),
                    self.plain_local_mul(&b.right),
                ) {
                    (
                        Op::Dot2Locals(
                            (a as u32) | ((bl as u32) << 16),
                            (c as u32) | ((d as u32) << 16),
                        ),
                        b.left.without_parentheses().span().start,
                        b.right.without_parentheses().span().start,
                    )
                } else if let (Some(a), Some((bl, c))) = (
                    self.plain_local_read_u8(&b.left),
                    self.plain_local_mul(&b.right),
                ) {
                    (
                        Op::AddMulLocals(a, bl as u32, c as u32),
                        b.right.without_parentheses().span().start,
                        pos,
                    )
                } else if let (Some((a, bl)), Some(c)) = (
                    self.plain_local_mul(&b.left),
                    self.plain_local_read_u8(&b.right),
                ) {
                    (
                        Op::MulAddLocals(a, bl as u32, c as u32),
                        b.left.without_parentheses().span().start,
                        pos,
                    )
                } else {
                    return false;
                }
            }
            BinaryOperator::Subtraction => {
                if let (Some(a), Some((bl, c))) = (
                    self.plain_local_read_u8(&b.left),
                    self.plain_local_mul(&b.right),
                ) {
                    (
                        Op::SubMulLocals(a, bl as u32, c as u32),
                        b.right.without_parentheses().span().start,
                        pos,
                    )
                } else if let (Some((a, bl)), Some(c)) = (
                    self.plain_local_mul(&b.left),
                    self.plain_local_read_u8(&b.right),
                ) {
                    (
                        Op::MulSubLocals(a, bl as u32, c as u32),
                        b.left.without_parentheses().span().start,
                        pos,
                    )
                } else {
                    return false;
                }
            }
            _ => return false,
        };
        let at = self.emit(op);
        if site0 != pos || site1 != pos {
            self.f().sites.push((at as u32, [site0, site1]));
        }
        true
    }

    // ---------- functions ----------

    fn compile_program(&mut self, program: &'a oxc_ast::ast::Program<'a>) -> R<()> {
        self.fns.push(FnState::new(false));
        self.f().is_async = !self.sync_module;
        let name = self.atom("");
        let syms = match program.scope_id.get() {
            Some(scope) => self.declare_scope(scope),
            None => Vec::new(),
        };
        self.init_scope(&syms);
        self.imports(&program.body)?;
        self.scan_const_decls(&program.body);
        self.hoist_functions(&program.body, program.scope_id.get(), program.span)?;
        let last_runtime = if self.typescript {
            program.body.iter().rposition(|st| !is_erased_stmt(st))
        } else {
            program.body.len().checked_sub(1)
        };
        if last_runtime.is_none()
            && let Some(d) = program.directives.last()
        {
            let text = js_str(&d.expression.value);
            self.push_str(&text);
            self.emit(Op::Return);
        }
        for (i, st) in program.body.iter().enumerate() {
            if Some(i) == last_runtime
                && let Statement::ExpressionStatement(e) = st
            {
                self.pos = e.span.start;
                self.expr(&e.expression)?;
                self.emit(Op::Return);
                break;
            }
            self.stmt(st)?;
        }
        self.emit(Op::Undef);
        self.emit(Op::Return);
        let mut f = self.fns.pop().expect("program state");
        let ic_len = assign_ic_slots(&mut f.code);
        self.protos.insert(
            0,
            FuncProto {
                ic: crate::bytecode::Ic::default(),
                code: std::sync::Arc::from(f.code),
                meta: std::sync::Arc::new(ProtoMeta {
                    pos: PosTable::from_dense(f.pos),
                    captures: Box::new([]),
                    callees: f.callees.into_boxed_slice(),
                    sites: f.sites.into_boxed_slice(),
                    text: None,
                    ic_len,
                    length: 0,
                    is_module_entry: self.sync_module,
                    implicit: false,
                }),
                name,
                nparams: 0,
                nlocals: f.nlocals,
                source_tag: crate::bytecode::PROGRAM_SOURCE_TAG,
                is_async: !self.sync_module,
                is_generator: false,
                is_arrow: false,
                is_program: !self.sync_module,
                class: 0,
                home: false,
                needs_extra: false,
            },
        );
        // Closure instructions index `protos` assuming the program is not in the list; shift them.
        let shift_closures = |code: &mut [Op]| {
            for op in code.iter_mut() {
                if let Op::Closure(i) = op {
                    *i += 1;
                }
            }
        };
        for p in self.protos.iter_mut() {
            if let Some(code) = std::sync::Arc::get_mut(&mut p.code) {
                shift_closures(code);
            } else {
                let mut owned = p.code.to_vec();
                shift_closures(&mut owned);
                p.code = std::sync::Arc::from(owned);
            }
        }
        Ok(())
    }

    fn closure_for_function(&mut self, f: &'a Function<'a>, name: Option<&str>) -> R<()> {
        self.closure_for_function_at(f, name, f.span.start)
    }

    fn closure_for_function_at(
        &mut self,
        f: &'a Function<'a>,
        name: Option<&str>,
        min_call_pos: u32,
    ) -> R<()> {
        let Some(body) = &f.body else {
            return Err(unsupported("Function declarations without a body", f.span));
        };
        let own_name =
            f.id.as_ref()
                .map(|id| id.name.as_str())
                .or(name)
                .unwrap_or("");
        let self_sym = match f.r#type {
            FunctionType::FunctionExpression => f.id.as_ref().and_then(|id| id.symbol_id.get()),
            _ => None,
        };
        let idx = self.compile_function(FnSpec {
            name: own_name,
            params: Some(&f.params),
            class: 0,
            fields: false,
            method: false,
            body: FnBody::Block(body),
            scope: f.scope_id.get(),
            is_async: f.r#async,
            is_generator: f.generator,
            is_arrow: false,
            self_sym,
            text: Some([f.span.start, f.span.end]),
            min_call_pos,
        })?;
        self.emit(Op::Closure(idx));
        Ok(())
    }

    fn closure_for_arrow(
        &mut self,
        f: &'a ArrowFunctionExpression<'a>,
        name: Option<&str>,
    ) -> R<()> {
        let body = match &f.body {
            ArrowFunctionBody::FunctionBody(b) => FnBody::Block(b),
            other => match other.as_expression() {
                Some(e) => FnBody::Expr(e),
                None => return Err(unsupported("This arrow function body", f.span)),
            },
        };
        let idx = self.compile_function(FnSpec {
            name: name.unwrap_or(""),
            params: Some(&f.params),
            class: 0,
            fields: false,
            method: false,
            body,
            scope: f.scope_id.get(),
            is_async: f.r#async,
            is_generator: false,
            is_arrow: true,
            self_sym: None,
            text: Some([f.span.start, f.span.end]),
            min_call_pos: f.span.start,
        })?;
        self.emit(Op::Closure(idx));
        Ok(())
    }

    fn compile_function(&mut self, spec: FnSpec<'a, '_>) -> R<u32> {
        let saved_pos = self.pos;
        let saved_chains = std::mem::take(&mut self.chains);
        let implicit = matches!(spec.body, FnBody::DefaultCtor(_));
        self.fns.push(FnState::new(spec.is_arrow));
        self.f().is_async = spec.is_async;
        self.f().is_generator = spec.is_generator;
        self.f().class = spec.class;
        self.f().fields = spec.fields;
        self.f().method = spec.method;
        self.f().min_call_pos = spec.min_call_pos;
        let no_items: &[FormalParameter<'a>] = &[];
        let (items, rest) = match spec.params {
            Some(p) => (&p.items[..], p.rest.as_deref()),
            None => (no_items, None),
        };
        let nparams = items.len() as u32;
        self.f().nlocals = nparams;
        let length = items.iter().take_while(|p| p.initializer.is_none()).count() as u32;
        if rest.is_some() {
            self.f().needs_extra = true;
        }
        // A derived constructor gets its new target as `this`; its own `this` is unbound until `super()`.
        if spec.class == CLASS_DERIVED {
            let nt = self.new_local();
            self.emit(Op::This);
            self.emit(Op::SetLocal(nt));
            let c = self.new_cell();
            self.emit(Op::NewCell(c));
            self.emit(Op::Uninit);
            self.emit(Op::SetCell(c));
            self.f().new_target = nt;
            self.f().this_store = Some(Store::Cell(c));
        }
        // Simple parameters bind straight to their argument slot. With parameter expressions, every parameter is
        // bound in order instead, so one read before its turn is in its TDZ.
        let simple = rest.is_none()
            && items.iter().all(|p| {
                p.initializer.is_none() && matches!(p.pattern, BindingPattern::BindingIdentifier(_))
            });
        for (i, p) in items.iter().enumerate() {
            if let BindingPattern::BindingIdentifier(id) = &p.pattern
                && let Some(s) = id.symbol_id.get()
            {
                if simple {
                    self.declare_symbol(s, Some(i as u32), false);
                } else {
                    self.param_tdz.insert(s);
                }
            }
        }
        let syms = match spec.scope {
            Some(scope) => self.declare_scope(scope),
            None => Vec::new(),
        };
        self.init_scope(&syms);
        if !spec.is_arrow
            && let Some(captured) = spec.scope.and_then(|s| self.args_owner.get(&s).copied())
        {
            self.f().needs_extra = true;
            self.emit(Op::Arguments);
            let store = if captured {
                let c = self.new_cell();
                self.emit(Op::NewCell(c));
                self.emit(Op::SetCell(c));
                Store::Cell(c)
            } else {
                let l = self.new_local();
                self.emit(Op::SetLocal(l));
                Store::Local(l)
            };
            self.f().args_store = Some(store);
        }
        // A named function expression's own name is bound outside its parameters, so their defaults see it too.
        if let Some(s) = spec.self_sym
            && self.syms.get(&s).is_some_and(|i| i.depth == self.depth())
        {
            self.readonly.insert(s);
            self.emit(Op::Callee);
            self.store_symbol(s, BindMode::Init, 0)?;
        }
        for (i, p) in items.iter().enumerate() {
            if simple
                && let BindingPattern::BindingIdentifier(id) = &p.pattern
                && let Some(s) = id.symbol_id.get()
            {
                if let Some(Store::Cell(c)) = self.syms.get(&s).map(|i| i.store) {
                    self.emit(Op::GetLocal(i as u32));
                    self.emit(Op::SetCell(c));
                }
                continue;
            }
            self.pos = p.span.start;
            self.emit(Op::GetLocal(i as u32));
            if let Some(init) = &p.initializer {
                let j = self.emit(Op::JumpIfNotUndef(0));
                self.emit(Op::Pop);
                let hint = pattern_name(&p.pattern);
                self.expr_named(init, hint)?;
                self.patch(j);
            }
            self.bind_pattern(&p.pattern, BindMode::Init)?;
        }
        if let Some(rest) = rest {
            self.emit(Op::Rest(nparams));
            self.bind_pattern(&rest.rest.argument, BindMode::Init)?;
        }
        if spec.is_generator {
            self.emit(Op::GeneratorStart);
        }
        // A base class's instance fields are defined as its constructor starts.
        if spec.class == CLASS_BASE && spec.fields {
            self.emit(Op::This);
            self.emit(Op::InitFields);
            self.emit(Op::Pop);
        }
        match spec.body {
            FnBody::Block(b) => {
                self.scan_const_decls(&b.statements);
                self.hoist_functions(&b.statements, spec.scope, b.span)?;
                for st in &b.statements {
                    self.stmt(st)?;
                }
                if spec.class != 0 {
                    self.pos = b.span.start;
                }
                self.emit(Op::Undef);
                self.ctor_result();
                self.emit(Op::Return);
            }
            FnBody::Expr(e) => {
                self.expr(e)?;
                self.emit(Op::Return);
            }
            FnBody::DefaultCtor(at) => {
                self.pos = at;
                if spec.class == CLASS_DERIVED {
                    self.f().needs_extra = true;
                    self.emit(Op::Rest(0));
                    self.super_call_with(None, at)?;
                    self.emit(Op::Pop);
                }
                self.emit(Op::Undef);
                self.ctor_result();
                self.emit(Op::Return);
            }
            FnBody::Fields(fields, at) => {
                self.pos = at;
                self.emit(Op::This);
                for p in fields {
                    self.class_field(p)?;
                }
                self.pos = at;
                self.emit(Op::Pop);
                self.emit(Op::Undef);
                self.emit(Op::Return);
            }
        }
        let mut f = self.fns.pop().expect("function state");
        self.last_home = f.home;
        self.chains = saved_chains;
        self.pos = saved_pos;
        let name = self.atom(spec.name);
        let ic_len = assign_ic_slots(&mut f.code);
        self.protos.push(FuncProto {
            ic: crate::bytecode::Ic::default(),
            code: std::sync::Arc::from(f.code),
            meta: std::sync::Arc::new(ProtoMeta {
                pos: PosTable::from_dense(f.pos),
                captures: f.captures.into_boxed_slice(),
                callees: f.callees.into_boxed_slice(),
                sites: f.sites.into_boxed_slice(),
                // A prelude built-in's offsets are in its own source, not the program's.
                text: spec.text.filter(|_| !self.internal),
                ic_len,
                length,
                is_module_entry: false,
                implicit,
            }),
            name,
            nparams,
            nlocals: f.nlocals,
            source_tag: crate::bytecode::PROGRAM_SOURCE_TAG,
            is_async: spec.is_async,
            is_generator: spec.is_generator,
            is_arrow: spec.is_arrow,
            is_program: false,
            class: spec.class,
            home: spec.is_arrow && f.home,
            needs_extra: f.needs_extra,
        });
        Ok(self.protos.len() as u32 - 1)
    }

    // ---------- statements ----------

    fn stmts(&mut self, stmts: &'a [Statement<'a>]) -> R<()> {
        for s in stmts {
            self.stmt(s)?;
        }
        Ok(())
    }

    fn block(&mut self, b: &'a BlockStatement<'a>) -> R<()> {
        let syms = match b.scope_id.get() {
            Some(scope) => self.declare_scope(scope),
            None => Vec::new(),
        };
        self.init_scope(&syms);
        self.scan_const_decls(&b.body);
        self.hoist_functions(&b.body, b.scope_id.get(), b.span)?;
        self.stmts(&b.body)
    }

    fn stmt(&mut self, st: &'a Statement<'a>) -> R<()> {
        if self.typescript && is_erased_stmt(st) {
            return Ok(());
        }
        self.pos = st.span().start;
        match st {
            Statement::BlockStatement(b) => self.block(b),
            Statement::EmptyStatement(_) => Ok(()),
            Statement::DebuggerStatement(d) => self.throw_syntax("DebuggerStatement", d.span),
            Statement::ExpressionStatement(e) => self.expr_stmt(&e.expression),
            Statement::VariableDeclaration(d) => self.var_decl(d),
            Statement::FunctionDeclaration(_) => Ok(()),
            Statement::IfStatement(s) => {
                self.expr(&s.test)?;
                let j = self.emit(Op::JumpIfFalse(0));
                self.stmt(&s.consequent)?;
                match &s.alternate {
                    Some(alt) => {
                        let end = self.emit(Op::Jump(0));
                        self.patch(j);
                        self.stmt(alt)?;
                        self.patch(end);
                    }
                    None => self.patch(j),
                }
                Ok(())
            }
            Statement::ReturnStatement(r) => {
                match &r.argument {
                    Some(a) => {
                        self.expr(a)?;
                        if self.f().is_async && self.f().is_generator {
                            self.emit(Op::Await);
                        }
                    }
                    None => {
                        self.emit(Op::Undef);
                    }
                }
                self.emit_return()
            }
            Statement::ThrowStatement(t) => {
                self.expr(&t.argument)?;
                self.emit(Op::Throw);
                Ok(())
            }
            Statement::WhileStatement(w) => self.while_loop(w, Vec::new()),
            Statement::DoWhileStatement(w) => self.do_while(w, Vec::new()),
            Statement::ForStatement(f) => self.for_loop(f, Vec::new()),
            Statement::ForOfStatement(f) => self.for_of(f, Vec::new()),
            Statement::ForInStatement(f) => self.for_in(f, Vec::new()),
            Statement::BreakStatement(b) => {
                self.jump_out(true, b.label.as_ref().map(|l| l.name.as_str()))
            }
            Statement::ContinueStatement(c) => {
                self.jump_out(false, c.label.as_ref().map(|l| l.name.as_str()))
            }
            Statement::LabeledStatement(l) => self.labeled(l),
            Statement::SwitchStatement(s) => self.switch(s, Vec::new()),
            Statement::TryStatement(t) => self.try_stmt(t),
            Statement::ClassDeclaration(c) => self.class_declaration(c),
            Statement::WithStatement(w) => self.throw_syntax("WithStatement", w.span),
            // Bound before the body runs (see `imports`); one below the top level of the program does nothing there,
            // and in a function throws when it runs.
            Statement::ImportDeclaration(d) => {
                if self.depth() > 0 {
                    let msg = self.str_const(
                        "An import declaration may only appear at the top level of the program.",
                    );
                    self.emit_at(d.span.start, Op::ThrowSyntax(msg));
                }
                Ok(())
            }
            // Only reached below the top level: `compile` refuses an export at the top.
            Statement::ExportAllDeclaration(d) => self.throw_syntax("ExportAllDeclaration", d.span),
            Statement::ExportDefaultDeclaration(d) => {
                self.throw_syntax("ExportDefaultDeclaration", d.span)
            }
            Statement::ExportNamedDeclaration(d) => {
                self.throw_syntax("ExportNamedDeclaration", d.span)
            }
            Statement::ExportDeclaration(d) => self.throw_syntax("ExportNamedDeclaration", d.span),
            Statement::ExportFromDeclaration(d) => {
                self.throw_syntax("ExportNamedDeclaration", d.span)
            }
            other => Err(unsupported("TypeScript syntax", other.span())),
        }
    }

    fn expr_stmt(&mut self, e: &'a Expression<'a>) -> R<()> {
        if let Expression::UpdateExpression(u) = e
            && let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &u.argument
            && let Some(l) = self.plain_local(id)
        {
            self.pos = u.span.start;
            self.emit(if u.operator == UpdateOperator::Increment {
                Op::IncLocal(l)
            } else {
                Op::DecLocal(l)
            });
            return Ok(());
        }
        if let Expression::AssignmentExpression(a) = e
            && a.operator == AssignmentOperator::Assign
            && let AssignmentTarget::AssignmentTargetIdentifier(id) = &a.left
        {
            if let Some(dst) = self.plain_local_write(id)
                && (self.try_emit_local_store(dst, &a.right)
                    || self.try_emit_local_imm_to(dst, &a.right))
            {
                return Ok(());
            }
            self.pos = a.span.start;
            self.expr_named(&a.right, Some(id.name.as_str()))?;
            return self.store_ident(id);
        }
        if let Expression::AssignmentExpression(a) = e
            && a.operator == AssignmentOperator::Assign
            && let AssignmentTarget::ComputedMemberExpression(m) = &a.left
            && !m.optional
            && !matches!(m.object, Expression::Super(_))
            && let Some((off, arr_l, idx_l)) = self.local_elem_target(&m.object, &m.expression)
        {
            if self.is_pure_set_elem_rhs(&a.right) {
                self.expr(&a.right)?;
                self.pos = a.span.start;
                self.emit_member(
                    Op::SetElemLocalOff(off, arr_l, idx_l),
                    &m.object,
                    Some(&m.expression),
                );
            } else {
                self.pos = a.span.start;
                self.emit_member(
                    Op::PrepElemLocalOff(off, arr_l, idx_l),
                    &m.object,
                    Some(&m.expression),
                );
                self.expr(&a.right)?;
                self.pos = a.span.start;
                self.emit_member(Op::SetElemDrop, &m.object, Some(&m.expression));
            }
            return Ok(());
        }
        if let Expression::AssignmentExpression(a) = e
            && a.operator == AssignmentOperator::Addition
            && let AssignmentTarget::AssignmentTargetIdentifier(id) = &a.left
            && let Some(l) = self.plain_local(id)
        {
            self.pos = a.span.start;
            if let Some(k) = self.i32_const(&a.right) {
                self.emit(Op::AddLocalI(l, k));
            } else {
                self.expr(&a.right)?;
                self.emit(Op::AddLocal(l));
            }
            return Ok(());
        }
        if let Expression::AssignmentExpression(a) = e
            && a.operator == AssignmentOperator::Subtraction
            && let AssignmentTarget::AssignmentTargetIdentifier(id) = &a.left
            && let Some(l) = self.plain_local(id)
            && let Some(k) = self.i32_const(&a.right)
        {
            self.pos = a.span.start;
            self.emit(Op::SubLocalI(l, k));
            return Ok(());
        }
        if let Expression::AssignmentExpression(a) = e
            && matches!(
                a.operator,
                AssignmentOperator::Multiplication | AssignmentOperator::Division
            )
            && let AssignmentTarget::AssignmentTargetIdentifier(id) = &a.left
            && let Some(dst) = self.plain_local(id).and_then(|l| u8::try_from(l).ok())
            && let Some(k) = self.i32_const(&a.right)
        {
            let kind = if a.operator == AssignmentOperator::Multiplication {
                crate::bytecode::LOCAL_OP_MUL_I
            } else {
                crate::bytecode::LOCAL_OP_DIV_I
            };
            let dst_src = (dst as u32) | ((dst as u32) << 16);
            self.emit_at(a.span.start, Op::LocalStore(kind, dst_src, k as u32));
            return Ok(());
        }
        if let Expression::YieldExpression(y) = e
            && !y.delegate
        {
            return self.yield_expr(y, true);
        }
        self.expr(e)?;
        self.emit(Op::Pop);
        Ok(())
    }

    /// A `yield`. Resuming it with `next(v)` continues after the inline return path with `v` pushed, unless `drop`;
    /// `return(v)` runs that path with `v` pushed, and `throw(e)` throws at the `yield`.
    fn yield_expr(&mut self, y: &'a YieldExpression<'a>, drop: bool) -> R<()> {
        match &y.argument {
            Some(a) => self.expr(a)?,
            None => {
                self.emit(Op::Undef);
            }
        }
        if y.delegate {
            self.yield_delegate()?;
            if drop {
                self.emit(Op::Pop);
            }
            return Ok(());
        }
        let is_async = self.f().is_async;
        if is_async {
            self.emit(Op::Await);
        }
        let at = self.emit(if drop { Op::YieldDrop(0) } else { Op::Yield(0) });
        self.return_path(is_async)?;
        self.patch(at);
        Ok(())
    }

    /// What a `return(v)` request runs at a `yield`: `v` is on the stack.
    fn return_path(&mut self, is_async: bool) -> R<()> {
        if is_async {
            self.emit(Op::Await);
        }
        self.emit_return()
    }

    /// `yield*` over the iterable on the stack, forwarding `next`, `throw` and `return` requests to its iterator.
    fn yield_delegate(&mut self) -> R<()> {
        let is_async = self.f().is_async;
        let flag = if is_async { DELEGATE_ASYNC } else { 0 };
        let it = self.iter_slot();
        self.emit(if is_async {
            Op::GetAsyncIter(it, ITER_DELEGATE)
        } else {
            Op::GetIter(it, ITER_DELEGATE)
        });
        self.emit(Op::Undef);
        let lp = self.here();
        self.emit(Op::DelegateCall(it, flag, 0));
        if is_async {
            self.emit(Op::Await);
        }
        let mut dones = vec![self.emit(Op::DelegateResult(0, REQ_NEXT))];
        let ys = self.here();
        self.emit(Op::YieldStar(lp));
        let to_ret = self.emit(Op::Jump(0));
        // A `throw(e)` request resumes here with `e` on the stack.
        let no_throw = self.emit(Op::DelegateCall(it, flag | 1, 0));
        if is_async {
            self.emit(Op::Await);
        }
        dones.push(self.emit(Op::DelegateResult(0, REQ_THROW)));
        self.emit(Op::Jump(ys));
        self.patch(no_throw);
        self.emit(Op::Pop);
        self.close_iter(it, is_async);
        let msg = self.str_const("The delegated iterator does not provide a throw() method.");
        self.emit(Op::ThrowType(msg));
        self.patch(to_ret);
        if is_async {
            self.emit(Op::Await);
        }
        let plain = self.emit(Op::DelegateCall(it, flag | 2, 0));
        if is_async {
            self.emit(Op::Await);
        }
        let ret_done = self.emit(Op::DelegateResult(0, REQ_RETURN));
        self.emit(Op::Jump(ys));
        self.patch(plain);
        self.patch(ret_done);
        self.emit_return()?;
        for d in dones {
            self.patch(d);
        }
        Ok(())
    }

    /// Closes the iterator in `slot` on a normal completion: calls its `return()` and checks the result.
    fn close_iter(&mut self, slot: u32, is_async: bool) {
        if !is_async {
            self.emit(Op::IterClose(slot));
            return;
        }
        let skip = self.emit(Op::AsyncClose(slot, 0));
        self.emit(Op::Await);
        self.emit(Op::CheckObject);
        self.emit(Op::Pop);
        self.patch(skip);
    }

    fn var_decl(&mut self, d: &'a VariableDeclaration<'a>) -> R<()> {
        match d.kind {
            // A `using` binding is a `const` that nothing disposes, as in the reference.
            VariableDeclarationKind::Var
            | VariableDeclarationKind::Let
            | VariableDeclarationKind::Const
            | VariableDeclarationKind::Using
            | VariableDeclarationKind::AwaitUsing => {}
        }
        for decl in &d.declarations {
            self.pos = decl.span.start;
            match &decl.init {
                Some(init) => {
                    if let Some(dst) = self.plain_local_init(&decl.id)
                        && (self.try_emit_local_store(dst, init)
                            || self.try_emit_local_imm_to(dst, init))
                    {
                        continue;
                    }
                    self.expr_named(init, pattern_name(&decl.id))?;
                    self.bind_pattern(&decl.id, BindMode::Init)?;
                }
                None => {
                    if d.kind != VariableDeclarationKind::Var {
                        self.emit(Op::Undef);
                        self.bind_pattern(&decl.id, BindMode::Init)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn emit_return(&mut self) -> R<()> {
        let unwinding = self.f().controls.iter().any(|c| {
            matches!(
                c,
                Control::Try
                    | Control::Iter(_)
                    | Control::Finally { .. }
                    | Control::Loop { iter: Some(_), .. }
            )
        });
        if !unwinding {
            self.ctor_result();
            self.emit(Op::Return);
            return Ok(());
        }
        let tmp = self.new_local();
        self.emit(Op::SetLocal(tmp));
        let n = self.f().controls.len();
        self.unwind_to(0, n)?;
        self.emit(Op::GetLocal(tmp));
        self.ctor_result();
        self.emit(Op::Return);
        Ok(())
    }

    /// Emits the cleanup for leaving controls `from..to` (innermost first).
    fn unwind_to(&mut self, from: usize, to: usize) -> R<()> {
        for i in (from..to).rev() {
            match &self.f().controls[i] {
                Control::Try => {
                    self.emit(Op::PopTry);
                }
                Control::Iter(slot) => {
                    let slot = *slot;
                    self.emit(Op::PopTry);
                    self.emit(Op::IterClose(slot));
                }
                Control::Loop {
                    iter: Some((slot, is_async)),
                    ..
                } => {
                    let (slot, is_async) = (*slot, *is_async);
                    self.emit(Op::PopTry);
                    self.close_iter(slot, is_async);
                }
                Control::Finally { body } => {
                    let body: &'a BlockStatement<'a> = body;
                    self.emit(Op::PopTry);
                    let tail = self.f().controls.split_off(i);
                    let r = self.block(body);
                    self.f().controls.extend(tail);
                    r?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn jump_out(&mut self, is_break: bool, label: Option<&str>) -> R<()> {
        let controls = &self.f().controls;
        let mut target = None;
        for (i, c) in controls.iter().enumerate().rev() {
            let hit = match (c, label) {
                (Control::Loop { .. }, None) => true,
                (Control::Switch { .. }, None) => is_break,
                (Control::Loop { labels, .. }, Some(l)) => labels.contains(&l),
                (Control::Switch { labels, .. }, Some(l)) => is_break && labels.contains(&l),
                (Control::Label { label: x, .. }, Some(l)) => is_break && *x == l,
                _ => false,
            };
            if hit {
                target = Some(i);
                break;
            }
        }
        let Some(t) = target else {
            return Err(CompileError {
                kind: DiagnosticKind::ParseError,
                message: "SyntaxError: Illegal break or continue statement".into(),
                offset: Some(self.pos),
            });
        };
        let n = self.f().controls.len();
        self.unwind_to(t + 1, n)?;
        if is_break
            && let Control::Loop {
                iter: Some((slot, is_async)),
                ..
            } = self.f().controls[t]
        {
            self.emit(Op::PopTry);
            self.close_iter(slot, is_async);
        }
        let j = self.emit(Op::Jump(0));
        match &mut self.f().controls[t] {
            Control::Loop {
                breaks, continues, ..
            } => {
                if is_break {
                    breaks.push(j)
                } else {
                    continues.push(j)
                }
            }
            Control::Switch { breaks, .. } | Control::Label { breaks, .. } => breaks.push(j),
            _ => {}
        }
        Ok(())
    }

    fn push_loop(&mut self, labels: Vec<&'a str>, iter: Option<(u32, bool)>) {
        self.f().controls.push(Control::Loop {
            labels,
            breaks: Vec::new(),
            continues: Vec::new(),
            iter,
        });
    }

    /// Pops the loop control, patching continues to `cont` and breaks to here.
    fn pop_loop_continues(&mut self, cont: u32) -> Vec<usize> {
        let Some(Control::Loop {
            breaks, continues, ..
        }) = self.f().controls.pop()
        else {
            return Vec::new();
        };
        for c in continues {
            if let Op::Jump(_) = self.f().code[c] {
                self.f().code[c] = Op::Jump(cont);
            }
        }
        breaks
    }

    fn while_loop(&mut self, w: &'a WhileStatement<'a>, labels: Vec<&'a str>) -> R<()> {
        let top = self.here();
        self.expr(&w.test)?;
        let exit = self.emit(Op::JumpIfFalse(0));
        self.push_loop(labels, None);
        self.stmt(&w.body)?;
        self.emit(Op::Jump(top));
        let breaks = self.pop_loop_continues(top);
        self.patch(exit);
        for b in breaks {
            self.patch(b);
        }
        Ok(())
    }

    fn do_while(&mut self, w: &'a DoWhileStatement<'a>, labels: Vec<&'a str>) -> R<()> {
        let top = self.here();
        self.push_loop(labels, None);
        self.stmt(&w.body)?;
        let cont = self.here();
        let breaks = self.pop_loop_continues(cont);
        self.expr(&w.test)?;
        self.emit(Op::JumpIfTrue(top));
        for b in breaks {
            self.patch(b);
        }
        Ok(())
    }

    fn for_loop(&mut self, f: &'a ForStatement<'a>, labels: Vec<&'a str>) -> R<()> {
        let syms = match f.scope_id.get() {
            Some(scope) => self.declare_scope(scope),
            None => Vec::new(),
        };
        self.init_scope(&syms);
        match &f.init {
            Some(ForStatementInit::VariableDeclaration(d)) => self.var_decl(d)?,
            Some(other) => {
                if let Some(e) = other.as_expression() {
                    self.expr(e)?;
                    self.emit(Op::Pop);
                }
            }
            None => {}
        }
        let per_iteration: Vec<u32> = syms
            .iter()
            .filter_map(|s| match self.syms.get(s) {
                Some(SymInfo {
                    store: Store::Cell(c),
                    depth,
                    ..
                }) if *depth == self.depth() => Some(*c),
                _ => None,
            })
            .collect();
        if per_iteration.is_empty()
            && let Some(t) = &f.test
            && let Expression::BinaryExpression(b) = t.without_parentheses()
            && let Some(is_le) = match b.operator {
                BinaryOperator::LessThan => Some(false),
                BinaryOperator::LessEqualThan => Some(true),
                _ => None,
            }
            && let Expression::Identifier(lhs_id) = b.left.without_parentheses()
            && let Expression::Identifier(rhs_id) = b.right.without_parentheses()
            && let Some(u) = &f.update
            && let Some(idx_u32) = self.for_loop_inc_local(f, u)
            && let Ok(idx) = u8::try_from(idx_u32)
            && self.plain_local_read(lhs_id) == Some(idx_u32)
            && let Some(lim) = self
                .plain_local_read(rhs_id)
                .and_then(|l| u8::try_from(l).ok())
            && idx != lim
        {
            self.pos = t.span().start;
            self.expr(t)?;
            let exit = self.emit(Op::JumpIfFalse(0));
            let body_start = self.here();
            self.push_loop(labels, None);
            self.stmt(&f.body)?;
            let cont = self.here();
            let breaks = self.pop_loop_continues(cont);
            let upd_pos = u.span().start;
            let test_pos = t.span().start;
            self.pos = upd_pos;
            let ab = (idx as u32) | ((lim as u32) << 16);
            let at = self.emit(if is_le {
                Op::ForLoopLe(ab, body_start)
            } else {
                Op::ForLoopLt(ab, body_start)
            });
            if test_pos != upd_pos {
                self.f().sites.push((at as u32, [upd_pos, test_pos]));
            }
            self.patch(exit);
            for b in breaks {
                self.patch(b);
            }
            return Ok(());
        }
        // The first iteration gets its own copy too, so closures made by the initializer keep the initial binding.
        for c in &per_iteration {
            self.emit(Op::GetCell(*c));
            self.emit(Op::NewCell(*c));
            self.emit(Op::SetCell(*c));
        }
        let top = self.here();
        let exit = match &f.test {
            Some(t) => {
                self.expr(t)?;
                Some(self.emit(Op::JumpIfFalse(0)))
            }
            None => None,
        };
        self.push_loop(labels, None);
        self.stmt(&f.body)?;
        let cont = self.here();
        let breaks = self.pop_loop_continues(cont);
        for c in &per_iteration {
            self.emit(Op::GetCell(*c));
            self.emit(Op::NewCell(*c));
            self.emit(Op::SetCell(*c));
        }
        if let Some(u) = &f.update {
            self.expr_stmt(u)?;
        }
        self.emit(Op::Jump(top));
        if let Some(e) = exit {
            self.patch(e);
        }
        for b in breaks {
            self.patch(b);
        }
        Ok(())
    }

    /// Binds the loop variable of a `for...of`/`for...in` head from the value on the stack.
    fn bind_for_left(&mut self, left: &'a ForStatementLeft<'a>, syms: &[SymbolId]) -> R<()> {
        self.init_scope(syms);
        match left {
            ForStatementLeft::VariableDeclaration(d) => {
                let Some(decl) = d.declarations.first() else {
                    return Ok(());
                };
                self.bind_pattern(&decl.id, BindMode::Init)
            }
            other => match other.as_assignment_target() {
                Some(t) => self.assign_target(t),
                None => Err(unsupported("This loop head", other.span())),
            },
        }
    }

    fn for_of(&mut self, f: &'a ForOfStatement<'a>, labels: Vec<&'a str>) -> R<()> {
        if f.r#await {
            if !self.f().is_async {
                return Err(CompileError {
                    kind: DiagnosticKind::ParseError,
                    message:
                        "SyntaxError: Top-level `for await` is not supported in synchronous modules."
                            .into(),
                    offset: Some(f.span.start),
                });
            }
            return self.for_await(f, labels);
        }
        let syms = match f.scope_id.get() {
            Some(scope) => self.declare_scope(scope),
            None => Vec::new(),
        };
        self.init_scope(&syms);
        self.loop_head_expr(&f.right, &syms)?;
        let slot = self.iter_slot();
        self.emit(Op::GetIter(slot, ITER_FOR_OF));
        let handler = self.emit(Op::PushFinally(0));
        let top = self.here();
        let exit = self.emit(Op::IterNext(slot, 0));
        self.push_loop(labels, Some((slot, false)));
        self.bind_for_left(&f.left, &syms)?;
        self.stmt(&f.body)?;
        self.emit(Op::Jump(top));
        let breaks = self.pop_loop_continues(top);
        self.patch(exit);
        self.emit(Op::PopTry);
        let end = self.emit(Op::Jump(0));
        self.patch(handler);
        let exc = self.new_local();
        self.emit(Op::SetLocal(exc));
        self.emit(Op::IterCloseQuiet(slot));
        self.emit(Op::GetLocal(exc));
        self.emit(Op::Throw);
        self.patch(end);
        for b in breaks {
            self.patch(b);
        }
        Ok(())
    }

    /// `for await`: each step awaits `next()` outside the body's handler, so a failed step does not close the
    /// iterator, while a throw from the binding or body closes it and awaits `return()`.
    fn for_await(&mut self, f: &'a ForOfStatement<'a>, labels: Vec<&'a str>) -> R<()> {
        let syms = match f.scope_id.get() {
            Some(scope) => self.declare_scope(scope),
            None => Vec::new(),
        };
        self.init_scope(&syms);
        self.loop_head_expr(&f.right, &syms)?;
        let slot = self.iter_slot();
        self.emit(Op::GetAsyncIter(slot, ITER_FOR_AWAIT));
        let top = self.here();
        self.emit(Op::Undef);
        self.emit(Op::DelegateCall(slot, DELEGATE_ASYNC | DELEGATE_NO_ARG, 0));
        self.emit(Op::Await);
        let exit = self.emit(Op::DelegateResult(0, REQ_NEXT));
        let handler = self.emit(Op::PushFinally(0));
        self.push_loop(labels, Some((slot, true)));
        self.bind_for_left(&f.left, &syms)?;
        self.stmt(&f.body)?;
        let cont = self.here();
        self.emit(Op::PopTry);
        self.emit(Op::Jump(top));
        let breaks = self.pop_loop_continues(cont);
        self.patch(handler);
        let exc = self.new_local();
        self.emit(Op::SetLocal(exc));
        let swallow = self.emit(Op::PushCatch(0));
        let skip = self.emit(Op::AsyncClose(slot, 0));
        self.emit(Op::Await);
        self.emit(Op::Pop);
        self.patch(skip);
        self.emit(Op::PopTry);
        let rethrow = self.emit(Op::Jump(0));
        self.patch(swallow);
        self.emit(Op::Pop);
        self.patch(rethrow);
        self.emit(Op::GetLocal(exc));
        self.emit(Op::Throw);
        self.patch(exit);
        self.emit(Op::Pop);
        for b in breaks {
            self.patch(b);
        }
        Ok(())
    }

    /// The iterated expression of a `for...of`/`for...in` head, which sees the loop's own bindings in their TDZ
    /// although it comes after them in the source.
    fn loop_head_expr(&mut self, e: &'a Expression<'a>, syms: &[SymbolId]) -> R<()> {
        let mut forced = Vec::new();
        for s in syms {
            if let Some(info) = self.syms.get_mut(s)
                && info.tdz
                && !info.switch_scoped
            {
                info.switch_scoped = true;
                forced.push(*s);
            }
        }
        let r = self.expr(e);
        for s in forced {
            if let Some(info) = self.syms.get_mut(&s) {
                info.switch_scoped = false;
            }
        }
        r
    }

    fn for_in(&mut self, f: &'a ForInStatement<'a>, labels: Vec<&'a str>) -> R<()> {
        let syms = match f.scope_id.get() {
            Some(scope) => self.declare_scope(scope),
            None => Vec::new(),
        };
        self.init_scope(&syms);
        self.loop_head_expr(&f.right, &syms)?;
        let slot = self.iter_slot();
        self.pos = f.right.span().start;
        self.emit(Op::ForIn(slot));
        self.pos = f.span.start;
        let top = self.here();
        let exit = self.emit(Op::IterNext(slot, 0));
        self.push_loop(labels, None);
        self.bind_for_left(&f.left, &syms)?;
        self.stmt(&f.body)?;
        self.emit(Op::Jump(top));
        let breaks = self.pop_loop_continues(top);
        self.patch(exit);
        for b in breaks {
            self.patch(b);
        }
        Ok(())
    }

    fn labeled(&mut self, l: &'a LabeledStatement<'a>) -> R<()> {
        let mut labels = vec![l.label.name.as_str()];
        let mut body = &l.body;
        while let Statement::LabeledStatement(inner) = body {
            labels.push(inner.label.name.as_str());
            body = &inner.body;
        }
        self.pos = body.span().start;
        match body {
            Statement::WhileStatement(w) => self.while_loop(w, labels),
            Statement::DoWhileStatement(w) => self.do_while(w, labels),
            Statement::ForStatement(f) => self.for_loop(f, labels),
            Statement::ForOfStatement(f) => self.for_of(f, labels),
            Statement::ForInStatement(f) => self.for_in(f, labels),
            Statement::SwitchStatement(s) => self.switch(s, labels),
            other => {
                for label in &labels {
                    self.f().controls.push(Control::Label {
                        label,
                        breaks: Vec::new(),
                    });
                }
                self.stmt(other)?;
                for _ in &labels {
                    if let Some(Control::Label { breaks, .. }) = self.f().controls.pop() {
                        for b in breaks {
                            self.patch(b);
                        }
                    }
                }
                Ok(())
            }
        }
    }

    fn switch(&mut self, s: &'a SwitchStatement<'a>, labels: Vec<&'a str>) -> R<()> {
        self.expr(&s.discriminant)?;
        let tmp = self.new_local();
        self.emit(Op::SetLocal(tmp));
        let syms = match s.scope_id.get() {
            Some(scope) => {
                self.switch_scopes.insert(scope);
                self.declare_scope(scope)
            }
            None => Vec::new(),
        };
        self.init_scope(&syms);
        for case in &s.cases {
            self.hoist_functions_at(&case.consequent, s.span.start)?;
        }
        let mut jumps = Vec::new();
        for case in &s.cases {
            if let Some(t) = &case.test {
                self.emit(Op::GetLocal(tmp));
                self.expr(t)?;
                self.emit(Op::StrictEq);
                jumps.push(Some(self.emit(Op::JumpIfTrue(0))));
            } else {
                jumps.push(None);
            }
        }
        let to_default = self.emit(Op::Jump(0));
        self.f().controls.push(Control::Switch {
            labels,
            breaks: Vec::new(),
        });
        let mut default_at = None;
        for (case, j) in s.cases.iter().zip(jumps) {
            match j {
                Some(j) => self.patch(j),
                None => default_at = Some(self.here()),
            }
            self.stmts(&case.consequent)?;
        }
        let Some(Control::Switch { breaks, .. }) = self.f().controls.pop() else {
            return Ok(());
        };
        match default_at {
            Some(d) => self.f().code[to_default] = Op::Jump(d),
            None => self.patch(to_default),
        }
        for b in breaks {
            self.patch(b);
        }
        Ok(())
    }

    fn try_stmt(&mut self, t: &'a TryStatement<'a>) -> R<()> {
        let fin = if let Some(fb) = &t.finalizer {
            let h = self.emit(Op::PushFinally(0));
            self.f().controls.push(Control::Finally { body: fb });
            Some((h, fb))
        } else {
            None
        };
        match &t.handler {
            Some(h) => {
                let catch_at = self.emit(Op::PushCatch(0));
                self.f().controls.push(Control::Try);
                self.block(&t.block)?;
                self.f().controls.pop();
                self.emit(Op::PopTry);
                let after = self.emit(Op::Jump(0));
                self.patch(catch_at);
                let mut syms = match h.scope_id.get() {
                    Some(scope) => self.declare_scope(scope),
                    None => Vec::new(),
                };
                if let Some(scope) = h.body.scope_id.get() {
                    syms.extend(self.declare_scope(scope));
                }
                self.init_scope(&syms);
                for s in &syms {
                    if self
                        .scoping
                        .symbol_flags(*s)
                        .contains(SymbolFlags::CatchVariable)
                        && let Some(SymInfo {
                            store: Store::Cell(c),
                            ..
                        }) = self.syms.get(s)
                    {
                        let c = *c;
                        self.emit(Op::NewCell(c));
                    }
                }
                match &h.param {
                    Some(p) => self.bind_pattern(&p.pattern, BindMode::Init)?,
                    None => {
                        self.emit(Op::Pop);
                    }
                }
                self.block(&h.body)?;
                self.patch(after);
            }
            None => self.block(&t.block)?,
        }
        if let Some((h, fb)) = fin {
            self.f().controls.pop();
            self.emit(Op::PopTry);
            self.block(fb)?;
            let end = self.emit(Op::Jump(0));
            self.patch(h);
            let exc = self.new_local();
            self.emit(Op::SetLocal(exc));
            self.block(fb)?;
            self.emit(Op::GetLocal(exc));
            self.emit(Op::Throw);
            self.patch(end);
        }
        Ok(())
    }

    // ---------- patterns ----------

    /// Binds a declaration pattern from the value on the stack, consuming it.
    fn bind_pattern(&mut self, p: &'a BindingPattern<'a>, mode: BindMode) -> R<()> {
        match p {
            BindingPattern::BindingIdentifier(id) => match id.symbol_id.get() {
                Some(s) => self.store_symbol(s, mode, id.span.start),
                None => {
                    self.emit(Op::Pop);
                    Ok(())
                }
            },
            BindingPattern::AssignmentPattern(a) => {
                let j = self.emit(Op::JumpIfNotUndef(0));
                self.emit(Op::Pop);
                self.expr_named(&a.right, pattern_name(&a.left))?;
                self.patch(j);
                self.bind_pattern(&a.left, mode)
            }
            BindingPattern::ObjectPattern(o) => {
                let saved = self.pos;
                self.pos = o.span.start;
                self.emit(Op::RequireCoercible);
                let mut saved_keys = Vec::new();
                for prop in &o.properties {
                    self.pos = prop.span.start;
                    self.emit(Op::Dup);
                    let k =
                        self.destruct_key(&prop.key, prop.computed, prop.span, o.rest.is_some())?;
                    saved_keys.push(k);
                    self.bind_pattern(&prop.value, mode)?;
                }
                let r = match &o.rest {
                    Some(rest) => {
                        self.pos = rest.span.start;
                        self.push_keys(&saved_keys);
                        self.emit(Op::ObjRest(saved_keys.len() as u32));
                        self.bind_pattern(&rest.argument, mode)
                    }
                    None => {
                        self.emit(Op::Pop);
                        Ok(())
                    }
                };
                self.pos = saved;
                r
            }
            BindingPattern::ArrayPattern(a) => {
                let saved = self.pos;
                self.pos = a.span.start;
                let slot = self.iter_slot();
                self.emit(Op::GetIter(slot, ITER_DESTRUCTURE));
                let guard = self.emit(Op::PushFinally(0));
                self.f().controls.push(Control::Iter(slot));
                for el in &a.elements {
                    self.pos = el.as_ref().map_or(a.span.start, |p| p.span().start);
                    self.emit(Op::IterStep(slot));
                    match el {
                        Some(p) => self.bind_pattern(p, mode)?,
                        None => {
                            self.emit(Op::Pop);
                        }
                    }
                }
                if let Some(rest) = &a.rest {
                    self.pos = rest.span.start;
                    self.emit(Op::IterRest(slot));
                    self.bind_pattern(&rest.argument, mode)?;
                }
                self.pos = a.span.start;
                self.close_iter_guard(guard, slot);
                self.pos = saved;
                Ok(())
            }
        }
    }

    /// Reads a destructuring pattern property's key from the object on the stack, at the property, as the
    /// reference's `GET_PROP`/`GET_ELEM` in destructuring mode do. A computed key is made a key at its expression
    /// first, and kept in a local when `keep` (an object rest excludes it).
    fn destruct_key(
        &mut self,
        key: &'a PropertyKey<'a>,
        computed: bool,
        span: Span,
        keep: bool,
    ) -> R<KeyRef> {
        if !computed && let Some(k) = static_key(key, false) {
            let a = self.atom(&k);
            self.emit(Op::DestructProp(a));
            return Ok(KeyRef::Static(k));
        }
        let Some(e) = key.as_expression() else {
            return Err(unsupported("Private names", span));
        };
        self.expr(e)?;
        self.pos = e.span().start;
        self.emit(Op::ToKey);
        self.pos = span.start;
        let k = if keep {
            let t = self.new_local();
            self.emit(Op::Dup);
            self.emit(Op::SetLocal(t));
            KeyRef::Local(t)
        } else {
            KeyRef::Static(String::new())
        };
        self.emit(Op::DestructElem);
        Ok(k)
    }

    /// Ends array destructuring guarded by the `PushFinally` at `guard`: closes the iterator, and on an abrupt
    /// completion closes it quietly and rethrows.
    fn close_iter_guard(&mut self, guard: usize, slot: u32) {
        self.f().controls.pop();
        self.emit(Op::PopTry);
        self.emit(Op::IterClose(slot));
        let end = self.emit(Op::Jump(0));
        self.patch(guard);
        let exc = self.new_local();
        self.emit(Op::SetLocal(exc));
        self.emit(Op::IterCloseQuiet(slot));
        self.emit(Op::GetLocal(exc));
        self.emit(Op::Throw);
        self.patch(end);
    }

    fn push_keys(&mut self, keys: &[KeyRef]) {
        for k in keys {
            match k {
                KeyRef::Static(s) => self.push_str(s),
                KeyRef::Local(l) => {
                    self.emit(Op::GetLocal(*l));
                }
            }
        }
    }

    /// Assigns the value on the stack to an assignment target, consuming it.
    fn assign_target(&mut self, t: &'a AssignmentTarget<'a>) -> R<()> {
        match t {
            AssignmentTarget::ArrayAssignmentTarget(a) => {
                let saved = self.pos;
                self.pos = a.span.start;
                let slot = self.iter_slot();
                self.emit(Op::GetIter(slot, ITER_DESTRUCTURE));
                let guard = self.emit(Op::PushFinally(0));
                self.f().controls.push(Control::Iter(slot));
                for el in &a.elements {
                    self.pos = el.as_ref().map_or(a.span.start, |m| m.span().start);
                    self.emit(Op::IterStep(slot));
                    match el {
                        Some(m) => self.assign_maybe_default(m)?,
                        None => {
                            self.emit(Op::Pop);
                        }
                    }
                }
                if let Some(rest) = &a.rest {
                    self.pos = rest.span.start;
                    self.emit(Op::IterRest(slot));
                    self.assign_target(&rest.target)?;
                }
                self.pos = a.span.start;
                self.close_iter_guard(guard, slot);
                self.pos = saved;
                Ok(())
            }
            AssignmentTarget::ObjectAssignmentTarget(o) => {
                let saved = self.pos;
                self.pos = o.span.start;
                self.emit(Op::RequireCoercible);
                let mut saved_keys = Vec::new();
                for prop in &o.properties {
                    self.pos = prop.span().start;
                    self.emit(Op::Dup);
                    match prop {
                        AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) => {
                            let name = p.binding.name.as_str();
                            let a = self.atom(name);
                            self.emit(Op::DestructProp(a));
                            saved_keys.push(KeyRef::Static(name.to_owned()));
                            if let Some(init) = &p.init {
                                let j = self.emit(Op::JumpIfNotUndef(0));
                                self.emit(Op::Pop);
                                self.expr_named(init, Some(name))?;
                                self.patch(j);
                            }
                            self.pos = p.binding.span.start;
                            self.store_ident(&p.binding)?;
                        }
                        AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                            let k =
                                self.destruct_key(&p.name, p.computed, p.span, o.rest.is_some())?;
                            saved_keys.push(k);
                            self.assign_maybe_default(&p.binding)?;
                        }
                    }
                }
                let r = match &o.rest {
                    Some(rest) => {
                        self.pos = rest.span.start;
                        self.push_keys(&saved_keys);
                        self.emit(Op::ObjRest(saved_keys.len() as u32));
                        self.assign_target(&rest.target)
                    }
                    None => {
                        self.emit(Op::Pop);
                        Ok(())
                    }
                };
                self.pos = saved;
                r
            }
            other => match other.as_simple_assignment_target() {
                Some(s) => {
                    let saved = self.pos;
                    self.pos = s.span().start;
                    let r = self.assign_simple(s);
                    self.pos = saved;
                    r
                }
                None => Err(unsupported("This assignment target", other.span())),
            },
        }
    }

    fn assign_maybe_default(&mut self, m: &'a AssignmentTargetMaybeDefault<'a>) -> R<()> {
        match m {
            AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) => {
                let j = self.emit(Op::JumpIfNotUndef(0));
                self.emit(Op::Pop);
                self.expr(&d.init)?;
                self.patch(j);
                self.assign_target(&d.binding)
            }
            other => match other.as_assignment_target() {
                Some(t) => self.assign_target(t),
                None => Err(unsupported("This assignment target", other.span())),
            },
        }
    }

    fn assign_simple(&mut self, s: &'a SimpleAssignmentTarget<'a>) -> R<()> {
        match unwrap_simple_target(s, self.typescript) {
            Some(UnwrappedTarget::Ident(id)) => self.store_ident(id),
            Some(UnwrappedTarget::Member(m)) if Self::super_member(Some(m)).is_some() => {
                self.super_target(m.object().span())
            }
            Some(UnwrappedTarget::Member(MemberExpression::StaticMemberExpression(m))) => {
                self.expr(&m.object)?;
                self.emit(Op::Swap);
                let a = self.atom(m.property.name.as_str());
                self.emit_member(Op::SetProp(a, 0), &m.object, None);
                self.emit(Op::Pop);
                Ok(())
            }
            Some(UnwrappedTarget::Member(MemberExpression::ComputedMemberExpression(m))) => {
                self.expr(&m.object)?;
                self.expr(&m.expression)?;
                self.emit_member(Op::WriteKey, &m.object, Some(&m.expression));
                self.emit(Op::Rot3Back);
                self.emit_member(Op::SetElem, &m.object, Some(&m.expression));
                self.emit(Op::Pop);
                Ok(())
            }
            _ => Err(unsupported("This assignment target", s.span())),
        }
    }

    // ---------- expressions ----------

    fn expr_named(&mut self, e: &'a Expression<'a>, name: Option<&str>) -> R<()> {
        let inner = if self.typescript {
            unwrap_ts_expr(e)
        } else {
            e
        };
        match inner {
            Expression::ClassExpression(c) if c.id.is_none() => {
                self.pos = c.span.start;
                self.compile_class(c, name)
            }
            Expression::ArrowFunctionExpression(a) => {
                self.pos = a.span.start;
                self.closure_for_arrow(a, name)
            }
            Expression::FunctionExpression(f) if f.id.is_none() => {
                self.pos = f.span.start;
                self.closure_for_function(f, name)
            }
            _ => self.expr(e),
        }
    }

    fn expr(&mut self, e: &'a Expression<'a>) -> R<()> {
        let saved = self.pos;
        self.pos = e.span().start;
        let r = self.expr_inner(e);
        self.pos = saved;
        r
    }

    fn expr_inner(&mut self, e: &'a Expression<'a>) -> R<()> {
        match e {
            Expression::BooleanLiteral(b) => {
                self.emit(if b.value { Op::True } else { Op::False });
            }
            Expression::NullLiteral(_) => {
                self.emit(Op::Null);
            }
            Expression::NumericLiteral(n) => self.push_num(n.value),
            Expression::StringLiteral(s) => {
                let text = js_str(&s.value);
                self.push_str(&text);
            }
            Expression::TemplateLiteral(t) => self.template(t)?,
            Expression::Identifier(id) => self.load_ident(id)?,
            Expression::ThisExpression(_) => self.emit_this()?,
            Expression::ArrayExpression(a) => self.array_lit(a)?,
            Expression::ObjectExpression(o) => self.object_lit(o)?,
            Expression::ArrowFunctionExpression(a) => self.closure_for_arrow(a, None)?,
            Expression::FunctionExpression(f) => self.closure_for_function(f, None)?,
            Expression::UnaryExpression(u) => {
                if let Some(val) = self.eval_const_expr(e) {
                    self.push_const_prim(val);
                } else {
                    self.unary(u)?;
                }
            }
            Expression::BinaryExpression(b) => {
                if let Some(val) = self.eval_const_expr(e) {
                    self.push_const_prim(val);
                    return Ok(());
                }
                if self.try_emit_linear_op(b) {
                    return Ok(());
                }
                let op = binary_op(b.operator);
                if let Some(arith) = Arith::of(op) {
                    let lhs = self.plain_local_expr(&b.left);
                    let rhs = self.plain_local_expr(&b.right);
                    match (lhs, rhs) {
                        (Some((_, a)), Some((_, bi))) => {
                            self.emit(Op::ArithLocals(arith, a, bi));
                            return Ok(());
                        }
                        (None, Some((_, bi))) => {
                            self.expr(&b.left)?;
                            self.emit(Op::ArithLocalR(arith, bi));
                            return Ok(());
                        }
                        (Some((sym, ai)), None)
                            if !self.is_int_const(&b.right)
                                && !self.expr_writes_symbol(&b.right, sym) =>
                        {
                            self.expr(&b.right)?;
                            self.emit(Op::ArithLocalL(arith, ai));
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                self.expr(&b.left)?;
                self.expr(&b.right)?;
                self.emit(op);
            }
            Expression::LogicalExpression(l) => {
                self.expr(&l.left)?;
                let j = self.emit(match l.operator {
                    LogicalOperator::And => Op::JumpIfFalseKeep(0),
                    LogicalOperator::Or => Op::JumpIfTrueKeep(0),
                    LogicalOperator::Coalesce => Op::JumpIfNotNullishKeep(0),
                });
                self.expr(&l.right)?;
                self.patch(j);
            }
            Expression::ConditionalExpression(c) => {
                self.expr(&c.test)?;
                let j = self.emit(Op::JumpIfFalse(0));
                self.expr(&c.consequent)?;
                let end = self.emit(Op::Jump(0));
                self.patch(j);
                self.expr(&c.alternate)?;
                self.patch(end);
            }
            Expression::AssignmentExpression(a) => self.assignment(a)?,
            Expression::UpdateExpression(u) => self.update(u)?,
            Expression::SequenceExpression(s) => {
                let n = s.expressions.len();
                for (i, x) in s.expressions.iter().enumerate() {
                    self.expr(x)?;
                    if i + 1 < n {
                        self.emit(Op::Pop);
                    }
                }
            }
            Expression::ParenthesizedExpression(p) => self.expr(&p.expression)?,
            Expression::CallExpression(c) => self.call(c)?,
            Expression::NewExpression(n) => {
                self.expr(&n.callee)?;
                self.emit(Op::Undef);
                let argc = self.args(&n.arguments)?;
                self.pos = n.span.start;
                let at = match argc {
                    Some(argc) => self.emit(Op::New(argc)),
                    None => self.emit(Op::NewSpread),
                };
                let callee = if self.typescript {
                    unwrap_ts_expr(&n.callee)
                } else {
                    &n.callee
                };
                self.name_callee(at, callee);
            }
            Expression::StaticMemberExpression(m) if matches!(m.object, Expression::Super(_)) => {
                if let Some(m) = e.as_member_expression() {
                    self.super_get(m, false)?;
                }
            }
            Expression::ComputedMemberExpression(m) if matches!(m.object, Expression::Super(_)) => {
                if let Some(m) = e.as_member_expression() {
                    self.super_get(m, false)?;
                }
            }
            Expression::StaticMemberExpression(m) => {
                self.expr(&m.object)?;
                if m.optional {
                    self.opt_chain();
                }
                let a = self.atom(m.property.name.as_str());
                self.emit_member(Op::GetProp(a, 0), &m.object, None);
            }
            Expression::ComputedMemberExpression(m) => {
                if !m.optional
                    && let Some((off, arr_l, idx_l)) =
                        self.local_elem_target(&m.object, &m.expression)
                {
                    self.emit_member(
                        Op::GetElemLocalOff(off, arr_l, idx_l),
                        &m.object,
                        Some(&m.expression),
                    );
                } else {
                    self.expr(&m.object)?;
                    if m.optional {
                        self.opt_chain();
                    }
                    self.elem_key(&m.object, &m.expression)?;
                }
            }
            Expression::ChainExpression(c) => {
                self.chains.push(Vec::new());
                match &c.expression {
                    ChainElement::CallExpression(call) => self.call(call)?,
                    ChainElement::TSNonNullExpression(t) if self.typescript => {
                        self.expr(&t.expression)?;
                    }
                    other => match other.as_member_expression() {
                        Some(m) => self.expr(m_as_expr(m))?,
                        None => return Err(unsupported("TypeScript syntax", other.span())),
                    },
                }
                let patches = self.chains.pop().unwrap_or_default();
                for p in patches {
                    self.patch(p);
                }
            }
            Expression::AwaitExpression(a) => {
                if !self.f().is_async {
                    return Err(CompileError {
                        kind: DiagnosticKind::ParseError,
                        message:
                            "SyntaxError: Top-level `await` is not supported in synchronous modules."
                                .into(),
                        offset: Some(a.span.start),
                    });
                }
                self.expr(&a.argument)?;
                self.emit(Op::Await);
            }
            Expression::YieldExpression(y) => self.yield_expr(y, false)?,
            Expression::ClassExpression(c) => self.compile_class(c, None)?,
            Expression::RegExpLiteral(r) => {
                let pattern = r.regex.pattern.text.as_str();
                let flags = r.regex.flags.to_string();
                if let Err(message) = crate::builtins::regexp::validate_literal(pattern, &flags) {
                    let prefix = format!("Invalid regular expression: /{pattern}/{flags}: ");
                    let reason = match message.strip_prefix(&prefix) {
                        Some(reason) => format!(
                            "Invalid regular expression: /{pattern}/: {}",
                            acorn_regex_reason(reason)
                        ),
                        None => "Invalid regular expression flag".to_owned(),
                    };
                    // Acorn locates a literal's errors just after its opening slash.
                    return Err(CompileError {
                        kind: DiagnosticKind::ParseError,
                        message: parse_message(&reason),
                        offset: Some(r.span.start + 1),
                    });
                }
                self.push_str(pattern);
                self.push_str(&flags);
                self.emit(Op::RegExp);
            }
            Expression::BigIntLiteral(b) => self.push_bigint(b.value.as_str()),
            Expression::TaggedTemplateExpression(t) => self.tagged_template(t)?,
            Expression::Super(s) => self.throw_syntax("Super", s.span)?,
            Expression::ImportExpression(i) => match &i.options {
                // The options are evaluated, after the specifier's string, and ignored.
                Some(options) => self.import_call(
                    i.span.start,
                    |c| {
                        c.expr(&i.source)?;
                        c.emit_at(i.source.span().start, Op::ToStr);
                        c.expr(options)?;
                        c.emit(Op::Pop);
                        Ok(())
                    },
                    4,
                    None,
                )?,
                None => self.import_call(i.span.start, |c| c.expr(&i.source), 4, None)?,
            },
            Expression::ImportMeta(m) => self.throw_syntax("MetaProperty", m.span)?,
            Expression::NewTarget(m) => self.throw_syntax("MetaProperty", m.span)?,
            Expression::PrivateFieldExpression(p) => {
                return Err(unsupported("Private fields", p.span));
            }
            Expression::PrivateInExpression(p) => {
                return Err(unsupported("Private fields", p.span));
            }
            Expression::TSAsExpression(t) if self.typescript => self.expr(&t.expression)?,
            Expression::TSSatisfiesExpression(t) if self.typescript => self.expr(&t.expression)?,
            Expression::TSNonNullExpression(t) if self.typescript => self.expr(&t.expression)?,
            Expression::TSInstantiationExpression(t) if self.typescript => {
                self.expr(&t.expression)?
            }
            other => return Err(unsupported("This syntax", other.span())),
        }
        Ok(())
    }

    fn opt_chain(&mut self) {
        let j = self.emit(Op::OptChain(0));
        if let Some(c) = self.chains.last_mut() {
            c.push(j);
        }
    }

    fn elem_key(&mut self, object: &'a Expression<'a>, key: &'a Expression<'a>) -> R<()> {
        self.expr(key)?;
        self.emit_member(Op::GetElem, object, Some(key));
        Ok(())
    }

    fn template(&mut self, t: &'a TemplateLiteral<'a>) -> R<()> {
        let mut parts = 0u32;
        for (i, q) in t.quasis.iter().enumerate() {
            let cooked =
                q.value.cooked.as_ref().map(js_str).unwrap_or_else(|| {
                    crate::strings::external_text(q.value.raw.as_str().to_owned())
                });
            if !cooked.is_empty() || (t.expressions.is_empty() && i == 0) {
                self.push_str(&cooked);
                parts += 1;
            }
            if let Some(e) = t.expressions.get(i) {
                self.expr(e)?;
                self.emit_at(e.without_parentheses().span().start, Op::ToStr);
                parts += 1;
            }
        }
        if parts != 1 {
            self.emit(Op::Concat(parts));
        }
        Ok(())
    }

    /// `tag\`...\``: calls the tag, read like a callee, with the site's strings array and the substitutions.
    fn tagged_template(&mut self, t: &'a TaggedTemplateExpression<'a>) -> R<()> {
        let tag = if self.typescript {
            unwrap_ts_expr(&t.tag)
        } else {
            &t.tag
        };
        match tag {
            tag if Self::super_member(tag.as_member_expression()).is_some() => {
                if let Some(m) = tag.as_member_expression() {
                    self.super_get(m, true)?;
                }
            }
            Expression::StaticMemberExpression(m) => {
                self.expr(&m.object)?;
                let a = self.atom(m.property.name.as_str());
                self.emit_member(Op::GetMethod(a, 0), &m.object, None);
            }
            Expression::ComputedMemberExpression(m) => {
                self.expr(&m.object)?;
                self.emit(Op::Dup);
                self.elem_key(&m.object, &m.expression)?;
                self.emit(Op::Swap);
            }
            tag => {
                self.expr(tag)?;
                self.emit(Op::Undef);
            }
        }
        let quasis = &t.quasi.quasis;
        let cooked = quasis
            .iter()
            .map(|q| {
                q.value.cooked.as_ref().map(|c| {
                    let i = self.str_const(&js_str(c));
                    self.consts[i as usize].get()
                })
            })
            .collect();
        let raw = quasis
            .iter()
            .map(|q| {
                let i = self.str_const(&crate::strings::external_text(
                    q.value.raw.as_str().to_owned(),
                ));
                self.consts[i as usize].get()
            })
            .collect();
        self.templates.push(TemplateSite { cooked, raw });
        self.emit(Op::Template(self.templates.len() as u32 - 1));
        for e in &t.quasi.expressions {
            self.expr(e)?;
        }
        self.pos = t.span.start;
        self.emit(Op::Call(1 + t.quasi.expressions.len() as u32));
        Ok(())
    }

    fn array_lit(&mut self, a: &'a ArrayExpression<'a>) -> R<()> {
        let simple = a.elements.iter().all(|e| e.as_expression().is_some());
        if simple {
            for el in &a.elements {
                if let Some(e) = el.as_expression() {
                    self.expr(e)?;
                }
            }
            self.emit(Op::NewArray(a.elements.len() as u32));
            return Ok(());
        }
        self.emit(Op::NewArray(0));
        for el in &a.elements {
            match el {
                ArrayExpressionElement::SpreadElement(s) => {
                    self.expr(&s.argument)?;
                    self.pos = s.span.start;
                    self.emit(Op::ArraySpread);
                }
                ArrayExpressionElement::Elision(_) => {
                    // The TDZ marker is how an array holds a hole.
                    self.emit(Op::Uninit);
                    self.emit(Op::ArrayPush);
                }
                other => {
                    if let Some(e) = other.as_expression() {
                        self.expr(e)?;
                        self.emit(Op::ArrayPush);
                    }
                }
            }
        }
        Ok(())
    }

    fn object_lit(&mut self, o: &'a ObjectExpression<'a>) -> R<()> {
        let named = o
            .properties
            .iter()
            .filter(|p| matches!(p, ObjectPropertyKind::ObjectProperty(_)))
            .count();
        self.emit(Op::NewObject(named as u32));
        for p in &o.properties {
            match p {
                ObjectPropertyKind::SpreadProperty(s) => {
                    self.expr(&s.argument)?;
                    self.pos = s.span.start;
                    self.emit(Op::ObjectSpread);
                }
                ObjectPropertyKind::ObjectProperty(p) => {
                    if p.kind != PropertyKind::Init {
                        let setter = p.kind == PropertyKind::Set;
                        self.pos = p.span.start;
                        match static_key(&p.key, p.computed) {
                            Some(k) => {
                                let name = format!("{} {k}", if setter { "set" } else { "get" });
                                self.object_method(&p.value, &name, [p.span.start, p.span.end])?;
                                self.set_home(1);
                                let a = self.atom(&k);
                                self.pos = p.span.start;
                                self.emit(Op::DefineAccessor(a, setter));
                            }
                            None => {
                                let Some(e) = p.key.as_expression() else {
                                    return Err(unsupported("Private names", p.span));
                                };
                                self.expr(e)?;
                                self.emit_at(e.without_parentheses().span().start, Op::ToKey);
                                self.object_method(&p.value, "", [p.span.start, p.span.end])?;
                                self.set_home(2);
                                self.pos = p.span.start;
                                self.emit(Op::DefineAccessorElem(setter));
                            }
                        }
                        continue;
                    }
                    self.pos = p.span.start;
                    match static_key(&p.key, p.computed) {
                        Some(k) => {
                            if p.method {
                                self.object_method(&p.value, &k, [p.span.start, p.span.end])?;
                                self.set_home(1);
                            } else {
                                self.expr_named(&p.value, Some(&k))?;
                            }
                            let a = self.atom(&k);
                            self.pos = p.span.start;
                            self.emit(Op::DefineField(a));
                        }
                        None => {
                            let Some(e) = p.key.as_expression() else {
                                return Err(unsupported("Private names", p.span));
                            };
                            self.expr(e)?;
                            self.emit_at(e.without_parentheses().span().start, Op::ToKey);
                            if p.method {
                                self.object_method(&p.value, "", [p.span.start, p.span.end])?;
                            } else {
                                self.expr(&p.value)?;
                            }
                            // A computed key names an anonymous function when the literal runs.
                            if is_anonymous_fn(&p.value, self.typescript) {
                                self.emit_at(p.value.span().start, Op::NameByKey(0));
                            }
                            if p.method {
                                self.set_home(2);
                            }
                            self.pos = p.span.start;
                            self.emit(Op::DefineElem);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Pushes call arguments; returns the count, or `None` after building one array for spread arguments.
    fn args(&mut self, args: &'a [Argument<'a>]) -> R<Option<u32>> {
        if args.iter().all(|a| a.as_expression().is_some()) {
            for a in args {
                if let Some(e) = a.as_expression() {
                    self.expr(e)?;
                }
            }
            return Ok(Some(args.len() as u32));
        }
        self.emit(Op::NewArray(0));
        for a in args {
            match a {
                Argument::SpreadElement(s) => {
                    self.expr(&s.argument)?;
                    self.pos = s.span.start;
                    self.emit(Op::ArraySpread);
                }
                other => {
                    if let Some(e) = other.as_expression() {
                        self.expr(e)?;
                        self.emit(Op::ArrayPush);
                    }
                }
            }
        }
        Ok(None)
    }

    /// `delete`: a member expression deletes, optionally; an identifier fails when it runs, as in the reference;
    /// anything else is evaluated and gives true.
    fn delete(&mut self, argument: &'a Expression<'a>) -> R<()> {
        let argument = if self.typescript {
            unwrap_ts_expr(argument)
        } else {
            argument.without_parentheses()
        };
        if let Expression::Identifier(id) = argument {
            let msg = self.str_const("Only data fields may be deleted.");
            self.pos = id.span.start;
            self.emit(Op::ThrowType(msg));
            return Ok(());
        }
        let member = match argument {
            Expression::ChainExpression(c) => match &c.expression {
                ChainElement::TSNonNullExpression(t) if self.typescript => {
                    unwrap_ts_expr(&t.expression).as_member_expression()
                }
                other => other.as_member_expression(),
            },
            other => other.as_member_expression(),
        };
        let Some(member) = member else {
            self.expr(argument)?;
            self.emit(Op::Pop);
            self.emit(Op::True);
            return Ok(());
        };
        if let Some(m) = Self::super_member(Some(member)) {
            return self.super_delete(m);
        }
        self.chains.push(Vec::new());
        match member {
            MemberExpression::StaticMemberExpression(m) => {
                self.expr(&m.object)?;
                if m.optional {
                    self.opt_chain();
                }
                let a = self.atom(m.property.name.as_str());
                self.pos = m.span.start;
                self.emit_member(Op::DelProp(a), &m.object, None);
            }
            MemberExpression::ComputedMemberExpression(m) => {
                self.expr(&m.object)?;
                if m.optional {
                    self.opt_chain();
                }
                self.expr(&m.expression)?;
                self.pos = m.span.start;
                self.emit_member(Op::DelElem, &m.object, Some(&m.expression));
            }
            MemberExpression::PrivateFieldExpression(p) => {
                return Err(unsupported("Private fields", p.span));
            }
        }
        // A short-circuited chain deletes nothing and gives true.
        let patches = self.chains.pop().unwrap_or_default();
        if !patches.is_empty() {
            let end = self.emit(Op::Jump(0));
            for p in patches {
                self.patch(p);
            }
            self.emit(Op::Pop);
            self.emit(Op::True);
            self.patch(end);
        }
        Ok(())
    }

    fn call(&mut self, c: &'a CallExpression<'a>) -> R<()> {
        if self.internal
            && let Expression::Identifier(id) = &c.callee
            && !c.optional
            && c.arguments.iter().all(|a| a.as_expression().is_some())
        {
            let args: Vec<&Expression> = c
                .arguments
                .iter()
                .filter_map(|a| a.as_expression())
                .collect();
            match (id.name.as_str(), args.as_slice()) {
                ("$Call", [f, this, rest @ ..]) => {
                    self.expr(f)?;
                    self.expr(this)?;
                    for a in rest {
                        self.expr(a)?;
                    }
                    self.emit(Op::Call(rest.len() as u32));
                    return Ok(());
                }
                ("$ArraySet", [array, index, value]) => {
                    self.expr(array)?;
                    self.expr(index)?;
                    self.emit(Op::WriteKey);
                    self.expr(value)?;
                    self.emit(Op::SetElem);
                    return Ok(());
                }
                _ => {}
            }
        }
        let callee_expr = if self.typescript {
            unwrap_ts_expr(&c.callee)
        } else {
            &c.callee
        };
        match callee_expr {
            callee if Self::super_member(callee.as_member_expression()).is_some() => {
                if let Some(m) = callee.as_member_expression() {
                    self.super_get(m, true)?;
                }
            }
            Expression::StaticMemberExpression(m) => {
                self.expr(&m.object)?;
                if m.optional {
                    self.opt_chain();
                }
                let a = self.atom(m.property.name.as_str());
                self.emit_member(Op::GetMethod(a, 0), &m.object, None);
            }
            Expression::ComputedMemberExpression(m) => {
                self.expr(&m.object)?;
                if m.optional {
                    self.opt_chain();
                }
                self.emit(Op::Dup);
                self.elem_key(&m.object, &m.expression)?;
                self.emit(Op::Swap);
            }
            Expression::Super(_) => return self.super_call(c),
            callee => {
                self.expr(callee)?;
                self.emit(Op::Undef);
            }
        }
        if c.optional {
            let j = self.emit(Op::OptCall(0));
            if let Some(ch) = self.chains.last_mut() {
                ch.push(j);
            }
        }
        self.pos = c.span.start;
        let argc = self.args(&c.arguments)?;
        self.pos = c.span.start;
        let at = match argc {
            Some(argc) => self.emit(Op::Call(argc)),
            None => self.emit(Op::CallSpread),
        };
        self.name_callee(at, callee_expr);
        // A callee that isn't a function fails at the callee, which the reference's node has without parentheses.
        let callee = c.callee.without_parentheses().span().start;
        if callee != self.pos {
            self.f().sites.push((at as u32, [callee, callee]));
        }
        Ok(())
    }

    /// Notes how the call or `new` at `at` names its callee in errors, when it can be named.
    fn name_callee(&mut self, at: usize, callee: &Expression) {
        if let Some(name) = callee_name(callee, &|n| self.real_name(n)) {
            self.f().callees.push((at as u32, name.into()));
        }
    }

    fn unary(&mut self, u: &'a UnaryExpression<'a>) -> R<()> {
        match u.operator {
            UnaryOperator::Typeof => {
                let arg = if self.typescript {
                    unwrap_ts_expr(&u.argument)
                } else {
                    &u.argument
                };
                if let Expression::Identifier(id) = arg
                    && self.ident_symbol(id).is_none()
                    && id.name.as_str() != "undefined"
                    && id.name.as_str() != "arguments"
                {
                    let g = self.global_slot(id.name.as_str());
                    self.emit(Op::TypeofGlobal(g));
                    return Ok(());
                }
                self.expr(&u.argument)?;
                self.emit(Op::Typeof);
            }
            UnaryOperator::Delete => self.delete(&u.argument)?,
            UnaryOperator::Void => {
                self.expr(&u.argument)?;
                self.emit(Op::Pop);
                self.emit(Op::Undef);
            }
            op => {
                if let (UnaryOperator::UnaryNegation, Expression::NumericLiteral(n)) =
                    (op, &u.argument)
                {
                    self.push_num(-n.value);
                    return Ok(());
                }
                self.expr(&u.argument)?;
                self.emit(match op {
                    UnaryOperator::UnaryPlus => Op::ToNumber,
                    UnaryOperator::UnaryNegation => Op::Neg,
                    UnaryOperator::LogicalNot => Op::Not,
                    _ => Op::BitNot,
                });
            }
        }
        Ok(())
    }

    fn assignment(&mut self, a: &'a AssignmentExpression<'a>) -> R<()> {
        let op = a.operator;
        if op == AssignmentOperator::Assign
            && matches!(
                &a.left,
                AssignmentTarget::ArrayAssignmentTarget(_)
                    | AssignmentTarget::ObjectAssignmentTarget(_)
            )
        {
            self.expr(&a.right)?;
            self.emit(Op::Dup);
            return self.assign_target(&a.left);
        }
        let target = a
            .left
            .as_simple_assignment_target()
            .and_then(|t| unwrap_simple_target(t, self.typescript));
        if let Some(UnwrappedTarget::Member(m)) = target
            && let Some(m) = Self::super_member(Some(m))
        {
            return self.super_assign(m, a);
        }
        if op == AssignmentOperator::Assign {
            return match target {
                Some(UnwrappedTarget::Ident(id)) => {
                    self.expr_named(&a.right, Some(id.name.as_str()))?;
                    self.emit(Op::Dup);
                    self.store_ident(id)
                }
                Some(UnwrappedTarget::Member(MemberExpression::StaticMemberExpression(m))) => {
                    self.expr(&m.object)?;
                    self.expr(&a.right)?;
                    let at = self.atom(m.property.name.as_str());
                    self.emit_member(Op::SetProp(at, 0), &m.object, None);
                    Ok(())
                }
                Some(UnwrappedTarget::Member(MemberExpression::ComputedMemberExpression(m))) => {
                    self.expr(&m.object)?;
                    self.expr(&m.expression)?;
                    self.emit_member(Op::WriteKey, &m.object, Some(&m.expression));
                    self.expr(&a.right)?;
                    self.emit_member(Op::SetElem, &m.object, Some(&m.expression));
                    Ok(())
                }
                _ => Err(unsupported("This assignment target", a.left.span())),
            };
        }
        let logical = match op {
            AssignmentOperator::LogicalAnd => Some(Op::JumpIfFalseKeep(0)),
            AssignmentOperator::LogicalOr => Some(Op::JumpIfTrueKeep(0)),
            AssignmentOperator::LogicalNullish => Some(Op::JumpIfNotNullishKeep(0)),
            _ => None,
        };
        match target {
            Some(UnwrappedTarget::Ident(id)) => {
                if let Some(jop) = logical {
                    self.load_ident(id)?;
                    let j = self.emit(jop);
                    self.expr_named(&a.right, Some(id.name.as_str()))?;
                    self.emit(Op::Dup);
                    self.store_ident(id)?;
                    self.patch(j);
                    return Ok(());
                }
                self.load_ident(id)?;
                self.expr(&a.right)?;
                self.emit(compound_op(op));
                self.emit(Op::Dup);
                self.store_ident(id)
            }
            Some(UnwrappedTarget::Member(MemberExpression::StaticMemberExpression(m))) => {
                let at = self.atom(m.property.name.as_str());
                self.expr(&m.object)?;
                self.emit(Op::Dup);
                self.emit_member(Op::GetPropW(at), &m.object, None);
                if let Some(jop) = logical {
                    let j = self.emit(jop);
                    self.expr(&a.right)?;
                    self.emit_member(Op::SetProp(at, 0), &m.object, None);
                    let end = self.emit(Op::Jump(0));
                    self.patch(j);
                    self.emit(Op::Swap);
                    self.emit(Op::Pop);
                    self.patch(end);
                    return Ok(());
                }
                self.expr(&a.right)?;
                self.emit(compound_op(op));
                self.emit_member(Op::SetProp(at, 0), &m.object, None);
                Ok(())
            }
            Some(UnwrappedTarget::Member(MemberExpression::ComputedMemberExpression(m))) => {
                self.expr(&m.object)?;
                self.expr(&m.expression)?;
                self.emit_member(Op::WriteKey, &m.object, Some(&m.expression));
                self.emit(Op::Dup2);
                self.emit_member(Op::GetElem, &m.object, Some(&m.expression));
                if let Some(jop) = logical {
                    let j = self.emit(jop);
                    self.expr(&a.right)?;
                    self.emit_member(Op::SetElem, &m.object, Some(&m.expression));
                    let end = self.emit(Op::Jump(0));
                    self.patch(j);
                    self.emit(Op::Rot3);
                    self.emit(Op::Pop);
                    self.emit(Op::Pop);
                    self.patch(end);
                    return Ok(());
                }
                self.expr(&a.right)?;
                self.emit(compound_op(op));
                self.emit_member(Op::SetElem, &m.object, Some(&m.expression));
                Ok(())
            }
            _ => Err(unsupported("This assignment target", a.left.span())),
        }
    }

    fn update(&mut self, u: &'a UpdateExpression<'a>) -> R<()> {
        let step = if u.operator == UpdateOperator::Increment {
            Op::Inc
        } else {
            Op::Dec
        };
        match unwrap_simple_target(&u.argument, self.typescript) {
            Some(UnwrappedTarget::Ident(id)) => {
                self.load_ident(id)?;
                if u.prefix {
                    self.emit(step);
                    self.emit(Op::Dup);
                } else {
                    self.emit(Op::ToNumeric);
                    self.emit(Op::Dup);
                    self.emit(step);
                }
                self.store_ident(id)
            }
            Some(UnwrappedTarget::Member(m)) if Self::super_member(Some(m)).is_some() => {
                self.super_update(m, u)
            }
            Some(UnwrappedTarget::Member(MemberExpression::StaticMemberExpression(m))) => {
                let at = self.atom(m.property.name.as_str());
                self.expr(&m.object)?;
                self.emit(Op::Dup);
                self.emit_member(Op::GetPropW(at), &m.object, None);
                if u.prefix {
                    self.emit(step);
                    self.emit_member(Op::SetProp(at, 0), &m.object, None);
                } else {
                    self.emit(Op::ToNumeric);
                    self.emit(Op::Dup);
                    self.emit(Op::Rot3);
                    self.emit(step);
                    self.emit_member(Op::SetProp(at, 0), &m.object, None);
                    self.emit(Op::Pop);
                }
                Ok(())
            }
            Some(UnwrappedTarget::Member(MemberExpression::ComputedMemberExpression(m))) => {
                self.expr(&m.object)?;
                self.expr(&m.expression)?;
                self.emit_member(Op::WriteKey, &m.object, Some(&m.expression));
                self.emit(Op::Dup2);
                self.emit_member(Op::GetElem, &m.object, Some(&m.expression));
                if u.prefix {
                    self.emit(step);
                    self.emit_member(Op::SetElem, &m.object, Some(&m.expression));
                } else {
                    let t = self.new_local();
                    self.emit(Op::ToNumeric);
                    self.emit(Op::Dup);
                    self.emit(Op::SetLocal(t));
                    self.emit(step);
                    self.emit_member(Op::SetElem, &m.object, Some(&m.expression));
                    self.emit(Op::Pop);
                    self.emit(Op::GetLocal(t));
                }
                Ok(())
            }
            _ => Err(unsupported("This update target", u.argument.span())),
        }
    }
}

enum KeyRef {
    Static(String),
    Local(u32),
}

enum FnBody<'a> {
    Block(&'a FunctionBody<'a>),
    Expr(&'a Expression<'a>),
    /// A class without a constructor of its own: `constructor() {}`, or `constructor(...args) { super(...args) }`.
    DefaultCtor(u32),
    /// A class's field initializer: defines the fields on `this`, in order.
    Fields(Vec<&'a PropertyDefinition<'a>>, u32),
}

struct FnSpec<'a, 'n> {
    name: &'n str,
    params: Option<&'a FormalParameters<'a>>,
    /// A class constructor (`CLASS_BASE`, `CLASS_DERIVED`) and whether its class has instance fields.
    class: u8,
    fields: bool,
    method: bool,
    body: FnBody<'a>,
    scope: Option<ScopeId>,
    is_async: bool,
    is_generator: bool,
    is_arrow: bool,
    self_sym: Option<SymbolId>,
    /// The function's source text, as `Function.prototype.toString` returns it (see `FuncProto::text`).
    text: Option<[u32; 2]>,
    /// Earliest source offset in the immediate parent function at which this closure can execute.
    min_call_pos: u32,
}

impl<'a> FnState<'a> {
    fn new(is_arrow: bool) -> Self {
        FnState {
            code: Vec::new(),
            pos: Vec::new(),
            nlocals: 0,
            captures: Vec::new(),
            upval_of: FxHashMap::default(),
            args_store: None,
            args_upval: None,
            controls: Vec::new(),
            is_arrow,
            is_async: false,
            is_generator: false,
            needs_extra: false,
            callees: Vec::new(),
            sites: Vec::new(),
            barrier: 0,
            class: 0,
            fields: false,
            method: false,
            this_store: None,
            this_upval: None,
            new_target: 0,
            home: false,
            min_call_pos: 0,
        }
    }
}

/// How the reference names a callee, like native engines: identifiers, member chains with plain keys, and calls of
/// those (`search(...).catch`). A chain with any other link has no name.
fn callee_name(e: &Expression, real: &dyn Fn(&str) -> &str) -> Option<String> {
    match e {
        Expression::Identifier(id) => Some(real(id.name.as_str()).to_owned()),
        Expression::CallExpression(c) => Some(format!("{}(...)", callee_name(&c.callee, real)?)),
        Expression::StaticMemberExpression(m) => Some(format!(
            "{}.{}",
            callee_name(&m.object, real)?,
            m.property.name
        )),
        Expression::ComputedMemberExpression(m) => match &m.expression {
            Expression::StringLiteral(s) => Some(format!(
                "{}.{}",
                callee_name(&m.object, real)?,
                js_str(&s.value)
            )),
            _ => None,
        },
        _ => None,
    }
}

fn m_as_expr<'x, 'a>(m: &'x MemberExpression<'a>) -> &'x Expression<'a> {
    m.as_expression()
}

fn js_str(s: &oxc_str::JSStr) -> String {
    match s.as_str() {
        Some(t) => crate::strings::external_text(t.to_owned()),
        None => crate::strings::from_units(&s.encode_utf16().collect::<Vec<u16>>()),
    }
}

fn static_key(key: &PropertyKey, computed: bool) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) if !computed => Some(id.name.as_str().to_owned()),
        PropertyKey::StringLiteral(s) => Some(js_str(&s.value)),
        PropertyKey::NumericLiteral(n) => Some(num_to_string(n.value)),
        PropertyKey::BigIntLiteral(b) => Some(b.value.as_str().to_owned()),
        _ => None,
    }
}

fn pattern_name<'x>(p: &'x BindingPattern) -> Option<&'x str> {
    match p {
        BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
        _ => None,
    }
}

fn is_builtin_global(name: &str) -> bool {
    crate::host::GLOBAL_NAMES.contains(&name)
}

fn binary_op(op: BinaryOperator) -> Op {
    match op {
        BinaryOperator::Equality => Op::Eq,
        BinaryOperator::Inequality => Op::Ne,
        BinaryOperator::StrictEquality => Op::StrictEq,
        BinaryOperator::StrictInequality => Op::StrictNe,
        BinaryOperator::LessThan => Op::Lt,
        BinaryOperator::LessEqualThan => Op::Le,
        BinaryOperator::GreaterThan => Op::Gt,
        BinaryOperator::GreaterEqualThan => Op::Ge,
        BinaryOperator::Addition => Op::Add,
        BinaryOperator::Subtraction => Op::Sub,
        BinaryOperator::Multiplication => Op::Mul,
        BinaryOperator::Division => Op::Div,
        BinaryOperator::Remainder => Op::Mod,
        BinaryOperator::Exponential => Op::Pow,
        BinaryOperator::ShiftLeft => Op::Shl,
        BinaryOperator::ShiftRight => Op::Shr,
        BinaryOperator::ShiftRightZeroFill => Op::UShr,
        BinaryOperator::BitwiseOR => Op::BitOr,
        BinaryOperator::BitwiseXOR => Op::BitXor,
        BinaryOperator::BitwiseAnd => Op::BitAnd,
        BinaryOperator::In => Op::In,
        BinaryOperator::Instanceof => Op::InstanceOf,
    }
}

fn compound_op(op: AssignmentOperator) -> Op {
    match op {
        AssignmentOperator::Addition => Op::Add,
        AssignmentOperator::Subtraction => Op::Sub,
        AssignmentOperator::Multiplication => Op::Mul,
        AssignmentOperator::Division => Op::Div,
        AssignmentOperator::Remainder => Op::Mod,
        AssignmentOperator::Exponential => Op::Pow,
        AssignmentOperator::ShiftLeft => Op::Shl,
        AssignmentOperator::ShiftRight => Op::Shr,
        AssignmentOperator::ShiftRightZeroFill => Op::UShr,
        AssignmentOperator::BitwiseOR => Op::BitOr,
        AssignmentOperator::BitwiseXOR => Op::BitXor,
        AssignmentOperator::BitwiseAnd => Op::BitAnd,
        _ => Op::Nop,
    }
}

// ---------- classes ----------

/// A class element the reference compiles: a method, an accessor or a field, with a plain or computed name.
fn supported_member(m: &ClassElement, typescript: bool) -> bool {
    if typescript && is_erased_member(m) {
        return true;
    }
    let (key, computed) = match m {
        ClassElement::MethodDefinition(d) => (&d.key, d.computed),
        ClassElement::PropertyDefinition(d) => (&d.key, d.computed),
        _ => return false,
    };
    computed
        || matches!(
            key,
            PropertyKey::StaticIdentifier(_)
                | PropertyKey::StringLiteral(_)
                | PropertyKey::NumericLiteral(_)
                | PropertyKey::BigIntLiteral(_)
        )
}

/// What an unsupported class element is called in the error (the reference's `classSyntaxName`).
fn class_syntax_name(m: &ClassElement) -> &'static str {
    match m {
        ClassElement::StaticBlock(_) => "StaticBlock",
        ClassElement::MethodDefinition(d) => {
            if matches!(d.key, PropertyKey::PrivateIdentifier(_)) {
                "PrivateIdentifier"
            } else if d.kind == MethodDefinitionKind::Get {
                "Getter"
            } else if d.kind == MethodDefinitionKind::Set {
                "Setter"
            } else if d.computed {
                "ComputedClassMember"
            } else if d.value.r#async {
                "AsyncMethod"
            } else {
                "GeneratorMethod"
            }
        }
        ClassElement::PropertyDefinition(d) => {
            if matches!(d.key, PropertyKey::PrivateIdentifier(_)) {
                "PrivateIdentifier"
            } else if d.computed {
                "ComputedClassMember"
            } else {
                "PropertyDefinition"
            }
        }
        _ => "ClassHeritage",
    }
}

/// NamedEvaluation: whether `e` is an anonymous function or class definition, which takes the name it is given.
fn is_anonymous_fn(e: &Expression, typescript: bool) -> bool {
    let e = if typescript { unwrap_ts_expr(e) } else { e };
    match e {
        Expression::ArrowFunctionExpression(_) => true,
        Expression::FunctionExpression(f) => f.id.is_none(),
        Expression::ClassExpression(c) => c.id.is_none(),
        _ => false,
    }
}

impl<'a, 's> Compiler<'a, 's> {
    /// Notes the class field initializers, whose references come from a function of their own.
    fn find_field_values(&mut self, program: &oxc_ast::ast::Program) {
        struct Fields {
            spans: Vec<oxc_span::Span>,
            typescript: bool,
        }
        impl<'a> Visit<'a> for Fields {
            fn visit_property_definition(&mut self, it: &PropertyDefinition<'a>) {
                if self.typescript
                    && (it.declare
                        || it.r#type == PropertyDefinitionType::TSAbstractPropertyDefinition)
                {
                    return;
                }
                if let Some(v) = &it.value {
                    self.spans.push(v.span());
                }
                walk::walk_property_definition(self, it);
            }
        }
        let mut f = Fields {
            spans: Vec::new(),
            typescript: self.typescript,
        };
        f.visit_program(program);
        self.field_values = f.spans;
    }

    /// Whether a reference at `at` is in a field initializer that its declaration at `decl` is not in.
    fn in_other_field(&self, at: u32, decl: u32) -> bool {
        self.field_values
            .iter()
            .any(|v| v.start <= at && at < v.end && !(v.start <= decl && decl < v.end))
    }

    /// A binding the compiler makes, as a cell of the running function.
    fn pseudo_binding(&mut self, name: &str, tdz: bool) -> (SymbolId, u32) {
        let s = SymbolId::from_usize(self.scoping.symbols_len() + self.pseudo);
        self.pseudo += 1;
        let c = self.new_cell();
        let name = self.atom(name);
        self.syms.insert(
            s,
            SymInfo {
                depth: self.depth(),
                store: Store::Cell(c),
                tdz,
                is_const: true,
                decl_end: u32::MAX,
                switch_scoped: false,
                name,
            },
        );
        (s, c)
    }

    /// `this`: a derived constructor's binding (also from its arrows), checked for `super()`, or the frame's.
    fn emit_this(&mut self) -> R<()> {
        let Some(d) = self.fns.iter().rposition(|f| !f.is_arrow) else {
            self.emit(Op::This);
            return Ok(());
        };
        let Some(store) = self.fns[d].this_store else {
            self.emit(Op::This);
            return Ok(());
        };
        let name = self.atom("this");
        if d == self.depth() {
            match store {
                Store::Cell(c) => self.emit(Op::GetCellChk(c, name)),
                Store::Local(l) => self.emit(Op::GetLocalChk(l, name)),
            };
            return Ok(());
        }
        let u = self.resolve_this_upval(self.depth())?;
        self.emit(Op::GetUpvalChk(u, name));
        Ok(())
    }

    fn resolve_this_upval(&mut self, depth: usize) -> R<u32> {
        if let Some(u) = self.fns[depth].this_upval {
            return Ok(u);
        }
        let parent = depth - 1;
        let cap = if self.fns[parent].is_arrow {
            Capture::Upval(self.resolve_this_upval(parent)?)
        } else {
            match self.fns[parent].this_store {
                Some(Store::Cell(c)) => Capture::Cell(c),
                _ => {
                    return Err(CompileError {
                        kind: DiagnosticKind::ExecutionFailure,
                        message: "internal: a captured this has no cell".into(),
                        offset: Some(self.pos),
                    });
                }
            }
        };
        let f = &mut self.fns[depth];
        f.captures.push(cap);
        let i = f.captures.len() as u32 - 1;
        f.this_upval = Some(i);
        Ok(i)
    }

    /// Before a class constructor's `return`: `[v] -> [result]` by the return rules.
    fn ctor_result(&mut self) {
        let class = self.f().class;
        if class == 0 {
            return;
        }
        match self.f().this_store {
            Some(Store::Cell(c)) => self.emit(Op::GetCell(c)),
            Some(Store::Local(l)) => self.emit(Op::GetLocal(l)),
            None => self.emit(Op::This),
        };
        self.emit(Op::CtorReturn(class == CLASS_DERIVED));
    }

    fn class_declaration(&mut self, c: &'a Class<'a>) -> R<()> {
        if c.body
            .body
            .iter()
            .any(|m| !supported_member(m, self.typescript))
        {
            return self.compile_class(c, None);
        }
        self.compile_class(c, None)?;
        match c.id.as_ref().and_then(|id| id.symbol_id.get()) {
            Some(s) => self.store_symbol(s, BindMode::Init, c.span.start),
            None => {
                self.emit(Op::Pop);
                Ok(())
            }
        }
    }

    /// A class definition, which leaves its constructor on the stack (see `classes.rs`). `name` is an anonymous
    /// class's NamedEvaluation name.
    fn compile_class(&mut self, c: &'a Class<'a>, name: Option<&str>) -> R<()> {
        if let Some(m) = c
            .body
            .body
            .iter()
            .find(|m| !supported_member(m, self.typescript))
        {
            return self.throw_syntax(class_syntax_name(m), m.span());
        }
        let saved_pos = self.pos;
        self.pos = c.span.start;
        // The class's own name inside it: an immutable binding, in its TDZ until the class is defined.
        let mut restore = None;
        let inner = match &c.id {
            Some(id) => {
                let (ps, cell) = self.pseudo_binding(id.name.as_str(), true);
                self.emit(Op::NewCell(cell));
                self.emit(Op::Uninit);
                self.emit(Op::SetCell(cell));
                if let Some(s) = id.symbol_id.get() {
                    restore = Some((s, self.class_inner.insert(s, ps)));
                }
                Some(cell)
            }
            None => None,
        };
        let ts = self.typescript;
        // A computed field's key is evaluated once, in order, into a binding of its own.
        for m in &c.body.body {
            if ts && is_erased_member(m) {
                continue;
            }
            if let ClassElement::PropertyDefinition(p) = m
                && p.computed
            {
                let (ps, cell) = self.pseudo_binding("%key", false);
                self.emit(Op::NewCell(cell));
                self.field_keys.insert(p.span.start, ps);
            }
        }
        let heritage = c.heritage.as_ref().map(|h| &h.expression);
        let derived = heritage.is_some();
        if let Some(sc) = heritage {
            self.expr(sc)?;
        }
        let ctor = c.body.body.iter().find_map(|m| match m {
            ClassElement::MethodDefinition(d)
                if d.kind == MethodDefinitionKind::Constructor && !(ts && is_erased_member(m)) =>
            {
                Some(d)
            }
            _ => None,
        });
        let instance: Vec<&'a PropertyDefinition<'a>> = c
            .body
            .body
            .iter()
            .filter_map(|m| match m {
                ClassElement::PropertyDefinition(p)
                    if !p.r#static && !(ts && is_erased_member(m)) =>
                {
                    Some(&**p)
                }
                _ => None,
            })
            .collect();
        let statics: Vec<&'a PropertyDefinition<'a>> = c
            .body
            .body
            .iter()
            .filter_map(|m| match m {
                ClassElement::PropertyDefinition(p)
                    if p.r#static && !(ts && is_erased_member(m)) =>
                {
                    Some(&**p)
                }
                _ => None,
            })
            .collect();
        let class_name =
            c.id.as_ref()
                .map(|id| id.name.as_str())
                .or(name)
                .unwrap_or("");
        let class = if derived { CLASS_DERIVED } else { CLASS_BASE };
        let fields = !instance.is_empty();
        let idx = match ctor {
            Some(d) => {
                let Some(body) = &d.value.body else {
                    return Err(unsupported("Function declarations without a body", d.span));
                };
                self.compile_function(FnSpec {
                    name: class_name,
                    params: Some(&d.value.params),
                    class,
                    fields,
                    method: true,
                    body: FnBody::Block(body),
                    scope: d.value.scope_id.get(),
                    is_async: false,
                    is_generator: false,
                    is_arrow: false,
                    self_sym: None,
                    text: Some([c.span.start, c.span.end]),
                    min_call_pos: c.span.start,
                })?
            }
            None => self.compile_function(FnSpec {
                name: class_name,
                params: None,
                class,
                fields,
                method: true,
                body: FnBody::DefaultCtor(c.span.start),
                scope: None,
                is_async: false,
                is_generator: false,
                is_arrow: false,
                self_sym: None,
                text: Some([c.span.start, c.span.end]),
                min_call_pos: c.span.start,
            })?,
        };
        self.pos = c.span.start;
        self.emit(Op::Closure(idx));
        let at = heritage.map_or(c.span.start, |s| s.without_parentheses().span().start);
        self.emit_at(at, Op::Class(derived));
        for m in &c.body.body {
            if ts && is_erased_member(m) {
                continue;
            }
            match m {
                ClassElement::PropertyDefinition(p) if p.computed => {
                    let Some(e) = p.key.as_expression() else {
                        continue;
                    };
                    self.expr(e)?;
                    self.emit_at(e.without_parentheses().span().start, Op::ToKey);
                    if let Some(s) = self.field_keys.get(&p.span.start).copied() {
                        self.store_symbol(s, BindMode::Init, p.span.start)?;
                    }
                }
                ClassElement::MethodDefinition(d)
                    if d.kind != MethodDefinitionKind::Constructor =>
                {
                    let key = if d.computed {
                        let Some(e) = d.key.as_expression() else {
                            continue;
                        };
                        self.expr(e)?;
                        self.emit_at(e.without_parentheses().span().start, Op::ToKey);
                        0
                    } else {
                        let k = static_key(&d.key, false).unwrap_or_default();
                        self.atom(&k)
                    };
                    let kind = match d.kind {
                        MethodDefinitionKind::Get => 4,
                        MethodDefinitionKind::Set => 8,
                        _ => 0,
                    };
                    let flags = u8::from(d.r#static) | if d.computed { 2 } else { 0 } | kind;
                    self.pos = d.span.start;
                    // `static` and TypeScript modifiers belong to the class element, not the method, so the text starts after them.
                    let start = match d.r#static || ts {
                        true => {
                            skip_method_modifiers(self.source, d.span.start, d.key.span().start)
                        }
                        false => d.span.start,
                    };
                    self.closure_for_method(&d.value, "", [start, d.span.end])?;
                    self.pos = d.span.start;
                    self.emit(Op::DefineMethod(key, flags));
                }
                _ => {}
            }
        }
        if fields {
            let idx = self.compile_function(FnSpec {
                name: "<instance_members_initializer>",
                params: None,
                class: 0,
                fields: false,
                method: true,
                body: FnBody::Fields(instance, c.span.start),
                scope: None,
                is_async: false,
                is_generator: false,
                is_arrow: false,
                self_sym: None,
                text: None,
                min_call_pos: c.span.start,
            })?;
            self.pos = c.span.start;
            self.emit(Op::Closure(idx));
            self.emit(Op::SetFields);
        }
        self.pos = c.span.start;
        self.emit(Op::Pop);
        if let Some(cell) = inner {
            self.emit(Op::Dup);
            self.emit(Op::SetCell(cell));
        }
        if !statics.is_empty() {
            let idx = self.compile_function(FnSpec {
                name: "<static_initializer>",
                params: None,
                class: 0,
                fields: false,
                method: true,
                body: FnBody::Fields(statics, c.span.start),
                scope: None,
                is_async: false,
                is_generator: false,
                is_arrow: false,
                self_sym: None,
                text: None,
                min_call_pos: c.span.start,
            })?;
            self.pos = c.span.start;
            self.emit(Op::Dup);
            self.emit(Op::Closure(idx));
            self.emit(Op::InitStatic);
            self.emit(Op::Pop);
        }
        if let Some((s, old)) = restore {
            match old {
                Some(o) => self.class_inner.insert(s, o),
                None => self.class_inner.remove(&s),
            };
        }
        self.pos = saved_pos;
        Ok(())
    }

    /// A method's closure: a function that may use `super`.
    fn closure_for_method(&mut self, f: &'a Function<'a>, name: &str, text: [u32; 2]) -> R<()> {
        let Some(body) = &f.body else {
            return Err(unsupported("Function declarations without a body", f.span));
        };
        let idx = self.compile_function(FnSpec {
            name,
            params: Some(&f.params),
            class: 0,
            fields: false,
            method: true,
            body: FnBody::Block(body),
            scope: f.scope_id.get(),
            is_async: f.r#async,
            is_generator: f.generator,
            is_arrow: false,
            self_sym: None,
            text: Some(text),
            min_call_pos: f.span.start,
        })?;
        self.emit(Op::Closure(idx));
        Ok(())
    }

    /// One field in a field initializer, `[this] -> [this]`.
    fn class_field(&mut self, p: &'a PropertyDefinition<'a>) -> R<()> {
        self.pos = p.span.start;
        if let Some(s) = self.field_keys.get(&p.span.start).copied() {
            self.load_symbol(s, p.span.start)?;
            match &p.value {
                Some(v) => {
                    self.expr(v)?;
                    if is_anonymous_fn(v, self.typescript) {
                        self.emit_at(v.span().start, Op::NameByKey(0));
                    }
                }
                None => {
                    self.emit(Op::Undef);
                }
            }
            self.pos = p.span.start;
            self.emit(Op::DefineClassField(0, true));
            return Ok(());
        }
        let name = static_key(&p.key, false).unwrap_or_default();
        match &p.value {
            Some(v) => self.expr_named(v, Some(&name))?,
            None => {
                self.emit(Op::Undef);
            }
        }
        let a = self.atom(&name);
        self.pos = p.span.start;
        self.emit(Op::DefineClassField(a, false));
        Ok(())
    }

    /// `super(...)` in a derived constructor.
    fn super_call(&mut self, c: &'a CallExpression<'a>) -> R<()> {
        if self.f().class != CLASS_DERIVED {
            if self.f().is_arrow {
                return self.throw_message(
                    "super() inside an arrow function is not supported. Call super() directly in the constructor.",
                    c.callee.span(),
                );
            }
            return self.throw_syntax("Super", c.callee.span());
        }
        let argc = self.args(&c.arguments)?;
        self.super_call_with(argc, c.span.start)
    }

    /// Constructs the parent with the arguments on the stack (an array when `argc` is `None`), binds `this`, then
    /// defines the instance fields: `[...] -> [instance]`.
    fn super_call_with(&mut self, argc: Option<u32>, at: u32) -> R<()> {
        self.pos = at;
        let nt = self.f().new_target;
        self.emit(Op::SuperCall(argc.unwrap_or(u32::MAX), nt));
        let Some(Store::Cell(c)) = self.f().this_store else {
            return Ok(());
        };
        self.emit(Op::GetCell(c));
        self.emit(Op::SuperBind);
        self.emit(Op::Dup);
        self.emit(Op::SetCell(c));
        if self.f().fields {
            self.emit(Op::Dup);
            self.emit(Op::InitFields);
            self.emit(Op::Pop);
        }
        Ok(())
    }

    /// An object literal's method or accessor: a method's closure, so it may use `super`.
    fn object_method(&mut self, v: &'a Expression<'a>, name: &str, text: [u32; 2]) -> R<()> {
        self.last_home = false;
        match v {
            Expression::FunctionExpression(f) => {
                self.pos = f.span.start;
                let Some(body) = &f.body else {
                    return Err(unsupported("Function declarations without a body", f.span));
                };
                let own = f.id.as_ref().map_or(name, |id| id.name.as_str());
                let idx = self.compile_function(FnSpec {
                    name: own,
                    params: Some(&f.params),
                    class: 0,
                    fields: false,
                    method: true,
                    body: FnBody::Block(body),
                    scope: f.scope_id.get(),
                    is_async: f.r#async,
                    is_generator: f.generator,
                    is_arrow: false,
                    self_sym: None,
                    text: Some(text),
                    min_call_pos: f.span.start,
                })?;
                self.emit(Op::Closure(idx));
                Ok(())
            }
            other => self.expr_named(other, Some(name)),
        }
    }

    /// Gives the method just made the object `depth` below it as its home, when it uses `super`.
    fn set_home(&mut self, depth: u32) {
        if std::mem::take(&mut self.last_home) {
            self.emit(Op::SetHome(depth));
        }
    }

    /// Throws a SyntaxError of kind UnsupportedSyntax with this message when it runs.
    fn throw_message(&mut self, message: &str, span: oxc_span::Span) -> R<()> {
        self.throw_syntax(&format!("!{message}"), span)
    }

    /// Whether `super` here is in a method (through arrows), whose home object it reads.
    fn in_method(&self) -> bool {
        self.fns
            .iter()
            .rposition(|f| !f.is_arrow)
            .is_some_and(|d| self.fns[d].method)
    }

    /// `super.x`'s base: pushes the home object and `this`. False, after the error, outside methods.
    fn super_base(&mut self, at: oxc_span::Span) -> R<bool> {
        let Some(d) = self.fns.iter().rposition(|f| !f.is_arrow) else {
            self.throw_syntax("Super", at)?;
            return Ok(false);
        };
        if !self.fns[d].method {
            self.throw_syntax("Super", at)?;
            return Ok(false);
        }
        for f in &mut self.fns[d..] {
            f.home = true;
        }
        self.emit(Op::Home);
        self.emit_this()?;
        Ok(true)
    }

    /// `super.x` or `super[k]`'s base and key: `[home, this, (key)]`; false outside methods.
    fn super_ref(&mut self, m: &'a MemberExpression<'a>) -> R<Option<(Atom, u8)>> {
        if !self.super_base(m.object().span())? {
            return Ok(None);
        }
        Ok(Some(match m {
            MemberExpression::ComputedMemberExpression(c) => {
                self.expr(&c.expression)?;
                self.emit_at(c.expression.without_parentheses().span().start, Op::ToKey);
                (0, 2)
            }
            MemberExpression::StaticMemberExpression(s) => (self.atom(s.property.name.as_str()), 0),
            MemberExpression::PrivateFieldExpression(_) => (0, 0),
        }))
    }

    /// `m` when it is a member of `super`.
    fn super_member(m: Option<&'a MemberExpression<'a>>) -> Option<&'a MemberExpression<'a>> {
        m.filter(|m| matches!(m.object(), Expression::Super(_)))
    }

    /// Reads `super.x` (`keep`: `[f, this]` for a call).
    fn super_get(&mut self, m: &'a MemberExpression<'a>, keep: bool) -> R<()> {
        let Some((a, flags)) = self.super_ref(m)? else {
            return Ok(());
        };
        self.pos = m.span().start;
        self.emit(Op::GetSuper(a, flags | u8::from(keep)));
        Ok(())
    }

    /// Stores `[home, this, (key)]` in locals for a read-modify-write of `super.x`.
    fn super_save(&mut self, flags: u8) -> Vec<u32> {
        let n = if flags & 2 != 0 { 3 } else { 2 };
        let locals: Vec<u32> = (0..n).map(|_| self.new_local()).collect();
        for l in locals.iter().rev() {
            self.emit(Op::SetLocal(*l));
        }
        locals
    }

    fn super_load(&mut self, locals: &[u32]) {
        for l in locals {
            self.emit(Op::GetLocal(*l));
        }
    }

    /// `super.x = v`, `super.x op= v` and the logical assignments.
    fn super_assign(
        &mut self,
        m: &'a MemberExpression<'a>,
        a: &'a AssignmentExpression<'a>,
    ) -> R<()> {
        let Some((key, flags)) = self.super_ref(m)? else {
            return Ok(());
        };
        let at = m.span().start;
        if a.operator == AssignmentOperator::Assign {
            self.expr(&a.right)?;
            self.pos = at;
            self.emit(Op::PutSuper(key, flags));
            return Ok(());
        }
        let base = self.super_save(flags);
        self.super_load(&base);
        self.pos = at;
        self.emit(Op::GetSuper(key, flags));
        let logical = match a.operator {
            AssignmentOperator::LogicalAnd => Some(Op::JumpIfFalseKeep(0)),
            AssignmentOperator::LogicalOr => Some(Op::JumpIfTrueKeep(0)),
            AssignmentOperator::LogicalNullish => Some(Op::JumpIfNotNullishKeep(0)),
            _ => None,
        };
        let v = self.new_local();
        if let Some(jop) = logical {
            let j = self.emit(jop);
            self.expr(&a.right)?;
            self.emit(Op::SetLocal(v));
            self.super_load(&base);
            self.emit(Op::GetLocal(v));
            self.pos = at;
            self.emit(Op::PutSuper(key, flags));
            self.patch(j);
            return Ok(());
        }
        self.expr(&a.right)?;
        self.pos = a.span.start;
        self.emit(compound_op(a.operator));
        self.emit(Op::SetLocal(v));
        self.super_load(&base);
        self.emit(Op::GetLocal(v));
        self.pos = at;
        self.emit(Op::PutSuper(key, flags));
        Ok(())
    }

    /// `super.x++` and the like.
    fn super_update(&mut self, m: &'a MemberExpression<'a>, u: &'a UpdateExpression<'a>) -> R<()> {
        let Some((key, flags)) = self.super_ref(m)? else {
            return Ok(());
        };
        let at = m.span().start;
        let base = self.super_save(flags);
        self.super_load(&base);
        self.pos = at;
        self.emit(Op::GetSuper(key, flags));
        self.emit(Op::ToNumeric);
        let old = self.new_local();
        if !u.prefix {
            self.emit(Op::Dup);
            self.emit(Op::SetLocal(old));
        }
        self.pos = u.span.start;
        self.emit(if u.operator == UpdateOperator::Increment {
            Op::Inc
        } else {
            Op::Dec
        });
        let v = self.new_local();
        self.emit(Op::SetLocal(v));
        self.super_load(&base);
        self.emit(Op::GetLocal(v));
        self.pos = at;
        self.emit(Op::PutSuper(key, flags));
        if !u.prefix {
            self.emit(Op::Pop);
            self.emit(Op::GetLocal(old));
        }
        Ok(())
    }

    /// `delete super.x` / `delete super[key]`: evaluates the reference, then throws, before the computed key's
    /// `ToPropertyKey`.
    fn super_delete(&mut self, m: &'a MemberExpression<'a>) -> R<()> {
        if !self.super_base(m.object().span())? {
            return Ok(());
        }
        if let MemberExpression::ComputedMemberExpression(c) = m {
            self.expr(&c.expression)?;
        }
        let msg = self.str_const("Unsupported reference to 'super'.");
        self.pos = m.span().start;
        self.emit(Op::ThrowReference(msg));
        Ok(())
    }

    /// A destructuring target `super.x`, which is not supported.
    fn super_target(&mut self, at: oxc_span::Span) -> R<()> {
        if self.in_method() {
            return self.throw_message("Destructuring into super.x is not supported.", at);
        }
        self.throw_syntax("Super", at)
    }
}

// ---------- erasable TypeScript ----------

/// Rejects non-erasable TypeScript syntax (`enum`, `namespace` with values, parameter properties, decorators,
/// `import =`, `export =`, angle-bracket type assertions) with `UnsupportedSyntax` at the earliest site.
fn check_unsupported_ts(program: &oxc_ast::ast::Program) -> R<()> {
    struct Check {
        first: Option<(u32, &'static str)>,
        in_ambient: bool,
    }
    impl Check {
        fn record(&mut self, at: u32, message: &'static str) {
            if self.first.is_none_or(|(prev, _)| at < prev) {
                self.first = Some((at, message));
            }
        }
    }
    impl<'a> Visit<'a> for Check {
        fn visit_decorator(&mut self, it: &Decorator<'a>) {
            self.record(it.span.start, "SyntaxError: Decorators are not supported.");
        }

        fn visit_ts_enum_declaration(&mut self, it: &TSEnumDeclaration<'a>) {
            if it.declare || self.in_ambient {
                return;
            }
            self.record(
                it.span.start,
                "SyntaxError: TypeScript enums are not supported. Use a plain object instead.",
            );
        }

        fn visit_ts_namespace_declaration(&mut self, it: &TSNamespaceDeclaration<'a>) {
            if it.declare || self.in_ambient || is_type_only_namespace(it) {
                return;
            }
            self.record(
                it.span.start,
                "SyntaxError: TypeScript namespaces with runtime values are not supported.",
            );
        }

        fn visit_ts_external_module_declaration(&mut self, it: &TSExternalModuleDeclaration<'a>) {
            if it.declare || self.in_ambient {
                return;
            }
            self.record(
                it.span.start,
                "SyntaxError: TypeScript namespaces with runtime values are not supported.",
            );
        }

        fn visit_ts_import_equals_declaration(&mut self, it: &TSImportEqualsDeclaration<'a>) {
            if self.in_ambient {
                return;
            }
            self.record(
                it.span.start,
                "SyntaxError: TypeScript 'import =' declarations are not supported.",
            );
        }

        fn visit_ts_export_assignment(&mut self, it: &TSExportAssignment<'a>) {
            if self.in_ambient {
                return;
            }
            self.record(
                it.span.start,
                "SyntaxError: TypeScript 'export =' declarations are not supported.",
            );
        }

        fn visit_ts_type_assertion(&mut self, it: &TSTypeAssertion<'a>) {
            if self.in_ambient {
                return;
            }
            self.record(
                it.span.start,
                "SyntaxError: Angle-bracket type assertions are not supported. Use 'as' instead.",
            );
        }

        fn visit_formal_parameter(&mut self, it: &FormalParameter<'a>) {
            if !self.in_ambient && (it.accessibility.is_some() || it.readonly || it.r#override) {
                self.record(
                    it.span.start,
                    "SyntaxError: TypeScript parameter properties are not supported. Declare and assign the field in the constructor instead.",
                );
            }
            walk::walk_formal_parameter(self, it);
        }

        fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
            if it.declare {
                let prev = self.in_ambient;
                self.in_ambient = true;
                walk::walk_variable_declaration(self, it);
                self.in_ambient = prev;
                return;
            }
            walk::walk_variable_declaration(self, it);
        }

        fn visit_function(&mut self, it: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
            if it.declare {
                let prev = self.in_ambient;
                self.in_ambient = true;
                walk::walk_function(self, it, flags);
                self.in_ambient = prev;
                return;
            }
            walk::walk_function(self, it, flags);
        }

        fn visit_class(&mut self, it: &Class<'a>) {
            if it.declare {
                let prev = self.in_ambient;
                self.in_ambient = true;
                walk::walk_class(self, it);
                self.in_ambient = prev;
                return;
            }
            walk::walk_class(self, it);
        }

        fn visit_ts_global_declaration(&mut self, it: &TSGlobalDeclaration<'a>) {
            let prev = self.in_ambient;
            self.in_ambient = true;
            walk::walk_ts_global_declaration(self, it);
            self.in_ambient = prev;
        }
    }
    let mut check = Check {
        first: None,
        in_ambient: false,
    };
    check.visit_program(program);
    if let Some((at, message)) = check.first {
        return Err(CompileError {
            kind: DiagnosticKind::UnsupportedSyntax,
            message: message.into(),
            offset: Some(at),
        });
    }
    Ok(())
}

/// Whether a `namespace` / `module` declaration contains only type declarations (no runtime values).
fn is_type_only_namespace(m: &TSNamespaceDeclaration) -> bool {
    if m.declare {
        return true;
    }
    match &m.body {
        TSNamespaceDeclarationBody::TSNamespaceDeclaration(inner) => is_type_only_namespace(inner),
        TSNamespaceDeclarationBody::TSModuleBlock(block) => {
            block.directives.is_empty()
                && block
                    .body
                    .iter()
                    .all(|st| matches!(st, Statement::EmptyStatement(_)) || is_erased_stmt(st))
        }
    }
}

fn is_erased_decl(d: &Declaration) -> bool {
    match d {
        Declaration::TSTypeAliasDeclaration(_)
        | Declaration::TSInterfaceDeclaration(_)
        | Declaration::TSGlobalDeclaration(_) => true,
        Declaration::TSExternalModuleDeclaration(m) => m.declare,
        Declaration::TSNamespaceDeclaration(m) => is_type_only_namespace(m),
        Declaration::TSEnumDeclaration(e) => e.declare,
        Declaration::VariableDeclaration(v) => v.declare,
        Declaration::FunctionDeclaration(f) => f.declare || f.body.is_none(),
        Declaration::ClassDeclaration(c) => c.declare,
        Declaration::TSImportEqualsDeclaration(_) => false,
    }
}

/// Whether a statement is purely type-only (erased with no runtime effect in TypeScript mode).
fn is_erased_stmt(st: &Statement) -> bool {
    if let Some(d) = st.as_declaration() {
        return is_erased_decl(d);
    }
    match st {
        Statement::TSNamespaceExportDeclaration(_) => true,
        Statement::ImportDeclaration(d) => {
            d.import_kind.is_type()
                || d.specifiers.as_ref().is_some_and(|specs| {
                    !specs.is_empty()
                        && specs.iter().all(|s| {
                            matches!(
                                s,
                                ImportDeclarationSpecifier::ImportSpecifier(x)
                                    if x.import_kind.is_type()
                            )
                        })
                })
        }
        Statement::ExportAllDeclaration(d) => d.export_kind.is_type(),
        Statement::ExportDeclaration(d) => is_erased_decl(&d.declaration),
        Statement::ExportNamedDeclaration(d) => {
            d.export_kind.is_type()
                || (!d.specifiers.is_empty()
                    && d.specifiers.iter().all(|s| s.export_kind.is_type()))
        }
        Statement::ExportFromDeclaration(d) => {
            d.export_kind.is_type()
                || (!d.specifiers.is_empty()
                    && d.specifiers.iter().all(|s| s.export_kind.is_type()))
        }
        _ => false,
    }
}

/// Whether a class element is purely type-only (erased with no runtime effect in TypeScript mode).
fn is_erased_member(m: &ClassElement) -> bool {
    match m {
        ClassElement::TSIndexSignature(_) => true,
        ClassElement::PropertyDefinition(p) => {
            p.declare || p.r#type == PropertyDefinitionType::TSAbstractPropertyDefinition
        }
        ClassElement::MethodDefinition(d) => {
            d.r#type == MethodDefinitionType::TSAbstractMethodDefinition || d.value.body.is_none()
        }
        _ => false,
    }
}

/// Unwraps erased TypeScript expression wrappers (`as`, `satisfies`, `!`, instantiation) and parens.
fn unwrap_ts_expr<'a>(mut e: &'a Expression<'a>) -> &'a Expression<'a> {
    loop {
        e = match e {
            Expression::ParenthesizedExpression(p) => &p.expression,
            Expression::TSAsExpression(t) => &t.expression,
            Expression::TSSatisfiesExpression(t) => &t.expression,
            Expression::TSNonNullExpression(t) => &t.expression,
            Expression::TSTypeAssertion(t) => &t.expression,
            Expression::TSInstantiationExpression(t) => &t.expression,
            _ => return e,
        };
    }
}

enum UnwrappedTarget<'a> {
    Ident(&'a IdentifierReference<'a>),
    Member(&'a MemberExpression<'a>),
}

fn unwrap_simple_target<'a>(
    s: &'a SimpleAssignmentTarget<'a>,
    typescript: bool,
) -> Option<UnwrappedTarget<'a>> {
    match s {
        SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => Some(UnwrappedTarget::Ident(id)),
        SimpleAssignmentTarget::StaticMemberExpression(_)
        | SimpleAssignmentTarget::ComputedMemberExpression(_) => {
            s.as_member_expression().map(UnwrappedTarget::Member)
        }
        SimpleAssignmentTarget::TSAsExpression(t) if typescript => {
            unwrap_expr_target(&t.expression, typescript)
        }
        SimpleAssignmentTarget::TSSatisfiesExpression(t) if typescript => {
            unwrap_expr_target(&t.expression, typescript)
        }
        SimpleAssignmentTarget::TSNonNullExpression(t) if typescript => {
            unwrap_expr_target(&t.expression, typescript)
        }
        SimpleAssignmentTarget::TSTypeAssertion(t) if typescript => {
            unwrap_expr_target(&t.expression, typescript)
        }
        _ => None,
    }
}

fn unwrap_expr_target<'a>(e: &'a Expression<'a>, typescript: bool) -> Option<UnwrappedTarget<'a>> {
    let e = if typescript { unwrap_ts_expr(e) } else { e };
    match e {
        Expression::Identifier(id) => Some(UnwrappedTarget::Ident(id)),
        e @ (Expression::StaticMemberExpression(_) | Expression::ComputedMemberExpression(_)) => {
            e.as_member_expression().map(UnwrappedTarget::Member)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_safe_outer_consts_and_fuses_immediates() {
        let src = r#"
            "use strict";
            const SQRT = Math.sqrt;
            const SIM_W = 96;
            const SIM_H = 60;
            const PERTURBANCE = 0.03;
            function make() {
                const buf = new Float32Array(256);
                function update() {
                    let s = 0;
                    for (let x = 0; x < SIM_W; x += 1) {
                        const row = x * SIM_W;
                        s += buf[row + SIM_W * 2] * PERTURBANCE + (SIM_H - 2);
                    }
                    return s;
                }
                return {
                    paint(u) {
                        const sx = u * SIM_W;
                        const a = buf;
                        const base = 0;
                        const hY = a[base + SIM_W * 2];
                        return sx + hY + a[base + SIM_W * 2] + SQRT(0.6 * 0.6 + 1);
                    },
                    update,
                };
            }
            return make;
        "#;
        let mut atoms = Strings::new();
        let prog =
            compile_module(src, false, &mut atoms).unwrap_or_else(|e| panic!("{}", e.message));
        let update = prog
            .protos
            .iter()
            .find(|p| atoms.text(p.name) == "update")
            .expect("update proto");
        let paint = prog
            .protos
            .iter()
            .find(|p| atoms.text(p.name) == "paint")
            .expect("paint proto");

        // Neither `update` nor `paint` may emit `GetUpvalChk` for any folded numeric `const`.
        for proto in [update, paint] {
            for op in proto.code.iter() {
                if let Op::GetUpvalChk(_, name) = *op {
                    let text = atoms.text(name);
                    assert!(
                        !matches!(text, "SIM_W" | "SIM_H" | "PERTURBANCE"),
                        "unexpected GetUpvalChk({text}) in {}",
                        atoms.text(proto.name)
                    );
                }
            }
        }
        // `update` only captures `buf`, not `SIM_W`/`SIM_H`/`PERTURBANCE`.
        assert_eq!(update.meta.captures.len(), 1);
        assert!(
            update
                .code
                .iter()
                .any(|op| matches!(op, Op::JumpUnlessI(Arith::Lt, 96, _))),
            "expected fused JumpUnlessI(Lt, 96) in update: {:?}",
            update.code
        );
        assert!(
            update
                .code
                .iter()
                .any(|op| matches!(op, Op::LocalStore(crate::bytecode::LOCAL_OP_MUL_I, _, 96))),
            "expected fused LocalStore(MUL_I, 96) in update: {:?}",
            update.code
        );
        assert!(
            update.code.iter().any(|op| matches!(op, Op::AddI(192))),
            "expected folded AddI(192) in update: {:?}",
            update.code
        );
        assert!(
            paint
                .code
                .iter()
                .any(|op| matches!(op, Op::LocalStore(crate::bytecode::LOCAL_OP_MUL_I, _, 96))),
            "expected fused LocalStore(MUL_I, 96) in paint: {:?}",
            paint.code
        );
        assert!(
            paint
                .code
                .iter()
                .any(|op| matches!(op, Op::LocalStore(crate::bytecode::LOCAL_OP_GET_ELEM, _, idx_off) if (idx_off >> 16) == 192)),
            "expected fused LocalStore(GET_ELEM, off=192) in paint: {:?}",
            paint.code
        );
        assert!(
            paint
                .code
                .iter()
                .any(|op| matches!(op, Op::GetElemLocalOff(192, _, _))),
            "expected fused GetElemLocalOff(192) in paint: {:?}",
            paint.code
        );
        // `0.6 * 0.6 + 1` folds to a single constant `1.36`.
        let expected_bits = (0.6_f64 * 0.6_f64 + 1.0_f64).to_bits();
        assert!(
            prog.consts
                .iter()
                .any(|v| matches!(v.get(), Value::Num(n) if n.to_bits() == expected_bits))
        );
    }

    #[test]
    fn keeps_upval_chk_for_early_hoisted_call() {
        let src = "g(); const X = 96; function g() { return f(); } function f() { return X; }";
        let mut atoms = Strings::new();
        let prog = compile(src, false, &mut atoms).unwrap_or_else(|e| panic!("{}", e.message));
        let f = prog
            .protos
            .iter()
            .find(|p| atoms.text(p.name) == "f")
            .expect("f proto");
        assert!(
            f.code.iter().any(|op| matches!(op, Op::GetUpvalChk(_, _))),
            "expected TDZ GetUpvalChk in f: {:?}",
            f.code
        );
    }

    #[test]
    fn canonicalizes_folded_nan_bits() {
        let mut atoms = Strings::new();
        let prog =
            compile("return 0 / 0;", false, &mut atoms).unwrap_or_else(|e| panic!("{}", e.message));
        assert!(
            prog.consts
                .iter()
                .any(|v| matches!(v.get(), Value::Num(n) if n.is_nan()))
        );
    }

    fn has_for_loop(src: &str) -> (bool, bool) {
        let mut atoms = Strings::new();
        let prog =
            compile(src, false, &mut atoms).unwrap_or_else(|e| panic!("compile: {}", e.message));
        let lt = prog
            .protos
            .iter()
            .any(|f| f.code.iter().any(|op| matches!(op, Op::ForLoopLt(_, _))));
        let le = prog
            .protos
            .iter()
            .any(|f| f.code.iter().any(|op| matches!(op, Op::ForLoopLe(_, _))));
        (lt, le)
    }

    #[test]
    fn fuses_numeric_add_one_for_loops_only_when_sound() {
        for src in [
            "function f(n) { for (let i = 0; i < n; i += 1) {} }",
            "function f(n) { for (var i = 0; i < n; i += 1) {} }",
            "function f(n) { let i; for (i = 0; i < n; i += 1) {} }",
            "function f(n) { for (let i = -3; i < n; i = i + 1) {} }",
            "function f(n) { for (let i = 0.5; i < n; i = 1 + i) {} }",
            "function f(n) { for (let i = -0, k = 1; i < n; i += 1) {} }",
        ] {
            assert_eq!(
                has_for_loop(src),
                (true, false),
                "expected ForLoopLt: {src}"
            );
        }
        assert_eq!(
            has_for_loop("function f(n) { for (let i = 0; i <= n; i += 1) {} }"),
            (false, true)
        );
        for src in [
            "function f(n) { for (let i = '0'; i < n; i += 1) {} }",
            "function f(n) { for (let i = 0n; i < n; i += 1) {} }",
            "function f(n) { for (let i = 0; i < n; i += 2) {} }",
            "function f(n) { let i = 0; for (; i < n; i += 1) {} }",
            "function f(n) { for (let i = 0; i < n; i += 1) { i = 'x'; } }",
            "function f(n) { for (let i = 0; i < n; i += 1) { [i] = ['x']; } }",
            "function f(n) { for (let i = 0; i < n; i += 1) { ({ i } = { i: 'x' }); } }",
            "function f(n) { for (let i = 0, _ = (i = 'x'); i < n; i += 1) {} }",
            "function f(n) { for (var i = 0; i < n; i += 1) { var i = 'x'; } }",
            "function f(n) { for (i = 0; i < n; i += 1) { var i = 'x'; } }",
            "function f(n) { for (var i = 0, [i] = ['x']; i < n; i += 1) {} }",
            "function f(n) { for (let i = 0; i < n; i += 1) { const g = () => i; } }",
            "function f(n) { for (const i = 0; i < n; i += 1) {} }",
        ] {
            assert_eq!(has_for_loop(src), (false, false), "must not fuse: {src}");
        }
    }
}
