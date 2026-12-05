//! Pure input rules for accounts. No I/O, fully unit-tested.

use crate::error::ApiError;

pub const USERNAME_MIN: usize = 3;
pub const USERNAME_MAX: usize = 32;
pub const PASSWORD_MIN: usize = 10;
pub const PASSWORD_MAX: usize = 128;
pub const EMAIL_MAX: usize = 254;

pub const RESERVED_USERNAMES: &[&str] = &[
    "admin",
    "administrator",
    "root",
    "fvp",
    "hub",
    "support",
    "moderator",
    "system",
    "anonymous",
    "null",
];

/// 3–32 chars of `[A-Za-z0-9_.-]`, starting with a letter or digit, not reserved.
/// Returns the lower-cased form used for uniqueness.
pub fn username(u: &str) -> Result<String, ApiError> {
    let len = u.chars().count();
    if !(USERNAME_MIN..=USERNAME_MAX).contains(&len) {
        return Err(ApiError::bad_request(
            "invalid_username",
            format!("Usernames are {USERNAME_MIN} to {USERNAME_MAX} characters long."),
        ));
    }
    if !u.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')) {
        return Err(ApiError::bad_request(
            "invalid_username",
            "Usernames can only use letters A–Z, digits, and the characters _ . -",
        ));
    }
    if !u.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
        return Err(ApiError::bad_request(
            "invalid_username",
            "Usernames must start with a letter or a digit.",
        ));
    }
    let lower = u.to_ascii_lowercase();
    if RESERVED_USERNAMES.contains(&lower.as_str()) {
        return Err(ApiError::bad_request("reserved_username", "That username is reserved. Please pick another."));
    }
    Ok(lower)
}

/// A pseudonym a profile is published under: the username rules (3–32
/// characters of `[A-Za-z0-9_.-]`, starting with a letter or digit, not
/// reserved) plus single spaces inside. Whitespace is trimmed and collapsed
/// first; slurs are refused. Returns `(display, lower-cased key)`.
pub fn pseudonym(raw: &str) -> Result<(String, String), ApiError> {
    let display = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let bad = |m: String| {
        ApiError::bad_request(
            "invalid_pseudonym",
            format!("The profile’s author name “{display}” can’t be used on the Hub: {m} Set a different author name in FVP (Movie info → Author) and upload again."),
        )
    };
    let len = display.chars().count();
    if !(USERNAME_MIN..=USERNAME_MAX).contains(&len) {
        return Err(bad(format!("author names are {USERNAME_MIN} to {USERNAME_MAX} characters long.")));
    }
    if !display.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | ' ')) {
        return Err(bad("author names can only use letters A–Z, digits, spaces and the characters _ . -".into()));
    }
    if !display.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
        return Err(bad("author names must start with a letter or a digit.".into()));
    }
    let lower = display.to_ascii_lowercase();
    if RESERVED_USERNAMES.contains(&lower.as_str()) {
        return Err(bad("that name is reserved.".into()));
    }
    if crate::wordlist::is_blocked(&display) {
        return Err(bad("it contains a word the Hub doesn’t allow.".into()));
    }
    Ok((display, lower))
}

/// 10–128 characters, and not the username (case-insensitive).
pub fn password(pw: &str, username: &str) -> Result<(), ApiError> {
    let len = pw.chars().count();
    if len < PASSWORD_MIN {
        return Err(ApiError::bad_request(
            "invalid_password",
            format!("Passwords must be at least {PASSWORD_MIN} characters long."),
        ));
    }
    if len > PASSWORD_MAX {
        return Err(ApiError::bad_request(
            "invalid_password",
            format!("Passwords can be at most {PASSWORD_MAX} characters long."),
        ));
    }
    if pw.to_lowercase() == username.to_lowercase() {
        return Err(ApiError::bad_request(
            "password_equals_username",
            "Your password can't be the same as your username.",
        ));
    }
    Ok(())
}

