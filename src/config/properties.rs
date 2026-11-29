//! Spring-style property resolution: the packaged `application*.yml` values (one layer per
//! active profile, the later profile winning), environment variables bound with Spring's
//! relaxed names on top of them, and `${name:default}` placeholders resolved against the
//! whole environment, as `PropertySourcesPlaceholderConfigurer` does.

use std::collections::HashMap;
use std::time::Duration;

use super::profiles;

/// A configuration problem that stops start-up, worded like Spring's binding failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

pub type Result<T> = std::result::Result<T, ConfigError>;

/// The environment of one start: variables plus the property layers of the active profiles.
pub struct Properties {
    env: HashMap<String, String>,
    profiles: Vec<String>,
    layers: Vec<&'static [(&'static str, &'static str)]>,
}

/// The profiles named by `SPRING_PROFILES_INCLUDE` and `SPRING_PROFILES_ACTIVE`, in Spring
/// Boot's order: included profiles first, then the active ones, without duplicates. A later
/// profile's properties win over an earlier one's.
#[must_use]
pub fn active_profiles<S: std::hash::BuildHasher>(env: &HashMap<String, String, S>) -> Vec<String> {
    let list = |name: &str| -> Vec<String> {
        lookup_env(env, name).map_or_else(Vec::new, |value| split_list(&value))
    };
    let mut profiles: Vec<String> = Vec::new();
    for profile in list("spring.profiles.include")
        .into_iter()
        .chain(list("spring.profiles.active"))
    {
        if !profiles.contains(&profile) {
            profiles.push(profile);
        }
    }
    profiles
}

