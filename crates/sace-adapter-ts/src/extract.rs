use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Class, ClassElement, Comment, Declaration, ExportDefaultDeclarationKind, Expression,
    FormalParameters, Function, MethodDefinition, MethodDefinitionKind, PropertyKey, Statement,
    TSAccessibility, TSTypeAnnotation, VariableDeclaration,
};
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, SourceType, Span};
use sace_engine::SyntaxError;
use sace_host::MemberLayout;

#[derive(Debug)]
pub(crate) struct ExtractedFile {
    pub(crate) declarations: Vec<DeclarationSpan>,
    pub(crate) error: Option<SyntaxError>,
    pub(crate) fatal_error: bool,
    pub(crate) has_statements: bool,
}

#[derive(Debug)]
pub(crate) struct DeclarationSpan {
    pub(crate) name: String,
    pub(crate) kind: &'static str,
    pub(crate) namespace: &'static str,
    pub(crate) visibility: &'static str,
    pub(crate) surface: String,
    pub(crate) doc: String,
    pub(crate) span: Span,
    pub(crate) start: u32,
    pub(crate) children: Vec<Self>,
    /// Member structure of a parent (class or binding group) in source coordinates: where its
    /// children may sit and which of its members stay in its own body (see
    /// [`sace_host::cut_children`]).
    pub(crate) layout: Option<MemberLayout>,
    /// Named and default specifiers of an `import` declaration: `(source, names, is_type)`.
    pub(crate) import_uses: Vec<ImportSpecifierUse>,
    overload_pending: bool,
}

impl DeclarationSpan {
    fn new(kind: &'static str, namespace: &'static str, name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind,
            namespace,
            visibility: "private",
            surface: String::new(),
            doc: String::new(),
            span: Span::default(),
            start: 0,
            children: Vec::new(),
            layout: None,
            import_uses: Vec::new(),
            overload_pending: false,
        }
    }

    fn with_surface(mut self, surface: String) -> Self {
        self.surface = surface;
        self
    }

    fn push_into(self, declarations: &mut Vec<Self>) {
        if let Some(previous) = declarations.last_mut()
            && previous.overload_pending
            && previous.name == self.name
            && previous.kind == self.kind
        {
            previous.span.end = self.span.end;
            if !previous
                .surface
                .lines()
                .any(|surface| surface == self.surface)
            {
                previous.surface.push('\n');
                previous.surface.push_str(&self.surface);
            }
            previous.overload_pending = self.overload_pending;
        } else {
            declarations.push(self);
        }
    }
}

#[derive(Debug)]
struct Source<'a> {
    text: &'a str,
    comments: &'a [Comment],
    javascript: bool,
}

