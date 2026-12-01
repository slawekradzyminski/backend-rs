//! `MaxQueryDepthInstrumentation(20)` and the `MaxQueryComplexityInstrumentation(1000)` of
//! `CommerceGraphQlConfig`, measured on the selected operation (fragments expanded) after
//! validation, before execution.

use std::sync::Arc;

use async_graphql::extensions::{Extension, ExtensionContext, ExtensionFactory, NextValidation};
use async_graphql::parser::types::{
    DocumentOperations, ExecutableDocument, OperationDefinition, Selection, SelectionSet,
};
use async_graphql::{ErrorExtensionValues, ServerError, ValidationResult, Value as GqlValue};
use serde_json::{Map, Value};

const MAX_DEPTH: usize = 20;
const MAX_COMPLEXITY: i64 = 1000;
const PAGED_FIELDS: [&str; 4] = ["carts", "orders", "inventory", "inventoryMovements"];

/// What is checked once validation passed: the measured depth and complexity of the selected
/// operation, and a refusal graphql-java reaches before execution that async-graphql does not
/// (an `Int` literal over 32 bits, a variable value it would not coerce).
pub(crate) struct Checked {
    pub limits: Option<(usize, i64)>,
    pub refused: Option<Value>,
}

/// The operation the request selects (`operationName`, or the only operation).
pub(crate) fn select<'a>(
    document: &'a ExecutableDocument,
    name: Option<&str>,
) -> Option<&'a OperationDefinition> {
    match (&document.operations, name) {
        (DocumentOperations::Single(operation), None) => Some(&operation.node),
        (DocumentOperations::Multiple(map), None) if map.len() == 1 => {
            map.values().next().map(|operation| &operation.node)
        }
        (DocumentOperations::Multiple(map), Some(name)) => {
            map.get(name).map(|operation| &operation.node)
        }
        (DocumentOperations::Single(_), Some(_)) | (DocumentOperations::Multiple(_), None) => None,
    }
}

pub(crate) fn analyse(
    document: &ExecutableDocument,
    operation: &OperationDefinition,
    variables: &Map<String, Value>,
) -> (usize, i64) {
    let walker = Walker {
        document,
        operation,
        variables,
    };
    let selection = &operation.selection_set.node;
    (
        walker.depth(selection, 1, 0),
        walker.complexity(selection, 0),
    )
}

struct Walker<'a> {
    document: &'a ExecutableDocument,
    operation: &'a OperationDefinition,
    variables: &'a Map<String, Value>,
}

/// Fragment cycles are a validation error; the walk stops at this nesting anyway.
const GUARD: usize = 256;

impl Walker<'_> {
    /// The fields of a selection set with fragments expanded; a field node reached twice (the
    /// same fragment spread twice) counts once, as graphql-java's traversal merges it.
    fn fields<'s>(
        &'s self,
        set: &'s SelectionSet,
        guard: usize,
        out: &mut Vec<&'s async_graphql::parser::types::Field>,
    ) {
        if guard > GUARD {
            return;
        }
        for item in &set.items {
            match &item.node {
                Selection::Field(field) => {
                    if !out
                        .iter()
                        .any(|seen| std::ptr::eq(*seen, &raw const field.node))
                    {
                        out.push(&field.node);
                    }
                }
                Selection::InlineFragment(fragment) => {
                    self.fields(&fragment.node.selection_set.node, guard + 1, out);
                }
                Selection::FragmentSpread(spread) => {
                    if let Some(fragment) =
                        self.document.fragments.get(&spread.node.fragment_name.node)
                    {
                        self.fields(&fragment.node.selection_set.node, guard + 1, out);
                    }
                }
            }
        }
    }

    fn depth(&self, set: &SelectionSet, level: usize, guard: usize) -> usize {
        let mut fields = Vec::new();
        self.fields(set, guard, &mut fields);
        fields
            .iter()
            .map(|field| {
                if guard > GUARD {
                    level
                } else {
                    level.max(self.depth(&field.selection_set.node, level + 1, guard + 1))
                }
            })
            .max()
            .unwrap_or(0)
    }

    fn complexity(&self, set: &SelectionSet, guard: usize) -> i64 {
        let mut fields = Vec::new();
        self.fields(set, guard, &mut fields);
        fields
            .iter()
            .map(|field| {
                let children = if guard > GUARD {
                    0
                } else {
                    self.complexity(&field.selection_set.node, guard + 1)
                };
                let name = field.name.node.as_str();
                let argument = if name == "products" { "limit" } else { "size" };
                let multiplier = if name == "products" || PAGED_FIELDS.contains(&name) {
                    self.int_argument(field, argument)
                        .unwrap_or(20)
                        .clamp(1, 101)
                } else {
                    1
                };
                1i64.saturating_add(multiplier.saturating_mul(children))
            })
            .fold(0i64, i64::saturating_add)
    }

    /// An argument's value: a literal, or a variable (its value, else its default).
    fn int_argument(&self, field: &async_graphql::parser::types::Field, name: &str) -> Option<i64> {
        let (_, value) = field
            .arguments
            .iter()
            .find(|(arg, _)| arg.node.as_str() == name)?;
        match &value.node {
            async_graphql_value::Value::Number(number) => number.as_i64(),
            async_graphql_value::Value::Variable(variable) => {
                if let Some(value) = self.variables.get(variable.as_str()) {
                    return value.as_i64();
                }
                self.operation
                    .variable_definitions
                    .iter()
                    .find(|definition| definition.node.name.node == *variable)
                    .and_then(|definition| definition.node.default_value.as_ref())
                    .and_then(|value| match &value.node {
                        GqlValue::Number(number) => number.as_i64(),
                        _ => None,
                    })
            }
            _ => None,
        }
    }
}

