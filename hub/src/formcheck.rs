//! Extra bot signals on the website's sign-up and upload forms:
//!
//! - `website_url_confirm`: a field placed off-screen, out of the tab order and
//!   hidden from screen readers. People never see it; form-filling bots fill it.
//! - `form_ms`: milliseconds from the form appearing to its submission, as the
//!   page measured it. People take seconds; bots submit at once.
//!
//! One signal alone changes nothing: browser autofill sometimes fills hidden
//! fields, and a password manager can be quick. Both together refuse the
//! request with the same error a failed anti-robot check gives (never a silent
//! failure). Requests without the fields (the desktop app, direct API use)
//! carry no signal; the captcha and the rate limits cover those.

pub const MIN_FORM_MS: u64 = 3_000;

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Clean,
    /// One weak signal: carry on as normal.
    Suspect,
    /// Both signals: refuse.
    Bot,
}

pub fn verdict(extra_field: &str, form_ms: Option<u64>) -> Verdict {
    let filled = !extra_field.trim().is_empty();
    let too_fast = form_ms.is_some_and(|ms| ms < MIN_FORM_MS);
    match (filled, too_fast) {
        (true, true) => Verdict::Bot,
        (false, false) => Verdict::Clean,
        _ => Verdict::Suspect,
    }
}

/// Logs the outcome (never the IP or the field's content) and says whether to refuse.
pub fn refuse(form: &'static str, extra_field: &str, form_ms: Option<u64>) -> bool {
    match verdict(extra_field, form_ms) {
        Verdict::Clean => false,
        Verdict::Suspect => {
            tracing::info!(form, "form check: one bot signal, allowed");
            false
        }
        Verdict::Bot => {
            tracing::warn!(form, "form check: bot signals, refused");
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdicts() {
        assert_eq!(verdict("", None), Verdict::Clean);
        assert_eq!(verdict("", Some(12_000)), Verdict::Clean);
        assert_eq!(verdict("  ", Some(12_000)), Verdict::Clean);
        // One signal: allowed.
        assert_eq!(verdict("http://spam.example", None), Verdict::Suspect);
        assert_eq!(verdict("http://spam.example", Some(9_000)), Verdict::Suspect);
        assert_eq!(verdict("", Some(200)), Verdict::Suspect);
        // Both: refused.
        assert_eq!(verdict("x", Some(0)), Verdict::Bot);
        assert_eq!(verdict("x", Some(MIN_FORM_MS - 1)), Verdict::Bot);
        assert_eq!(verdict("x", Some(MIN_FORM_MS)), Verdict::Suspect);
    }
}