impl Source<'_> {
    fn slice(&self, span: Span) -> &str {
        self.text
            .get(span.start as usize..span.end as usize)
            .unwrap_or_default()
    }

    fn face_text(&self, span: Span) -> String {
        let mut face = String::new();
        let mut cursor = span.start;
        let first = self
            .comments
            .partition_point(|comment| comment.span.start < span.start);
        for comment in self.comments[first..]
            .iter()
            .take_while(|comment| comment.span.end <= span.end)
        {
            face.push_str(self.slice(Span::new(cursor, comment.span.start)));
            face.push(' ');
            cursor = comment.span.end;
        }
        face.push_str(self.slice(Span::new(cursor, span.end)));
        face.trim().to_string()
    }

    fn leading_doc(&self, start: u32, floor: u32) -> (u32, String) {
        let end = self
            .comments
            .partition_point(|comment| comment.span.end <= start);
        let mut begin = start;
        let mut doc = None;
        for comment in self.comments[..end].iter().rev() {
            if comment.span.start < floor
                || !comment.is_leading()
                || !self
                    .slice(Span::new(comment.span.end, begin))
                    .trim()
                    .is_empty()
            {
                break;
            }
            begin = comment.span.start;
            let raw = self.slice(comment.span);
            if doc.is_none()
                && let Some(inner) = raw
                    .strip_prefix("/**")
                    .and_then(|text| text.strip_suffix("*/"))
            {
                doc = Some(
                    inner
                        .lines()
                        .map(|line| {
                            let line = line.trim_start();
                            line.strip_prefix('*').unwrap_or(line).trim()
                        })
                        .filter(|line| !line.starts_with("@sace-contract"))
                        .collect::<Vec<_>>()
                        .join("\n")
                        .trim()
                        .to_string(),
                );
            }
        }
        (begin, doc.unwrap_or_default())
    }

    fn locate(
        &self,
        mut declaration: DeclarationSpan,
        span: Span,
        floor: u32,
        exported: bool,
    ) -> DeclarationSpan {
        declaration.span = span;
        (declaration.start, declaration.doc) = self.leading_doc(span.start, floor);
        if exported {
            declaration.visibility = "exported";
        }
        declaration
    }

    fn statement(&self, statement: &Statement<'_>, floor: u32, rank: usize) -> DeclarationSpan {
        let span = statement.span();
        let unnamed = || format!("__init_{rank}");
        let exported = match statement {
            Statement::ExportDeclaration(export) => {
                return self.declaration(&export.declaration, span, floor, true, rank);
            }
            Statement::ExportDefaultDeclaration(export) => {
                let declaration = match &export.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                        self.function(function, span, floor, true, true)
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                        self.class(class, span, floor, true, true)
                    }
                    ExportDefaultDeclarationKind::TSInterfaceDeclaration(interface) => self.locate(
                        DeclarationSpan::new("interface", "type", interface.id.name.as_str())
                            .with_surface(self.face_text(span)),
                        span,
                        floor,
                        true,
                    ),
                    _ => self.locate(
                        DeclarationSpan::new("default_export", "value", unnamed())
                            .with_surface(self.face_text(span)),
                        span,
                        floor,
                        true,
                    ),
                };
                return declaration;
            }
            Statement::ExportNamedDeclaration(_)
            | Statement::ExportFromDeclaration(_)
            | Statement::ExportAllDeclaration(_)
            | Statement::TSNamespaceExportDeclaration(_)
            | Statement::TSExportAssignment(_) => true,
            _ => false,
        };
        if let Some(declaration) = statement.as_declaration() {
            return self.declaration(declaration, span, floor, exported, rank);
        }
        let declaration = if exported {
            DeclarationSpan::new("reexport", "value", unnamed()).with_surface(self.face_text(span))
        } else if let Statement::ImportDeclaration(import) = statement {
            let mut decl = DeclarationSpan::new("import", "layout", format!("__import_{rank}"))
                .with_surface(self.face_text(span));
            if let Some(specifiers) = &import.specifiers {
                let specifier_source = import.source.value.to_string();
                let decl_is_type = import.import_kind.is_type();
                for specifier in specifiers {
                    let (names, is_type) = match specifier {
                        oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(spec) => (
                            vec![spec.imported.name().to_string()],
                            decl_is_type || spec.import_kind.is_type(),
                        ),
                        oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {
                            (vec!["default".to_owned()], decl_is_type)
                        }
                        oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {
                            continue;
                        }
                    };
                    decl.import_uses.push(ImportSpecifierUse {
                        specifier: specifier_source.clone(),
                        names,
                        is_type,
                    });
                }
            }
            decl
        } else if self.javascript
            && let Statement::ExpressionStatement(statement) = statement
            && let Expression::AssignmentExpression(assignment) = &statement.expression
            && assignment.operator.is_assign()
        {
            let target = self.slice(assignment.left.span());
            if target == "module.exports"
                || target.starts_with("exports.")
                || target.starts_with("module.exports.")
            {
                let (_, doc) = self.leading_doc(span.start, floor);
                let value = self.value_type(&assignment.right, &doc);
                return self.locate(
                    DeclarationSpan::new("cjs_export", "value", target)
                        .with_surface(format!("cjs {target}: {value}")),
                    span,
                    floor,
                    true,
                );
            }
            DeclarationSpan::new("initializer", "value", unnamed())
                .with_surface("initializer".into())
        } else {
            DeclarationSpan::new("initializer", "value", unnamed())
                .with_surface("initializer".into())
        };
        self.locate(declaration, span, floor, exported)
    }

    fn declaration(
        &self,
        declaration: &Declaration<'_>,
        span: Span,
        floor: u32,
        exported: bool,
        rank: usize,
    ) -> DeclarationSpan {
        let declaration = match declaration {
            Declaration::FunctionDeclaration(function) => {
                return self.function(function, span, floor, exported, false);
            }
            Declaration::ClassDeclaration(class) => {
                return self.class(class, span, floor, exported, false);
            }
            Declaration::VariableDeclaration(variables) => {
                return self.variables(variables, span, floor, exported, rank);
            }
            Declaration::TSInterfaceDeclaration(interface) => {
                DeclarationSpan::new("interface", "type", interface.id.name.as_str())
                    .with_surface(self.face_text(span))
            }
            Declaration::TSTypeAliasDeclaration(alias) => {
                let name = alias.id.name.as_str();
                let generics = alias
                    .type_parameters
                    .as_ref()
                    .map_or_else(String::new, |node| self.face_text(node.span()));
                let target = self.face_text(alias.type_annotation.span());
                DeclarationSpan::new("type", "type", name)
                    .with_surface(format!("type {name}{generics} = {target}"))
            }
            Declaration::TSEnumDeclaration(enumeration) => {
                DeclarationSpan::new("enum", "both", enumeration.id.name.as_str())
                    .with_surface(self.face_text(span))
            }
            Declaration::TSNamespaceDeclaration(namespace) => {
                DeclarationSpan::new("namespace", "both", namespace.id.name.as_str())
                    .with_surface(self.face_text(span))
            }
            Declaration::TSExternalModuleDeclaration(module) => {
                DeclarationSpan::new("namespace", "both", module.id.value.as_str())
                    .with_surface(self.face_text(span))
            }
            Declaration::TSGlobalDeclaration(_) => {
                DeclarationSpan::new("namespace", "both", "global")
                    .with_surface(self.face_text(span))
            }
            Declaration::TSImportEqualsDeclaration(import) => {
                DeclarationSpan::new("import", "layout", import.id.name.as_str())
                    .with_surface(self.face_text(span))
            }
        };
        self.locate(declaration, span, floor, exported)
    }

    fn variables(
        &self,
        variables: &VariableDeclaration<'_>,
        span: Span,
        floor: u32,
        exported: bool,
        rank: usize,
    ) -> DeclarationSpan {
        let kind = variables.kind.as_str();
        let (_, doc) = self.leading_doc(span.start, floor);
        let mut bindings = Vec::new();
        let mut cursor = span.start;
        for variable in &variables.declarations {
            let inferred = || {
                Self::jsdoc_type(&doc, "@type", None).map_or_else(
                    || {
                        variable
                            .init
                            .as_ref()
                            .map_or_else(|| "unknown".into(), |value| self.value_type(value, &doc))
                    },
                    str::to_string,
                )
            };
            let value = variable
                .type_annotation
                .as_deref()
                .map_or_else(inferred, |annotation| {
                    self.face_text(annotation.type_annotation.span())
                });
            let names = variable.id.get_binding_identifiers();
            let name = names.first().map_or_else(
                || format!("__init_{rank}"),
                |name| name.name.as_str().to_string(),
            );
            let export = self.export_prefix(exported, false);
            let surface = names
                .iter()
                .map(|name| format!("{export}{kind} {}: {value}", name.name.as_str()))
                .collect::<Vec<_>>()
                .join("\n");
            let binding = DeclarationSpan::new(kind, "value", name).with_surface(surface);
            bindings.push(self.locate(binding, variable.span(), cursor, exported));
            cursor = variable.span.end;
        }

        if bindings.len() > 1 {
            let mut group = self.locate(
                DeclarationSpan::new("binding_group", "layout", format!("__bindings_{rank}")),
                span,
                floor,
                false,
            );
            group.children = bindings;
            group.layout = Some(MemberLayout {
                region: group.start as usize..group.span.end as usize,
                own: Vec::new(),
            });
            group
        } else {
            let binding = bindings
                .pop()
                .unwrap_or_else(|| DeclarationSpan::new(kind, "value", format!("__init_{rank}")));
            self.locate(binding, span, floor, exported)
        }
    }

    fn function(
        &self,
        function: &Function<'_>,
        span: Span,
        floor: u32,
        exported: bool,
        default_export: bool,
    ) -> DeclarationSpan {
        let name = function
            .id
            .as_ref()
            .map_or("default", |id| id.name.as_str());
        let mut declaration = self.locate(
            DeclarationSpan::new("function", "value", name),
            span,
            floor,
            exported,
        );
        let signature = self.function_signature(function, &declaration.doc);
        let export = self.export_prefix(exported, default_export);
        declaration.surface = format!("{export}function {name}: {signature}");
        declaration.overload_pending = function.body.is_none();
        declaration
    }

    fn function_signature(&self, function: &Function<'_>, doc: &str) -> String {
        self.signature(
            &function.params,
            function
                .this_param
                .as_ref()
                .map(|parameter| parameter.span()),
            function.type_parameters.as_ref().map(|types| types.span()),
            function.return_type.as_deref(),
            doc,
        )
    }

    fn signature(
        &self,
        params: &FormalParameters<'_>,
        this_param: Option<Span>,
        type_params: Option<Span>,
        return_type: Option<&TSTypeAnnotation<'_>>,
        doc: &str,
    ) -> String {
        let mut rendered = Vec::new();
        if let Some(this_param) = this_param {
            rendered.push(self.face_text(this_param));
        }
        for param in &params.items {
            let value = if self.javascript {
                let name = self.slice(param.pattern.span());
                let optional = if param.optional || param.initializer.is_some() {
                    "?"
                } else {
                    ""
                };
                let annotation = Self::jsdoc_type(doc, "@param", Some(name))
                    .map_or_else(String::new, |ty| format!(": {ty}"));
                format!("{name}{optional}{annotation}")
            } else {
                self.face_text(param.span())
            };
            rendered.push(value);
        }
        if let Some(rest) = &params.rest {
            rendered.push(self.face_text(rest.span()));
        }
        let type_params = type_params.map_or_else(String::new, |span| self.face_text(span));
        let returns = return_type.map_or_else(
            || {
                Self::jsdoc_type(doc, "@returns", None)
                    .or_else(|| Self::jsdoc_type(doc, "@return", None))
                    .unwrap_or("unknown")
                    .to_string()
            },
            |return_type| self.face_text(return_type.type_annotation.span()),
        );
        format!("{type_params}({}) => {returns}", rendered.join(", "))
    }

    fn value_type(&self, expression: &Expression<'_>, doc: &str) -> String {
        match expression {
            Expression::ArrowFunctionExpression(function) => self.signature(
                &function.params,
                None,
                function.type_parameters.as_ref().map(|types| types.span()),
                function.return_type.as_deref(),
                doc,
            ),
            Expression::FunctionExpression(function) => self.function_signature(function, doc),
            Expression::ClassExpression(class) => class.id.as_ref().map_or_else(
                || "class".into(),
                |id| format!("class {}", id.name.as_str()),
            ),
            Expression::Identifier(identifier) if self.javascript => {
                format!("typeof {}", identifier.name.as_str())
            }
            _ => "unknown".into(),
        }
    }

    fn class(
        &self,
        class: &Class<'_>,
        span: Span,
        floor: u32,
        exported: bool,
        default_export: bool,
    ) -> DeclarationSpan {
        let name = class.id.as_ref().map_or("default", |id| id.name.as_str());
        let start = span.start.min(class.span.start);
        let start = class
            .decorators
            .first()
            .map_or(start, |decorator| start.min(decorator.span.start));
        let span = Span::new(start, span.end.max(class.span.end));
        let head = if class.heritage.is_some()
            || !class.implements.is_empty()
            || class.type_parameters.is_some()
        {
            self.face_text(Span::new(class.span.start, class.body.span.start))
        } else {
            name.to_string()
        };
        let export = self.export_prefix(exported, default_export);
        let mut declaration = self.locate(
            DeclarationSpan::new("class", "both", name)
                .with_surface(format!("{export}class {name}: {head}")),
            span,
            floor,
            exported,
        );
        let mut cursor = class.body.span.start.saturating_add(1);
        for element in &class.body.body {
            if let ClassElement::MethodDefinition(method) = element {
                let child = self.method(method, name, cursor);
                child.push_into(&mut declaration.children);
            } else if let Some(previous) = declaration.children.last_mut() {
                previous.overload_pending = false;
            }
            cursor = element.span().end;
        }
        declaration.layout = Some(class_layout(class));
        declaration
    }

    fn method(&self, method: &MethodDefinition<'_>, owner: &str, floor: u32) -> DeclarationSpan {
        let key = match &method.key {
            PropertyKey::PrivateIdentifier(key) => format!("#{}", key.name.as_str()),
            key => key
                .static_name()
                .map_or_else(|| self.face_text(key.span()), std::borrow::Cow::into_owned),
        };
        let name = format!("{owner}.{key}");
        let span = method.span();
        let start = method
            .decorators
            .first()
            .map_or(span.start, |decorator| span.start.min(decorator.span.start));
        let mut child = self.locate(
            DeclarationSpan::new("method", "value", name),
            Span::new(start, span.end),
            floor,
            false,
        );
        let static_prefix = if method.r#static { "static " } else { "" };
        let accessor = match method.kind {
            MethodDefinitionKind::Get => "get ",
            MethodDefinitionKind::Set => "set ",
            MethodDefinitionKind::Constructor | MethodDefinitionKind::Method => "",
        };
        let optional = if method.optional { "?" } else { "" };
        let signature = self.function_signature(&method.value, &child.doc);
        child.surface = format!("method {static_prefix}{accessor}{key}{optional}: {signature}");
        child.visibility = match method.accessibility {
            Some(TSAccessibility::Private) => "private",
            Some(TSAccessibility::Protected) => "protected",
            _ if matches!(method.key, PropertyKey::PrivateIdentifier(_)) => "private",
            _ => "public",
        };
        child.overload_pending = method.value.body.is_none();
        child
    }

    fn export_prefix(&self, exported: bool, default_export: bool) -> &'static str {
        if !self.javascript {
            ""
        } else if default_export {
            "export default "
        } else if exported {
            "export "
        } else {
            ""
        }
    }

    fn jsdoc_type<'doc>(doc: &'doc str, tag: &str, name: Option<&str>) -> Option<&'doc str> {
        doc.match_indices(tag).find_map(|(offset, _)| {
            let value = doc
                .get(offset + tag.len()..)?
                .trim_start()
                .strip_prefix('{')?;
            let mut depth = 1usize;
            for (index, ch) in value.char_indices() {
                match ch {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    let remaining = value.get(index + 1..)?.trim_start();
                    let documented = remaining
                        .split(|ch: char| ch.is_whitespace() || matches!(ch, '=' | ']'))
                        .next()?
                        .trim_start_matches('[')
                        .trim_start_matches("...");
                    return name
                        .is_none_or(|name| name == documented)
                        .then(|| &value[..index]);
                }
            }
            None
        })
    }
}

