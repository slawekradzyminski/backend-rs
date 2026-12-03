//! `GET /api/v1/products/search`: every parameter is bound as a string and validated at once; the
//! 400 body is the map of every problem, keyed by parameter (in insertion order).
//!
//! One page query with the filters and the order in SQL, one aggregate query for the ratings of
//! the page, one grouped query for the facets, which ignore the category filter. Text matching
//! is `translate(lower(column), accented, plain) LIKE '%term%' ESCAPE '\'`, the term lower-cased
//! and folded the same way.

use std::collections::HashMap;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::Row;
use sqlx::postgres::PgArguments;
use sqlx::query::Query as SqlQuery;

use crate::AppState;
use crate::decimal::ScaledDecimal;
use crate::error::ApiResult;
use crate::params::Query;
use crate::validation::{is_blank, trim_controls, utf16_len};

use super::{PRODUCT_COLUMNS, Product, local_date_time};

const ACCENTED: &str = "ąćęłńóśźżĄĆĘŁŃÓŚŹŻàáâãäåāăèéêëēěìíîïīòôõöøōőùúûüūůűýÿçčďğľĺňřšťžñÀÁÂÃÄÅĀĂÈÉÊËĒĚÌÍÎÏĪÒÔÕÖØŌŐÙÚÛÜŪŮŰÝŸÇČĎĞĽĹŇŘŠŤŽÑ";
const PLAIN: &str = "acelnoszzacelnoszzaaaaaaaaeeeeeeiiiiiooooooouuuuuuuyyccdgllnrstznaaaaaaaaeeeeeeiiiiiooooooouuuuuuuyyccdgllnrstzn";

const SORTS: [&str; 6] = [
    "relevance",
    "newest",
    "price_asc",
    "price_desc",
    "name_asc",
    "rating_desc",
];

/// `SearchFolding.fold`.
fn fold(value: &str) -> String {
    let accented: Vec<char> = ACCENTED.chars().collect();
    let plain: Vec<char> = PLAIN.chars().collect();
    value
        .chars()
        .map(|c| match accented.iter().position(|a| *a == c) {
            Some(index) => plain[index],
            None => c,
        })
        .collect()
}

