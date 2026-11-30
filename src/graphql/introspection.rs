//! Introspection answered as graphql-java answers it. async-graphql's own `__schema` and
//! `__type` differ in texts consumers see (built-in scalar and meta-type descriptions, the
//! directive list, an extra `Float` type), so the root introspection fields are re-resolved from
//! `introspection.json`: the complete introspection of the Java v3.25.2 image, captured once.
//! async-graphql still validates the document; only the values are replaced.

use std::collections::HashMap;
use std::sync::OnceLock;

use async_graphql::parser::types::{
    ExecutableDocument, Field, OperationDefinition, Selection, SelectionSet,
};
use serde_json::{Map, Value};

struct Canonical {
    schema: Value,
    types: HashMap<String, Value>,
}

fn canonical() -> &'static Canonical {
    static CANONICAL: OnceLock<Canonical> = OnceLock::new();
    CANONICAL.get_or_init(|| {
        let schema: Value =
            serde_json::from_str(include_str!("introspection.json")).expect("the captured schema");
        let types = schema["types"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|ty| Some((ty["name"].as_str()?.to_owned(), ty.clone())))
            .collect();
        Canonical { schema, types }
    })
}

/// The introspection type a field of an introspection type returns (`None`: a leaf).
fn child_type(parent: &str, field: &str) -> Option<&'static str> {
    Some(match (parent, field) {
        ("__Schema", "types" | "queryType" | "mutationType" | "subscriptionType")
        | ("__Type", "interfaces" | "possibleTypes" | "ofType")
        | ("__Field" | "__InputValue", "type") => "__Type",
        ("__Schema", "directives") => "__Directive",
        ("__Type", "fields") => "__Field",
        ("__Type", "inputFields") | ("__Field" | "__Directive", "args") => "__InputValue",
        ("__Type", "enumValues") => "__EnumValue",
        _ => return None,
    })
}

struct Projector<'a> {
    document: &'a ExecutableDocument,
    variables: &'a Map<String, Value>,
}

/// `includeDeprecated` of a list field (default `false`).
fn include_deprecated(field: &Field, variables: &Map<String, Value>) -> bool {
    field
        .arguments
        .iter()
        .find(|(name, _)| name.node.as_str() == "includeDeprecated")
        .is_some_and(|(_, value)| match &value.node {
            async_graphql_value::Value::Boolean(flag) => *flag,
            async_graphql_value::Value::Variable(name) => variables
                .get(name.as_str())
                .and_then(Value::as_bool)
                .unwrap_or(false),
            _ => false,
        })
}

impl<'a> Projector<'a> {
    /// The fields of a selection set with fragments expanded, in document order.
    fn fields(&self, set: &'a SelectionSet, out: &mut Vec<&'a Field>, guard: usize) {
        if guard > 64 {
            return;
        }
        for item in &set.items {
            match &item.node {
                Selection::Field(field) => out.push(&field.node),
                Selection::InlineFragment(fragment) => {
                    self.fields(&fragment.node.selection_set.node, out, guard + 1);
                }
                Selection::FragmentSpread(spread) => {
                    if let Some(fragment) =
                        self.document.fragments.get(&spread.node.fragment_name.node)
                    {
                        self.fields(&fragment.node.selection_set.node, out, guard + 1);
                    }
                }
            }
        }
    }

    /// A `__Type` reference: named types resolve to the full type, wrappers stay as they are.
    fn resolve_type(node: &Value) -> &Value {
        match node["name"].as_str() {
            Some(name) => canonical().types.get(name).unwrap_or(node),
            None => node,
        }
    }

    /// The fields of the selection sets grouped by response key (fields with the same key merge
    /// their selections), in document order.
    fn grouped(&self, sets: &[&'a SelectionSet]) -> Vec<(String, Vec<&'a Field>)> {
        let mut fields = Vec::new();
        for set in sets {
            self.fields(set, &mut fields, 0);
        }
        let mut groups: Vec<(String, Vec<&'a Field>)> = Vec::new();
        for field in fields {
            let key = field.alias.as_ref().map_or_else(
                || field.name.node.to_string(),
                |alias| alias.node.to_string(),
            );
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, members)) => members.push(field),
                None => groups.push((key, vec![field])),
            }
        }
        groups
    }

    fn project(&self, node: &Value, ty: &str, sets: &[&'a SelectionSet]) -> Value {
        let node = if ty == "__Type" {
            Self::resolve_type(node)
        } else {
            node
        };
        let mut out = Map::new();
        for (key, members) in self.grouped(sets) {
            let field = members[0];
            let name = field.name.node.as_str();
            let children: Vec<&'a SelectionSet> = members
                .iter()
                .map(|member| &member.selection_set.node)
                .collect();
            let value = if name == "__typename" {
                Value::from(ty)
            } else {
                let raw = node.get(name).cloned().unwrap_or(Value::Null);
                match (child_type(ty, name), raw) {
                    (Some(child), Value::Array(items)) => {
                        let all = !matches!(name, "fields" | "enumValues" | "inputFields" | "args")
                            || include_deprecated(field, self.variables);
                        Value::Array(
                            items
                                .iter()
                                .filter(|item| all || item["isDeprecated"] != Value::Bool(true))
                                .map(|item| self.project(item, child, &children))
                                .collect(),
                        )
                    }
                    (Some(child), item @ Value::Object(_)) => self.project(&item, child, &children),
                    (_, raw) => raw,
                }
            };
            out.insert(key, value);
        }
        Value::Object(out)
    }
}

