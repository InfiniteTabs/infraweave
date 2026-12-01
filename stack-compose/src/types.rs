//! Static types of OpenTofu expressions, so the editor can flag e.g. looping over a string before a
//! runner does. [`Type::Any`] means unknown, never wrong: nothing may be reported about an `Any`,
//! so every unmodelled function or expression shape collapses to it.

use std::collections::BTreeMap;
use std::fmt;

use hcl::expr::{Expression, Operation, Traversal, TraversalOperator};

/// OpenTofu's type system without `optional` or value marks, which do not change a value's shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Type {
    /// Not known; accepted anywhere and never an error.
    Any,
    String,
    Number,
    Bool,
    /// The type of a literal `null`, which converts to anything.
    Null,
    List(Box<Type>),
    Set(Box<Type>),
    Map(Box<Type>),
    Tuple(Vec<Type>),
    Object(BTreeMap<String, Type>),
}

impl Type {
    /// Anything unrecognised becomes [`Type::Any`] rather than an error.
    pub fn parse(src: &str) -> Type {
        TypeParser::new(src).parse()
    }

    pub fn from_json(value: &serde_json::Value) -> Type {
        match value {
            serde_json::Value::String(text) => Type::parse(text),
            _ => Type::Any,
        }
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, Type::Any)
    }

    /// For a map or object, the type of its values, which is what `each.value` gets.
    pub fn element(&self) -> Option<Type> {
        match self {
            Type::List(inner) | Type::Set(inner) | Type::Map(inner) => Some((**inner).clone()),
            Type::Tuple(items) => Some(unify_all(items.iter().cloned())),
            Type::Object(fields) => Some(unify_all(fields.values().cloned())),
            Type::Any => Some(Type::Any),
            _ => None,
        }
    }

    pub fn is_collection(&self) -> bool {
        matches!(
            self,
            Type::List(_) | Type::Set(_) | Type::Map(_) | Type::Tuple(_) | Type::Object(_)
        )
    }

    /// Follows OpenTofu's conversion rules: primitives convert to each other, collections convert
    /// when their elements do, and `Any` fits either way.
    pub fn convertible_to(&self, target: &Type) -> bool {
        if self.is_unknown() || target.is_unknown() || matches!(self, Type::Null) {
            return true;
        }

        match (self, target) {
            // Whether a given string parses as a number is a value question, not a type one.
            (
                Type::String | Type::Number | Type::Bool,
                Type::String | Type::Number | Type::Bool,
            ) => true,

            (Type::List(from) | Type::Set(from), Type::List(to) | Type::Set(to)) => {
                from.convertible_to(to)
            }
            (Type::Tuple(items), Type::List(to) | Type::Set(to)) => {
                items.iter().all(|item| item.convertible_to(to))
            }
            (Type::Tuple(items), Type::Tuple(targets)) => {
                items.len() == targets.len()
                    && items
                        .iter()
                        .zip(targets)
                        .all(|(item, target)| item.convertible_to(target))
            }
            (Type::Map(from), Type::Map(to)) => from.convertible_to(to),
            (Type::Object(fields), Type::Map(to)) => {
                fields.values().all(|field| field.convertible_to(to))
            }
            (Type::Map(from), Type::Object(targets)) => {
                targets.values().all(|target| from.convertible_to(target))
            }
            (Type::Object(fields), Type::Object(targets)) => {
                // Extra attributes are allowed; OpenTofu drops them.
                targets.iter().all(|(name, target)| match fields.get(name) {
                    Some(field) => field.convertible_to(target),
                    None => false,
                })
            }
            _ => false,
        }
    }

    pub fn missing_attributes(&self, target: &Type) -> Vec<String> {
        match (self, target) {
            (Type::Object(fields), Type::Object(targets)) => targets
                .keys()
                .filter(|name| !fields.contains_key(*name))
                .cloned()
                .collect(),
            _ => Vec::new(),
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::Any => f.write_str("any"),
            Type::String => f.write_str("string"),
            Type::Number => f.write_str("number"),
            Type::Bool => f.write_str("bool"),
            Type::Null => f.write_str("null"),
            Type::List(inner) => write!(f, "list({inner})"),
            Type::Set(inner) => write!(f, "set({inner})"),
            Type::Map(inner) => write!(f, "map({inner})"),
            Type::Tuple(items) => {
                let rendered: Vec<String> = items.iter().map(Type::to_string).collect();
                write!(f, "tuple([{}])", rendered.join(", "))
            }
            Type::Object(fields) => {
                let rendered: Vec<String> = fields
                    .iter()
                    .map(|(name, field)| format!("{name} = {field}"))
                    .collect();
                write!(f, "object({{{}}})", rendered.join(", "))
            }
        }
    }
}

