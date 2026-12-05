use ruff_python_ast::visitor::{Visitor, walk_expr, walk_pattern, walk_stmt};
use ruff_python_ast::{
    Alias, Comprehension, ExceptHandler, Expr, ExprContext, Identifier, Parameters, Pattern, Stmt,
    StmtClassDef, StmtFunctionDef, TypeParam, TypeParams,
};
use ruff_text_size::{Ranged, TextRange};
use sace_model::EdgeKind;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalImport<'a> {
    pub(crate) statement: &'a Stmt,
    pub(crate) alias: &'a Alias,
}

#[derive(Debug, Default)]
struct Bindings<'a> {
    locals: BTreeSet<&'a str>,
    imports: BTreeMap<&'a str, LocalImport<'a>>,
    globals: BTreeSet<&'a str>,
    nonlocals: BTreeSet<&'a str>,
    is_class: bool,
    receiver: Option<&'a str>,
}

impl<'a> Bindings<'a> {
    fn suite(body: &'a [Stmt], parameters: Option<&'a Parameters>, is_class: bool) -> Self {
        let mut scope = Self {
            is_class,
            ..Self::default()
        };
        if let Some(parameters) = parameters {
            scope.locals.extend(
                parameters
                    .iter()
                    .map(|entry| entry.as_parameter().name.as_str()),
            );
        }
        scope.visit_body(body);
        scope
    }

    fn local(&mut self, name: &'a str) {
        self.locals.insert(name);
        self.imports.remove(name);
    }

    fn imports(&mut self, statement: &'a Stmt, aliases: &'a [Alias]) {
        for alias in aliases {
            let name = alias.name.as_str();
            if name == "*" {
                continue;
            }
            let binding = alias.asname.as_ref().map_or_else(
                || name.split('.').next().unwrap_or(name),
                Identifier::as_str,
            );
            if self.locals.insert(binding) {
                self.imports
                    .insert(binding, LocalImport { statement, alias });
            } else {
                self.imports.remove(binding);
            }
        }
    }

    fn target(&mut self, target: &'a Expr) {
        self.visit_expr(target);
    }
}

impl<'a> Visitor<'a> for Bindings<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::FunctionDef(node) => {
                self.local(node.name.as_str());
            }
            Stmt::ClassDef(node) => {
                self.local(node.name.as_str());
            }
            Stmt::Global(node) => self
                .globals
                .extend(node.names.iter().map(Identifier::as_str)),
            Stmt::Nonlocal(node) => self
                .nonlocals
                .extend(node.names.iter().map(Identifier::as_str)),
            Stmt::Import(node) => self.imports(stmt, &node.names),
            Stmt::ImportFrom(node) => self.imports(stmt, &node.names),
            _ => walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Name(node) if matches!(node.ctx, ExprContext::Store | ExprContext::Del) => {
                self.local(node.id.as_str());
            }
            // Lambda parameters and comprehension targets belong to the inner scope.
            Expr::Lambda(_) => {}
            _ => walk_expr(self, expr),
        }
    }

    fn visit_comprehension(&mut self, comprehension: &'a Comprehension) {
        self.visit_expr(&comprehension.iter);
        for condition in &comprehension.ifs {
            self.visit_expr(condition);
        }
    }

    fn visit_except_handler(&mut self, handler: &'a ExceptHandler) {
        let ExceptHandler::ExceptHandler(handler) = handler;
        if let Some(name) = &handler.name {
            self.local(name.as_str());
        }
        self.visit_body(&handler.body);
    }

    fn visit_pattern(&mut self, pattern: &'a Pattern) {
        let name = match pattern {
            Pattern::MatchAs(node) => node.name.as_ref(),
            Pattern::MatchStar(node) => node.name.as_ref(),
            Pattern::MatchMapping(node) => node.rest.as_ref(),
            _ => None,
        };
        if let Some(name) = name {
            self.local(name.as_str());
        }
        walk_pattern(self, pattern);
    }
}

#[derive(Debug)]
pub(crate) struct Access<'a> {
    pub(crate) name: &'a str,
    pub(crate) name_range: TextRange,
    pub(crate) attributes: Vec<&'a str>,
    pub(crate) kind: EdgeKind,
    pub(crate) receiver: bool,
    pub(crate) super_receiver: bool,
    pub(crate) import: Option<LocalImport<'a>>,
    pub(crate) captures_replacement: bool,
}

