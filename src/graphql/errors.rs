//! Request errors in graphql-java's words: the parser's `InvalidSyntax`, the validator's
//! `Validation error (<Rule>@[<path>]) : ...` texts, variable coercion and operation selection.
//! async-graphql finds the same problems at the same places; this module rewrites its messages
//! (and, where graphql-java points elsewhere, the location) for the cases consumers meet.

use std::collections::HashMap;
use std::sync::OnceLock;

use async_graphql::ServerError;
use async_graphql::parser::types::{
    BaseType, ExecutableDocument, Field, OperationDefinition, OperationType, Selection,
    SelectionSet, ServiceDocument, Type, TypeKind, TypeSystemDefinition,
};
use async_graphql::parser::{Pos, Positioned};
use regex::Regex;
use serde_json::{Map, Value};

/// A request error: `locations` absent for errors graphql-java reports without one.
pub(crate) fn error(message: &str, locations: Option<Vec<Pos>>, classification: &str) -> Value {
    let mut map = Map::new();
    map.insert("message".into(), Value::from(message));
    if let Some(locations) = locations {
        map.insert(
            "locations".into(),
            Value::Array(
                locations
                    .iter()
                    .map(|pos| serde_json::json!({"line": pos.line, "column": pos.column}))
                    .collect(),
            ),
        );
    }
    let mut extensions = Map::new();
    extensions.insert("classification".into(), Value::from(classification));
    map.insert("extensions".into(), Value::Object(extensions));
    Value::Object(map)
}

fn validation(message: &str, pos: Pos) -> Value {
    error(message, Some(vec![pos]), "ValidationError")
}

/// The SDL as the messages need it: object fields (type as written), field arguments, input
/// object fields (type, whether a default exists), enum values and leaf type names.
struct Catalog {
    fields: HashMap<String, HashMap<String, Type>>,
    arguments: HashMap<(String, String), HashMap<String, Type>>,
    inputs: HashMap<String, Vec<(String, Type, bool)>>,
    enums: HashMap<String, Vec<String>>,
    leaves: Vec<String>,
}

fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let document: ServiceDocument =
            async_graphql::parser::parse_schema(include_str!("commerce.graphqls"))
                .expect("the commerce SDL parses");
        let mut fields = HashMap::new();
        let mut arguments = HashMap::new();
        let mut inputs = HashMap::new();
        let mut enums = HashMap::new();
        let mut leaves: Vec<String> = ["String", "Int", "Float", "Boolean", "ID"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        for definition in document.definitions {
            if let TypeSystemDefinition::Type(definition) = definition {
                let name = definition.node.name.node.to_string();
                match definition.node.kind {
                    TypeKind::Object(object) => {
                        let mut map = HashMap::new();
                        for field in object.fields {
                            let field_name = field.node.name.node.to_string();
                            let args = field
                                .node
                                .arguments
                                .into_iter()
                                .map(|arg| (arg.node.name.node.to_string(), arg.node.ty.node))
                                .collect();
                            arguments.insert((name.clone(), field_name.clone()), args);
                            map.insert(field_name, field.node.ty.node);
                        }
                        fields.insert(name, map);
                    }
                    TypeKind::InputObject(input) => {
                        let list = input
                            .fields
                            .into_iter()
                            .map(|field| {
                                (
                                    field.node.name.node.to_string(),
                                    field.node.ty.node,
                                    field.node.default_value.is_some(),
                                )
                            })
                            .collect();
                        inputs.insert(name, list);
                    }
                    TypeKind::Enum(values) => {
                        enums.insert(
                            name.clone(),
                            values
                                .values
                                .into_iter()
                                .map(|value| value.node.value.node.to_string())
                                .collect(),
                        );
                        leaves.push(name);
                    }
                    TypeKind::Scalar => leaves.push(name),
                    _ => {}
                }
            }
        }
        Catalog {
            fields,
            arguments,
            inputs,
            enums,
            leaves,
        }
    })
}

fn base_name(ty: &Type) -> &str {
    match &ty.base {
        BaseType::Named(name) => name.as_str(),
        BaseType::List(inner) => base_name(inner),
    }
}

/// A field of the document with the names of the fields leading to it (`QueryPath`).
struct Located<'a> {
    path: Vec<String>,
    parent: String,
    field: &'a Positioned<Field>,
}

