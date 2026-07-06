//! Name validation: hostnames at the filesystem root and path components
//! coming out of llms.txt manifests. Checklist follows ghfs's
//! `validate_name` (reject empty, `..`, path separators, control chars).

/// Does `name` look like a public DNS hostname? Used to decide whether a
/// `lookup` at the mount root should synthesize a domain directory. Must be
/// cheap and network-free.
pub fn looks_like_hostname(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.len() < 3 || name.len() > 253 || !name.contains('.') {
        return false;
    }
    let labels: Vec<&str> = name.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    for label in &labels {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if !label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return false;
        }
    }
    // TLD label: alphabetic, at least 2 chars. Filters out version-ish
    // names like "v1.2" and most stray file lookups.
    let tld = labels.last().unwrap();
    tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())
}

/// Validate a single path component derived from a manifest URL before it is
/// allowed to become a directory or file name on the mounted filesystem.
pub fn valid_component(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 {
        return false;
    }
    if name == "." || name == ".." || name.contains("..") {
        return false;
    }
    if name.contains('/') || name.contains('\\') {
        return false;
    }
    if name.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostnames_accepted() {
        assert!(looks_like_hostname("mintlify.com"));
        assert!(looks_like_hostname("docs.perplexity.ai"));
        assert!(looks_like_hostname("www.mintlify.com"));
        assert!(looks_like_hostname("a-b.example.co.uk"));
        // "md" is a real TLD; readme.md is hostname-shaped and allowed
        // (probing it just fails fast and is negative-cached).
        assert!(looks_like_hostname("readme.md"));
    }

    #[test]
    fn hostnames_rejected() {
        assert!(!looks_like_hostname(""));
        assert!(!looks_like_hostname("nodots"));
        assert!(!looks_like_hostname(".DS_Store"));
        assert!(!looks_like_hostname("._foo.txt")); // label "_foo" ok but tld "txt"...
        assert!(!looks_like_hostname("foo..com"));
        assert!(!looks_like_hostname("-foo.com"));
        assert!(!looks_like_hostname("foo-.com"));
        assert!(!looks_like_hostname("foo.c"));
        assert!(!looks_like_hostname("foo.123"));
        assert!(!looks_like_hostname("foo bar.com"));
        assert!(!looks_like_hostname("foo/bar.com"));
        let long = "a".repeat(64) + ".com";
        assert!(!looks_like_hostname(&long));
    }

    #[test]
    fn components_validated() {
        assert!(valid_component("quickstart.md"));
        assert!(valid_component("agent"));
        assert!(valid_component("index.md"));
        assert!(!valid_component(""));
        assert!(!valid_component("."));
        assert!(!valid_component(".."));
        assert!(!valid_component("a..b"));
        assert!(!valid_component("a/b"));
        assert!(!valid_component("a\\b"));
        assert!(!valid_component("a\0b"));
        assert!(!valid_component("a\nb"));
        assert!(!valid_component("a\x1bb"));
        let long = "a".repeat(256);
        assert!(!valid_component(&long));
    }
}
