#[path = "../account_notifications.rs"]
mod notifications;
mod sessions;
pub(crate) mod store;

#[cfg(test)]
pub use store::NEVER_EXPIRES;
pub use store::{AuthError, AuthStore, AuthUser, SessionToken, UserActivity, UserLogin, UserRole};
