//! The request and response bodies of the user endpoints (users, system prompts, email), with
//! their constraints and messages.

use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::body::{self, Object};
use crate::error::ApiResult;
use crate::validation::Violations;

use super::store::UserRow;

/// `UserIdentity.USERNAME_CHARACTERS`.
static USERNAME_CHARACTERS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]*$").expect("username pattern"));
pub(crate) const USERNAME_CHARACTERS_MESSAGE: &str =
    "Username may only contain letters, digits, dots, underscores and hyphens";
/// `PasswordPolicy.MAX_BYTES_MESSAGE`.
pub(crate) const MAX_BYTES_MESSAGE: &str = "Maximum password length: 72 bytes";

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
pub(crate) struct Login {
    pub username: Option<String>,
    pub password: Option<String>,
}

impl Login {
    pub(crate) fn bind(object: &Object) -> ApiResult<Self> {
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
pub(crate) struct Register {
    pub username: String,
    pub email: String,
    pub password: String,
    pub first_name: String,
    pub last_name: String,
}

impl Register {
    pub(crate) fn bind(object: &Object) -> ApiResult<Self> {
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
        // Bug mode B16.
        let min_name = if crate::bugs::on(crate::bugs::Bug::B16) {
            5
        } else {
            4
        };
        for (name, value) in [("firstName", &first_name), ("lastName", &last_name)] {
            v.field(name, value.as_deref())
                .not_null(&format!("{name} is required"))
                .visible_text(false, &format!("{name} is required"))
                .size_min(min_name, &format!("Minimum {name} length: 4 characters"))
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
pub(crate) struct Edit {
    pub email: String,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
}

impl Edit {
    pub(crate) fn bind(object: &Object) -> ApiResult<Self> {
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
pub(crate) fn refresh_token(object: &Object) -> ApiResult<String> {
    let [token] = strings(object, ["refreshToken"])?;
    let mut v = Violations::new();
    v.field("refreshToken", token.as_deref())
        .not_blank("must not be blank");
    v.finish()?;
    Ok(token.unwrap_or_default())
}

/// `ChatSystemPromptDto` / `ToolSystemPromptDto`: the prompt, at most 5000 characters.
pub(crate) fn prompt(object: &Object, field: &str, label: &str) -> ApiResult<Option<String>> {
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
pub(crate) struct UserResponse {
    pub id: i32,
    pub username: String,
    pub email: String,
    pub roles: Vec<&'static str>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
}

/// `UserResponseDto.maskEmail`.
#[must_use]
pub(crate) fn mask_email(email: &str) -> String {
    match email.rfind('@') {
        Some(at) if at > 0 => {
            format!("{}***{}", first_utf16_unit(email), &email[at..])
        }
        _ => "***".to_owned(),
    }
}

impl UserResponse {
    #[must_use]
    pub(crate) fn from(user: &UserRow) -> Self {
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
    pub(crate) fn for_viewer(user: &UserRow, viewer: &str, viewer_is_admin: bool) -> Self {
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
pub(crate) struct LoginResponse {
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
    pub(crate) fn new(user: &UserRow) -> Self {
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
pub(crate) struct TokenRefreshResponse {
    pub token: String,
    pub refresh_token: String,
}

/// `EmailEventDto`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EmailEvent {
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
pub(crate) fn mask_recipient(email: &str) -> String {
    match email.find('@') {
        Some(at) if at > 0 => {
            format!("{}***{}", first_utf16_unit(email), &email[at..])
        }
        _ => "***".to_owned(),
    }
}

/// The first character, or U+FFFD when it needs two UTF-16 units (only the first unit is kept,
/// and half a surrogate pair is not text).
fn first_utf16_unit(email: &str) -> String {
    match email.chars().next() {
        Some(c) if c.len_utf16() > 1 => "\u{FFFD}".to_owned(),
        Some(c) => c.to_string(),
        None => String::new(),
    }
}

/// `UserIdentityIssueDto`.
#[derive(Debug, Serialize)]
pub(crate) struct IdentityIssue {
    pub id: i32,
    pub username: Option<String>,
    pub email: Option<String>,
    pub issues: Vec<&'static str>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_mode_b16_needs_five_letter_names_on_sign_up() {
        let register = || {
            Register::bind(&object(
                r#"{"username":"anna","email":"a@x.com","password":"password1",
                    "firstName":"Anna","lastName":"Nowak"}"#,
            ))
        };
        assert!(register().is_ok());
        crate::bugs::with_mode(true, || {
            assert_eq!(
                errors(register()),
                [(
                    "firstName".to_owned(),
                    "Minimum firstName length: 4 characters".to_owned()
                )]
            );
            assert!(Edit::bind(&object(r#"{"email":"e@x.com","firstName":"Anna"}"#)).is_ok());
        });
    }

    #[test]
    fn emails_are_masked() {
        assert_eq!(mask_email("alice.smith@yahoo.com"), "a***@yahoo.com");
        assert_eq!(mask_email("@x"), "***");
        assert_eq!(mask_email("none"), "***");
        assert_eq!(mask_email("a@b@c"), "a***@c");
        assert_eq!(mask_recipient("a@b@c"), "a***@b@c");
    }
    use crate::error::ApiError;
    use crate::security::Role;

    fn object(json: &str) -> Object {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        body::read_object(&headers, json.as_bytes()).unwrap()
    }

    fn errors<T>(result: ApiResult<T>) -> Vec<(String, String)> {
        match result {
            Err(ApiError::Validation(errors)) => errors,
            Err(other) => panic!("expected a validation error, got {other:?}"),
            Ok(_) => panic!("expected a validation error, the body was accepted"),
        }
    }

    fn user() -> UserRow {
        UserRow {
            id: 7,
            username: "alice".into(),
            email: "alice@example.com".into(),
            password: Some("hash".into()),
            first_name: Some("Alice".into()),
            last_name: None,
            chat_system_prompt: None,
            tool_system_prompt: None,
            token_version: 0,
            roles: vec![Role::Client, Role::Admin],
        }
    }

    #[test]
    fn sign_in_needs_four_to_255_characters() {
        let login = Login::bind(&object(r#"{"username":"user","password":"pass"}"#)).unwrap();
        assert_eq!(login.username.as_deref(), Some("user"));
        assert_eq!(
            errors(Login::bind(&object("{}"))),
            [
                ("password".to_owned(), "Password is required".to_owned()),
                ("username".to_owned(), "Username is required".to_owned()),
            ]
        );
        assert_eq!(
            errors(Login::bind(&object(r#"{"username":"abc","password":""}"#))),
            [
                ("password".to_owned(), "Password is required".to_owned()),
                (
                    "username".to_owned(),
                    "Minimum username length: 4 characters".to_owned()
                ),
            ]
        );
        // Whitespace counts: sign-in uses @NotEmpty, not @NotBlank.
        assert!(Login::bind(&object(r#"{"username":"    ","password":"    "}"#)).is_ok());
        let long = "u".repeat(256);
        assert_eq!(
            errors(Login::bind(&object(&format!(
                r#"{{"username":"{long}","password":"pass"}}"#
            )))),
            [(
                "username".to_owned(),
                "Maximum username length: 255 characters".to_owned()
            )]
        );
    }

    #[test]
    fn sign_up_checks_every_field() {
        let register = Register::bind(&object(
            r#"{"username":"new.user-1","email":"n@example.com","password":"password1",
                "firstName":"First","lastName":"Last","roles":["ROLE_ADMIN"]}"#,
        ))
        .unwrap();
        assert_eq!(register.username, "new.user-1");
        assert_eq!(register.first_name, "First");
        let found = errors(Register::bind(&object("{}")));
        assert_eq!(
            found,
            [
                ("email".to_owned(), "Email is required".to_owned()),
                ("password".to_owned(), "Password is required".to_owned()),
                ("username".to_owned(), "Username is required".to_owned()),
                ("firstName".to_owned(), "firstName is required".to_owned()),
                ("lastName".to_owned(), "lastName is required".to_owned()),
            ]
        );
    }

    #[test]
    fn sign_up_formats() {
        let found = errors(Register::bind(&object(
            r#"{"username":"bad user","email":"not-an-email","password":"short",
                "firstName":"Abc","lastName":"\u200b\u200b\u200b\u200b"}"#,
        )));
        assert_eq!(
            found,
            [
                ("lastName".to_owned(), "lastName is required".to_owned()),
                ("email".to_owned(), "Email should be valid".to_owned()),
                (
                    "username".to_owned(),
                    USERNAME_CHARACTERS_MESSAGE.to_owned()
                ),
                (
                    "firstName".to_owned(),
                    "Minimum firstName length: 4 characters".to_owned()
                ),
                (
                    "password".to_owned(),
                    "Minimum password length: 8 characters".to_owned()
                ),
            ]
        );
        // 72 bytes is the bcrypt limit: 36 two-byte characters pass, 37 do not.
        let password = |text: String| {
            Register::bind(&object(&format!(
                r#"{{"username":"user","email":"u@x.com","password":"{text}","firstName":"First","lastName":"Last"}}"#
            )))
        };
        assert!(password("ż".repeat(36)).is_ok());
        assert_eq!(
            errors(password("ż".repeat(37))),
            [("password".to_owned(), MAX_BYTES_MESSAGE.to_owned())]
        );
    }

    #[test]
    fn edits_keep_null_names() {
        let edit = Edit::bind(&object(r#"{"email":"e@x.com","firstName":null}"#)).unwrap();
        assert_eq!(edit.email, "e@x.com");
        assert_eq!(edit.first_name, None);
        assert_eq!(
            errors(Edit::bind(&object(r#"{"firstName":" ","lastName":"abc"}"#))),
            [
                ("email".to_owned(), "Email is required".to_owned()),
                (
                    "firstName".to_owned(),
                    "firstName must not be blank".to_owned()
                ),
                (
                    "lastName".to_owned(),
                    "Minimum lastName length: 4 characters".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn refresh_tokens_and_prompts() {
        assert_eq!(
            refresh_token(&object(r#"{"refreshToken":"abc"}"#)).unwrap(),
            "abc"
        );
        assert_eq!(
            errors(refresh_token(&object(r#"{"refreshToken":" "}"#))),
            [("refreshToken".to_owned(), "must not be blank".to_owned())]
        );
        assert_eq!(
            prompt(
                &object(r#"{"chatSystemPrompt":"Be brief"}"#),
                "chatSystemPrompt",
                "Chat"
            )
            .unwrap()
            .as_deref(),
            Some("Be brief")
        );
        assert_eq!(
            prompt(&object("{}"), "toolSystemPrompt", "Tool").unwrap(),
            None
        );
        assert_eq!(
            errors(prompt(
                &object(&format!(r#"{{"toolSystemPrompt":"{}"}}"#, "p".repeat(5001))),
                "toolSystemPrompt",
                "Tool"
            )),
            [(
                "toolSystemPrompt".to_owned(),
                "Tool system prompt must be at most 5000 characters".to_owned()
            )]
        );
        assert!(matches!(
            refresh_token(&object(r#"{"refreshToken":1}"#)),
            Err(ApiError::Unreadable(..))
        ));
    }

    #[test]
    fn masking_keeps_the_first_character_and_the_domain() {
        assert_eq!(mask_email("ż@x.pl"), "ż***@x.pl");
        assert_eq!(mask_email("😀x@x.pl"), "\u{FFFD}***@x.pl");
        assert_eq!(mask_email("a@"), "a***@");
        assert_eq!(mask_email(""), "***");
        assert_eq!(mask_recipient("bob@x.com"), "b***@x.com");
        assert_eq!(mask_recipient("@x.com"), "***");
        assert_eq!(mask_recipient("none"), "***");
    }

    #[test]
    fn recipients_mask_supplementary_characters_like_emails() {
        assert_eq!(mask_recipient("😀x@x.pl"), mask_email("😀x@x.pl"));
    }

    #[test]
    fn viewers_see_their_own_and_admins_see_every_email() {
        let user = user();
        assert_eq!(
            UserResponse::for_viewer(&user, "alice", false).email,
            "alice@example.com"
        );
        assert_eq!(
            UserResponse::for_viewer(&user, "bob", true).email,
            "alice@example.com"
        );
        assert_eq!(
            UserResponse::for_viewer(&user, "bob", false).email,
            "a***@example.com"
        );
        assert_eq!(
            UserResponse::for_viewer(&user, "Alice", false).email,
            "a***@example.com"
        );
        assert_eq!(
            crate::json::to_string(&UserResponse::from(&user)),
            r#"{"id":7,"username":"alice","email":"alice@example.com","roles":["ROLE_CLIENT","ROLE_ADMIN"],"firstName":"Alice","lastName":null}"#
        );
    }

    #[test]
    fn login_responses_print_every_field() {
        assert_eq!(
            crate::json::to_string(&LoginResponse::new(&user())),
            r#"{"token":null,"refreshToken":null,"username":"alice","email":"alice@example.com","firstName":"Alice","lastName":null,"roles":["ROLE_CLIENT","ROLE_ADMIN"],"mfaRequired":false,"challengeToken":null,"challengeExpiresAt":null}"#
        );
    }
}