/// The most specific type both arguments are usable as, or [`Type::Any`].
pub fn unify(left: &Type, right: &Type) -> Type {
    if left == right {
        return left.clone();
    }
    match (left, right) {
        (Type::Null, other) | (other, Type::Null) => other.clone(),
        (Type::List(a), Type::List(b)) => Type::List(Box::new(unify(a, b))),
        (Type::Set(a), Type::Set(b)) => Type::Set(Box::new(unify(a, b))),
        (Type::Map(a), Type::Map(b)) => Type::Map(Box::new(unify(a, b))),
        (Type::List(a), Type::Set(b)) | (Type::Set(b), Type::List(a)) => {
            Type::List(Box::new(unify(a, b)))
        }
        (Type::Tuple(a), Type::Tuple(b)) if a.len() == b.len() => Type::Tuple(
            a.iter()
                .zip(b)
                .map(|(left, right)| unify(left, right))
                .collect(),
        ),
        (Type::Object(a), Type::Object(b)) if a.keys().eq(b.keys()) => Type::Object(
            a.iter()
                .map(|(name, left)| {
                    let right = b.get(name).unwrap_or(&Type::Any);
                    (name.clone(), unify(left, right))
                })
                .collect(),
        ),
        _ => Type::Any,
    }
}

fn unify_all(types: impl IntoIterator<Item = Type>) -> Type {
    let mut iter = types.into_iter();
    let Some(first) = iter.next() else {
        return Type::Any;
    };
    iter.fold(first, |accumulated, next| unify(&accumulated, &next))
}

/// The types names in scope refer to; [`TypeEnv::with_each`] narrows it per repeated module call.
#[derive(Debug, Clone, Default)]
pub struct TypeEnv {
    pub variables: BTreeMap<String, Type>,
    pub locals: BTreeMap<String, Type>,
    /// `module.<name>`; a repeated module is a collection of its instances.
    pub modules: BTreeMap<String, Type>,
    pub each_value: Option<Type>,
    pub each_key: Option<Type>,
    pub has_count: bool,
}

impl TypeEnv {
    pub fn with_each(&self, collection: &Type) -> TypeEnv {
        let mut env = self.clone();
        env.each_value = Some(collection.element().unwrap_or(Type::Any));
        env.each_key = Some(match collection {
            // Iterating a set hands the element itself back as the key.
            Type::Set(inner) => (**inner).clone(),
            Type::Map(_) | Type::Object(_) => Type::String,
            _ => Type::Any,
        });
        env
    }

    pub fn with_count(&self) -> TypeEnv {
        let mut env = self.clone();
        env.has_count = true;
        env
    }
}

/// [`Type::Any`] for text that does not parse, as half-typed editor text often does not.
pub fn infer_source(expression: &str, env: &TypeEnv) -> Type {
    let Ok(body) = hcl::parse(&format!("__expr = {expression}\n")) else {
        return Type::Any;
    };
    match body.attributes().next() {
        Some(attribute) => infer(attribute.expr(), env),
        None => Type::Any,
    }
}

pub fn infer(expr: &Expression, env: &TypeEnv) -> Type {
    infer_scoped(expr, env, &mut Vec::new())
}

/// One `for` expression's iterator bindings.
struct Binding {
    key: Option<String>,
    key_type: Type,
    value: String,
    value_type: Type,
}