/// Spring's comma-delimited list conversion: split on commas, trim, drop empty elements.
#[must_use]
pub fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The environment variable names Spring Boot's `SystemEnvironmentPropertyMapper` accepts for a
/// property: dots become underscores and dashes are either removed or become underscores
/// (`server.forward-headers-strategy` → `SERVER_FORWARDHEADERSSTRATEGY`,
/// `SERVER_FORWARD_HEADERS_STRATEGY`), upper or lower case.
fn env_candidates(name: &str) -> Vec<String> {
    let no_dash = name.replace('-', "").replace('.', "_");
    let underscore = name.replace(['-', '.'], "_");
    let mut candidates = vec![name.to_owned()];
    for candidate in [
        no_dash.to_ascii_uppercase(),
        underscore.to_ascii_uppercase(),
        no_dash,
        underscore,
    ] {
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

fn lookup_env<S: std::hash::BuildHasher>(
    env: &HashMap<String, String, S>,
    name: &str,
) -> Option<String> {
    env_candidates(name)
        .iter()
        .find_map(|candidate| env.get(candidate).cloned())
}

impl Properties {
    /// The properties for `env`, with the packaged profile files of the active profiles.
    #[must_use]
    pub fn new(env: HashMap<String, String>) -> Self {
        let profiles = active_profiles(&env);
        let mut layers = vec![profiles::BASE];
        for profile in &profiles {
            if let Some(layer) = profiles::layer(profile) {
                layers.push(layer);
            }
        }
        Properties {
            env,
            profiles,
            layers,
        }
    }

    /// The active profiles, in activation order.
    #[must_use]
    pub fn profiles(&self) -> &[String] {
        &self.profiles
    }

    /// Whether `profile` is active.
    #[must_use]
    pub fn has_profile(&self, profile: &str) -> bool {
        self.profiles.iter().any(|active| active == profile)
    }

    /// The raw value of a property: an environment variable under any relaxed name first, then
    /// the last profile layer that sets it. Placeholders are resolved.
    pub fn get(&self, name: &str) -> Result<Option<String>> {
        self.get_depth(name, 0)
    }

    fn get_depth(&self, name: &str, depth: usize) -> Result<Option<String>> {
        if depth > 32 {
            return Err(ConfigError(format!(
                "Circular placeholder reference '{name}' in property definitions"
            )));
        }
        if let Some(value) = lookup_env(&self.env, name) {
            // Environment values are taken literally except for placeholders, as Spring does.
            return self.resolve(&value, depth + 1).map(Some);
        }
        for layer in self.layers.iter().rev() {
            if let Some((_, value)) = layer.iter().find(|(key, _)| *key == name) {
                return self.resolve(value, depth + 1).map(Some);
            }
        }
        Ok(None)
    }

    /// Resolves `${name}` and `${name:default}` placeholders (nested defaults included).
    fn resolve(&self, text: &str, depth: usize) -> Result<String> {
        let mut out = String::new();
        let mut rest = text;
        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let end = matching_brace(after).ok_or_else(|| {
                ConfigError(format!("Unterminated placeholder in value \"{text}\""))
            })?;
            let inner = &after[..end];
            let (name, default) = match split_default(inner) {
                Some((name, default)) => (name, Some(default)),
                None => (inner, None),
            };
            match self.get_depth(name, depth)? {
                Some(value) => out.push_str(&value),
                None => match default {
                    Some(default) => out.push_str(&self.resolve(default, depth + 1)?),
                    None => {
                        return Err(ConfigError(format!(
                            "Could not resolve placeholder '{name}' in value \"{text}\""
                        )));
                    }
                },
            }
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    /// A string property, or `default` when it is not set anywhere.
    pub fn string(&self, name: &str, default: &str) -> Result<String> {
        Ok(self.get(name)?.unwrap_or_else(|| default.to_owned()))
    }

    /// A string property that may be absent.
    pub fn optional(&self, name: &str) -> Result<Option<String>> {
        self.get(name)
    }

    pub fn boolean(&self, name: &str, default: bool) -> Result<bool> {
        match self.get(name)? {
            None => Ok(default),
            Some(text) if text.trim().is_empty() => Ok(default),
            Some(text) => parse_bool(&text).ok_or_else(|| bind_error(name, &text, "boolean")),
        }
    }

    pub fn int<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T> {
        match self.get(name)? {
            None => Ok(default),
            Some(text) => text
                .trim()
                .parse()
                .map_err(|_| bind_error(name, &text, std::any::type_name::<T>())),
        }
    }

    pub fn float(&self, name: &str, default: f64) -> Result<f64> {
        match self.get(name)? {
            None => Ok(default),
            Some(text) => text
                .trim()
                .parse()
                .map_err(|_| bind_error(name, &text, "double")),
        }
    }

    /// A `java.time.Duration` (ISO-8601 or Spring's simple form; bare numbers in `unit`).
    pub fn duration_in(&self, name: &str, default: &str, unit: Unit) -> Result<Duration> {
        let text = self.string(name, default)?;
        parse_duration(&text, unit).ok_or_else(|| bind_error(name, &text, "java.time.Duration"))
    }

    /// A duration whose bare numbers are milliseconds (Spring's default unit).
    pub fn duration(&self, name: &str, default: &str) -> Result<Duration> {
        self.duration_in(name, default, Unit::Millis)
    }

    /// A `DataSize` (`64KB`, `2MB`; bare numbers are bytes) in bytes.
    pub fn size(&self, name: &str, default: &str) -> Result<u64> {
        let text = self.string(name, default)?;
        parse_size(&text)
            .ok_or_else(|| bind_error(name, &text, "org.springframework.util.unit.DataSize"))
    }

    /// A comma-separated list.
    pub fn list(&self, name: &str, default: &str) -> Result<Vec<String>> {
        Ok(split_list(&self.string(name, default)?))
    }
}

fn bind_error(name: &str, text: &str, target: &str) -> ConfigError {
    ConfigError(format!(
        "Failed to bind properties under '{name}' to {target}: invalid value '{text}'"
    ))
}

/// The index of the `}` closing a placeholder that starts at the beginning of `text`.
fn matching_brace(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
            depth += 1;
            i += 2;
            continue;
        }
        if bytes[i] == b'}' {
            if depth == 0 {
                return Some(i);
            }
            depth -= 1;
        }
        i += 1;
    }
    None
}

/// Splits `name:default` at the first `:` outside a nested placeholder.
fn split_default(inner: &str) -> Option<(&str, &str)> {
    let bytes = inner.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
            depth += 1;
            i += 2;
            continue;
        }
        match bytes[i] {
            b'}' => depth = depth.saturating_sub(1),
            b':' if depth == 0 => return Some((&inner[..i], &inner[i + 1..])),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Spring's boolean conversion: true/on/yes/1 and false/off/no/0, any case.
#[must_use]
pub fn parse_bool(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Some(true),
        "false" | "off" | "no" | "0" => Some(false),
        _ => None,
    }
}

/// The unit of a bare number in a duration (`@DurationUnit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Millis,
    Seconds,
}

