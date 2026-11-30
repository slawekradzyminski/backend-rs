//! The request and response bodies of the user endpoints (`dto/user`, `dto/systemprompt`,
//! `dto/email`), with the constraints and messages of the Java classes.

use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::body::{self, Object};
use crate::error::ApiResult;
use crate::security::Role;
use crate::validation::Violations;

use super::store::UserRow;

/// `UserIdentity.USERNAME_CHARACTERS`.
static USERNAME_CHARACTERS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]*$").expect("username pattern"));
pub const USERNAME_CHARACTERS_MESSAGE: &str =
    "Username may only contain letters, digits, dots, underscores and hyphens";
/// `PasswordPolicy.MAX_BYTES_MESSAGE`.
pub const MAX_BYTES_MESSAGE: &str = "Maximum password length: 72 bytes";

/// Binds the string fields `names` of `object` in document order (see [`crate::body`]).
fn strings<const N: usize>(object: &Object, names: [&str; N]) -> ApiResult<[Option<String>; N]> {
    let mut values: [Option<String>; N] = std::array::from_fn(|_| None);
    for (key, value) in &object.fields {
        if let Some(index) = names.iter().position(|name| name == key) {
            values[index] = body::string(value, key)?;
        }
    }
    Ok(values)
}

/// `LoginDto`.
#[derive(Debug, Clone, Default)]
pub struct Login {
    pub username: Option<String>,
    pub password: Option<String>,
}

impl Login {
    pub fn bind(object: &Object) -> ApiResult<Self> {
        let [username, password] = strings(object, ["username", "password"])?;
        let login = Login { username, password };
        let mut v = Violations::new();
        v.field("username", login.username.as_deref())
            .not_empty("Username is required")
            .size_min(4, "Minimum username length: 4 characters")
            .size_max(255, "Maximum username length: 255 characters");
        v.field("password", login.password.as_deref())
            .not_empty("Password is required")
            .size_min(4, "Minimum password length: 4 characters")
            .size_max(255, "Maximum password length: 255 characters");
        v.finish()?;
        Ok(login)
    }
}

/// `UserRegisterDto` (`roles` is `@JsonIgnore`: whatever is sent there is ignored).
#[derive(Debug, Clone, Default)]
pub struct Register {
    pub username: String,
    pub email: String,
    pub password: String,
    pub first_name: String,
    pub last_name: String,
}

impl Register {
    pub fn bind(object: &Object) -> ApiResult<Self> {
        let [username, email, password, first_name, last_name] = strings(
            object,
            ["username", "email", "password", "firstName", "lastName"],
        )?;
        let mut v = Violations::new();
        v.field("username", username.as_deref())
            .not_null("Username is required")
            .visible_text(false, "Username is required")
            .size_min(4, "Minimum username length: 4 characters")
            .size_max(255, "Maximum username length: 255 characters")
            .pattern(&USERNAME_CHARACTERS, USERNAME_CHARACTERS_MESSAGE);
        v.field("email", email.as_deref())
            .not_blank("Email is required")
            .email("Email should be valid");
        v.field("password", password.as_deref())
            .not_null("Password is required")
            .visible_text(false, "Password is required")
            .min_length_unless_blank(8, "Minimum password length: 8 characters")
            .max_utf8_bytes(72, MAX_BYTES_MESSAGE);
        for (name, value) in [("firstName", &first_name), ("lastName", &last_name)] {
            v.field(name, value.as_deref())
                .not_null(&format!("{name} is required"))
                .visible_text(false, &format!("{name} is required"))
                .size_min(4, &format!("Minimum {name} length: 4 characters"))
                .size_max(255, &format!("Maximum {name} length: 255 characters"));
        }
        v.finish()?;
        Ok(Register {
            username: username.unwrap_or_default(),
            email: email.unwrap_or_default(),
            password: password.unwrap_or_default(),
            first_name: first_name.unwrap_or_default(),
            last_name: last_name.unwrap_or_default(),
        })
    }
}

/// `UserEditDto`: null names stay unchanged; the email is required.
#[derive(Debug, Clone, Default)]
pub struct Edit {
    pub email: String,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
}

impl Edit {
    pub fn bind(object: &Object) -> ApiResult<Self> {
        let [email, first_name, last_name] = strings(object, ["email", "firstName", "lastName"])?;
        let mut v = Violations::new();
        v.field("email", email.as_deref())
            .email("Email should be valid")
            .not_blank("Email is required");
        for (name, value) in [("firstName", &first_name), ("lastName", &last_name)] {
            v.field(name, value.as_deref())
                .visible_text(false, &format!("{name} must not be blank"))
                .size_min(4, &format!("Minimum {name} length: 4 characters"))
                .size_max(255, &format!("Maximum {name} length: 255 characters"));
        }
        v.finish()?;
        Ok(Edit {
            email: email.unwrap_or_default(),
            first_name,
            last_name,
        })
    }
}