/// `__type(name:)`'s argument: a literal or a variable.
fn type_argument(field: &Field, variables: &Map<String, Value>) -> Option<String> {
    let (_, value) = field
        .arguments
        .iter()
        .find(|(name, _)| name.node.as_str() == "name")?;
    match &value.node {
        async_graphql_value::Value::String(text) => Some(text.clone()),
        async_graphql_value::Value::Variable(name) => variables
            .get(name.as_str())
            .and_then(Value::as_str)
            .map(str::to_owned),
        _ => None,
    }
}

/// Replaces the values of the operation's root `__schema` and `__type` fields in `data`.
pub(crate) fn patch(
    document: &ExecutableDocument,
    operation: &OperationDefinition,
    variables: &Map<String, Value>,
    data: &mut Value,
) {
    let Value::Object(map) = data else {
        return;
    };
    let projector = Projector {
        document,
        variables,
    };
    for (key, members) in projector.grouped(&[&operation.selection_set.node]) {
        let field = members[0];
        let sets: Vec<&SelectionSet> = members
            .iter()
            .map(|member| &member.selection_set.node)
            .collect();
        let value = match field.name.node.as_str() {
            "__schema" => projector.project(&canonical().schema, "__Schema", &sets),
            "__type" => match type_argument(field, variables)
                .and_then(|name| canonical().types.get(&name))
            {
                Some(ty) => projector.project(ty, "__Type", &sets),
                None => Value::Null,
            },
            _ => continue,
        };
        if map.contains_key(&key) {
            map.insert(key, value);
        }
    }
}

/// `GoodFaithIntrospection`: in the merged operation, `__schema`, `__type` and the list fields
/// of `__Type` that make introspection expensive may each appear once.
pub(crate) fn good_faith(
    document: &ExecutableDocument,
    operation: &OperationDefinition,
) -> Option<Value> {
    const LIMITED: [(&str, &str); 6] = [
        ("Query", "__schema"),
        ("Query", "__type"),
        ("__Type", "fields"),
        ("__Type", "inputFields"),
        ("__Type", "interfaces"),
        ("__Type", "possibleTypes"),
    ];
    fn walk<'a>(
        projector: &Projector<'a>,
        sets: &[&'a SelectionSet],
        ty: &str,
        counts: &mut HashMap<(String, String), usize>,
        guard: usize,
    ) -> Option<String> {
        if guard > 64 {
            return None;
        }
        for (_, members) in projector.grouped(sets) {
            let name = members[0].name.node.as_str();
            let coordinate = (ty.to_owned(), name.to_owned());
            if LIMITED.iter().any(|(t, f)| *t == ty && *f == name) {
                let count = counts.entry(coordinate.clone()).or_insert(0);
                *count += 1;
                if *count > 1 {
                    return Some(format!("{}.{}", coordinate.0, coordinate.1));
                }
            }
            let child = match (ty, name) {
                ("Query", "__schema") => Some("__Schema"),
                ("Query", "__type") => Some("__Type"),
                (parent, field) if parent.starts_with("__") => child_type(parent, field),
                _ => None,
            };
            if let Some(child) = child {
                let sets: Vec<&'a SelectionSet> = members
                    .iter()
                    .map(|member| &member.selection_set.node)
                    .collect();
                if let Some(found) = walk(projector, &sets, child, counts, guard + 1) {
                    return Some(found);
                }
            }
        }
        None
    }
    let variables = Map::new();
    let projector = Projector {
        document,
        variables: &variables,
    };
    let root = match operation.ty {
        async_graphql::parser::types::OperationType::Query => "Query",
        _ => return None,
    };
    let mut counts = HashMap::new();
    let coordinate = walk(
        &projector,
        &[&operation.selection_set.node],
        root,
        &mut counts,
        0,
    )?;
    Some(serde_json::json!({
        "message": format!("This request is not asking for introspection in good faith - {coordinate} is present too often!"),
        "extensions": {"classification": "BadFaithIntrospection"},
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_captured_schema_has_the_commerce_types() {
        let names: Vec<&str> = canonical().types.keys().map(String::as_str).collect();
        assert!(names.contains(&"Query"));
        assert!(!names.contains(&"Float"));
        assert_eq!(
            canonical().schema["directives"].as_array().map(Vec::len),
            Some(7)
        );
    }

    #[test]
    fn root_fields_are_projected_with_aliases() {
        let document = async_graphql::parser::parse_query(
            r#"{ t: __type(name: "OrderStatus") { name kind enumValues { name } } __schema { description q: queryType { name } } }"#,
        )
        .unwrap();
        let operation = crate::graphql::limits::select(&document, None).unwrap();
        let mut data = serde_json::json!({"t": {}, "__schema": {}});
        patch(&document, operation, &Map::new(), &mut data);
        assert_eq!(data["t"]["kind"], "ENUM");
        assert_eq!(data["t"]["enumValues"][0]["name"], "PENDING");
        assert_eq!(data["__schema"]["description"], Value::Null);
        assert_eq!(data["__schema"]["q"]["name"], "Query");
    }
}
