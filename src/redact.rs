use std::borrow::Cow;

pub const MARK: &str = "[redacted]";

type Shape = (&'static str, fn(char) -> bool, usize);

fn alnum(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn slug(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn upper(c: char) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}

const SHAPES: [Shape; 13] = [
    ("ghp_", alnum, 36),
    ("gho_", alnum, 36),
    ("ghu_", alnum, 36),
    ("ghs_", alnum, 36),
    ("ghr_", alnum, 36),
    ("github_pat_", word, 22),
    ("glpat-", slug, 20),
    ("xoxb-", slug, 10),
    ("xoxp-", slug, 10),
    ("xoxa-", slug, 10),
    ("xoxr-", slug, 10),
    ("sk-", slug, 20),
    ("AKIA", upper, 16),
];

fn secret_len(rest: &str) -> Option<usize> {
    SHAPES.iter().find_map(|&(prefix, allowed, min_body)| {
        let body = rest.strip_prefix(prefix)?;
        let len = body.chars().take_while(|&c| allowed(c)).count();
        (len >= min_body).then_some(prefix.len() + len)
    })
}

pub fn redact(text: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut copied = 0;
    let mut after_word = false;
    let mut i = 0;
    while let Some(c) = text[i..].chars().next() {
        if !after_word && let Some(len) = secret_len(&text[i..]) {
            out.push_str(&text[copied..i]);
            out.push_str(MARK);
            i += len;
            copied = i;
            after_word = true;
            continue;
        }
        after_word = slug(c);
        i += c.len_utf8();
    }
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GH: &str = "ghp_aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3z5A";

    #[test]
    fn a_github_token_is_replaced_wherever_it_sits() {
        assert_eq!(GH.len(), 40);
        assert_eq!(redact(GH), MARK);
        assert_eq!(
            redact(&format!("Your new token: {GH}. Copy it now.")),
            format!("Your new token: {MARK}. Copy it now.")
        );
        assert_eq!(
            redact(&format!("{GH}\n{}", GH.replace("ghp_", "ghs_"))),
            format!("{MARK}\n{MARK}")
        );
    }

    #[test]
    fn other_providers_tokens_are_replaced() {
        for secret in [
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz",
            "glpat-abcdefghij0123456789",
            "xoxb-1234567890-abcdefghij",
            "sk-ant-api03-abcdefghijklmnopqrstuvwxyz",
            "AKIAIOSFODNN7EXAMPLE",
        ] {
            assert_eq!(
                redact(&format!("key {secret} here")),
                format!("key {MARK} here"),
                "{secret}"
            );
        }
    }

    #[test]
    fn ordinary_text_is_left_alone_and_borrowed() {
        for text in [
            "Generate token",
            "ghp_short",
            "task-0123456789abcdefghijklmnop",
            "risk-assessment-for-the-quarter-report",
            "AKIA lowercase follows",
            "Ünïcödé text with sk- in it",
        ] {
            assert!(
                matches!(redact(text), Cow::Borrowed(t) if t == text),
                "{text}"
            );
        }
    }
}