fn root_type(ty: OperationType) -> &'static str {
    match ty {
        OperationType::Query => "Query",
        OperationType::Mutation => "Mutation",
        OperationType::Subscription => "Subscription",
    }
}

/// The field at `pos` (its name, or one of its arguments or their values).
fn locate(document: &ExecutableDocument, pos: Pos) -> Option<Located<'_>> {
    fn walk<'a>(
        set: &'a SelectionSet,
        parent: &str,
        prefix: &[String],
        pos: Pos,
    ) -> Option<Located<'a>> {
        for item in &set.items {
            match &item.node {
                Selection::Field(field) => {
                    let mut path = prefix.to_vec();
                    path.push(field.node.name.node.to_string());
                    let hit = field.pos == pos
                        || field
                            .node
                            .arguments
                            .iter()
                            .any(|(name, value)| name.pos == pos || value.pos == pos);
                    if hit {
                        return Some(Located {
                            path,
                            parent: parent.to_owned(),
                            field,
                        });
                    }
                    let child = catalog()
                        .fields
                        .get(parent)
                        .and_then(|fields| fields.get(field.node.name.node.as_str()))
                        .map_or("", base_name);
                    if let Some(found) = walk(&field.node.selection_set.node, child, &path, pos) {
                        return Some(found);
                    }
                }
                Selection::InlineFragment(fragment) => {
                    let ty = fragment
                        .node
                        .type_condition
                        .as_ref()
                        .map_or(parent, |condition| condition.node.on.node.as_str());
                    if let Some(found) = walk(&fragment.node.selection_set.node, ty, prefix, pos) {
                        return Some(found);
                    }
                }
                Selection::FragmentSpread(_) => {}
            }
        }
        None
    }
    for (_, operation) in document.operations.iter() {
        let root = root_type(operation.node.ty);
        if let Some(found) = walk(&operation.node.selection_set.node, root, &[], pos) {
            return Some(found);
        }
    }
    for fragment in document.fragments.values() {
        let ty = fragment.node.type_condition.node.on.node.as_str();
        if let Some(found) = walk(&fragment.node.selection_set.node, ty, &[], pos) {
            return Some(found);
        }
    }
    None
}

fn rule(rule: &str, located: Option<&Located<'_>>) -> String {
    match located {
        Some(located) => format!("Validation error ({rule}@[{}])", located.path.join("/")),
        None => format!("Validation error ({rule})"),
    }
}