fn aborted(message: String) -> ServerError {
    let mut error = ServerError::new(message, None);
    let mut extensions = ErrorExtensionValues::default();
    extensions.set("classification", "ExecutionAborted");
    error.extensions = Some(extensions);
    error
}

/// The extension that refuses an operation over either limit after validation passed.
pub(crate) struct Limits;

impl ExtensionFactory for Limits {
    fn create(&self) -> Arc<dyn Extension> {
        Arc::new(LimitsExtension)
    }
}

struct LimitsExtension;

#[async_graphql::async_trait::async_trait]
impl Extension for LimitsExtension {
    async fn validation(
        &self,
        ctx: &ExtensionContext<'_>,
        next: NextValidation<'_>,
    ) -> Result<ValidationResult, Vec<ServerError>> {
        let result = next.run(ctx).await?;
        let Some(checked) = ctx.data_opt::<Checked>() else {
            return Ok(result);
        };
        if let Some(refused) = &checked.refused {
            let mut error = ServerError::new(refused["message"].as_str().unwrap_or_default(), None);
            error.locations = refused["locations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|location| {
                    Some(async_graphql::Pos {
                        line: usize::try_from(location["line"].as_u64()?).ok()?,
                        column: usize::try_from(location["column"].as_u64()?).ok()?,
                    })
                })
                .collect();
            let mut extensions = ErrorExtensionValues::default();
            extensions.set(
                "classification",
                refused["extensions"]["classification"]
                    .as_str()
                    .unwrap_or("ValidationError"),
            );
            error.extensions = Some(extensions);
            return Err(vec![error]);
        }
        if let Some((depth, complexity)) = checked.limits {
            if depth > MAX_DEPTH {
                return Err(vec![aborted(format!(
                    "maximum query depth exceeded {depth} > {MAX_DEPTH}"
                ))]);
            }
            if complexity > MAX_COMPLEXITY {
                return Err(vec![aborted(format!(
                    "maximum query complexity exceeded {complexity} > {MAX_COMPLEXITY}"
                ))]);
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure(query: &str, name: Option<&str>, variables: &Value) -> Option<(usize, i64)> {
        let document = async_graphql::parser::parse_query(query).unwrap();
        let variables = variables.as_object().cloned().unwrap_or_default();
        select(&document, name).map(|operation| analyse(&document, operation, &variables))
    }

    #[test]
    fn depth_counts_nested_fields() {
        assert_eq!(measure("{ __typename }", None, &Value::Null), Some((1, 1)));
        assert_eq!(
            measure("{ cart { items { product { id } } } }", None, &Value::Null).map(|m| m.0),
            Some(4)
        );
        let deep = format!("{{ {} x {} }}", "a { ".repeat(25), "} ".repeat(25));
        assert_eq!(measure(&deep, None, &Value::Null).map(|m| m.0), Some(26));
    }

    #[test]
    fn paged_fields_multiply_their_children() {
        // Default page size 20: 1 + 20 * (1 + 1).
        assert_eq!(
            measure("{ orders { items { id } } }", None, &Value::Null).map(|m| m.1),
            Some(41)
        );
        assert_eq!(
            measure(
                "{ products(limit: 5) { items { id name } } }",
                None,
                &Value::Null
            )
            .map(|m| m.1),
            Some(1 + 5 * 3)
        );
        // The multiplier is clamped to 1..=101.
        assert_eq!(
            measure("{ carts(size: 0) { total } }", None, &Value::Null).map(|m| m.1),
            Some(2)
        );
        assert_eq!(
            measure("{ inventory(size: 5000) { total } }", None, &Value::Null).map(|m| m.1),
            Some(1 + 101)
        );
        // `size` is not the argument of `products`.
        assert_eq!(
            measure("{ products(size: 1) { total } }", None, &Value::Null).map(|m| m.1),
            Some(21)
        );
    }

    #[test]
    fn variables_and_their_defaults_set_the_multiplier() {
        let query = "query Q($n: Int = 3) { orders(size: $n) { total } }";
        assert_eq!(measure(query, None, &Value::Null).map(|m| m.1), Some(4));
        assert_eq!(
            measure(query, None, &serde_json::json!({"n": 50})).map(|m| m.1),
            Some(51)
        );
        assert_eq!(
            measure(
                "query Q($n: Int) { orders(size: $n) { total } }",
                None,
                &Value::Null
            )
            .map(|m| m.1),
            Some(21)
        );
    }

    #[test]
    fn fragments_are_expanded_and_shared_nodes_counted_once() {
        let query = "query { cart { ...F ...F ... on Cart { total } } } fragment F on Cart { id }";
        assert_eq!(measure(query, None, &Value::Null), Some((2, 3)));
    }

    #[test]
    fn operations_are_selected_by_name() {
        let two = "query A { a } query B { b c }";
        assert_eq!(measure(two, None, &Value::Null), None);
        assert_eq!(measure(two, Some("B"), &Value::Null), Some((1, 2)));
        assert_eq!(measure(two, Some("C"), &Value::Null), None);
        assert_eq!(measure("query A { a }", None, &Value::Null), Some((1, 1)));
        assert_eq!(measure("{ a }", Some("A"), &Value::Null), None);
    }
}