/// `ProductSearchCriteria.likePattern`.
fn like_pattern(query: &str) -> String {
    let mut pattern = String::from("%");
    for c in fold(&query.to_lowercase()).chars() {
        if c == '\\' || c == '%' || c == '_' {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

/// Validated search parameters.
#[derive(Debug, Clone, PartialEq)]
struct Criteria {
    like_pattern: Option<String>,
    categories: Vec<String>,
    min_price: Option<ScaledDecimal>,
    max_price: Option<ScaledDecimal>,
    min_rating: Option<ScaledDecimal>,
    in_stock_only: bool,
    sort: &'static str,
    page: i32,
    size: i32,
}

fn is_absent(value: Option<&str>) -> bool {
    value.is_none_or(is_blank)
}

/// `Integer.valueOf(value.trim())`.
fn parse_integer(value: &str) -> Option<i32> {
    let text = trim_controls(value);
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.strip_prefix('+').unwrap_or(text).parse().ok()
}

/// `ProductSearchCriteria.parse`: the criteria, or the errors in insertion order.
fn parse(query: &Query) -> Result<Criteria, Vec<(&'static str, String)>> {
    let mut errors: Vec<(&'static str, String)> = Vec::new();
    let put =
        |errors: &mut Vec<(&'static str, String)>, key: &'static str, message: String| match errors
            .iter_mut()
            .find(|(k, _)| *k == key)
        {
            Some(entry) => entry.1 = message,
            None => errors.push((key, message)),
        };
    let decimal = |errors: &mut Vec<(&'static str, String)>, name: &'static str| {
        let value = query.string(name);
        if is_absent(value.as_deref()) {
            return None;
        }
        let parsed = ScaledDecimal::parse(trim_controls(value.as_deref().unwrap_or("")));
        if parsed.is_none() {
            put(errors, name, "must be a number".into());
        }
        parsed
    };
    let min_price = decimal(&mut errors, "minPrice");
    let max_price = decimal(&mut errors, "maxPrice");
    let min_rating = decimal(&mut errors, "minRating");
    let in_stock = query.string("inStock");
    let in_stock_only = if is_absent(in_stock.as_deref()) {
        false
    } else {
        let flag = trim_controls(in_stock.as_deref().unwrap_or(""));
        if flag.eq_ignore_ascii_case("false") {
            false
        } else if flag.eq_ignore_ascii_case("true") {
            true
        } else {
            put(&mut errors, "inStock", "must be true or false".into());
            false
        }
    };
    let integer = |errors: &mut Vec<(&'static str, String)>, name: &'static str| {
        let value = query.string(name);
        if is_absent(value.as_deref()) {
            return None;
        }
        let parsed = parse_integer(value.as_deref().unwrap_or(""));
        if parsed.is_none() {
            put(errors, name, "must be an integer".into());
        }
        parsed
    };
    let page = integer(&mut errors, "page");
    let size = integer(&mut errors, "size");
    let q = query.string("q").unwrap_or_default();
    let q = trim_controls(&q).to_owned();
    if utf16_len(&q) > 100 {
        put(&mut errors, "q", "must be at most 100 characters".into());
    }
    let mut categories: Vec<String> = Vec::new();
    for value in query.values("category") {
        for name in value.split(',') {
            let name = trim_controls(name);
            if name.is_empty() {
                continue;
            }
            let name = name.to_lowercase();
            if !categories.contains(&name) {
                categories.push(name);
            }
        }
    }
    if categories.len() > 20 {
        put(
            &mut errors,
            "category",
            "must list at most 20 categories".into(),
        );
    }
    if min_price.as_ref().is_some_and(|p| p.signum() < 0) {
        put(&mut errors, "minPrice", "must be zero or greater".into());
    }
    if max_price.as_ref().is_some_and(|p| p.signum() < 0) {
        put(&mut errors, "maxPrice", "must be zero or greater".into());
    }
    if let (Some(min), Some(max)) = (&min_price, &max_price)
        && min.compare(max) == std::cmp::Ordering::Greater
        && !errors.iter().any(|(k, _)| *k == "minPrice")
    {
        errors.push(("minPrice", "must not be greater than maxPrice".into()));
    }
    if let Some(rating) = &min_rating
        && (rating.compare(&ScaledDecimal::from_i64(1)) == std::cmp::Ordering::Less
            || rating.compare(&ScaledDecimal::from_i64(5)) == std::cmp::Ordering::Greater)
    {
        put(&mut errors, "minRating", "must be between 1 and 5".into());
    }
    let sort_value = query.string("sort");
    let mut sort = "relevance";
    if !is_absent(sort_value.as_deref()) {
        let normalized = trim_controls(sort_value.as_deref().unwrap_or("")).to_uppercase();
        match SORTS
            .iter()
            .find(|candidate| candidate.to_uppercase() == normalized)
        {
            Some(found) => sort = found,
            None => put(
                &mut errors,
                "sort",
                format!("must be one of {}", SORTS.join(", ")),
            ),
        }
    }
    let page = page.unwrap_or(0);
    if page < 0 {
        put(&mut errors, "page", "must be zero or greater".into());
    }
    let size = size.unwrap_or(20);
    if !(1..=100).contains(&size) {
        put(&mut errors, "size", "must be between 1 and 100".into());
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let like_pattern = (!q.is_empty()).then(|| like_pattern(&q));
    if sort == "relevance" && like_pattern.is_none() {
        sort = "newest";
    }
    Ok(Criteria {
        like_pattern,
        categories,
        min_price,
        max_price,
        min_rating,
        in_stock_only,
        sort,
        page,
        size,
    })
}

/// A bind value of the dynamic queries.
#[derive(Debug, Clone)]
enum Bind {
    Text(String),
    Float(f64),
}

/// The SQL of the filters (`ProductSearchSpecifications.filters`) over alias `p`.
fn filters(criteria: &Criteria, include_category: bool, binds: &mut Vec<Bind>) -> String {
    let mut predicates = Vec::new();
    let param = |binds: &mut Vec<Bind>, bind: Bind| {
        binds.push(bind);
        format!("${}", binds.len())
    };
    if let Some(pattern) = &criteria.like_pattern {
        let pattern = param(binds, Bind::Text(pattern.clone()));
        let fold = |column: &str| {
            format!(
                "translate(lower(p.{column}), '{ACCENTED}', '{PLAIN}') LIKE {pattern} ESCAPE '\\'"
            )
        };
        predicates.push(format!(
            "({} OR {} OR {})",
            fold("name"),
            fold("category"),
            fold("description")
        ));
    }
    if include_category && !criteria.categories.is_empty() {
        let list: Vec<String> = criteria
            .categories
            .iter()
            .map(|c| param(binds, Bind::Text(c.clone())))
            .collect();
        predicates.push(format!("lower(p.category) IN ({})", list.join(", ")));
    }
    if let Some(min) = &criteria.min_price {
        let at = param(binds, Bind::Text(min.to_string()));
        predicates.push(format!("p.price >= {at}::numeric"));
    }
    if let Some(max) = &criteria.max_price {
        let at = param(binds, Bind::Text(max.to_string()));
        // Bug mode B03.
        if crate::bugs::on(crate::bugs::Bug::B03) {
            predicates.push(format!("p.price < {at}::numeric"));
        } else {
            predicates.push(format!("p.price <= {at}::numeric"));
        }
    }
    if criteria.in_stock_only {
        predicates.push("p.stock_quantity > 0".to_owned());
    }
    if let Some(rating) = &criteria.min_rating {
        let at = param(binds, Bind::Float(rating.to_f64()));
        predicates.push(format!("{AVERAGE_RATING} >= {at}::float8"));
    }
    if predicates.is_empty() {
        "TRUE".to_owned()
    } else {
        predicates.join(" AND ")
    }
}

const AVERAGE_RATING: &str = "(SELECT avg(r.rating::float8) FROM product_reviews r \
     WHERE r.product_id = p.id AND r.status = 'APPROVED')";
const REVIEW_COUNT: &str = "(SELECT count(r.id) FROM product_reviews r \
     WHERE r.product_id = p.id AND r.status = 'APPROVED')";

fn order_by(criteria: &Criteria, binds: &[Bind]) -> String {
    let relevance = || {
        // The pattern is the first bind of the filters.
        let weight = |column: &str, weight: i32| {
            format!(
                "CASE WHEN translate(lower(p.{column}), '{ACCENTED}', '{PLAIN}') LIKE $1 ESCAPE '\\' \
                 THEN {weight} ELSE 0 END"
            )
        };
        format!(
            "{} + {} + {}",
            weight("name", 4),
            weight("category", 2),
            weight("description", 1)
        )
    };
    debug_assert!(criteria.like_pattern.is_none() || matches!(binds.first(), Some(Bind::Text(_))));
    match criteria.sort {
        "relevance" => format!("({}) DESC, lower(p.name) ASC, p.id ASC", relevance()),
        "price_asc" => "p.price ASC, p.id ASC".to_owned(),
        "price_desc" => "p.price DESC, p.id ASC".to_owned(),
        "name_asc" => "lower(p.name) ASC, p.id ASC".to_owned(),
        "rating_desc" => format!(
            "coalesce({AVERAGE_RATING}, 0.0) DESC, {REVIEW_COUNT} DESC, lower(p.name) ASC, p.id ASC"
        ),
        _ => "p.created_at DESC, p.id DESC".to_owned(),
    }
}

fn bind_all<'q>(
    mut query: SqlQuery<'q, sqlx::Postgres, PgArguments>,
    binds: &'q [Bind],
) -> SqlQuery<'q, sqlx::Postgres, PgArguments> {
    for bind in binds {
        query = match bind {
            Bind::Text(text) => query.bind(text),
            Bind::Float(value) => query.bind(*value),
        };
    }
    query
}

/// `ProductSearchItemDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchItem {
    id: i64,
    name: String,
    description: String,
    price: ScaledDecimal,
    stock_quantity: i32,
    category: String,
    image_url: Option<String>,
    #[serde(serialize_with = "local_date_time")]
    created_at: chrono::NaiveDateTime,
    #[serde(serialize_with = "local_date_time")]
    updated_at: chrono::NaiveDateTime,
    average_rating: Option<ScaledDecimal>,
    review_count: i64,
}

#[derive(Debug, Serialize)]
struct CategoryFacet {
    value: String,
    count: i64,
}

#[derive(Debug, Serialize)]
struct PriceRange {
    min: Option<ScaledDecimal>,
    max: Option<ScaledDecimal>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Facets {
    categories: Vec<CategoryFacet>,
    price_range: PriceRange,
    in_stock_count: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchResult {
    content: Vec<SearchItem>,
    page_number: i32,
    page_size: i32,
    total_elements: i64,
    total_pages: i32,
    facets: Facets,
}

pub(crate) async fn search(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let query = Query::of(&uri);
    let criteria = match parse(&query) {
        Ok(criteria) => criteria,
        Err(errors) => {
            let mut map = Map::new();
            for (key, message) in errors {
                map.insert(key.to_owned(), Value::String(message));
            }
            return Ok(crate::error::response(
                StatusCode::BAD_REQUEST,
                &Value::Object(map),
            ));
        }
    };
    let result = run(&state, &criteria).await?;
    crate::users::json(&headers, &result)
}

async fn run(state: &AppState, criteria: &Criteria) -> ApiResult<SearchResult> {
    let mut conn = state.pool.begin().await?;
    let mut binds = Vec::new();
    let predicate = filters(criteria, true, &mut binds);
    let order = order_by(criteria, &binds);
    let offset = i64::from(criteria.page) * i64::from(criteria.size);
    // Bug mode B04.
    let offset = if crate::bugs::on(crate::bugs::Bug::B04) && offset > 0 {
        offset + 1
    } else {
        offset
    };
    // `predicate` and `order` hold fixed SQL with `$n` placeholders (the sort is one of a fixed
    // list; relevance reuses the pattern bound as `$1`) and `size` and `offset` are parsed
    // integers, so the text is safe; `QueryBuilder` cannot reuse `$1` across the clauses.
    let sql = format!(
        "SELECT {} FROM products p WHERE {predicate} ORDER BY {order} LIMIT {} OFFSET {offset}",
        PRODUCT_COLUMNS
            .split(", ")
            .map(|column| format!("p.{column}"))
            .collect::<Vec<_>>()
            .join(", "),
        criteria.size
    );
    let rows = bind_all(sqlx::query(sqlx::AssertSqlSafe(sql.as_str())), &binds)
        .fetch_all(&mut *conn)
        .await?;
    let products = rows
        .iter()
        .map(Product::from_row)
        .collect::<Result<Vec<_>, _>>()?;
    let size = i64::from(criteria.size);
    let fetched = i64::try_from(products.len()).unwrap_or(0);
    // `PageableExecutionUtils.getPage`: no count query when the page tells the total.
    let total = if offset == 0 && size > fetched {
        fetched
    } else if fetched > 0 && size > fetched {
        offset + fetched
    } else {
        let count_sql = format!("SELECT count(p.id) FROM products p WHERE {predicate}");
        bind_all(sqlx::query(sqlx::AssertSqlSafe(count_sql.as_str())), &binds)
            .fetch_one(&mut *conn)
            .await?
            .try_get::<i64, _>(0)?
    };
    let ids: Vec<i64> = products.iter().map(|p| p.id).collect();
    let mut ratings: HashMap<i64, (i64, i64)> = HashMap::new();
    if !ids.is_empty() {
        let rows = sqlx::query(
            "SELECT r.product_id, sum(r.rating)::bigint, count(r.id) FROM product_reviews r \
             WHERE r.status = 'APPROVED' AND r.product_id = ANY($1) GROUP BY r.product_id",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?;
        for row in rows {
            ratings.insert(row.try_get(0)?, (row.try_get(1)?, row.try_get(2)?));
        }
    }
    let content = products
        .into_iter()
        .map(|product| {
            let (average_rating, review_count) = match ratings.get(&product.id) {
                Some((sum, count)) if *count > 0 => {
                    (Some(ScaledDecimal::divide_half_up(*sum, *count, 1)), *count)
                }
                _ => (None, 0),
            };
            SearchItem {
                id: product.id,
                name: product.name,
                description: product.description,
                price: product.price,
                stock_quantity: product.stock_quantity,
                category: product.category,
                image_url: product.image_url,
                created_at: product.created_at,
                updated_at: product.updated_at,
                average_rating,
                review_count,
            }
        })
        .collect();
    let mut facet_binds = Vec::new();
    let facet_predicate = filters(criteria, false, &mut facet_binds);
    let facet_sql = format!(
        "SELECT p.category, count(p.id), min(p.price)::text, max(p.price)::text, \
         sum(CASE WHEN p.stock_quantity > 0 THEN 1 ELSE 0 END)::bigint \
         FROM products p WHERE {facet_predicate} GROUP BY p.category"
    );
    let rows = bind_all(
        sqlx::query(sqlx::AssertSqlSafe(facet_sql.as_str())),
        &facet_binds,
    )
    .fetch_all(&mut *conn)
    .await?;
    conn.commit().await?;
    let mut categories = Vec::new();
    let mut min: Option<ScaledDecimal> = None;
    let mut max: Option<ScaledDecimal> = None;
    let mut in_stock = 0;
    for row in rows {
        let value: String = row.try_get(0)?;
        let count: i64 = row.try_get(1)?;
        let low: Option<String> = row.try_get(2)?;
        let high: Option<String> = row.try_get(3)?;
        in_stock += row.try_get::<Option<i64>, _>(4)?.unwrap_or(0);
        if let Some(low) = low.as_deref().and_then(ScaledDecimal::parse)
            && min
                .as_ref()
                .is_none_or(|m| low.compare(m) == std::cmp::Ordering::Less)
        {
            min = Some(low);
        }
        if let Some(high) = high.as_deref().and_then(ScaledDecimal::parse)
            && max
                .as_ref()
                .is_none_or(|m| high.compare(m) == std::cmp::Ordering::Greater)
        {
            max = Some(high);
        }
        categories.push(CategoryFacet { value, count });
    }
    categories.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.value.encode_utf16().cmp(b.value.encode_utf16()))
    });
    let total_pages = i32::try_from((total + size - 1) / size).unwrap_or(i32::MAX);
    Ok(SearchResult {
        content,
        page_number: criteria.page,
        page_size: criteria.size,
        total_elements: total,
        total_pages,
        facets: Facets {
            categories,
            price_range: PriceRange { min, max },
            in_stock_count: in_stock,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_mode_b03_changes_the_maximum_price_predicate() {
        let found = criteria("minPrice=1&maxPrice=9.50").unwrap();
        let sql = crate::bugs::with_mode(true, || filters(&found, true, &mut Vec::new()));
        assert_eq!(sql, "p.price >= $1::numeric AND p.price < $2::numeric");
        let sql = filters(&found, true, &mut Vec::new());
        assert_eq!(sql, "p.price >= $1::numeric AND p.price <= $2::numeric");
    }

    #[test]
    fn criteria_trim_normalise_and_split() {
        let uri: Uri = "/x?q=%20Za%C5%BC%C3%B3%C5%82%C4%87_%25%20&category=Beauty,%20beauty&category=Home&inStock=TRUE&sort=%20Price_Asc"
            .parse()
            .unwrap();
        let criteria = parse(&Query::of(&uri)).unwrap();
        assert_eq!(criteria.like_pattern.as_deref(), Some("%zazolc\\_\\%%"));
        assert_eq!(criteria.categories, ["beauty", "home"]);
        assert!(criteria.in_stock_only);
        assert_eq!(criteria.sort, "price_asc");
        let uri: Uri = "/x?sort=relevance".parse().unwrap();
        assert_eq!(parse(&Query::of(&uri)).unwrap().sort, "newest");
        let uri: Uri = "/x?minPrice=5&maxPrice=1".parse().unwrap();
        assert_eq!(
            parse(&Query::of(&uri)).unwrap_err(),
            vec![("minPrice", "must not be greater than maxPrice".to_owned())]
        );
    }
    fn criteria(query: &str) -> Result<Criteria, Vec<(&'static str, String)>> {
        let uri: Uri = format!("/x?{query}").parse().unwrap();
        parse(&Query::of(&uri))
    }

    fn error_keys(query: &str) -> Vec<&'static str> {
        criteria(query)
            .unwrap_err()
            .into_iter()
            .map(|(key, _)| key)
            .collect()
    }

    #[test]
    fn defaults_without_parameters() {
        let found = criteria("").unwrap();
        assert_eq!(
            found,
            Criteria {
                like_pattern: None,
                categories: vec![],
                min_price: None,
                max_price: None,
                min_rating: None,
                in_stock_only: false,
                sort: "newest",
                page: 0,
                size: 20,
            }
        );
        // Relevance stays when there is a query.
        assert_eq!(criteria("q=mug").unwrap().sort, "relevance");
        // Blank values count as absent.
        assert_eq!(
            criteria("page=%20&size=&minPrice=%20&inStock=")
                .unwrap()
                .size,
            20
        );
    }

    #[test]
    fn folding_and_like_patterns() {
        assert_eq!(fold("Łódź Ñandú"), "lodz nandu");
        assert_eq!(fold("ÆØ"), "Æo");
        assert_eq!(ACCENTED.chars().count(), PLAIN.chars().count());
        assert_eq!(like_pattern("a\\b"), "%a\\\\b%");
        assert_eq!(like_pattern("ŻÓŁW"), "%zolw%");
        assert_eq!(like_pattern(""), "%%");
    }

    #[test]
    fn every_invalid_parameter_is_reported() {
        assert_eq!(
            criteria("minPrice=x&maxPrice=-1&minRating=6&inStock=yes&page=-1&size=0&sort=best")
                .unwrap_err(),
            vec![
                ("minPrice", "must be a number".to_owned()),
                ("inStock", "must be true or false".to_owned()),
                ("maxPrice", "must be zero or greater".to_owned()),
                ("minRating", "must be between 1 and 5".to_owned()),
                (
                    "sort",
                    "must be one of relevance, newest, price_asc, price_desc, name_asc, rating_desc"
                        .to_owned()
                ),
                ("page", "must be zero or greater".to_owned()),
                ("size", "must be between 1 and 100".to_owned()),
            ]
        );
    }

    #[test]
    fn integers_are_32_bit() {
        assert_eq!(error_keys("page=1.5"), ["page"]);
        assert_eq!(error_keys("page=2147483648"), ["page"]);
        assert_eq!(error_keys("size=101"), ["size"]);
        assert_eq!(criteria("page=%2B3&size=100").unwrap().page, 3);
        assert_eq!(criteria("size=%201%20").unwrap().size, 1);
        assert_eq!(parse_integer(" -0 "), Some(0));
        assert_eq!(parse_integer("+"), None);
        assert_eq!(parse_integer("1_000"), None);
    }

    #[test]
    fn price_and_rating_bounds() {
        assert!(criteria("minPrice=0&maxPrice=0").is_ok());
        assert!(criteria("minPrice=1.0&maxPrice=1").is_ok());
        assert_eq!(
            error_keys("minPrice=-1&maxPrice=-5"),
            ["minPrice", "maxPrice"]
        );
        assert!(criteria("minRating=1").is_ok());
        assert!(criteria("minRating=5.0").is_ok());
        assert_eq!(error_keys("minRating=0.99"), ["minRating"]);
        assert_eq!(error_keys("minRating=5.01"), ["minRating"]);
        assert!(criteria("minPrice=1e2").unwrap().min_price.is_some());
    }

    #[test]
    fn queries_and_categories_are_limited() {
        let long = "q".repeat(101);
        assert_eq!(error_keys(&format!("q={long}")), ["q"]);
        assert!(criteria(&format!("q={}", "q".repeat(100))).is_ok());
        assert_eq!(criteria("q=%20%20").unwrap().like_pattern, None,);
        let many: Vec<String> = (0..21).map(|i| format!("c{i}")).collect();
        assert_eq!(
            error_keys(&format!("category={}", many.join(","))),
            ["category"]
        );
        let duplicates: Vec<String> = (0..30).map(|i| format!("C{}", i % 20)).collect();
        assert_eq!(
            criteria(&format!("category={}", duplicates.join(",")))
                .unwrap()
                .categories
                .len(),
            20
        );
        assert_eq!(
            criteria("category=,,%20,").unwrap().categories,
            Vec::<String>::new()
        );
    }

    #[test]
    fn sorts_match_case_insensitively() {
        for (value, sort) in [
            ("NEWEST", "newest"),
            ("Rating_Desc", "rating_desc"),
            ("name_asc", "name_asc"),
            ("price_desc", "price_desc"),
        ] {
            assert_eq!(criteria(&format!("sort={value}")).unwrap().sort, sort);
        }
        assert_eq!(error_keys("sort=price-asc"), ["sort"]);
        assert!(!criteria("inStock=False").unwrap().in_stock_only);
    }

    #[test]
    fn filters_number_their_parameters() {
        let found = criteria(
            "q=mug&category=Home,Office&minPrice=1&maxPrice=9.50&inStock=true&minRating=4",
        )
        .unwrap();
        let mut binds = Vec::new();
        let sql = filters(&found, true, &mut binds);
        assert_eq!(binds.len(), 6);
        assert!(sql.contains("LIKE $1 ESCAPE"), "{sql}");
        assert!(sql.contains("lower(p.category) IN ($2, $3)"), "{sql}");
        assert!(
            sql.contains("p.price >= $4::numeric AND p.price <= $5::numeric"),
            "{sql}"
        );
        assert!(sql.contains("p.stock_quantity > 0"), "{sql}");
        assert!(sql.ends_with(">= $6::float8"), "{sql}");
        assert!(matches!(&binds[4], Bind::Text(max) if max == "9.50"));
        assert!(matches!(binds[5], Bind::Float(rating) if (rating - 4.0).abs() < f64::EPSILON));

        let mut binds = Vec::new();
        let without_category = filters(&found, false, &mut binds);
        assert!(!without_category.contains("IN ("));
        assert_eq!(binds.len(), 4);

        let mut binds = Vec::new();
        assert_eq!(filters(&criteria("").unwrap(), true, &mut binds), "TRUE");
        assert_eq!(binds.len(), 0);
    }

    #[test]
    fn each_sort_has_a_stable_order() {
        let order = |query: &str| order_by(&criteria(query).unwrap(), &[Bind::Text("%x%".into())]);
        assert!(order("q=x").starts_with("(CASE WHEN"));
        assert!(order("q=x").ends_with(") DESC, lower(p.name) ASC, p.id ASC"));
        assert_eq!(order("sort=price_asc"), "p.price ASC, p.id ASC");
        assert_eq!(order("sort=price_desc"), "p.price DESC, p.id ASC");
        assert_eq!(order("sort=name_asc"), "lower(p.name) ASC, p.id ASC");
        assert_eq!(order(""), "p.created_at DESC, p.id DESC");
        assert!(order("sort=rating_desc").starts_with("coalesce("));
    }
}