/// Spring's `DurationStyle`: ISO-8601 (`PT5S`, `P1D`, `PT0.5S`) or the simple form (`10s`,
/// `500ms`, `2m`, `1h`, `1d`, `10us`, `10ns`); a bare number is in `unit`. Negative durations
/// are rejected (no property here accepts one).
#[must_use]
pub fn parse_duration(text: &str, unit: Unit) -> Option<Duration> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let upper = text.to_ascii_uppercase();
    if upper.starts_with('P') || upper.starts_with("+P") {
        return parse_iso_duration(upper.trim_start_matches('+'));
    }
    let digits = text.strip_prefix('+').unwrap_or(text);
    let split = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let (number, suffix) = digits.split_at(split);
    let value: u64 = number.parse().ok()?;
    Some(match suffix.to_ascii_lowercase().as_str() {
        "" => match unit {
            Unit::Millis => Duration::from_millis(value),
            Unit::Seconds => Duration::from_secs(value),
        },
        "ms" => Duration::from_millis(value),
        "ns" => Duration::from_nanos(value),
        "us" => Duration::from_micros(value),
        "s" => Duration::from_secs(value),
        "m" => Duration::from_secs(value.checked_mul(60)?),
        "h" => Duration::from_secs(value.checked_mul(3600)?),
        "d" => Duration::from_secs(value.checked_mul(86_400)?),
        _ => return None,
    })
}

/// `java.time.Duration.parse`: `PnDTnHnMn.nS`, every part optional but at least one present.
fn parse_iso_duration(text: &str) -> Option<Duration> {
    let body = text.strip_prefix('P')?;
    let (days_part, time_part) = match body.split_once('T') {
        Some((days, time)) => (days, Some(time)),
        None => (body, None),
    };
    let mut nanos: u128 = 0;
    let mut any = false;
    if !days_part.is_empty() {
        let days: u128 = days_part.strip_suffix('D')?.parse().ok()?;
        nanos += days * 86_400 * 1_000_000_000;
        any = true;
    }
    if let Some(mut time) = time_part {
        if time.is_empty() {
            return None;
        }
        for (unit, factor) in [('H', 3_600u128), ('M', 60), ('S', 1)] {
            if let Some(position) = time.find(unit) {
                let value = &time[..position];
                nanos += parse_decimal_seconds(value, factor, unit == 'S')?;
                time = &time[position + 1..];
                any = true;
            }
        }
        if !time.is_empty() {
            return None;
        }
    }
    if !any {
        return None;
    }
    let secs = u64::try_from(nanos / 1_000_000_000).ok()?;
    let sub = u32::try_from(nanos % 1_000_000_000).ok()?;
    Some(Duration::new(secs, sub))
}

/// `value` (an integer, or with a fraction of up to 9 digits for seconds) times `factor`
/// seconds, in nanoseconds.
fn parse_decimal_seconds(value: &str, factor: u128, fraction_allowed: bool) -> Option<u128> {
    let (whole, fraction) = match value.split_once(['.', ',']) {
        Some((whole, fraction)) if fraction_allowed => (whole, fraction),
        Some(_) => return None,
        None => (value, ""),
    };
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if fraction.len() > 9 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole: u128 = whole.parse().ok()?;
    let fraction_nanos: u128 = if fraction.is_empty() {
        0
    } else {
        format!("{fraction:0<9}").parse().ok()?
    };
    Some(whole * factor * 1_000_000_000 + fraction_nanos)
}

