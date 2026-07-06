//! HTTP client for the Mintlify docs protocol.
//!
//! Every request carries `User-Agent: mintfs/<version>` and follows
//! redirects (http→https, apex→www); the redirect target is treated as the
//! same site by pinning the *final* URL.
//!
//! Auth seam: [`Client::new`] takes an optional per-domain cookie provider
//! placeholder. v0 supports public sites only; a future version can plug a
//! per-domain cookie jar (e.g. the existing `mintlify_end_user_auth` flow)
//! into `apply_auth`.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::Duration;

use crate::manifest::{self, Manifest};

/// Outcome of probing a candidate site root for llms.txt.
#[derive(Debug)]
pub enum Probe {
    /// 200 + body parses as llms.txt. `final_url` is the post-redirect URL.
    Hit {
        final_url: String,
        body: String,
        deployment_id: String,
        manifest: Manifest,
    },
    /// The server answered but this prefix does not serve llms.txt
    /// (404, non-200, or a body that is not llms.txt-shaped).
    NotHere,
    /// DNS failure, connection refused, TLS error, or timeout — the whole
    /// domain should be negative-cached.
    Unreachable,
}

#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
}

impl Client {
    pub fn new() -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(format!("mintfs/{}", crate::VERSION))
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()?;
        Ok(Self { http })
    }

    /// Auth seam for per-domain cookies (unused in v0 — public sites only).
    fn apply_auth(&self, req: reqwest::RequestBuilder, _domain: &str) -> reqwest::RequestBuilder {
        req
    }

    /// Probe `url` (an llms.txt candidate) and classify the outcome.
    pub async fn probe_llms(&self, domain: &str, url: &str) -> Probe {
        let req = self.apply_auth(self.http.get(url), domain);
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!(url, error = %e, "probe unreachable");
                return Probe::Unreachable;
            }
        };
        if resp.status() != reqwest::StatusCode::OK {
            tracing::debug!(url, status = %resp.status(), "probe miss");
            return Probe::NotHere;
        }
        let final_url = resp.url().to_string();
        let header_dep = deployment_id_from_headers(resp.headers());
        let body = match resp.text().await {
            Ok(b) => b,
            Err(_) => return Probe::NotHere,
        };
        let Some(manifest) = manifest::parse(&body) else {
            tracing::debug!(url, "probe 200 but body is not llms.txt");
            return Probe::NotHere;
        };
        let deployment_id = header_dep.unwrap_or_else(|| body_hash(&body));
        Probe::Hit {
            final_url,
            body,
            deployment_id,
            manifest,
        }
    }

    /// Fetch a file (page markdown, llms-full.txt, ...). Returns the body
    /// bytes on 200; errors otherwise.
    pub async fn fetch_file(&self, domain: &str, url: &str) -> anyhow::Result<Vec<u8>> {
        let req = self.apply_auth(self.http.get(url), domain);
        let resp = req.send().await?;
        if resp.status() != reqwest::StatusCode::OK {
            anyhow::bail!("GET {url}: HTTP {}", resp.status());
        }
        Ok(resp.bytes().await?.to_vec())
    }
}

/// Extract a whole-site deployment/generation id from response headers.
///
/// The design brief suggests `X-Served-Version` / `X-Version` / `ETag`, but
/// live Mintlify responses (checked 2026-07) carry none of them, so callers
/// fall back to a hash of the llms.txt body — an equally valid generation
/// marker (any deploy that changes the manifest changes the hash).
fn deployment_id_from_headers(headers: &reqwest::header::HeaderMap) -> Option<String> {
    for name in ["x-served-version", "x-version", "etag"] {
        if let Some(v) = headers.get(name) {
            if let Ok(s) = v.to_str() {
                let s = s.trim().trim_matches('"');
                if !s.is_empty() {
                    return Some(format!("{name}:{s}"));
                }
            }
        }
    }
    None
}

/// Deterministic 64-bit hash of the manifest body, hex-encoded.
/// `DefaultHasher::new()` uses fixed keys, so this is stable across runs.
pub fn body_hash(body: &str) -> String {
    let mut h = DefaultHasher::new();
    body.hash(&mut h);
    format!("h{:016x}", h.finish())
}

/// Candidate llms.txt URLs for a probe walk, shortest prefix first.
///
/// For each prefix `p` of `components`, yields
/// `https://{domain}/{p}/.well-known/llms.txt` and
/// `https://{domain}/{p}/llms.txt`, together with the prefix that produced
/// them (used both for negative caching and to know which fs components the
/// base path consumed).
pub fn probe_candidates(domain: &str, components: &[String]) -> Vec<(Vec<String>, Vec<String>)> {
    let mut out = Vec::new();
    for depth in 0..=components.len() {
        let prefix: Vec<String> = components[..depth].to_vec();
        let joined = if prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", prefix.join("/"))
        };
        let urls = vec![
            format!("https://{domain}/{joined}.well-known/llms.txt"),
            format!("https://{domain}/{joined}llms.txt"),
        ];
        out.push((prefix, urls));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_shortest_first() {
        let c = probe_candidates("mintlify.com", &["docs".to_string()]);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].0, Vec::<String>::new());
        assert_eq!(
            c[0].1,
            vec![
                "https://mintlify.com/.well-known/llms.txt",
                "https://mintlify.com/llms.txt"
            ]
        );
        assert_eq!(c[1].0, vec!["docs".to_string()]);
        assert_eq!(
            c[1].1[0],
            "https://mintlify.com/docs/.well-known/llms.txt"
        );
    }

    #[test]
    fn body_hash_stable_and_distinct() {
        assert_eq!(body_hash("abc"), body_hash("abc"));
        assert_ne!(body_hash("abc"), body_hash("abd"));
        assert!(body_hash("x").starts_with('h'));
    }

    #[test]
    fn header_deployment_id_priority() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("etag", "\"abc\"".parse().unwrap());
        assert_eq!(deployment_id_from_headers(&h).as_deref(), Some("etag:abc"));
        h.insert("x-served-version", "v42".parse().unwrap());
        assert_eq!(
            deployment_id_from_headers(&h).as_deref(),
            Some("x-served-version:v42")
        );
        assert_eq!(deployment_id_from_headers(&reqwest::header::HeaderMap::new()), None);
    }
}