fn infer_scoped(expr: &Expression, env: &TypeEnv, bound: &mut Vec<Binding>) -> Type {
    match expr {
        Expression::Null => Type::Null,
        Expression::Bool(_) => Type::Bool,
        Expression::Number(_) => Type::Number,
        Expression::String(_) => Type::String,
        Expression::TemplateExpr(_) => Type::String,
        Expression::Array(items) => Type::Tuple(
            items
                .iter()
                .map(|item| infer_scoped(item, env, bound))
                .collect(),
        ),
        Expression::Object(object) => {
            let mut fields = BTreeMap::new();
            for (key, value) in object.iter() {
                let name = match key {
                    hcl::ObjectKey::Identifier(identifier) => identifier.as_str().to_string(),
                    hcl::ObjectKey::Expression(Expression::String(text)) => text.clone(),
                    // A computed key leaves the attribute names unknown, so it is a map.
                    _ => {
                        let values = object
                            .values()
                            .map(|value| infer_scoped(value, env, bound))
                            .collect::<Vec<_>>();
                        return Type::Map(Box::new(unify_all(values)));
                    }
                };
                fields.insert(name, infer_scoped(value, env, bound));
            }
            Type::Object(fields)
        }
        Expression::Parenthesis(inner) => infer_scoped(inner, env, bound),
        Expression::Conditional(conditional) => unify(
            &infer_scoped(&conditional.true_expr, env, bound),
            &infer_scoped(&conditional.false_expr, env, bound),
        ),
        Expression::Operation(operation) => match operation.as_ref() {
            Operation::Unary(op) => match op.operator {
                hcl::expr::UnaryOperator::Neg => Type::Number,
                hcl::expr::UnaryOperator::Not => Type::Bool,
            },
            Operation::Binary(op) => {
                use hcl::expr::BinaryOperator::*;
                match op.operator {
                    Plus | Minus | Mul | Div | Mod => Type::Number,
                    Eq | NotEq | Less | LessEq | Greater | GreaterEq | And | Or => Type::Bool,
                }
            }
        },
        Expression::FuncCall(call) => {
            let args: Vec<Type> = call
                .args
                .iter()
                .map(|arg| infer_scoped(arg, env, bound))
                .collect();
            function_result(call.name.to_string().as_str(), &args)
        }
        Expression::ForExpr(for_expr) => {
            let collection = infer_scoped(&for_expr.collection_expr, env, bound);
            let (key_type, value_type) = iteration_types(&collection);

            bound.push(Binding {
                key: for_expr.key_var.as_ref().map(|k| k.as_str().to_string()),
                key_type,
                value: for_expr.value_var.as_str().to_string(),
                value_type,
            });
            let result = match &for_expr.key_expr {
                Some(_) => {
                    let value = infer_scoped(&for_expr.value_expr, env, bound);
                    // Grouping mode (`...`) collects each key's values into a list.
                    let value = if for_expr.grouping {
                        Type::List(Box::new(value))
                    } else {
                        value
                    };
                    Type::Map(Box::new(value))
                }
                None => Type::List(Box::new(infer_scoped(&for_expr.value_expr, env, bound))),
            };
            bound.pop();
            result
        }
        Expression::Traversal(traversal) => infer_traversal(traversal, env, bound),
        Expression::Variable(name) => lookup_bound(name.as_str(), bound).unwrap_or(Type::Any),
        _ => Type::Any,
    }
}

fn iteration_types(collection: &Type) -> (Type, Type) {
    match collection {
        Type::List(inner) => (Type::Number, (**inner).clone()),
        Type::Tuple(items) => (Type::Number, unify_all(items.iter().cloned())),
        Type::Set(inner) => (Type::Number, (**inner).clone()),
        Type::Map(inner) => (Type::String, (**inner).clone()),
        Type::Object(fields) => (Type::String, unify_all(fields.values().cloned())),
        _ => (Type::Any, Type::Any),
    }
}

fn lookup_bound(name: &str, bound: &[Binding]) -> Option<Type> {
    bound.iter().rev().find_map(|binding| {
        if binding.value == name {
            Some(binding.value_type.clone())
        } else if binding.key.as_deref() == Some(name) {
            Some(binding.key_type.clone())
        } else {
            None
        }
    })
}