pub(crate) fn inspect(text: &str, source_type: SourceType, check_semantics: bool) -> ExtractedFile {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, source_type).parse();
    let parser_error = parsed
        .diagnostics
        .errors()
        .next()
        .map(|diagnostic| SyntaxError {
            line: diagnostic
                .labels
                .first()
                .map_or(1, |label| line_at(text, label.offset() as usize)),
            message: diagnostic.to_string(),
        });
    if parsed.fatal_error {
        return ExtractedFile {
            declarations: Vec::new(),
            error: parser_error,
            fatal_error: true,
            has_statements: false,
        };
    }

    let error = if check_semantics && parser_error.is_none() {
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&parsed.program);
        semantic
            .diagnostics
            .errors()
            .next()
            .map(|diagnostic| SyntaxError {
                line: diagnostic
                    .labels
                    .first()
                    .map_or(1, |label| line_at(text, label.offset() as usize)),
                message: diagnostic.to_string(),
            })
    } else {
        parser_error
    };

    let has_statements = !parsed.program.body.is_empty();
    let source = Source {
        text,
        comments: &parsed.program.comments,
        javascript: source_type.is_javascript(),
    };
    let mut floor = parsed
        .program
        .hashbang
        .as_ref()
        .map_or(0, |node| node.span().end);
    if let Some(directive) = parsed.program.directives.last() {
        floor = directive.span().end;
    }
    let mut declarations = Vec::new();
    for (index, statement) in parsed.program.body.iter().enumerate() {
        let entry = source.statement(statement, floor, index + 1);
        if entry.start >= floor && entry.span.end >= entry.start {
            floor = entry.span.end;
            entry.push_into(&mut declarations);
        }
    }
    ExtractedFile {
        declarations,
        error,
        fatal_error: false,
        has_statements,
    }
}

