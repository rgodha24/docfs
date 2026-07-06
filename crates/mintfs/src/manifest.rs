//! llms.txt manifest parsing and URL→filesystem-path mapping.
//!
//! Format (validated live against Mintlify-hosted sites):
//!
//! ```text
//! # Site Title
//!
//! > optional description
//!
//! ## Section
//!
//! - [Page Title](https://host/base/path/page.md): optional description
//! ```
//!
//! Each linked URL is the raw-markdown URL of a page. The set of URLs,
//! relative to the site root, defines the directory tree mintfs serves.

use crate::names::valid_component;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub title: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct Manifest {
    pub title: String,
    pub pages: Vec<Page>,
}

/// Parse a candidate llms.txt body. Returns `None` when the body is not
/// llms.txt-shaped (e.g. an HTML page served with a 200) — the first
/// non-empty line must be a `# ` H1 title.
pub fn parse(body: &str) -> Option<Manifest> {
    let mut title: Option<String> = None;
    let mut pages = Vec::new();

    for raw in body.lines() {
        let line = raw.trim_end();
        if title.is_none() {
            let t = line.trim_start_matches('\u{feff}').trim();
            if t.is_empty() {
                continue;
            }
            match t.strip_prefix("# ") {
                Some(rest) => {
                    title = Some(rest.trim().to_string());
                    continue;
                }
                None => return None,
            }
        }
        let Some(rest) = line.trim_start().strip_prefix("- [") else {
            continue;
        };
        let Some(close) = rest.find("](") else {
            continue;
        };
        let page_title = &rest[..close];
        let after = &rest[close + 2..];
        let Some(end) = after.find(')') else {
            continue;
        };
        let url = after[..end].trim();
        if url.starts_with("http://") || url.starts_with("https://") {
            pages.push(Page {
                title: page_title.to_string(),
                url: url.to_string(),
            });
        }
    }

    title.map(|title| Manifest { title, pages })
}

/// Split a URL into `(host_lowercase_no_www, path_without_leading_slash)`.
/// Query strings and fragments are stripped. Returns `None` for non-http(s)
/// URLs.
fn host_and_path(url: &str) -> Option<(String, String)> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let (host, path) = match rest.split_once('/') {
        Some((h, p)) => (h, p),
        None => (rest, ""),
    };
    let host = host.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    Some((host, path.trim_matches('/').to_string()))
}

