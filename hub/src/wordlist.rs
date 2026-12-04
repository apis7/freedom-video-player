//! Slur check for public free text on uploaded profiles. The list lives in
//! `hub/wordlist.txt` (compiled in). Whole-word matching only.

use std::sync::OnceLock;

static RAW: &str = include_str!("../wordlist.txt");

fn parse(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_lowercase)
        .collect()
}

pub fn bundled() -> &'static [String] {
    static LIST: OnceLock<Vec<String>> = OnceLock::new();
    LIST.get_or_init(|| parse(RAW))
}

/// Undo simple look-alike swaps and lower-case.
fn fold(c: char) -> char {
    match c {
        '0' => 'o',
        '1' | '!' => 'i',
        '3' => 'e',
        '4' | '@' => 'a',
        '5' | '$' => 's',
        '7' => 't',
        c => c,
    }
}

/// True if any whole word of `text` is on `list`.
pub fn contains_listed(text: &str, list: &[String]) -> bool {
    let folded: String = text.chars().flat_map(char::to_lowercase).map(fold).collect();
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .any(|w| list.iter().any(|l| l == w))
}

/// Check against the bundled list.
pub fn is_blocked(text: &str) -> bool {
    contains_listed(text, bundled())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list() -> Vec<String> {
        parse("# comment\nbadword\n\n  other  \n")
    }

    #[test]
    fn parses_comments_and_blanks() {
        assert_eq!(list(), vec!["badword".to_string(), "other".to_string()]);
        let b = bundled();
        assert!(b.len() >= 5);
        assert!(b.iter().all(|w| !w.is_empty() && w.chars().all(|c| c.is_alphabetic())));
    }

    #[test]
    fn whole_words_only() {
        let l = list();
        assert!(contains_listed("a BadWord here", &l));
        assert!(contains_listed("x,badword.", &l));
        assert!(!contains_listed("badwords", &l));
        assert!(!contains_listed("notbadword", &l));
        assert!(!contains_listed("Family Friendly", &l));
        assert!(!contains_listed("", &l));
    }

    #[test]
    fn look_alikes_are_folded() {
        let l = list();
        assert!(contains_listed("b4dw0rd", &l));
        assert!(contains_listed("0ther", &l));
    }

    #[test]
    fn ordinary_words_pass_the_bundled_list() {
        for t in ["Family Friendly", "No Language", "Spicy scenes cut", "Scunthorpe", "Chinking glasses", "Nigeria"] {
            assert!(!is_blocked(t), "{t}");
        }
    }
}