/// Optional email. `None`, empty or whitespace-only means "no email".
/// Returns the trimmed address to store. Deliberately simple: one `@`,
/// a non-empty local part, a dotted domain, no spaces or control characters.
pub fn email(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(e) = raw.map(str::trim).filter(|e| !e.is_empty()) else {
        return Ok(None);
    };
    let bad = || ApiError::bad_request("invalid_email", "That doesn't look like an email address.");
    if e.chars().count() > EMAIL_MAX {
        return Err(bad());
    }
    if e.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | ',' | ';' | '"' | '\\')) {
        return Err(bad());
    }
    let (local, domain) = e.split_once('@').ok_or_else(bad)?;
    if local.is_empty() || local.chars().count() > 64 || domain.contains('@') {
        return Err(bad());
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2
        || labels.iter().any(|l| l.is_empty() || l.len() > 63 || l.starts_with('-') || l.ends_with('-'))
        || !domain.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '.')
    {
        return Err(bad());
    }
    Ok(Some(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pseudonyms() {
        assert_eq!(pseudonym("snippy_the_happy_snipper").unwrap(), ("snippy_the_happy_snipper".into(), "snippy_the_happy_snipper".into()));
        assert_eq!(pseudonym("  Clean   Cuts 42 ").unwrap(), ("Clean Cuts 42".into(), "clean cuts 42".into()));
        assert_eq!(pseudonym("SnippyTheHappySnipper").unwrap().1, "snippythehappysnipper");
        for bad in ["ab", "x".repeat(33).as_str(), "_lead", "bad!", "Admin", " ", "naïve"] {
            assert_eq!(pseudonym(bad).unwrap_err().code, "invalid_pseudonym", "{bad}");
        }
        let slur = &crate::wordlist::bundled()[0];
        assert!(pseudonym(&format!("the {slur} guy")).is_err());
    }

    #[test]
    fn usernames() {
        assert_eq!(username("Alice_01").unwrap(), "alice_01");
        assert!(username("a.b-c").is_ok());
        assert!(username("9lives").is_ok());
        assert!(username(&"a".repeat(32)).is_ok());

        assert_eq!(username("ab").unwrap_err().code, "invalid_username");
        assert_eq!(username(&"a".repeat(33)).unwrap_err().code, "invalid_username");
        assert_eq!(username("_alice").unwrap_err().code, "invalid_username");
        assert_eq!(username(".alice").unwrap_err().code, "invalid_username");
        assert_eq!(username("al ice").unwrap_err().code, "invalid_username");
        assert_eq!(username("alicé").unwrap_err().code, "invalid_username");
        assert_eq!(username("al@ce").unwrap_err().code, "invalid_username");
    }

    #[test]
    fn reserved_names_case_insensitive() {
        for r in RESERVED_USERNAMES {
            assert_eq!(username(r).unwrap_err().code, "reserved_username", "{r}");
            assert_eq!(username(&r.to_uppercase()).unwrap_err().code, "reserved_username", "{r}");
        }
        assert!(username("admin2").is_ok());
    }

    #[test]
    fn passwords() {
        assert!(password("correct horse", "alice").is_ok());
        assert_eq!(password("short", "alice").unwrap_err().code, "invalid_password");
        assert!(password(&"x".repeat(128), "alice").is_ok());
        assert_eq!(password(&"x".repeat(129), "alice").unwrap_err().code, "invalid_password");
        // length counts characters, not bytes
        assert!(password("éééééééééé", "alice").is_ok());
        assert_eq!(password("LongUserName", "longusername").unwrap_err().code, "password_equals_username");
    }

    #[test]
    fn emails() {
        assert_eq!(email(None).unwrap(), None);
        assert_eq!(email(Some("   ")).unwrap(), None);
        assert_eq!(email(Some(" a@b.co ")).unwrap().as_deref(), Some("a@b.co"));
        assert!(email(Some("first.last+tag@sub.example.org")).unwrap().is_some());
        for bad in ["plain", "a@b", "@b.co", "a@@b.co", "a@b..co", "a b@c.co", "a@-b.co", "a@b.co>", "a@b_c.co"] {
            assert_eq!(email(Some(bad)).unwrap_err().code, "invalid_email", "{bad}");
        }
        let long = format!("{}@example.com", "a".repeat(250));
        assert!(email(Some(&long)).is_err());
    }
}
