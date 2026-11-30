//! Two-factor authentication (`security/mfa`, `service/mfa`): TOTP, the secret encryption and,
//! in the rest of slice 3, the endpoints, recovery codes and sign-in challenges.

pub(crate) mod crypto;
pub(crate) mod totp;