/// Map a page URL to a path relative to the site root.
///
/// `site_root` is the pinned root URL (no trailing slash), e.g.
/// `https://www.mintlify.com/docs`. A page URL
/// `https://www.mintlify.com/docs/agent/customize.md` maps to
/// `agent/customize.md`. Hosts are compared ignoring a leading `www.` so
/// apex→www redirects don't break mapping. Returns `None` for URLs outside
/// the site root or containing invalid path components.
pub fn url_to_rel_path(site_root: &str, page_url: &str) -> Option<String> {
    let (root_host, root_path) = host_and_path(site_root)?;
    let (page_host, page_path) = host_and_path(page_url)?;
    if root_host != page_host {
        return None;
    }
    let rel = if root_path.is_empty() {
        page_path
    } else if page_path == root_path {
        String::new()
    } else {
        page_path.strip_prefix(&format!("{root_path}/"))?.to_string()
    };
    if rel.is_empty() {
        return None;
    }
    if !rel.split('/').all(valid_component) {
        return None;
    }
    Some(rel)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINTLIFY: &str = include_str!("../tests/fixtures/mintlify-docs-llms.txt");
    const PERPLEXITY: &str = include_str!("../tests/fixtures/perplexity-llms.txt");
    const RESEND: &str = include_str!("../tests/fixtures/resend-docs-llms.txt");

    #[test]
    fn parses_mintlify_fixture() {
        let m = parse(MINTLIFY).expect("parses");
        assert_eq!(m.title, "Mintlify");
        assert!(m.pages.len() > 100, "got {} pages", m.pages.len());
        assert!(m
            .pages
            .iter()
            .any(|p| p.url == "https://www.mintlify.com/docs/agent/customize.md"));
        assert!(m
            .pages
            .iter()
            .any(|p| p.url == "https://www.mintlify.com/docs/quickstart.md"));
        // llms.txt emits index.md for pages that have children
        assert!(m.pages.iter().any(|p| p.url.ends_with("/index.md")));
    }

    #[test]
    fn parses_perplexity_fixture() {
        let m = parse(PERPLEXITY).expect("parses");
        assert_eq!(m.title, "Perplexity");
        assert!(m.pages.len() > 50);
        // subdomain site: base path is the domain root. A couple of entries
        // point at other perplexity.ai subdomains — url_to_rel_path must
        // exclude exactly those.
        let root = "https://docs.perplexity.ai";
        let on_site = m
            .pages
            .iter()
            .filter(|p| url_to_rel_path(root, &p.url).is_some())
            .count();
        let off_site = m.pages.len() - on_site;
        assert!(on_site > 150, "on_site={on_site}");
        assert!(off_site <= 2, "off_site={off_site}");
    }

    #[test]
    fn parses_resend_fixture() {
        let m = parse(RESEND).expect("parses");
        assert_eq!(m.title, "Resend");
        assert!(m.pages.len() > 50);
        assert!(m.pages.iter().any(|p| p.url.contains("resend.com/docs/")));
    }

    #[test]
    fn rejects_html_body() {
        assert!(parse("<!DOCTYPE html><html><head></head></html>").is_none());
        assert!(parse("").is_none());
        assert!(parse("404 page not found").is_none());
    }

    #[test]
    fn parses_description_suffix_and_sections() {
        let body = "# T\n\n> desc\n\n## Sec\n\n- [A](https://x.com/a.md): with desc\n- [B](https://x.com/b.md)\n- not a link\n";
        let m = parse(body).unwrap();
        assert_eq!(m.pages.len(), 2);
        assert_eq!(m.pages[0].url, "https://x.com/a.md");
        assert_eq!(m.pages[1].title, "B");
    }

    #[test]
    fn rel_path_with_base_path() {
        let root = "https://www.mintlify.com/docs";
        assert_eq!(
            url_to_rel_path(root, "https://www.mintlify.com/docs/agent/customize.md").as_deref(),
            Some("agent/customize.md")
        );
        // apex vs www tolerated
        assert_eq!(
            url_to_rel_path(root, "https://mintlify.com/docs/quickstart.md").as_deref(),
            Some("quickstart.md")
        );
        // outside root
        assert_eq!(url_to_rel_path(root, "https://www.mintlify.com/blog/x.md"), None);
        assert_eq!(url_to_rel_path(root, "https://other.com/docs/x.md"), None);
        // root itself
        assert_eq!(url_to_rel_path(root, "https://www.mintlify.com/docs"), None);
    }

    #[test]
    fn rel_path_domain_root_site() {
        let root = "https://docs.perplexity.ai";
        assert_eq!(
            url_to_rel_path(root, "https://docs.perplexity.ai/getting-started/overview.md")
                .as_deref(),
            Some("getting-started/overview.md")
        );
    }

    #[test]
    fn rel_path_rejects_traversal() {
        let root = "https://docs.x.com";
        assert_eq!(url_to_rel_path(root, "https://docs.x.com/a/../b.md"), None);
        assert_eq!(url_to_rel_path(root, "https://docs.x.com/..%2f/b.md"), None);
        assert_eq!(url_to_rel_path(root, "https://docs.x.com/a\u{1}/b.md"), None);
    }

    #[test]
    fn fixture_urls_all_map_under_root() {
        let m = parse(MINTLIFY).unwrap();
        let root = "https://www.mintlify.com/docs";
        let mapped = m
            .pages
            .iter()
            .filter(|p| url_to_rel_path(root, &p.url).is_some())
            .count();
        // Every page in the live manifest lives under the site root.
        assert_eq!(mapped, m.pages.len());
    }
}