#[derive(Debug)]
pub(crate) struct Uses<'a> {
    pub(crate) accesses: Vec<Access<'a>>,
    pub(crate) alias_names: Vec<&'a Identifier>,
    pub(crate) global_names: Vec<&'a Identifier>,
    scopes: Vec<Bindings<'a>>,
    is_method: bool,
    replacement: Option<&'a str>,
    usage: EdgeKind,
}

impl<'a> Uses<'a> {
    pub(crate) fn of(body: &'a [Stmt], is_method: bool) -> Self {
        Self::scan(body, is_method, None)
    }

    pub(crate) fn for_rename(body: &'a [Stmt], replacement: &'a str) -> Self {
        Self::scan(body, false, Some(replacement))
    }

    fn scan(body: &'a [Stmt], is_method: bool, replacement: Option<&'a str>) -> Self {
        let mut visitor = Self {
            accesses: Vec::new(),
            alias_names: Vec::new(),
            global_names: Vec::new(),
            scopes: Vec::new(),
            is_method,
            replacement,
            usage: EdgeKind::References,
        };
        visitor.visit_body(body);
        visitor
    }

    fn binding(&self, name: &str) -> Option<&Bindings<'a>> {
        for (depth, scope) in self.scopes.iter().rev().enumerate() {
            if depth != 0 && scope.is_class {
                continue;
            }
            if scope.globals.contains(name) {
                return None;
            }
            if scope.locals.contains(name) && !scope.nonlocals.contains(name) {
                return Some(scope);
            }
        }
        None
    }

    fn record(&mut self, expr: &'a Expr) -> bool {
        let mut root = expr;
        let mut attributes = Vec::new();
        while let Expr::Attribute(attribute) = root {
            attributes.push(attribute.attr.as_str());
            root = &attribute.value;
        }
        if let Expr::Call(call) = root
            && !attributes.is_empty()
            && self.scopes.len() == 2
            && self
                .scopes
                .last()
                .is_some_and(|scope| scope.receiver.is_some())
            && call.arguments.args.is_empty()
            && call.arguments.keywords.is_empty()
            && let Expr::Name(name) = call.func.as_ref()
            && name.id.as_str() == "super"
            && self.binding("super").is_none()
        {
            attributes.reverse();
            self.accesses.push(Access {
                name: "super",
                name_range: name.range(),
                attributes,
                kind: self.usage.clone(),
                receiver: false,
                super_receiver: true,
                import: None,
                captures_replacement: false,
            });
            return true;
        }
        let Expr::Name(name) = root else { return false };
        let name_text = name.id.as_str();
        let renaming_global = self.replacement.is_some()
            && attributes.is_empty()
            && self
                .scopes
                .last()
                .is_some_and(|scope| scope.globals.contains(name_text));
        if !matches!(name.ctx, ExprContext::Load) && !renaming_global {
            return true;
        }
        let binding = self.binding(name_text);
        let receiver = binding.is_some_and(|scope| scope.receiver == Some(name_text));
        let import = binding
            .and_then(|scope| scope.imports.get(name_text))
            .copied();
        if binding.is_none() || import.is_some() || (receiver && !attributes.is_empty()) {
            attributes.reverse();
            self.accesses.push(Access {
                name: name_text,
                name_range: name.range(),
                attributes,
                kind: self.usage.clone(),
                receiver,
                super_receiver: false,
                import,
                captures_replacement: self
                    .replacement
                    .is_some_and(|replacement| self.binding(replacement).is_some()),
            });
        }
        true
    }

    fn record_call_target(&mut self, expr: &'a Expr, usage: EdgeKind) -> bool {
        let previous = std::mem::replace(&mut self.usage, usage);
        let is_name = self.record(expr);
        self.usage = previous;
        is_name
    }

    fn visit_with_usage(&mut self, expr: &'a Expr, usage: EdgeKind) {
        let previous = std::mem::replace(&mut self.usage, usage);
        self.visit_expr(expr);
        self.usage = previous;
    }

    fn push_type_params(&mut self, parameters: Option<&'a TypeParams>) {
        let mut scope = Bindings::default();
        if let Some(parameters) = parameters {
            scope
                .locals
                .extend(parameters.type_params.iter().map(|param| match param {
                    TypeParam::TypeVar(param) => param.name.as_str(),
                    TypeParam::TypeVarTuple(param) => param.name.as_str(),
                    TypeParam::ParamSpec(param) => param.name.as_str(),
                }));
        }
        self.scopes.push(scope);
        if let Some(parameters) = parameters {
            let previous = std::mem::replace(&mut self.usage, EdgeKind::TypeRef);
            self.visit_type_params(parameters);
            self.usage = previous;
        }
    }

    fn function(&mut self, node: &'a StmtFunctionDef) {
        let is_method = self.is_method && self.scopes.is_empty();
        for decorator in &node.decorator_list {
            self.visit_decorator(decorator);
        }
        self.push_type_params(node.type_params.as_deref());
        self.visit_parameters(&node.parameters);
        if let Some(returns) = &node.returns {
            self.visit_annotation(returns);
        }
        let mut scope = Bindings::suite(&node.body, Some(&node.parameters), false);
        if is_method
            && !node
                .decorator_list
                .iter()
                .any(|decorator| match &decorator.expression {
                    Expr::Name(name) => name.id.as_str() == "staticmethod",
                    Expr::Attribute(attribute) => attribute.attr.as_str() == "staticmethod",
                    _ => false,
                })
        {
            scope.receiver = node
                .parameters
                .posonlyargs
                .first()
                .or_else(|| node.parameters.args.first())
                .map(|param| param.parameter.name.as_str());
        }
        self.scopes.push(scope);
        self.visit_body(&node.body);
        self.scopes.pop();
        self.scopes.pop();
    }

    fn class(&mut self, node: &'a StmtClassDef) {
        for decorator in &node.decorator_list {
            self.visit_decorator(decorator);
        }
        self.push_type_params(node.type_params.as_deref());
        if let Some(arguments) = &node.arguments {
            for base in &arguments.args {
                self.visit_with_usage(base, EdgeKind::Extends);
            }
            for keyword in &arguments.keywords {
                self.visit_expr(&keyword.value);
            }
        }
        self.scopes.push(Bindings::suite(&node.body, None, true));
        self.visit_body(&node.body);
        self.scopes.pop();
        self.scopes.pop();
    }

    fn comprehension(
        &mut self,
        generators: &'a [Comprehension],
        values: impl IntoIterator<Item = &'a Expr>,
    ) {
        let Some((first, remaining)) = generators.split_first() else {
            return;
        };
        self.visit_expr(&first.iter);
        let mut scope = Bindings::default();
        scope.target(&first.target);
        self.scopes.push(scope);
        for check in &first.ifs {
            self.visit_expr(check);
        }
        for generator in remaining {
            self.visit_expr(&generator.iter);
            if let Some(scope) = self.scopes.last_mut() {
                scope.target(&generator.target);
            }
            for check in &generator.ifs {
                self.visit_expr(check);
            }
        }
        for value in values {
            self.visit_expr(value);
        }
        self.scopes.pop();
    }
}