/// Where a class element starts: its first decorator, else its own span.
fn element_start(element: &ClassElement<'_>) -> u32 {
    let decorators = match element {
        ClassElement::MethodDefinition(method) => method.decorators.first(),
        ClassElement::PropertyDefinition(property) => property.decorators.first(),
        ClassElement::AccessorProperty(property) => property.decorators.first(),
        ClassElement::StaticBlock(_) | ClassElement::TSIndexSignature(_) => None,
    };
    let start = element.span().start;
    decorators.map_or(start, |decorator| start.min(decorator.span.start))
}

/// A class's member layout: the inside of its body braces, with every element that is not an
/// extracted method child (properties, accessors, static blocks, index signatures) its own.
fn class_layout(class: &Class<'_>) -> MemberLayout {
    let body = class.body.span;
    let open = body.start as usize + 1;
    MemberLayout {
        region: open..(body.end as usize).saturating_sub(1).max(open),
        own: class
            .body
            .body
            .iter()
            .filter(|element| !matches!(element, ClassElement::MethodDefinition(_)))
            .map(|element| element_start(element) as usize..element.span().end as usize)
            .collect(),
    }
}

/// The [`class_layout`] of the class a stored class body declares (its methods cut out), in the
/// body's own coordinates. `None` when the body no longer parses to a class.
pub(crate) fn stored_class_layout(body: &str, source_type: SourceType) -> Option<MemberLayout> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, body, source_type).parse();
    if parsed.fatal_error {
        return None;
    }
    parsed.program.body.iter().find_map(|statement| {
        let class = match statement {
            Statement::ExportDefaultDeclaration(export) => match &export.declaration {
                ExportDefaultDeclarationKind::ClassDeclaration(class) => class,
                _ => return None,
            },
            Statement::ExportDeclaration(export) => match &export.declaration {
                Declaration::ClassDeclaration(class) => class,
                _ => return None,
            },
            statement => match statement.as_declaration() {
                Some(Declaration::ClassDeclaration(class)) => class,
                _ => return None,
            },
        };
        Some(class_layout(class))
    })
}