/// The text of the token graphql-java's lexer reads at `pos`.
fn token_at(query: &str, pos: Pos) -> Result<String, String> {
    static PATTERNS: OnceLock<[Regex; 3]> = OnceLock::new();
    let Some(line) = query.split('\n').nth(pos.line.saturating_sub(1)) else {
        return Ok("<EOF>".into());
    };
    let rest: String = line.chars().skip(pos.column.saturating_sub(1)).collect();
    let is_last_line = query.split('\n').count() == pos.line;
    let rest = rest.trim_end_matches('\r');
    let Some(first) = rest.chars().next() else {
        return Ok(if is_last_line {
            "<EOF>".into()
        } else {
            "\n".into()
        });
    };
    let [name, number, string] = PATTERNS.get_or_init(|| {
        [
            Regex::new(r"^[_A-Za-z][_0-9A-Za-z]*").expect("a pattern"),
            Regex::new(r"^-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?").expect("a pattern"),
            Regex::new(r#"^"([^"\\]|\\.)*""#).expect("a pattern"),
        ]
    });
    if first == '"' {
        return match string.find(rest) {
            Some(found) => Ok(found.as_str().to_owned()),
            None => Err(rest.to_owned()),
        };
    }
    if rest.starts_with("...") {
        return Ok("...".into());
    }
    for pattern in [name, number] {
        if let Some(found) = pattern.find(rest) {
            return Ok(found.as_str().to_owned());
        }
    }
    if "{}()[]:=@$!|&".contains(first) {
        return Ok(first.to_string());
    }
    Err(first.to_string())
}

/// The text of the query from `pos` on.
fn text_at(query: &str, pos: Pos) -> String {
    let mut lines = query.split('\n').skip(pos.line.saturating_sub(1));
    let first: String = lines
        .next()
        .unwrap_or("")
        .chars()
        .skip(pos.column.saturating_sub(1))
        .collect();
    std::iter::once(first)
        .chain(lines.map(str::to_owned))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The line and column of a byte offset.
fn position(query: &str, offset: usize) -> Pos {
    let before = &query[..offset.min(query.len())];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    Pos { line, column }
}

/// A document that does not parse (or, for graphql-java, does not validate as one document).
pub(crate) fn syntax(query: &str, failure: &async_graphql::parser::Error) -> Value {
    use async_graphql::parser::Error as ParseError;
    match failure {
        ParseError::OperationDuplicated {
            operation, second, ..
        } => validation(
            &format!(
                "Validation error (DuplicateOperationName) : There can be only one operation named '{operation}'"
            ),
            *second,
        ),
        ParseError::FragmentDuplicated {
            fragment, second, ..
        } => validation(
            &format!(
                "Validation error (DuplicateFragmentName@[{fragment}]) : There can be only one fragment named '{fragment}'"
            ),
            *second,
        ),
        ParseError::MultipleOperations {
            anonymous,
            operation,
        } => {
            if operation > anonymous {
                let name = text_at(query, *operation)
                    .split(|c: char| !(c.is_alphanumeric() || c == '_' || c.is_whitespace()))
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_owned();
                validation(
                    &format!(
                        "Validation error (LoneAnonymousOperationViolation) : Operation '{name}' is following anonymous operation"
                    ),
                    *operation,
                )
            } else {
                validation(
                    "Validation error (LoneAnonymousOperationViolation) : Anonymous operation with other operations.",
                    *anonymous,
                )
            }
        }
        ParseError::MissingOperation => {
            static FRAGMENT: OnceLock<Regex> = OnceLock::new();
            let pattern =
                FRAGMENT.get_or_init(|| Regex::new(r"fragment\s+(\w+)").expect("a pattern"));
            match pattern.captures(query) {
                Some(found) => {
                    let offset = found.get(0).map_or(0, |m| m.start());
                    validation(
                        &format!(
                            "Validation error (UnusedFragment) : Unused fragment '{}'",
                            &found[1]
                        ),
                        position(query, offset),
                    )
                }
                None => error(
                    "Invalid syntax with offending token '<EOF>' at line 1 column 1",
                    Some(vec![Pos { line: 1, column: 1 }]),
                    "InvalidSyntax",
                ),
            }
        }
        _ => {
            let pos = failure
                .positions()
                .next()
                .unwrap_or(Pos { line: 1, column: 1 });
            let message = match token_at(query, pos) {
                Ok(token) => format!(
                    "Invalid syntax with offending token '{token}' at line {} column {}",
                    pos.line, pos.column
                ),
                Err(text) => format!(
                    "Invalid syntax with ANTLR error 'token recognition error at: '{text}'' at line {} column {}",
                    pos.line, pos.column
                ),
            };
            error(&message, Some(vec![pos]), "InvalidSyntax")
        }
    }
}

/// The Java class name of a JSON variable value as graphql-java reports it.
fn java_class(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "Boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            if number.as_i64().is_some_and(|n| i32::try_from(n).is_ok()) {
                "Integer"
            } else {
                "Long"
            }
        }
        Value::Number(_) => "Double",
        Value::String(_) => "String",
        Value::Array(_) => "ArrayList",
        Value::Object(_) => "LinkedHashMap",
    }
}

/// `Variable 'x' has an invalid value: ...` for a variable of the selected operation.
fn coercion(
    operation: &OperationDefinition,
    variables: &Map<String, Value>,
    name: &str,
) -> Option<Value> {
    let definition = operation
        .variable_definitions
        .iter()
        .find(|definition| definition.node.name.node.as_str() == name)?;
    let ty = &definition.node.var_type.node;
    let value = variables.get(name).filter(|value| !value.is_null());
    let detail = match value {
        None if !ty.nullable && definition.node.default_value.is_none() => {
            format!("Variable '{name}' has coerced Null value for NonNull type '{ty}'")
        }
        None => return None,
        Some(value) => {
            let class = java_class(value);
            match &ty.base {
                BaseType::Named(scalar) if scalar.as_str() == "Int" => {
                    if matches!(class, "Integer") {
                        return None;
                    }
                    if class == "Long" {
                        format!("Expected value to be in the integer range, but it was a '{value}'")
                    } else {
                        format!(
                            "Expected a value that can be converted to type 'Int' but it was a '{class}'"
                        )
                    }
                }
                BaseType::Named(scalar) if scalar.as_str() == "String" => {
                    if class == "String" {
                        return None;
                    }
                    format!("Expected a String input, but it was a '{class}'")
                }
                BaseType::Named(scalar) if scalar.as_str() == "Boolean" => {
                    if class == "Boolean" {
                        return None;
                    }
                    format!("Expected a Boolean input, but it was a '{class}'")
                }
                // graphql-java's `ID` takes any scalar (the resolver then refuses what is not
                // a number).
                BaseType::Named(scalar) if scalar.as_str() == "ID" => return None,
                BaseType::Named(name) => {
                    let values = catalog().enums.get(name.as_str())?;
                    match value {
                        Value::String(text) if values.iter().any(|v| v == text) => return None,
                        Value::String(text) => format!(
                            "Invalid input for enum '{name}'. No value found for name '{text}'"
                        ),
                        _ => format!(
                            "Invalid input for enum '{name}'. Unexpected value type '{class}'"
                        ),
                    }
                }
                BaseType::List(_) => return None,
            }
        }
    };
    Some(validation(
        &format!("Variable '{name}' has an invalid value: {detail}"),
        definition.pos,
    ))
}