fn infer_traversal(traversal: &Traversal, env: &TypeEnv, bound: &mut Vec<Binding>) -> Type {
    // The hcl parser reads `!var.enabled` as a traversal over `!var`; the operator still decides
    // the type.
    if let Expression::Operation(operation) = &traversal.expr {
        if let Operation::Unary(op) = operation.as_ref() {
            return match op.operator {
                hcl::expr::UnaryOperator::Neg => Type::Number,
                hcl::expr::UnaryOperator::Not => Type::Bool,
            };
        }
    }

    let Expression::Variable(root) = &traversal.expr else {
        let base = infer_scoped(&traversal.expr, env, bound);
        return apply_operators(base, &traversal.operators, env, bound);
    };

    let root = root.as_str();
    let operators = traversal.operators.as_slice();

    // An iterator name shadows every namespace.
    if let Some(bound_type) = lookup_bound(root, bound) {
        return apply_operators(bound_type, operators, env, bound);
    }

    let first_attr = operators.first().and_then(|operator| match operator {
        TraversalOperator::GetAttr(identifier) => Some(identifier.as_str()),
        _ => None,
    });

    match (root, first_attr) {
        ("var", Some(name)) => {
            let declared = env.variables.get(name).cloned().unwrap_or(Type::Any);
            apply_operators(declared, &operators[1..], env, bound)
        }
        ("local", Some(name)) => {
            let inferred = env.locals.get(name).cloned().unwrap_or(Type::Any);
            apply_operators(inferred, &operators[1..], env, bound)
        }
        ("module", Some(name)) => {
            let module = env.modules.get(name).cloned().unwrap_or(Type::Any);
            apply_operators(module, &operators[1..], env, bound)
        }
        ("each", Some("key")) => env.each_key.clone().unwrap_or(Type::Any),
        ("each", Some("value")) => {
            let value = env.each_value.clone().unwrap_or(Type::Any);
            apply_operators(value, &operators[1..], env, bound)
        }
        ("count", Some("index")) => Type::Number,
        ("path" | "terraform", Some(_)) => Type::String,
        _ => Type::Any,
    }
}

fn apply_operators(
    base: Type,
    operators: &[TraversalOperator],
    env: &TypeEnv,
    bound: &mut Vec<Binding>,
) -> Type {
    let mut current = base;
    for (position, operator) in operators.iter().enumerate() {
        // Everything after a splat applies to each element: `var.b[*].name` is a list of names.
        if matches!(
            operator,
            TraversalOperator::AttrSplat | TraversalOperator::FullSplat
        ) {
            let element = current.element().unwrap_or(Type::Any);
            let rest = &operators[position + 1..];
            return Type::List(Box::new(apply_operators(element, rest, env, bound)));
        }

        current = match operator {
            TraversalOperator::GetAttr(identifier) => match &current {
                Type::Object(fields) => fields
                    .get(identifier.as_str())
                    .cloned()
                    .unwrap_or(Type::Any),
                Type::Map(inner) => (**inner).clone(),
                _ => Type::Any,
            },
            TraversalOperator::Index(index) => {
                let _ = infer_scoped(index, env, bound);
                current.element().unwrap_or(Type::Any)
            }
            TraversalOperator::LegacyIndex(_) => current.element().unwrap_or(Type::Any),
            // Handled above.
            TraversalOperator::AttrSplat | TraversalOperator::FullSplat => current,
        };
    }
    current
}

/// Only functions whose result shape matters, mostly in `for_each` and `count`; the rest are `Any`.
fn function_result(name: &str, args: &[Type]) -> Type {
    let first = || args.first().cloned().unwrap_or(Type::Any);
    let element_of_first = || args.first().and_then(Type::element).unwrap_or(Type::Any);

    match name {
        "toset" => Type::Set(Box::new(element_of_first())),
        "tolist" => Type::List(Box::new(element_of_first())),
        "tomap" => Type::Map(Box::new(element_of_first())),
        "tostring" => Type::String,
        "tonumber" => Type::Number,
        "tobool" => Type::Bool,

        "keys" => Type::List(Box::new(Type::String)),
        "values" => Type::List(Box::new(element_of_first())),
        "sort" | "distinct" | "compact" | "reverse" | "slice" | "chunklist" => match first() {
            Type::Set(inner) => Type::List(inner),
            Type::Tuple(items) => Type::List(Box::new(unify_all(items))),
            other @ Type::List(_) => other,
            _ => Type::List(Box::new(Type::Any)),
        },
        "concat" => Type::List(Box::new(unify_all(
            args.iter().map(|arg| arg.element().unwrap_or(Type::Any)),
        ))),
        "flatten" => Type::List(Box::new(
            args.first()
                .and_then(Type::element)
                .and_then(|inner| inner.element())
                .unwrap_or(Type::Any),
        )),
        "setunion" | "setintersection" | "setsubtract" => Type::Set(Box::new(unify_all(
            args.iter().map(|arg| arg.element().unwrap_or(Type::Any)),
        ))),
        "merge" => unify_all(args.iter().cloned()),
        "zipmap" => Type::Map(Box::new(
            args.get(1).and_then(Type::element).unwrap_or(Type::Any),
        )),
        "range" => Type::List(Box::new(Type::Number)),
        "split" => Type::List(Box::new(Type::String)),
        "element" | "one" => element_of_first(),
        "lookup" | "try" | "coalesce" => unify_all(args.iter().cloned()),

        "length" | "index" | "parseint" | "ceil" | "floor" | "abs" | "max" | "min" | "pow"
        | "signum" => Type::Number,
        "join" | "format" | "lower" | "upper" | "title" | "trim" | "trimspace" | "trimprefix"
        | "trimsuffix" | "replace" | "substr" | "jsonencode" | "yamlencode" | "file" | "md5"
        | "sha1" | "sha256" | "uuid" | "timestamp" | "base64encode" | "base64decode"
        | "urlencode" => Type::String,
        "contains" | "can" | "startswith" | "endswith" | "alltrue" | "anytrue" | "fileexists" => {
            Type::Bool
        }
        "formatlist" => Type::List(Box::new(Type::String)),

        _ => Type::Any,
    }
}