pub(crate) fn line_at(text: &str, offset: usize) -> u32 {
    let Some(prefix) = text.get(..offset) else {
        return 1;
    };
    let mut line = 1u32;
    if prefix.is_ascii() {
        let bytes = prefix.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'\n' => {
                    line = line.saturating_add(1);
                    i += 1;
                }
                b'\r' => {
                    line = line.saturating_add(1);
                    i += if bytes.get(i + 1) == Some(&b'\n') {
                        2
                    } else {
                        1
                    };
                }
                _ => i += 1,
            }
        }
        return line;
    }
    let mut chars = prefix.chars().peekable();
    while let Some(ch) = chars.next() {
        if matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            line = line.saturating_add(1);
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
        }
    }
    line
}

/// Module specifiers one TypeScript or JavaScript body requests: static `import` and
/// `export ... from` sources, `import x = require(...)`, `import(...)` expressions and types,
/// and `require(...)` calls on the global `require`. Repository `forbid_import` policy
/// reads them because this adapter keeps imports as symbols, not container `external_imports`.
/// A body that does not parse as TypeScript is retried as TSX; both partial ASTs count.
pub(crate) fn module_requests(body: &str) -> Vec<String> {
    use oxc_ast::AstKind;
    use oxc_ast::ast::{Argument, TSModuleReference, TemplateLiteral};

    fn template(literal: &TemplateLiteral<'_>) -> Option<String> {
        match literal.quasis.as_slice() {
            [only] if literal.expressions.is_empty() => {
                only.value.cooked.as_ref().map(ToString::to_string)
            }
            _ => None,
        }
    }
    fn global_require(semantic: &oxc_semantic::Semantic<'_>, callee: &Expression<'_>) -> bool {
        let Expression::Identifier(id) = callee else {
            return false;
        };
        id.name == "require"
            && id.reference_id.get().is_some_and(|reference| {
                semantic
                    .scoping()
                    .get_reference(reference)
                    .symbol_id()
                    .is_none()
            })
    }

    let mut requests = std::collections::BTreeSet::new();
    for source_type in [SourceType::ts(), SourceType::tsx()] {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, body, source_type.with_module(true)).parse();
        let semantic = SemanticBuilder::new()
            .with_build_nodes(true)
            .build(&parsed.program)
            .semantic;
        for node in semantic.nodes().iter() {
            let request = match node.kind() {
                AstKind::ImportDeclaration(import) => Some(import.source.value.to_string()),
                AstKind::ExportFromDeclaration(export) => Some(export.source.value.to_string()),
                AstKind::ExportAllDeclaration(export) => Some(export.source.value.to_string()),
                AstKind::TSImportEqualsDeclaration(import) => match &import.module_reference {
                    TSModuleReference::ExternalModuleReference(module) => {
                        Some(module.expression.value.to_string())
                    }
                    _ => None,
                },
                AstKind::TSImportType(import) => Some(import.source.value.to_string()),
                AstKind::ImportExpression(import) => match &import.source {
                    Expression::StringLiteral(source) => Some(source.value.to_string()),
                    Expression::TemplateLiteral(source) => template(source),
                    _ => None,
                },
                AstKind::CallExpression(call) if global_require(&semantic, &call.callee) => {
                    match call.arguments.first() {
                        Some(Argument::StringLiteral(source)) => Some(source.value.to_string()),
                        Some(Argument::TemplateLiteral(source)) => template(source),
                        _ => None,
                    }
                }
                _ => None,
            };
            requests.extend(request);
        }
        if parsed.diagnostics.is_empty() {
            break;
        }
    }
    requests.into_iter().collect()
}

#[derive(Debug)]
pub(crate) struct ImportSpecifierUse {
    pub(crate) specifier: String,
    pub(crate) names: Vec<String>,
    pub(crate) is_type: bool,
}