/// `RefreshTokenRequestDto`.
pub fn refresh_token(object: &Object) -> ApiResult<String> {
    let [token] = strings(object, ["refreshToken"])?;
    let mut v = Violations::new();
    v.field("refreshToken", token.as_deref())
        .not_blank("must not be blank");
    v.finish()?;
    Ok(token.unwrap_or_default())
}

/// `ChatSystemPromptDto` / `ToolSystemPromptDto`: the prompt, at most 5000 characters.
pub fn prompt(object: &Object, field: &str, label: &str) -> ApiResult<Option<String>> {
    let [prompt] = strings(object, [field])?;
    let mut v = Violations::new();
    v.field(field, prompt.as_deref()).size_max(
        5000,
        &format!("{label} system prompt must be at most 5000 characters"),
    );
    v.finish()?;
    Ok(prompt)
}

/// `UserResponseDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserResponse {
    pub id: i32,
    pub username: String,
    pub email: String,
    pub roles: Vec<&'static str>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
}

/// `UserResponseDto.maskEmail`.
#[must_use]
pub fn mask_email(email: &str) -> String {
    match email.rfind('@') {
        Some(at) if at > 0 => {
            let first = email.chars().next().map_or_default(String::from);
            // Java's `charAt(0)` is one UTF-16 unit; a supplementary first character is split.
            let first = if first.chars().next().is_some_and(|c| c.len_utf16() > 1) {
                "\u{FFFD}".to_owned()
            } else {
                first
            };
            format!("{first}***{}", &email[at..])
        }
        _ => "***".to_owned(),
    }
}

impl UserResponse {
    #[must_use]
    pub fn from(user: &UserRow) -> Self {
        UserResponse {
            id: user.id,
            username: user.username.clone(),
            email: user.email.clone(),
            roles: user.roles.iter().map(|role| role.authority()).collect(),
            first_name: user.first_name.clone(),
            last_name: user.last_name.clone(),
        }
    }

    /// `forViewer`: masked unless the viewer is an administrator or the account itself.
    #[must_use]
    pub fn for_viewer(user: &UserRow, viewer: &str, viewer_is_admin: bool) -> Self {
        let mut dto = Self::from(user);
        if !viewer_is_admin && user.username != viewer {
            dto.email = mask_email(&user.email);
        }
        dto
    }
}

/// `LoginResponseDto`: every field always present.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginResponse {
    pub token: Option<String>,
    pub refresh_token: Option<String>,
    pub username: String,
    pub email: String,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub roles: Vec<&'static str>,
    pub mfa_required: bool,
    pub challenge_token: Option<String>,
    pub challenge_expires_at: Option<String>,
}

impl LoginResponse {
    #[must_use]
    pub fn new(user: &UserRow) -> Self {
        LoginResponse {
            token: None,
            refresh_token: None,
            username: user.username.clone(),
            email: user.email.clone(),
            first_name: user.first_name.clone(),
            last_name: user.last_name.clone(),
            roles: user.roles.iter().map(|role| role.authority()).collect(),
            mfa_required: false,
            challenge_token: None,
            challenge_expires_at: None,
        }
    }
}

/// `TokenRefreshResponseDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenRefreshResponse {
    pub token: String,
    pub refresh_token: String,
}

/// `EmailEventDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailEvent {
    #[serde(rename = "type")]
    pub kind: String,
    pub status: String,
    pub recipient_masked: String,
    pub created_at: String,
    pub updated_at: String,
    pub failure_reason: Option<String>,
}

/// `EmailEventDto.maskRecipient` (first `@`, unlike the user directory).
#[must_use]
pub fn mask_recipient(email: &str) -> String {
    match email.find('@') {
        Some(at) if at > 0 => {
            let first = email.chars().next().map_or_default(String::from);
            format!("{first}***{}", &email[at..])
        }
        _ => "***".to_owned(),
    }
}

/// `UserIdentityIssueDto`.
#[derive(Debug, Serialize)]
pub struct IdentityIssue {
    pub id: i32,
    pub username: Option<String>,
    pub email: Option<String>,
    pub issues: Vec<&'static str>,
}

/// The roles as JSON names.
#[must_use]
pub fn role_names(roles: &[Role]) -> Vec<&'static str> {
    roles.iter().map(|role| role.authority()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emails_are_masked_like_java() {
        assert_eq!(mask_email("alice.smith@yahoo.com"), "a***@yahoo.com");
        assert_eq!(mask_email("@x"), "***");
        assert_eq!(mask_email("none"), "***");
        assert_eq!(mask_email("a@b@c"), "a***@c");
        assert_eq!(mask_recipient("a@b@c"), "a***@b@c");
    }
}