/// Hand-written because a type expression is not an HCL expression: `object({ name = string })`
/// has a bare `string` where HCL wants a value.
struct TypeParser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> TypeParser<'a> {
    fn new(src: &'a str) -> Self {
        TypeParser {
            src: src.trim(),
            pos: 0,
        }
    }

    fn parse(&mut self) -> Type {
        let parsed = self.type_expr();
        self.skip_ws();
        // Trailing text means this was not a type expression; do not guess from the prefix.
        if self.pos < self.src.len() {
            return Type::Any;
        }
        parsed
    }

    fn type_expr(&mut self) -> Type {
        self.skip_ws();
        let Some(name) = self.identifier() else {
            return Type::Any;
        };

        match name {
            "string" => Type::String,
            "number" => Type::Number,
            "bool" => Type::Bool,
            "any" => Type::Any,
            "null" => Type::Null,
            "list" | "set" | "map" => {
                let Some(inner) = self.parenthesised() else {
                    // `list` on its own is `list(any)` in OpenTofu.
                    return match name {
                        "list" => Type::List(Box::new(Type::Any)),
                        "set" => Type::Set(Box::new(Type::Any)),
                        _ => Type::Map(Box::new(Type::Any)),
                    };
                };
                match name {
                    "list" => Type::List(Box::new(inner)),
                    "set" => Type::Set(Box::new(inner)),
                    _ => Type::Map(Box::new(inner)),
                }
            }
            "optional" => self.parenthesised().unwrap_or(Type::Any),
            "tuple" => self.tuple(),
            "object" => self.object(),
            _ => Type::Any,
        }
    }

    fn parenthesised(&mut self) -> Option<Type> {
        self.skip_ws();
        if !self.eat('(') {
            return None;
        }
        let inner = self.type_expr();
        // `optional(string, "default")` has a second argument to step over.
        self.skip_ws();
        while self.eat(',') {
            self.skip_value();
            self.skip_ws();
        }
        if !self.eat(')') {
            return Some(Type::Any);
        }
        Some(inner)
    }

    fn tuple(&mut self) -> Type {
        self.skip_ws();
        if !self.eat('(')
            || !{
                self.skip_ws();
                self.eat('[')
            }
        {
            return Type::Any;
        }

        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.eat(']') {
                break;
            }
            items.push(self.type_expr());
            self.skip_ws();
            if self.eat(',') {
                continue;
            }
            if self.eat(']') {
                break;
            }
            return Type::Any;
        }
        self.skip_ws();
        if !self.eat(')') {
            return Type::Any;
        }
        Type::Tuple(items)
    }

    fn object(&mut self) -> Type {
        self.skip_ws();
        if !self.eat('(')
            || !{
                self.skip_ws();
                self.eat('{')
            }
        {
            return Type::Any;
        }

        let mut fields = BTreeMap::new();
        loop {
            self.skip_ws();
            if self.eat('}') {
                break;
            }
            let Some(name) = self.attribute_name() else {
                return Type::Any;
            };
            self.skip_ws();
            // Both separators are accepted in the wild.
            if !self.eat('=') && !self.eat(':') {
                return Type::Any;
            }
            fields.insert(name, self.type_expr());
            self.skip_ws();
            if self.eat(',') {
                continue;
            }
            if self.eat('}') {
                break;
            }
            // A newline is a valid separator inside an object type.
            if self.pos < self.src.len() {
                continue;
            }
            return Type::Any;
        }
        self.skip_ws();
        if !self.eat(')') {
            return Type::Any;
        }
        Type::Object(fields)
    }

    fn attribute_name(&mut self) -> Option<String> {
        self.skip_ws();
        if self.eat('"') {
            let start = self.pos;
            while self.pos < self.src.len() && !self.src[self.pos..].starts_with('"') {
                self.pos += 1;
            }
            let name = self.src[start..self.pos].to_string();
            self.eat('"');
            return Some(name);
        }
        self.identifier().map(str::to_string)
    }

    fn skip_value(&mut self) {
        let mut depth = 0usize;
        let mut in_string = false;
        while self.pos < self.src.len() {
            let ch = self.src[self.pos..].chars().next().unwrap_or(' ');
            if in_string {
                if ch == '"' {
                    in_string = false;
                }
            } else {
                match ch {
                    '"' => in_string = true,
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' if depth == 0 => return,
                    ')' | ']' | '}' => depth -= 1,
                    ',' if depth == 0 => return,
                    _ => {}
                }
            }
            self.pos += ch.len_utf8();
        }
    }

    fn identifier(&mut self) -> Option<&'a str> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.src.len() {
            let ch = self.src[self.pos..].chars().next().unwrap_or(' ');
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        (self.pos > start).then(|| &self.src[start..self.pos])
    }

    fn skip_ws(&mut self) {
        while self.pos < self.src.len() {
            let ch = self.src[self.pos..].chars().next().unwrap_or(' ');
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn eat(&mut self, expected: char) -> bool {
        self.skip_ws();
        if self.src[self.pos..].starts_with(expected) {
            self.pos += expected.len_utf8();
            true
        } else {
            false
        }
    }
}

/// Locals can reference later locals, so inference repeats until stable; the cap stops a cycle,
/// which is reported elsewhere.
const LOCAL_INFERENCE_PASSES: usize = 4;

impl crate::parse::ParsedStack {
    pub fn type_env(&self) -> TypeEnv {
        let mut env = TypeEnv {
            variables: self
                .variables
                .iter()
                .map(|variable| {
                    let declared = variable
                        .variable_type
                        .as_deref()
                        .map(Type::parse)
                        // Without a declared type, the default is the only clue to the shape.
                        .filter(|declared| !declared.is_unknown())
                        .or_else(|| {
                            variable
                                .default
                                .as_deref()
                                .and_then(|default| hcl::parse(&format!("x = {default}\n")).ok())
                                .and_then(|body| {
                                    body.attributes().next().map(|attribute| {
                                        infer(attribute.expr(), &TypeEnv::default())
                                    })
                                })
                        })
                        .unwrap_or(Type::Any);
                    (variable.name.clone(), declared)
                })
                .collect(),
            modules: self
                .module_calls
                .iter()
                .map(|call| {
                    let instances = match call.meta.repeat_kind() {
                        // Module outputs are not published as types, so instances are unknown.
                        Some("for_each") => Type::Map(Box::new(Type::Any)),
                        Some("count") => Type::List(Box::new(Type::Any)),
                        _ => Type::Any,
                    };
                    (call.name.clone(), instances)
                })
                .collect(),
            ..TypeEnv::default()
        };

        for _ in 0..LOCAL_INFERENCE_PASSES {
            let mut changed = false;
            for local in &self.locals {
                let inferred = infer(&local.expr, &env);
                if env.locals.get(&local.name) != Some(&inferred) {
                    env.locals.insert(local.name.clone(), inferred);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        env
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn expr(src: &str) -> Expression {
        let body = hcl::parse(&format!("x = {src}\n")).expect("valid HCL");
        body.attributes()
            .next()
            .expect("one attribute")
            .expr()
            .clone()
    }

    fn type_of(src: &str) -> Type {
        infer(&expr(src), &TypeEnv::default())
    }

    fn env() -> TypeEnv {
        TypeEnv {
            variables: [
                ("name".to_string(), Type::String),
                ("count".to_string(), Type::Number),
                ("clusters".to_string(), Type::List(Box::new(Type::String))),
                ("tags".to_string(), Type::Map(Box::new(Type::String))),
                (
                    "buckets".to_string(),
                    Type::List(Box::new(Type::Object(
                        [
                            ("name".to_string(), Type::String),
                            ("versioned".to_string(), Type::Bool),
                        ]
                        .into(),
                    ))),
                ),
            ]
            .into(),
            ..TypeEnv::default()
        }
    }

    #[test]
    fn parses_the_primitive_types() {
        assert_eq!(Type::parse("string"), Type::String);
        assert_eq!(Type::parse("number"), Type::Number);
        assert_eq!(Type::parse("bool"), Type::Bool);
        assert_eq!(Type::parse("any"), Type::Any);
        assert_eq!(Type::parse("  string  "), Type::String);
    }

    #[test]
    fn parses_the_collection_types() {
        assert_eq!(
            Type::parse("list(string)"),
            Type::List(Box::new(Type::String))
        );
        assert_eq!(
            Type::parse("set(string)"),
            Type::Set(Box::new(Type::String))
        );
        assert_eq!(
            Type::parse("map(number)"),
            Type::Map(Box::new(Type::Number))
        );
        assert_eq!(
            Type::parse("list(map(string))"),
            Type::List(Box::new(Type::Map(Box::new(Type::String))))
        );
    }

    #[test]
    fn parses_structural_types() {
        assert_eq!(
            Type::parse("object({ name = string, size = number })"),
            Type::Object(
                [
                    ("name".to_string(), Type::String),
                    ("size".to_string(), Type::Number)
                ]
                .into()
            )
        );
        assert_eq!(
            Type::parse("tuple([string, number])"),
            Type::Tuple(vec![Type::String, Type::Number])
        );
    }

    #[test]
    fn an_optional_attribute_keeps_its_shape() {
        assert_eq!(
            Type::parse(r#"object({ name = optional(string, "x") })"#),
            Type::Object([("name".to_string(), Type::String)].into())
        );
    }

    #[test]
    fn a_multiline_object_type_parses() {
        let src = "object({\n  name = string\n  tags = map(string)\n})";
        assert_eq!(
            Type::parse(src),
            Type::Object(
                [
                    ("name".to_string(), Type::String),
                    ("tags".to_string(), Type::Map(Box::new(Type::String)))
                ]
                .into()
            )
        );
    }

    #[test]
    fn an_unrecognised_type_is_unknown_rather_than_wrong() {
        assert_eq!(Type::parse("weird(thing)"), Type::Any);
        assert_eq!(Type::parse(""), Type::Any);
        assert_eq!(Type::parse("string extra"), Type::Any);
    }

    #[test]
    fn types_render_back_to_what_an_author_would_write() {
        for src in [
            "string",
            "list(string)",
            "set(string)",
            "map(number)",
            "object({name = string})",
            "tuple([string, number])",
        ] {
            assert_eq!(Type::parse(src).to_string(), src, "for {src}");
        }
    }

    #[test]
    fn literals_infer_their_own_type() {
        assert_eq!(type_of(r#""a""#), Type::String);
        assert_eq!(type_of("3"), Type::Number);
        assert_eq!(type_of("true"), Type::Bool);
        assert_eq!(type_of("null"), Type::Null);
        assert_eq!(
            type_of(r#"["a", "b"]"#),
            Type::Tuple(vec![Type::String, Type::String])
        );
        assert_eq!(
            type_of(r#"{ a = 1 }"#),
            Type::Object([("a".to_string(), Type::Number)].into())
        );
    }

    #[test]
    fn an_interpolated_string_is_a_string() {
        assert_eq!(type_of(r#""${var.name}-assets""#), Type::String);
    }

    #[test]
    fn a_variable_has_the_type_it_declares() {
        assert_eq!(infer(&expr("var.name"), &env()), Type::String);
        assert_eq!(
            infer(&expr("var.clusters"), &env()),
            Type::List(Box::new(Type::String))
        );
        assert_eq!(infer(&expr("var.missing"), &env()), Type::Any);
    }

    #[test]
    fn toset_turns_a_list_into_a_set() {
        assert_eq!(
            infer(&expr("toset(var.clusters)"), &env()),
            Type::Set(Box::new(Type::String))
        );
        assert_eq!(
            type_of(r#"toset(["a", "b"])"#),
            Type::Set(Box::new(Type::String))
        );
    }

    #[test]
    fn indexing_and_attributes_walk_into_a_type() {
        assert_eq!(infer(&expr("var.tags[\"env\"]"), &env()), Type::String);
        assert_eq!(infer(&expr("var.buckets[0].name"), &env()), Type::String);
        assert_eq!(
            infer(&expr("var.buckets[*].name"), &env()),
            Type::List(Box::new(Type::String))
        );
    }

    #[test]
    fn a_for_expression_builds_a_list_or_a_map() {
        assert_eq!(
            infer(&expr("[for b in var.buckets : b.name]"), &env()),
            Type::List(Box::new(Type::String))
        );
        assert_eq!(
            infer(&expr("{ for b in var.buckets : b.name => b }"), &env()),
            Type::Map(Box::new(Type::Object(
                [
                    ("name".to_string(), Type::String),
                    ("versioned".to_string(), Type::Bool)
                ]
                .into()
            )))
        );
    }

    #[test]
    fn an_iterator_name_shadows_the_namespaces() {
        assert_eq!(
            infer(&expr("[for var in var.buckets : var.name]"), &env()),
            Type::List(Box::new(Type::String))
        );
    }

    #[test]
    fn each_takes_its_type_from_what_is_iterated() {
        let base = env();
        let looping = base.with_each(&Type::Set(Box::new(Type::String)));
        assert_eq!(infer(&expr("each.key"), &looping), Type::String);
        assert_eq!(infer(&expr("each.value"), &looping), Type::String);

        let over_objects = base.with_each(&Type::Map(Box::new(Type::Object(
            [("region".to_string(), Type::String)].into(),
        ))));
        assert_eq!(infer(&expr("each.key"), &over_objects), Type::String);
        assert_eq!(
            infer(&expr("each.value.region"), &over_objects),
            Type::String
        );
    }

    #[test]
    fn count_index_is_a_number() {
        assert_eq!(type_of("count.index"), Type::Number);
    }

    #[test]
    fn a_conditional_takes_both_branches_into_account() {
        assert_eq!(type_of(r#"true ? "a" : "b""#), Type::String);
        assert_eq!(type_of(r#"true ? 1 : 0"#), Type::Number);
        assert_eq!(type_of(r#"true ? "a" : 1"#), Type::Any);
        assert_eq!(type_of(r#"true ? "a" : null"#), Type::String);
    }

    #[test]
    fn arithmetic_and_comparison_have_known_types() {
        assert_eq!(type_of("1 + 2"), Type::Number);
        assert_eq!(type_of("var.a == var.b"), Type::Bool);
        assert_eq!(type_of("!var.enabled"), Type::Bool);
    }

    #[test]
    fn an_unmodelled_function_is_unknown_rather_than_wrong() {
        assert_eq!(type_of("cidrsubnet(var.cidr, 8, 1)"), Type::Any);
    }

    #[test]
    fn conversions_follow_opentofus_rules() {
        assert!(Type::String.convertible_to(&Type::Number));
        assert!(Type::Number.convertible_to(&Type::String));
        assert!(Type::Any.convertible_to(&Type::String));
        assert!(Type::String.convertible_to(&Type::Any));
        assert!(Type::Null.convertible_to(&Type::String));

        assert!(!Type::String.convertible_to(&Type::List(Box::new(Type::String))));
        assert!(!Type::List(Box::new(Type::String)).convertible_to(&Type::String));

        assert!(Type::Tuple(vec![Type::String, Type::String])
            .convertible_to(&Type::List(Box::new(Type::String))));
        assert!(Type::Tuple(vec![Type::String, Type::Number])
            .convertible_to(&Type::List(Box::new(Type::String))));
        assert!(Type::Object([("a".to_string(), Type::String)].into())
            .convertible_to(&Type::Map(Box::new(Type::String))));
    }

    #[test]
    fn an_object_needs_the_attributes_its_target_declares() {
        let target = Type::Object(
            [
                ("name".to_string(), Type::String),
                ("size".to_string(), Type::Number),
            ]
            .into(),
        );
        let given = Type::Object([("name".to_string(), Type::String)].into());
        assert!(!given.convertible_to(&target));
        assert_eq!(given.missing_attributes(&target), vec!["size".to_string()]);

        let extra = Type::Object(
            [
                ("name".to_string(), Type::String),
                ("size".to_string(), Type::Number),
                ("extra".to_string(), Type::Bool),
            ]
            .into(),
        );
        assert!(extra.convertible_to(&target));
    }
    #[test]
    fn text_is_inferred_the_same_as_an_expression() {
        let env = env();
        assert_eq!(infer_source("var.name", &env), Type::String);
        assert_eq!(
            infer_source("toset(var.clusters)", &env),
            Type::Set(Box::new(Type::String))
        );
        assert_eq!(infer_source("toset(var.", &env), Type::Any);
        assert_eq!(infer_source("", &env), Type::Any);
    }
}