/// Spring's `DataSize.parse`: `<number><unit>` with B, KB, MB, GB, TB (powers of 1024).
#[must_use]
pub fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let value: u64 = number.parse().ok()?;
    let factor: u64 = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "KB" => 1 << 10,
        "MB" => 1 << 20,
        "GB" => 1 << 30,
        "TB" => 1 << 40,
        _ => return None,
    };
    value.checked_mul(factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn durations_follow_spring() {
        let ms = |text| parse_duration(text, Unit::Millis);
        assert_eq!(ms("PT5S"), Some(Duration::from_secs(5)));
        assert_eq!(ms("pt15s"), Some(Duration::from_secs(15)));
        assert_eq!(ms("PT0.5S"), Some(Duration::from_millis(500)));
        assert_eq!(ms("P1D"), Some(Duration::from_hours(24)));
        assert_eq!(ms("P30D"), Some(Duration::from_hours(720)));
        assert_eq!(ms("PT24H"), Some(Duration::from_hours(24)));
        assert_eq!(ms("P1DT1H30M"), Some(Duration::from_mins(1530)));
        assert_eq!(ms("5m"), Some(Duration::from_mins(5)));
        assert_eq!(ms("1h"), Some(Duration::from_hours(1)));
        assert_eq!(ms("30s"), Some(Duration::from_secs(30)));
        assert_eq!(ms("100"), Some(Duration::from_millis(100)));
        assert_eq!(
            parse_duration("30", Unit::Seconds),
            Some(Duration::from_secs(30))
        );
        assert_eq!(ms("10us"), Some(Duration::from_micros(10)));
        for bad in ["", "soon", "PT", "P", "5x", "-5s", "PT1.5M"] {
            assert_eq!(ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn sizes_follow_spring() {
        assert_eq!(parse_size("64KB"), Some(65_536));
        assert_eq!(parse_size("2MB"), Some(2_097_152));
        assert_eq!(parse_size("10"), Some(10));
        assert_eq!(parse_size("1kb"), Some(1024));
        assert_eq!(parse_size("1XB"), None);
    }

    #[test]
    fn relaxed_names_match_spring_boot() {
        let props = Properties::new(env(&[
            ("SERVER_FORWARD_HEADERS_STRATEGY", "framework"),
            ("OLLAMA_BASEURL", "http://a"),
            ("PASSWORD_RESET_EXPOSE_TOKEN_IN_RESPONSE", "false"),
        ]));
        assert_eq!(
            props.get("server.forward-headers-strategy").unwrap(),
            Some("framework".into())
        );
        assert_eq!(
            props.get("ollama.base-url").unwrap(),
            Some("http://a".into())
        );
        assert!(
            !props
                .boolean("password-reset.expose-token-in-response", true)
                .unwrap()
        );
    }

    #[test]
    fn later_profiles_win_and_environment_wins_over_files() {
        let props = Properties::new(env(&[("SPRING_PROFILES_ACTIVE", "docker,aitesters")]));
        assert_eq!(props.profiles(), ["docker", "aitesters"]);
        assert!(
            !props
                .boolean("spring.jackson.serialization.indent-output", true)
                .unwrap()
        );
        let props = Properties::new(env(&[
            ("SPRING_PROFILES_ACTIVE", "aitesters,docker"),
            ("SPRING_JACKSON_SERIALIZATION_INDENT_OUTPUT", "false"),
        ]));
        assert!(
            !props
                .boolean("spring.jackson.serialization.indent-output", true)
                .unwrap()
        );
    }

    #[test]
    fn included_profiles_come_before_active_ones() {
        let profiles = active_profiles(&env(&[
            ("SPRING_PROFILES_ACTIVE", "docker, server"),
            ("SPRING_PROFILES_INCLUDE", "graphql,grpc,docker"),
        ]));
        assert_eq!(profiles, ["graphql", "grpc", "docker", "server"]);
    }

    #[test]
    fn placeholders_resolve_against_the_environment() {
        let props = Properties::new(env(&[
            ("SPRING_PROFILES_ACTIVE", "local"),
            ("WAREHOUSE_SERVICE_TOKEN", "w"),
        ]));
        assert_eq!(
            props.get("internal.service-tokens.warehouse").unwrap(),
            Some("w".into())
        );
        let props = Properties::new(env(&[("SPRING_PROFILES_ACTIVE", "local")]));
        assert_eq!(
            props.get("internal.service-tokens.warehouse").unwrap(),
            Some("local-warehouse-token".into())
        );
        let props = Properties::new(env(&[]));
        assert_eq!(
            props.get("internal.service-tokens.warehouse").unwrap(),
            Some(String::new())
        );
        assert!(props.get("activemq.destination").unwrap().is_none());
    }

    #[test]
    fn a_missing_placeholder_without_default_fails() {
        let props = Properties::new(env(&[]));
        let error = props.resolve("${nope.nothing}", 0).unwrap_err();
        assert!(
            error
                .0
                .contains("Could not resolve placeholder 'nope.nothing'")
        );
    }
}