/// The first variable of the operation graphql-java's coercion refuses.
pub(crate) fn first_coercion_error(
    operation: &OperationDefinition,
    variables: &Map<String, Value>,
) -> Option<Value> {
    operation
        .variable_definitions
        .iter()
        .find_map(|definition| coercion(operation, variables, definition.node.name.node.as_str()))
}

fn ast_value(value: &async_graphql_value::Value) -> (String, &'static str) {
    use async_graphql_value::Value as V;
    match value {
        V::String(text) => (format!("StringValue{{value='{text}'}}"), "StringValue"),
        V::Number(number) if number.is_f64() => {
            (format!("FloatValue{{value={number}}}"), "FloatValue")
        }
        V::Number(number) => (format!("IntValue{{value={number}}}"), "IntValue"),
        V::Boolean(flag) => (format!("BooleanValue{{value={flag}}}"), "BooleanValue"),
        V::Enum(name) => (format!("EnumValue{{name='{name}'}}"), "EnumValue"),
        V::Null => ("NullValue{}".into(), "NullValue"),
        V::List(items) => (
            format!(
                "ArrayValue{{values=[{}]}}",
                items
                    .iter()
                    .map(|item| ast_value(item).0)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            "ArrayValue",
        ),
        V::Object(fields) => (
            format!(
                "ObjectValue{{objectFields=[{}]}}",
                fields
                    .iter()
                    .map(|(name, value)| format!(
                        "ObjectField{{name='{name}', value={}}}",
                        ast_value(value).0
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            "ObjectValue",
        ),
        V::Variable(name) => (
            format!("VariableReference{{name='{name}'}}"),
            "VariableReference",
        ),
        V::Binary(_) => ("Binary".into(), "Binary"),
    }
}

fn wrong_type(
    located: &Located<'_>,
    argument: &str,
    ty: &str,
    detail: impl FnOnce(&str, &str) -> String,
) -> Option<String> {
    let (_, value) = located
        .field
        .node
        .arguments
        .iter()
        .find(|(name, _)| name.node.as_str() == argument)?;
    let (rendered, kind) = ast_value(&value.node);
    Some(format!(
        "{} : argument '{argument}' with value '{rendered}' is not a valid '{ty}' - {}",
        rule("WrongType", Some(located)),
        detail(&rendered, kind)
    ))
}

fn expected_ast(ty: &str) -> &'static str {
    match ty {
        "Int" => "'IntValue'",
        "Float" => "'FloatValue' or 'IntValue'",
        "Boolean" => "'BooleanValue'",
        "ID" => "'IntValue' or 'StringValue'",
        _ => "'StringValue'",
    }
}

struct Patterns {
    unknown_field: Regex,
    missing_argument: Regex,
    unknown_argument: Regex,
    leaf_selection: Regex,
    needs_selection: Regex,
    unused_variable: Regex,
    undefined_variable: Regex,
    unknown_fragment: Regex,
    invalid_argument: Regex,
    invalid_enum: Regex,
    missing_variable: Regex,
    unknown_operation: Regex,
    missing_input_field: Regex,
    unknown_type: Regex,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let re = |pattern: &str| Regex::new(pattern).expect("a pattern");
        Patterns {
            unknown_field: re(r#"^Unknown field "(\w+)" on type "(\w+)"\.$"#),
            missing_argument: re(r#"^Field "(\w+)" argument "(\w+)" of type "\w+" is required but not provided$"#),
            unknown_argument: re(r#"^Unknown argument "(\w+)" on field "(\w+)""#),
            leaf_selection: re(r#"^Field "(\w+)" must not have a selection since type "[^"]+" has no subfields$"#),
            needs_selection: re(r#"^Field "(\w+)" of type "[^"]+" must have a selection of subfields$"#),
            unused_variable: re(r#"^Variable "\$(\w+)" is not used"#),
            undefined_variable: re(r#"^Variable "\$(\w+)" is not defined"#),
            unknown_fragment: re(r#"^Unknown fragment: "(\w+)"$"#),
            invalid_argument: re(r#"^Invalid value for argument "(\w+)", expected type "([^"]+)"$"#),
            invalid_enum: re(r#"^Invalid value for argument "(\w+)", enumeration type "(\w+)" does not contain the value "(\w+)"$"#),
            missing_variable: re(r"^Variable (\w+) is not defined\.$"),
            unknown_operation: re(r#"^Unknown operation named "(.*)"$"#),
            missing_input_field: re(r#"^Invalid value for argument "(\w+)", field "(\w+)" of type "[^"]+" is required but not provided$"#),
            unknown_type: re(r#"^Unknown type "(\w+)"$"#),
        }
    })
}

/// async-graphql's validation and selection errors rewritten as graphql-java's.
pub(crate) fn rewrite(
    document: &ExecutableDocument,
    operation: Option<&OperationDefinition>,
    variables: &Map<String, Value>,
    errors: &[ServerError],
) -> Vec<Value> {
    let p = patterns();
    let mut out: Vec<Value> = Vec::new();
    let mut leaf_paths: Vec<Vec<String>> = Vec::new();
    let mut coerced = false;
    for server_error in errors {
        let message = server_error.message.as_str();
        let pos = server_error.locations.first().copied();
        let located = pos.and_then(|pos| locate(document, pos));
        let classification = server_error
            .extensions
            .as_ref()
            .and_then(|extensions| extensions.get("classification"))
            .and_then(|value| match value {
                async_graphql::Value::String(text) => Some(text.clone()),
                _ => None,
            });
        if let Some(classification) = classification {
            let locations =
                (!server_error.locations.is_empty()).then(|| server_error.locations.clone());
            out.push(error(message, locations, &classification));
            continue;
        }
        if message == "Operation name required in request." {
            out.push(error(
                "Must provide operation name if query contains multiple operations.",
                None,
                "ValidationError",
            ));
            continue;
        }
        if let Some(found) = p.unknown_operation.captures(message) {
            out.push(error(
                &format!("Unknown operation named '{}'.", &found[1]),
                None,
                "ValidationError",
            ));
            continue;
        }
        if message == "Schema is not configured for subscriptions." {
            if !out.iter().any(|e| {
                e["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("UnknownOperation"))
            }) {
                out.push(validation(
                    "Validation error (UnknownOperation): The 'Subscription' operation is not supported by the schema",
                    pos.unwrap_or(Pos { line: 1, column: 1 }),
                ));
            }
            continue;
        }
        let Some(pos) = pos else {
            out.push(error(message, Some(Vec::new()), "ValidationError"));
            continue;
        };
        let text = if let Some(found) = p.unknown_field.captures(message) {
            let parent_is_leaf = catalog().leaves.iter().any(|leaf| leaf == &found[2]);
            let under_leaf = located.as_ref().is_some_and(|located| {
                leaf_paths
                    .iter()
                    .any(|leaf| located.path.starts_with(leaf) && located.path.len() > leaf.len())
            });
            if parent_is_leaf && under_leaf {
                continue;
            }
            format!(
                "{} : Field '{}' in type '{}' is undefined",
                rule("FieldUndefined", located.as_ref()),
                &found[1],
                &found[2]
            )
        } else if let Some(found) = p.missing_argument.captures(message) {
            format!(
                "{} : Missing field argument '{}'",
                rule("MissingFieldArgument", located.as_ref()),
                &found[2]
            )
        } else if let Some(found) = p.unknown_argument.captures(message) {
            format!(
                "{} : Unknown field argument '{}'",
                rule("UnknownArgument", located.as_ref()),
                &found[1]
            )
        } else if let Some(found) = p.leaf_selection.captures(message) {
            let ty = located
                .as_ref()
                .and_then(|located| catalog().fields.get(&located.parent))
                .and_then(|fields| fields.get(&found[1]))
                .map_or_else(String::new, ToString::to_string);
            if let Some(located) = &located {
                leaf_paths.push(located.path.clone());
            }
            format!(
                "{} : Subselection not allowed on leaf type '{ty}' of field '{}'",
                rule("SubselectionNotAllowed", located.as_ref()),
                &found[1]
            )
        } else if let Some(found) = p.needs_selection.captures(message) {
            let ty = located
                .as_ref()
                .and_then(|located| catalog().fields.get(&located.parent))
                .and_then(|fields| fields.get(&found[1]))
                .map_or_else(String::new, ToString::to_string);
            format!(
                "{} : Subselection required for type '{ty}' of field '{}'",
                rule("SubselectionRequired", located.as_ref()),
                &found[1]
            )
        } else if let Some(found) = p.unused_variable.captures(message) {
            format!(
                "Validation error (UnusedVariable) : Unused variable '{}'",
                &found[1]
            )
        } else if let Some(found) = p.undefined_variable.captures(message) {
            let usage = located.as_ref().and_then(|located| {
                located.field.node.arguments.iter().find_map(|(_, value)| {
                    matches!(&value.node, async_graphql_value::Value::Variable(name) if name.as_str() == &found[1])
                        .then_some(value.pos)
                })
            });
            out.push(validation(
                &format!(
                    "{} : Undefined variable '{}'",
                    rule("UndefinedVariable", located.as_ref()),
                    &found[1]
                ),
                usage.unwrap_or(pos),
            ));
            continue;
        } else if let Some(found) = p.unknown_fragment.captures(message) {
            format!(
                "Validation error (UndefinedFragment) : Undefined fragment '{}'",
                &found[1]
            )
        } else if let Some(found) = p.missing_input_field.captures(message) {
            let Some(text) = located
                .as_ref()
                .and_then(|located| missing_fields(located, &found[1]))
            else {
                out.push(validation(message, pos));
                continue;
            };
            text
        } else if let Some(found) = p.unknown_type.captures(message) {
            out.push(validation(
                &format!(
                    "Validation error (UnknownType) : Unknown type '{}'",
                    &found[1]
                ),
                type_name_pos(document, pos, &found[1]).unwrap_or(pos),
            ));
            continue;
        } else if let Some(found) = p.invalid_enum.captures(message)
            && variable_argument(located.as_ref(), &found[1]).is_none()
        {
            let Some(text) = located.as_ref().and_then(|located| {
                wrong_type(located, &found[1], &found[2], |rendered, _| {
                    format!(
                        "Literal value not in allowable values for enum '{}' - '{rendered}'",
                        &found[2]
                    )
                })
            }) else {
                out.push(validation(message, pos));
                continue;
            };
            text
        } else if let Some((argument, variable)) = p
            .invalid_argument
            .captures(message)
            .or_else(|| p.invalid_enum.captures(message))
            .and_then(|found| {
                let argument = found[1].to_owned();
                variable_argument(located.as_ref(), &argument).map(|variable| (argument, variable))
            })
        {
            // A variable argument: graphql-java refuses the variable's value when coercing, or
            // an explicit null for a non-null argument when resolving the arguments.
            if coerced {
                continue;
            }
            coerced = true;
            if let Some(converted) =
                operation.and_then(|operation| coercion(operation, variables, &variable))
            {
                out.push(converted);
                continue;
            }
            let ty = located.as_ref().and_then(|located| {
                catalog()
                    .arguments
                    .get(&(
                        located.parent.clone(),
                        located.field.node.name.node.to_string(),
                    ))
                    .and_then(|args| args.get(&argument))
            });
            match ty {
                Some(ty) if !ty.nullable && variables.get(&variable).is_none_or(Value::is_null) => {
                    out.push(error(
                        &format!(
                            "Argument '{argument}' has coerced Null value for NonNull type '{ty}'"
                        ),
                        None,
                        "ValidationError",
                    ));
                }
                _ => out.push(validation(message, pos)),
            }
            continue;
        } else if let Some(found) = p.invalid_argument.captures(message) {
            let ty = found[2].trim_end_matches('!').to_owned();
            let Some(text) = located.as_ref().and_then(|located| {
                wrong_type(located, &found[1], &ty, |_, kind| {
                    format!(
                        "Expected an AST type of {} but it was a '{kind}'",
                        expected_ast(&ty)
                    )
                })
            }) else {
                out.push(validation(message, pos));
                continue;
            };
            text
        } else if let Some(found) = p.missing_variable.captures(message) {
            if let Some(operation) = operation
                && !coerced
                && let Some(converted) = coercion(operation, variables, &found[1])
            {
                coerced = true;
                out.push(converted);
            }
            continue;
        } else {
            message.to_owned()
        };
        out.push(validation(&text, pos));
    }
    out
}

/// The variable an argument of the located field is bound to.
fn variable_argument(located: Option<&Located<'_>>, argument: &str) -> Option<String> {
    located?
        .field
        .node
        .arguments
        .iter()
        .find(|(name, _)| name.node.as_str() == argument)
        .and_then(|(_, value)| match &value.node {
            async_graphql_value::Value::Variable(name) => Some(name.to_string()),
            _ => None,
        })
}

/// `WrongType ... is missing required fields '[a, b]'` for an input object literal.
fn missing_fields(located: &Located<'_>, argument: &str) -> Option<String> {
    let (_, value) = located
        .field
        .node
        .arguments
        .iter()
        .find(|(name, _)| name.node.as_str() == argument)?;
    let async_graphql_value::Value::Object(given) = &value.node else {
        return None;
    };
    let ty = catalog()
        .arguments
        .get(&(
            located.parent.clone(),
            located.field.node.name.node.to_string(),
        ))?
        .get(argument)?;
    let fields = catalog().inputs.get(base_name(ty))?;
    let missing: Vec<&str> = fields
        .iter()
        .filter(|(name, field_type, has_default)| {
            !field_type.nullable && !has_default && !given.keys().any(|key| key.as_str() == name)
        })
        .map(|(name, _, _)| name.as_str())
        .collect();
    Some(format!(
        "{} : argument '{argument}' with value '{}' is missing required fields '[{}]'",
        rule("WrongType", Some(located)),
        ast_value(&value.node).0,
        missing.join(", ")
    ))
}

/// The position of the type name after `on` from `pos` (an inline fragment's or a fragment's).
fn type_name_pos(document: &ExecutableDocument, pos: Pos, name: &str) -> Option<Pos> {
    fn walk(set: &SelectionSet, pos: Pos) -> Option<Pos> {
        for item in &set.items {
            match &item.node {
                Selection::InlineFragment(fragment) => {
                    if item.pos == pos || fragment.pos == pos {
                        return fragment.node.type_condition.as_ref().map(|c| c.node.on.pos);
                    }
                    if let Some(found) = walk(&fragment.node.selection_set.node, pos) {
                        return Some(found);
                    }
                }
                Selection::Field(field) => {
                    if let Some(found) = walk(&field.node.selection_set.node, pos) {
                        return Some(found);
                    }
                }
                Selection::FragmentSpread(_) => {}
            }
        }
        None
    }
    for (_, operation) in document.operations.iter() {
        if let Some(found) = walk(&operation.node.selection_set.node, pos) {
            return Some(found);
        }
    }
    for fragment in document.fragments.values() {
        if fragment.node.type_condition.node.on.node.as_str() == name
            && (fragment.pos == pos || fragment.node.type_condition.pos == pos)
        {
            return Some(fragment.node.type_condition.node.on.pos);
        }
        if let Some(found) = walk(&fragment.node.selection_set.node, pos) {
            return Some(found);
        }
    }
    None
}

/// Literal arguments graphql-java's validation refuses and async-graphql accepts: an `Int` over
/// 32 bits, a string for an enum.
pub(crate) fn literal_checks(
    document: &ExecutableDocument,
    operation: &OperationDefinition,
) -> Option<Value> {
    fn check(path: &[String], parent: &str, field: &Positioned<Field>) -> Option<Value> {
        let args = catalog()
            .arguments
            .get(&(parent.to_owned(), field.node.name.node.to_string()))?;
        for (name, value) in &field.node.arguments {
            let Some(ty) = args.get(name.node.as_str()) else {
                continue;
            };
            let base = base_name(ty);
            let (rendered, kind) = ast_value(&value.node);
            let detail = match &value.node {
                async_graphql_value::Value::Number(number)
                    if base == "Int"
                        && !number.is_f64()
                        && number.as_i64().is_none_or(|n| i32::try_from(n).is_err()) =>
                {
                    format!("Expected value to be in the integer range, but it was a '{number}'")
                }
                async_graphql_value::Value::String(_) if catalog().enums.contains_key(base) => {
                    format!("Expected an AST type of 'EnumValue' but it was a '{kind}'")
                }
                _ => continue,
            };
            return Some(validation(
                &format!(
                    "Validation error (WrongType@[{}]) : argument '{}' with value '{rendered}' is not a valid '{base}' - {detail}",
                    path.join("/"),
                    name.node
                ),
                name.pos,
            ));
        }
        None
    }
    fn walk(
        set: &SelectionSet,
        parent: &str,
        document: &ExecutableDocument,
        prefix: &[String],
        guard: usize,
    ) -> Option<Value> {
        if guard > 64 {
            return None;
        }
        for item in &set.items {
            match &item.node {
                Selection::Field(field) => {
                    let mut path = prefix.to_vec();
                    path.push(field.node.name.node.to_string());
                    if let Some(found) = check(&path, parent, field) {
                        return Some(found);
                    }
                    let child = catalog()
                        .fields
                        .get(parent)
                        .and_then(|fields| fields.get(field.node.name.node.as_str()))
                        .map_or("", base_name);
                    if let Some(found) = walk(
                        &field.node.selection_set.node,
                        child,
                        document,
                        &path,
                        guard + 1,
                    ) {
                        return Some(found);
                    }
                }
                Selection::InlineFragment(fragment) => {
                    if let Some(found) = walk(
                        &fragment.node.selection_set.node,
                        parent,
                        document,
                        prefix,
                        guard + 1,
                    ) {
                        return Some(found);
                    }
                }
                Selection::FragmentSpread(spread) => {
                    if let Some(fragment) = document.fragments.get(&spread.node.fragment_name.node)
                        && let Some(found) = walk(
                            &fragment.node.selection_set.node,
                            parent,
                            document,
                            prefix,
                            guard + 1,
                        )
                    {
                        return Some(found);
                    }
                }
            }
        }
        None
    }
    walk(
        &operation.selection_set.node,
        root_type(operation.ty),
        document,
        &[],
        0,
    )
}

/// Variables of type `ID` as graphql-java coerces them: any scalar becomes its text.
pub(crate) fn coerce_ids(operation: &OperationDefinition, variables: &mut Map<String, Value>) {
    for definition in &operation.variable_definitions {
        let ty = &definition.node.var_type.node;
        if !matches!(&ty.base, BaseType::Named(name) if name.as_str() == "ID") {
            continue;
        }
        let name = definition.node.name.node.as_str();
        if let Some(value) = variables.get_mut(name) {
            match value {
                Value::Bool(flag) => *value = Value::String(flag.to_string()),
                Value::Number(number) if number.is_f64() => {
                    *value = Value::String(number.to_string());
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_have_message_locations_and_classification() {
        assert_eq!(
            error(
                "m",
                Some(vec![Pos { line: 2, column: 5 }]),
                "ValidationError"
            ),
            serde_json::json!({
                "message": "m",
                "locations": [{"line": 2, "column": 5}],
                "extensions": {"classification": "ValidationError"}
            })
        );
        assert_eq!(
            error("m", None, "InvalidSyntax"),
            serde_json::json!({"message": "m", "extensions": {"classification": "InvalidSyntax"}})
        );
        assert_eq!(
            error("m", Some(vec![]), "X")["locations"],
            serde_json::json!([])
        );
    }

    #[test]
    fn offsets_become_lines_and_columns_in_characters() {
        let query = "{\n  é x\n}";
        assert_eq!(position(query, 0), Pos { line: 1, column: 1 });
        assert_eq!(position(query, 2), Pos { line: 2, column: 1 });
        // `é` is two bytes but one column.
        assert_eq!(position(query, 6), Pos { line: 2, column: 4 });
        assert_eq!(position(query, 1000), Pos { line: 3, column: 2 });
    }

    #[test]
    fn text_is_taken_from_a_position_to_the_end() {
        let query = "query {\n  products\n}";
        assert_eq!(text_at(query, Pos { line: 2, column: 3 }), "products\n}");
        assert_eq!(text_at(query, Pos { line: 1, column: 1 }), query);
        assert_eq!(text_at(query, Pos { line: 9, column: 1 }), "");
    }
}