impl<'a> Visitor<'a> for Uses<'a> {
    fn visit_stmt(&mut self, statement: &'a Stmt) {
        match statement {
            Stmt::FunctionDef(node) => self.function(node),
            Stmt::ClassDef(node) => self.class(node),
            Stmt::TypeAlias(node) => {
                self.push_type_params(node.type_params.as_deref());
                self.visit_annotation(&node.value);
                self.scopes.pop();
            }
            Stmt::Global(statement) => self.global_names.extend(&statement.names),
            _ => walk_stmt(self, statement),
        }
    }

    fn visit_alias(&mut self, alias: &'a Alias) {
        self.alias_names.push(&alias.name);
    }

    fn visit_annotation(&mut self, expr: &'a Expr) {
        self.visit_with_usage(expr, EdgeKind::TypeRef);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Call(call) => {
                let usage = if self.usage == EdgeKind::References {
                    EdgeKind::Calls
                } else {
                    self.usage.clone()
                };
                if self.record_call_target(&call.func, usage) {
                    self.visit_arguments(&call.arguments);
                } else {
                    walk_expr(self, expr);
                }
            }
            Expr::Lambda(lambda) => {
                if let Some(parameters) = &lambda.parameters {
                    self.visit_parameters(parameters);
                }
                let mut scope = Bindings::suite(&[], lambda.parameters.as_deref(), false);
                scope.visit_expr(&lambda.body);
                self.scopes.push(scope);
                self.visit_expr(&lambda.body);
                self.scopes.pop();
            }
            Expr::ListComp(node) => self.comprehension(&node.generators, [node.elt.as_ref()]),
            Expr::SetComp(node) => self.comprehension(&node.generators, [node.elt.as_ref()]),
            Expr::Generator(node) => self.comprehension(&node.generators, [node.elt.as_ref()]),
            Expr::DictComp(node) => self.comprehension(
                &node.generators,
                node.key.as_deref().into_iter().chain([node.value.as_ref()]),
            ),
            Expr::Name(_) | Expr::Attribute(_) => {
                if !self.record(expr) {
                    walk_expr(self, expr);
                }
            }
            _ => walk_expr(self, expr),
        }
    }
}
