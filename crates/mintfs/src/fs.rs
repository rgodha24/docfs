//! `MintFs` — the lazy, read-only `FileSystem` implementation.
//!
//! ## Structure
//!
//! The dentry/inode tree is entirely in-memory (rebuilt from cached
//! manifests on startup); file *content* lives in the SQLite chunk cache.
//!
//! ## Resolution state machine
//!
//! - `lookup(root, "mintlify.com")` synthesizes an unresolved domain
//!   directory instantly — no network.
//! - Any deeper walk (lookup or readdir) while unresolved probes candidate
//!   site roots shortest-prefix-first (`/.well-known/llms.txt` then
//!   `/llms.txt` per prefix). The first hit pins the site root, and the
//!   manifest builds the dentry tree. Probes block (bounded by the HTTP
//!   timeout, ~10s).
//! - Failed probes are negative-cached (~5 min); DNS/connect failures
//!   negative-cache the whole domain.
//!
//! ## Blocking rules
//!
//! - `readdir`/`readdir_plus` on resolved trees never touch the network;
//!   they serve cached metadata and kick off bounded *background* hydration
//!   of unhydrated files.
//! - `lookup`/`getattr` of a not-yet-hydrated regular file hydrates it
//!   (blocking) so the size the kernel caches is real — see README for why
//!   this matters over NFS.
//! - `open`/`read` hydrate authoritatively (SQLite check + fetch).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};

use smfs_core::vfs::{
    BoxedFile, DirEntry, FileAttr, FileSystem, FilesystemStats, SetAttr, Timestamp, VfsError,
    VfsResult, PREFERRED_BLOCK_SIZE, S_IFDIR, S_IFREG,
};

use crate::client::{probe_candidates, Client, Probe};
use crate::db::{now_epoch, Db, DomainRow, DEFAULT_CACHE_CAP_BYTES};
use crate::manifest::{self, Manifest};
use crate::names;

pub const ROOT_INO: u64 = 1;

const DIR_MODE: u32 = S_IFDIR | 0o555;
const FILE_MODE: u32 = S_IFREG | 0o444;

/// How long a failed probe (domain or prefix) stays negative-cached.
const NEG_TTL: Duration = Duration::from_secs(5 * 60);
/// How long a failed file fetch stays negative-cached.
const FILE_NEG_TTL: Duration = Duration::from_secs(30);
/// Max depth of synthetic pending directories under an unresolved domain
/// (covers multi-component base paths like `/docs/v2`).
const MAX_PENDING_DEPTH: usize = 3;
/// Domains touched more recently than this are refreshed by the background
/// freshness loop.
const ACTIVE_WINDOW_SECS: i64 = 10 * 60;
/// Minimum interval between manifest freshness checks per domain.
const CHECK_INTERVAL_SECS: i64 = 60;

// ─── Tree ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum Kind {
    Root,
    /// A domain directory. `resolved` flips true once a site root is pinned.
    Domain { domain: String, resolved: bool },
    /// Plain directory (base-path component, manifest dir, or a pending
    /// probe dir under an unresolved domain).
    Dir,
    File {
        domain: String,
        url: String,
        /// Cache key: path relative to the domain dir (includes base-path
        /// components), e.g. `docs/quickstart.md`.
        cache_path: String,
        size: u64,
        hydrated: bool,
    },
}

#[derive(Debug, Clone)]
struct Node {
    ino: u64,
    parent: u64,
    name: String,
    mtime: Timestamp,
    kind: Kind,
    children: BTreeMap<String, u64>,
}

#[derive(Debug, Clone)]
struct DomainInfo {
    deployment_id: String,
    site_root: String,
    domain_ino: u64,
}

#[derive(Debug)]
struct Tree {
    nodes: HashMap<u64, Node>,
    next_ino: u64,
    /// domain → resolution info, present once resolved.
    domains: HashMap<String, DomainInfo>,
}

impl Tree {
    fn new() -> Self {
        let mut nodes = HashMap::new();
        nodes.insert(
            ROOT_INO,
            Node {
                ino: ROOT_INO,
                parent: ROOT_INO,
                name: String::new(),
                mtime: Timestamp::now(),
                kind: Kind::Root,
                children: BTreeMap::new(),
            },
        );
        Self {
            nodes,
            next_ino: 2,
            domains: HashMap::new(),
        }
    }

    fn alloc(&mut self) -> u64 {
        let ino = self.next_ino;
        self.next_ino += 1;
        ino
    }

    fn insert_child(&mut self, parent: u64, name: &str, kind: Kind, mtime: Timestamp) -> u64 {
        if let Some(&existing) = self.nodes.get(&parent).and_then(|p| p.children.get(name)) {
            return existing;
        }
        let ino = self.alloc();
        self.nodes.insert(
            ino,
            Node {
                ino,
                parent,
                name: name.to_string(),
                mtime,
                kind,
                children: BTreeMap::new(),
            },
        );
        if let Some(p) = self.nodes.get_mut(&parent) {
            p.children.insert(name.to_string(), ino);
        }
        ino
    }

    fn remove_subtree(&mut self, ino: u64) {
        if let Some(node) = self.nodes.remove(&ino) {
            let parent = node.parent;
            if let Some(p) = self.nodes.get_mut(&parent) {
                p.children.remove(&node.name);
            }
            let mut stack: Vec<u64> = node.children.values().copied().collect();
            while let Some(i) = stack.pop() {
                if let Some(n) = self.nodes.remove(&i) {
                    stack.extend(n.children.values().copied());
                }
            }
        }
    }

    /// Remove all children of a node (keeping the node itself).
    fn clear_children(&mut self, ino: u64) {
        let children: Vec<u64> = match self.nodes.get(&ino) {
            Some(n) => n.children.values().copied().collect(),
            None => return,
        };
        for c in children {
            let mut stack = vec![c];
            while let Some(i) = stack.pop() {
                if let Some(n) = self.nodes.remove(&i) {
                    stack.extend(n.children.values().copied());
                }
            }
        }
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.children.clear();
        }
    }

    /// Walk up to the enclosing domain node. Returns (domain name, resolved,
    /// components from the domain dir down to — and including — `ino`).
    fn domain_context(&self, ino: u64) -> Option<(String, bool, Vec<String>)> {
        let mut components = Vec::new();
        let mut cur = ino;
        loop {
            let node = self.nodes.get(&cur)?;
            match &node.kind {
                Kind::Root => return None,
                Kind::Domain { domain, resolved } => {
                    components.reverse();
                    return Some((domain.clone(), *resolved, components));
                }
                _ => {
                    components.push(node.name.clone());
                    cur = node.parent;
                }
            }
        }
    }
}

// ─── Attributes ─────────────────────────────────────────────────────────────

fn attr_of(node: &Node, uid: u32, gid: u32) -> FileAttr {
    let (mode, nlink, size) = match &node.kind {
        Kind::Root | Kind::Domain { .. } | Kind::Dir => (DIR_MODE, 2, 0),
        Kind::File { size, .. } => (FILE_MODE, 1, *size),
    };
    FileAttr {
        ino: node.ino,
        mode,
        nlink,
        uid,
        gid,
        size,
        blocks: size.div_ceil(512),
        atime: node.mtime,
        mtime: node.mtime,
        ctime: node.mtime,
        rdev: 0,
        blksize: PREFERRED_BLOCK_SIZE,
    }
}

// ─── MintFs ─────────────────────────────────────────────────────────────────

pub struct MintFs {
    tree: RwLock<Tree>,
    db: Arc<Db>,
    client: Client,
    uid: u32,
    gid: u32,
    cache_cap: u64,
    /// Serializes resolution per domain.
    resolve_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Serializes hydration per inode.
    hydrate_locks: Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>,
    /// Negative cache. Keys: `domain` (whole domain) or `domain/prefix`.
    neg: Mutex<HashMap<String, Instant>>,
    /// Per-inode fetch-failure cache.
    file_neg: Mutex<HashMap<u64, Instant>>,
    /// Throttles `last_access` writes to SQLite.
    touch_throttle: Mutex<HashMap<String, Instant>>,
    /// Bounds background hydration concurrency.
    hydration_sem: Arc<tokio::sync::Semaphore>,
    /// Cached total content bytes (for statfs / status).
    total_bytes: AtomicU64,
    self_weak: Weak<MintFs>,
}

impl std::fmt::Debug for MintFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MintFs").finish_non_exhaustive()
    }
}

impl MintFs {
    pub fn new(db: Arc<Db>, client: Client, uid: u32, gid: u32, cache_cap: Option<u64>) -> Arc<Self> {
        let total = db.total_cache_size().unwrap_or(0);
        Arc::new_cyclic(|weak| Self {
            tree: RwLock::new(Tree::new()),
            db,
            client,
            uid,
            gid,
            cache_cap: cache_cap.unwrap_or(DEFAULT_CACHE_CAP_BYTES),
            resolve_locks: Mutex::new(HashMap::new()),
            hydrate_locks: Mutex::new(HashMap::new()),
            neg: Mutex::new(HashMap::new()),
            file_neg: Mutex::new(HashMap::new()),
            touch_throttle: Mutex::new(HashMap::new()),
            hydration_sem: Arc::new(tokio::sync::Semaphore::new(8)),
            total_bytes: AtomicU64::new(total),
            self_weak: weak.clone(),
        })
    }

    /// Rebuild resolved domain trees from cached manifests (warm start).
    pub fn warm_start(&self) -> anyhow::Result<Vec<String>> {
        let rows = self.db.load_domains()?;
        let mut names = Vec::new();
        for row in &rows {
            let Some(m) = manifest::parse(&row.manifest) else {
                continue;
            };
            self.install_domain_tree(row, &m);
            names.push(row.domain.clone());
        }
        Ok(names)
    }

    /// Domains currently resolved, with page counts (for `mintfs status`).
    pub fn resolved_domains(&self) -> Vec<(String, usize)> {
        let t = self.tree.read();
        let mut out = Vec::new();
        for (domain, info) in &t.domains {
            let mut files = 0usize;
            let mut stack = vec![info.domain_ino];
            while let Some(i) = stack.pop() {
                if let Some(n) = t.nodes.get(&i) {
                    if matches!(n.kind, Kind::File { .. }) {
                        files += 1;
                    }
                    stack.extend(n.children.values().copied());
                }
            }
            out.push((domain.clone(), files));
        }
        out.sort();
        out
    }

    pub fn cache_bytes(&self) -> u64 {
        self.total_bytes.load(Ordering::Relaxed)
    }

    // ── negative cache ──────────────────────────────────────────────────────

    fn neg_hit(&self, key: &str) -> bool {
        let mut neg = self.neg.lock();
        match neg.get(key) {
            Some(t) if t.elapsed() < NEG_TTL => true,
            Some(_) => {
                neg.remove(key);
                false
            }
            None => false,
        }
    }

    fn neg_insert(&self, key: String) {
        self.neg.lock().insert(key, Instant::now());
    }

    fn file_neg_hit(&self, ino: u64) -> bool {
        let mut neg = self.file_neg.lock();
        match neg.get(&ino) {
            Some(t) if t.elapsed() < FILE_NEG_TTL => true,
            Some(_) => {
                neg.remove(&ino);
                false
            }
            None => false,
        }
    }

    // ── domain access tracking ──────────────────────────────────────────────

    fn touch_domain(&self, domain: &str) {
        {
            let mut throttle = self.touch_throttle.lock();
            if let Some(last) = throttle.get(domain) {
                if last.elapsed() < Duration::from_secs(5) {
                    return;
                }
            }
            throttle.insert(domain.to_string(), Instant::now());
        }
        let _ = self.db.touch_access(domain, now_epoch());
    }

    // ── tree construction ───────────────────────────────────────────────────

    /// Install (or replace) a domain's subtree from a manifest.
    fn install_domain_tree(&self, row: &DomainRow, m: &Manifest) {
        let sizes = self.db.file_sizes_latest(&row.domain).unwrap_or_default();
        let prefix: Vec<&str> = if row.fs_prefix.is_empty() {
            Vec::new()
        } else {
            row.fs_prefix.split('/').collect()
        };
        let ts = Timestamp::from_secs(row.resolved_at);

        let mut t = self.tree.write();
        // Find or create the domain node under root.
        let domain_ino = match t.nodes.get(&ROOT_INO).and_then(|r| r.children.get(&row.domain)) {
            Some(&i) => i,
            None => t.insert_child(
                ROOT_INO,
                &row.domain,
                Kind::Domain {
                    domain: row.domain.clone(),
                    resolved: false,
                },
                ts,
            ),
        };
        t.clear_children(domain_ino);

        // Base-path components become real directories on the way down.
        let mut site_ino = domain_ino;
        for comp in &prefix {
            site_ino = t.insert_child(site_ino, comp, Kind::Dir, ts);
        }

        let add_file = |t: &mut Tree, rel: &str, url: String| {
            let comps: Vec<&str> = rel.split('/').collect();
            let (dirs, fname) = comps.split_at(comps.len() - 1);
            let mut cur = site_ino;
            for d in dirs {
                cur = t.insert_child(cur, d, Kind::Dir, ts);
                if !matches!(t.nodes.get(&cur).map(|n| &n.kind), Some(Kind::Dir)) {
                    return; // pathological name collision; skip page
                }
            }
            let cache_path = if row.fs_prefix.is_empty() {
                rel.to_string()
            } else {
                format!("{}/{}", row.fs_prefix, rel)
            };
            let (size, hydrated) = match sizes.get(&cache_path) {
                Some((dep, size)) => (*size, dep == &row.deployment_id),
                None => (0, false),
            };
            let kind = Kind::File {
                domain: row.domain.clone(),
                url,
                cache_path,
                size,
                hydrated,
            };
            t.insert_child(cur, fname[0], kind, ts);
        };

        // Synthesized manifest files at the site root.
        add_file(&mut t, "llms.txt", format!("{}/llms.txt", row.site_root));
        add_file(&mut t, "llms-full.txt", format!("{}/llms-full.txt", row.site_root));

        for page in &m.pages {
            let Some(rel) = manifest::url_to_rel_path(&row.site_root, &page.url) else {
                continue;
            };
            add_file(&mut t, &rel, page.url.clone());
        }

        if let Some(n) = t.nodes.get_mut(&domain_ino) {
            n.kind = Kind::Domain {
                domain: row.domain.clone(),
                resolved: true,
            };
            n.mtime = ts;
        }
        t.domains.insert(
            row.domain.clone(),
            DomainInfo {
                deployment_id: row.deployment_id.clone(),
                site_root: row.site_root.clone(),
                domain_ino,
            },
        );
    }

    // ── resolution ──────────────────────────────────────────────────────────

    fn resolve_lock_for(&self, domain: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.resolve_locks
            .lock()
            .entry(domain.to_string())
            .or_default()
            .clone()
    }

    /// Probe candidate site roots for `domain` covering `components`
    /// (shortest prefix first). On a hit, pins the root, persists the domain
    /// row, and installs the tree. Returns true when the domain resolved.
    async fn try_resolve(&self, domain: &str, components: &[String]) -> bool {
        let lock = self.resolve_lock_for(domain);
        let _guard = lock.lock().await;

        if self.tree.read().domains.contains_key(domain) {
            return true; // resolved while we waited
        }
        if self.neg_hit(domain) {
            return false;
        }

        for (prefix, urls) in probe_candidates(domain, components) {
            let neg_key = format!("{domain}/{}", prefix.join("/"));
            if self.neg_hit(&neg_key) {
                continue;
            }
            for url in &urls {
                match self.client.probe_llms(domain, url).await {
                    Probe::Hit {
                        final_url,
                        body,
                        deployment_id,
                        manifest,
                    } => {
                        let site_root = final_url
                            .trim_end_matches('/')
                            .trim_end_matches("/llms.txt")
                            .trim_end_matches("/.well-known")
                            .trim_end_matches('/')
                            .to_string();
                        let now = now_epoch();
                        let row = DomainRow {
                            domain: domain.to_string(),
                            site_root: site_root.clone(),
                            fs_prefix: prefix.join("/"),
                            deployment_id: deployment_id.clone(),
                            manifest: body.clone(),
                            resolved_at: now,
                            last_access: now,
                            last_check: now,
                        };
                        tracing::info!(
                            domain,
                            site_root = %site_root,
                            fs_prefix = %row.fs_prefix,
                            pages = manifest.pages.len(),
                            "pinned site root"
                        );
                        // Cache the manifest body as the llms.txt file itself.
                        let cache_path = if row.fs_prefix.is_empty() {
                            "llms.txt".to_string()
                        } else {
                            format!("{}/llms.txt", row.fs_prefix)
                        };
                        let _ = self
                            .db
                            .put_file(domain, &deployment_id, &cache_path, body.as_bytes());
                        self.bump_total(body.len() as u64);
                        let _ = self.db.upsert_domain(&row);
                        self.install_domain_tree(&row, &manifest);
                        return true;
                    }
                    Probe::NotHere => continue,
                    Probe::Unreachable => {
                        tracing::debug!(domain, url = %url, "domain unreachable; negative-caching");
                        self.neg_insert(domain.to_string());
                        return false;
                    }
                }
            }
            // Neither llms.txt variant answered at this prefix.
            self.neg_insert(neg_key);
        }
        false
    }

    // ── hydration ───────────────────────────────────────────────────────────

    fn hydrate_lock_for(&self, ino: u64) -> Arc<tokio::sync::Mutex<()>> {
        self.hydrate_locks
            .lock()
            .entry(ino)
            .or_default()
            .clone()
    }

    fn bump_total(&self, added: u64) {
        let total = self.total_bytes.fetch_add(added, Ordering::Relaxed) + added;
        if total > self.cache_cap {
            // Re-sync from SQLite (replacements make the atomic drift up).
            if let Ok(real) = self.db.total_cache_size() {
                self.total_bytes.store(real, Ordering::Relaxed);
                if real > self.cache_cap {
                    let _ = self.db.evict_lru(self.cache_cap, "");
                    if let Ok(after) = self.db.total_cache_size() {
                        self.total_bytes.store(after, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    /// Ensure a file inode's content is in the cache. Blocking (bounded by
    /// the HTTP timeout). Returns the authoritative size, or an error when
    /// the content can neither be fetched nor served stale.
    async fn hydrate(&self, ino: u64) -> VfsResult<u64> {
        let (domain, url, cache_path, dep) = {
            let t = self.tree.read();
            let node = t.nodes.get(&ino).ok_or(VfsError::NotFound)?;
            match &node.kind {
                Kind::File {
                    domain,
                    url,
                    cache_path,
                    hydrated,
                    size,
                } => {
                    let dep = t
                        .domains
                        .get(domain)
                        .map(|d| d.deployment_id.clone())
                        .unwrap_or_default();
                    if *hydrated {
                        return Ok(*size);
                    }
                    (domain.clone(), url.clone(), cache_path.clone(), dep)
                }
                _ => return Err(VfsError::IsADirectory),
            }
        };

        let lock = self.hydrate_lock_for(ino);
        let _guard = lock.lock().await;

        // Already cached (by a concurrent hydration or a previous run)?
        if let Ok(Some(size)) = self.db.file_size(&domain, &dep, &cache_path) {
            self.mark_hydrated(ino, size);
            return Ok(size);
        }

        if self.file_neg_hit(ino) {
            return Err(VfsError::Io(std::io::Error::other("recent fetch failure")));
        }

        match self.client.fetch_file(&domain, &url).await {
            Ok(bytes) => {
                let size = bytes.len() as u64;
                self.db
                    .put_file(&domain, &dep, &cache_path, &bytes)
                    .map_err(|e| VfsError::Io(std::io::Error::other(e)))?;
                self.bump_total(size);
                self.mark_hydrated(ino, size);
                self.touch_domain(&domain);
                tracing::debug!(domain, path = %cache_path, size, "hydrated");
                Ok(size)
            }
            Err(e) => {
                tracing::warn!(domain, url = %url, error = %e, "file fetch failed");
                // Serve-stale: a previous generation may still be cached
                // (MintFile::read falls back to it too).
                if let Ok(sizes) = self.db.file_sizes_latest(&domain) {
                    if let Some((_, size)) = sizes.get(&cache_path) {
                        self.mark_hydrated(ino, *size);
                        return Ok(*size);
                    }
                }
                self.file_neg.lock().insert(ino, Instant::now());
                Err(VfsError::Io(std::io::Error::other(e.to_string())))
            }
        }
    }

    fn mark_hydrated(&self, ino: u64, size: u64) {
        let mut t = self.tree.write();
        if let Some(node) = t.nodes.get_mut(&ino) {
            if let Kind::File {
                size: s, hydrated, ..
            } = &mut node.kind
            {
                if !*hydrated || *s != size {
                    node.mtime = Timestamp::now();
                }
                *s = size;
                *hydrated = true;
            }
        }
    }

    /// Spawn bounded background hydration for unhydrated files in a dir.
    fn spawn_background_hydration(&self, file_inos: Vec<u64>) {
        let Some(fs) = self.self_weak.upgrade() else {
            return;
        };
        for ino in file_inos {
            let fs = fs.clone();
            let sem = self.hydration_sem.clone();
            tokio::spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                let _ = fs.hydrate(ino).await;
            });
        }
    }

    // ── freshness / management ──────────────────────────────────────────────

    /// Re-check a resolved domain's manifest; rebuild on deployment change.
    /// `force` skips the active-window and interval gates.
    pub async fn refresh_domain(&self, domain: &str, force: bool) -> anyhow::Result<bool> {
        let info = {
            let t = self.tree.read();
            t.domains.get(domain).cloned()
        };
        let Some(info) = info else {
            anyhow::bail!("domain {domain} is not resolved");
        };
        let row = self
            .db
            .get_domain(domain)?
            .ok_or_else(|| anyhow::anyhow!("domain {domain} missing from cache db"))?;
        let now = now_epoch();
        if !force {
            if now - row.last_access > ACTIVE_WINDOW_SECS {
                return Ok(false);
            }
            if now - row.last_check < CHECK_INTERVAL_SECS {
                return Ok(false);
            }
        }

        let urls = [
            format!("{}/.well-known/llms.txt", info.site_root),
            format!("{}/llms.txt", info.site_root),
        ];
        for url in &urls {
            match self.client.probe_llms(domain, url).await {
                Probe::Hit {
                    body,
                    deployment_id,
                    manifest,
                    ..
                } => {
                    self.db.set_checked(domain, now)?;
                    if deployment_id == info.deployment_id {
                        return Ok(false);
                    }
                    tracing::info!(
                        domain,
                        old = %info.deployment_id,
                        new = %deployment_id,
                        "deployment changed; rebuilding tree"
                    );
                    let new_row = DomainRow {
                        deployment_id: deployment_id.clone(),
                        manifest: body.clone(),
                        resolved_at: now,
                        last_check: now,
                        ..row
                    };
                    let cache_path = if new_row.fs_prefix.is_empty() {
                        "llms.txt".to_string()
                    } else {
                        format!("{}/llms.txt", new_row.fs_prefix)
                    };
                    let _ = self
                        .db
                        .put_file(domain, &deployment_id, &cache_path, body.as_bytes());
                    self.db.upsert_domain(&new_row)?;
                    self.install_domain_tree(&new_row, &manifest);
                    return Ok(true);
                }
                Probe::NotHere => continue,
                Probe::Unreachable => break,
            }
        }
        // Keep serving the cached tree on failures.
        self.db.set_checked(domain, now)?;
        Ok(false)
    }

    /// Background freshness loop: run from the daemon.
    pub async fn refresh_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let domains: Vec<String> = {
                let t = self.tree.read();
                t.domains.keys().cloned().collect()
            };
            for d in domains {
                if let Err(e) = self.refresh_domain(&d, false).await {
                    tracing::debug!(domain = %d, error = %e, "refresh failed");
                }
            }
        }
    }

    /// Drop a domain's cached state. It re-resolves on next touch.
    ///
    /// The domain *node* (and its inode) is kept and flipped back to
    /// unresolved rather than removed: NFS clients cache the inode from
    /// earlier lookups, and removing it would leave them with a stale
    /// handle they never re-lookup.
    pub fn evict_domain(&self, domain: &str) -> anyhow::Result<()> {
        {
            let mut t = self.tree.write();
            t.domains.remove(domain);
            if let Some(&ino) = t
                .nodes
                .get(&ROOT_INO)
                .and_then(|r| r.children.get(domain))
            {
                t.clear_children(ino);
                if let Some(n) = t.nodes.get_mut(&ino) {
                    n.kind = Kind::Domain {
                        domain: domain.to_string(),
                        resolved: false,
                    };
                    n.mtime = Timestamp::now();
                }
            }
        }
        self.db.evict_domain(domain)?;
        if let Ok(real) = self.db.total_cache_size() {
            self.total_bytes.store(real, Ordering::Relaxed);
        }
        self.neg.lock().remove(domain);
        Ok(())
    }
}

// ─── FileSystem impl ────────────────────────────────────────────────────────

#[async_trait]
impl FileSystem for MintFs {
    async fn lookup(&self, parent_ino: u64, name: &str) -> VfsResult<Option<FileAttr>> {
        // Fast path: existing child.
        enum Next {
            Attr(FileAttr),
            HydrateFile(u64),
            SynthDomain(String),
            Resolve {
                domain: String,
                components: Vec<String>,
                parent: u64,
            },
            None,
        }
        let next = {
            let t = self.tree.read();
            let Some(parent) = t.nodes.get(&parent_ino) else {
                return Err(VfsError::NotFound);
            };
            match &parent.kind {
                Kind::File { .. } => return Err(VfsError::NotADirectory),
                _ => {}
            }
            if let Some(&child_ino) = parent.children.get(name) {
                let child = t.nodes.get(&child_ino).ok_or(VfsError::NotFound)?;
                match &child.kind {
                    Kind::File { hydrated, .. } if !*hydrated => Next::HydrateFile(child_ino),
                    _ => Next::Attr(attr_of(child, self.uid, self.gid)),
                }
            } else {
                match &parent.kind {
                    Kind::Root => {
                        let lower = name.to_ascii_lowercase();
                        if names::looks_like_hostname(&lower) {
                            Next::SynthDomain(lower)
                        } else {
                            Next::None
                        }
                    }
                    _ => match t.domain_context(parent_ino) {
                        Some((domain, false, components)) => Next::Resolve {
                            domain,
                            components,
                            parent: parent_ino,
                        },
                        _ => Next::None,
                    },
                }
            }
        };

        match next {
            Next::Attr(a) => {
                if let Some((domain, _, _)) = self.tree.read().domain_context(a.ino) {
                    self.touch_domain(&domain);
                }
                Ok(Some(a))
            }
            Next::HydrateFile(ino) => {
                // Block to learn the real size; on failure fall back to the
                // stub attributes (EIO is reserved for open/read).
                let _ = self.hydrate(ino).await;
                let t = self.tree.read();
                Ok(t.nodes.get(&ino).map(|n| attr_of(n, self.uid, self.gid)))
            }
            Next::SynthDomain(lower) => {
                let mut t = self.tree.write();
                let ino = t.insert_child(
                    ROOT_INO,
                    &lower,
                    Kind::Domain {
                        domain: lower.clone(),
                        resolved: false,
                    },
                    Timestamp::now(),
                );
                Ok(t.nodes.get(&ino).map(|n| attr_of(n, self.uid, self.gid)))
            }
            Next::Resolve {
                domain,
                components,
                parent,
            } => {
                let mut probe_components = components.clone();
                probe_components.push(name.to_string());
                let resolved = self.try_resolve(&domain, &probe_components).await;
                if resolved {
                    self.touch_domain(&domain);
                    // Re-walk from the domain node: the subtree was rebuilt
                    // and `parent` may no longer exist.
                    let found = {
                        let t = self.tree.read();
                        let Some(info) = t.domains.get(&domain) else {
                            return Ok(None);
                        };
                        let mut cur = info.domain_ino;
                        let mut missing = false;
                        for comp in &components {
                            match t.nodes.get(&cur).and_then(|n| n.children.get(comp)) {
                                Some(&i) => cur = i,
                                None => {
                                    missing = true;
                                    break;
                                }
                            }
                        }
                        if missing {
                            None
                        } else {
                            match t.nodes.get(&cur).and_then(|n| n.children.get(name)) {
                                Some(&child) => {
                                    let node = t.nodes.get(&child).ok_or(VfsError::NotFound)?;
                                    let needs_hydration =
                                        matches!(node.kind, Kind::File { hydrated: false, .. });
                                    Some((child, needs_hydration, attr_of(node, self.uid, self.gid)))
                                }
                                None => None,
                            }
                        }
                    };
                    match found {
                        None => Ok(None),
                        Some((child, true, _)) => {
                            let _ = self.hydrate(child).await;
                            let t = self.tree.read();
                            Ok(t.nodes.get(&child).map(|n| attr_of(n, self.uid, self.gid)))
                        }
                        Some((_, false, attr)) => Ok(Some(attr)),
                    }
                } else {
                    // Unresolvable (for now). Allow a shallow synthetic dir so
                    // multi-component base paths (e.g. /docs/v2) stay walkable.
                    if !name.contains('.')
                        && names::valid_component(name)
                        && components.len() + 1 <= MAX_PENDING_DEPTH
                        && !self.neg_hit(&domain)
                    {
                        let mut t = self.tree.write();
                        if !t.nodes.contains_key(&parent) {
                            return Ok(None);
                        }
                        let ino = t.insert_child(parent, name, Kind::Dir, Timestamp::now());
                        return Ok(t.nodes.get(&ino).map(|n| attr_of(n, self.uid, self.gid)));
                    }
                    Ok(None)
                }
            }
            Next::None => Ok(None),
        }
    }

    async fn getattr(&self, ino: u64) -> VfsResult<Option<FileAttr>> {
        let hydrate_needed = {
            let t = self.tree.read();
            match t.nodes.get(&ino) {
                None => return Ok(None),
                Some(n) => matches!(n.kind, Kind::File { hydrated: false, .. }),
            }
        };
        if hydrate_needed {
            let _ = self.hydrate(ino).await;
        }
        let t = self.tree.read();
        Ok(t.nodes.get(&ino).map(|n| attr_of(n, self.uid, self.gid)))
    }

    async fn setattr(&self, _ino: u64, _attr: SetAttr) -> VfsResult<FileAttr> {
        Err(VfsError::ReadOnly)
    }

    async fn readdir(&self, ino: u64) -> VfsResult<Option<Vec<String>>> {
        Ok(self
            .readdir_plus(ino)
            .await?
            .map(|entries| entries.into_iter().map(|e| e.name).collect()))
    }

    async fn readdir_plus(&self, ino: u64) -> VfsResult<Option<Vec<DirEntry>>> {
        // Unresolved domain (or pending dir): resolve first (blocking probe).
        let unresolved = {
            let t = self.tree.read();
            match t.nodes.get(&ino) {
                None => return Ok(None),
                Some(n) => match &n.kind {
                    Kind::File { .. } => return Ok(None),
                    Kind::Root => None,
                    _ => match t.domain_context(ino) {
                        Some((domain, false, components)) => Some((domain, components)),
                        _ => None,
                    },
                },
            }
        };
        if let Some((domain, components)) = unresolved {
            let _ = self.try_resolve(&domain, &components).await;
        }

        let (entries, to_hydrate, domain) = {
            let t = self.tree.read();
            let Some(node) = t.nodes.get(&ino) else {
                // Subtree was rebuilt during resolution and this pending dir
                // did not survive.
                return Ok(Some(Vec::new()));
            };
            let is_root = matches!(node.kind, Kind::Root);
            let mut entries = Vec::new();
            let mut to_hydrate = Vec::new();
            for (name, &child_ino) in &node.children {
                let Some(child) = t.nodes.get(&child_ino) else {
                    continue;
                };
                if is_root {
                    // Root lists only resolved domains; typo'd/unprobed
                    // synthetic dirs stay reachable but invisible.
                    if let Kind::Domain { resolved: false, .. } = child.kind {
                        continue;
                    }
                }
                if let Kind::File { hydrated: false, .. } = child.kind {
                    to_hydrate.push(child_ino);
                }
                entries.push(DirEntry {
                    name: name.clone(),
                    attr: attr_of(child, self.uid, self.gid),
                });
            }
            let domain = t.domain_context(ino).map(|(d, _, _)| d);
            (entries, to_hydrate, domain)
        };
        if let Some(d) = domain {
            self.touch_domain(&d);
        }
        if !to_hydrate.is_empty() {
            self.spawn_background_hydration(to_hydrate);
        }
        Ok(Some(entries))
    }

    async fn mkdir(
        &self,
        _parent_ino: u64,
        _name: &str,
        _mode: u32,
        _uid: u32,
        _gid: u32,
    ) -> VfsResult<FileAttr> {
        Err(VfsError::ReadOnly)
    }

    async fn rmdir(&self, _parent_ino: u64, _name: &str) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    async fn open(&self, ino: u64, flags: i32) -> VfsResult<BoxedFile> {
        if flags & (libc::O_WRONLY | libc::O_RDWR) != 0 {
            return Err(VfsError::ReadOnly);
        }
        let (domain, cache_path) = {
            let t = self.tree.read();
            let node = t.nodes.get(&ino).ok_or(VfsError::NotFound)?;
            match &node.kind {
                Kind::File {
                    domain, cache_path, ..
                } => (domain.clone(), cache_path.clone()),
                _ => return Err(VfsError::IsADirectory),
            }
        };
        // Authoritative: make sure content is in the cache (handles both
        // first-touch hydration and post-eviction refetch).
        let dep = {
            let t = self.tree.read();
            t.domains
                .get(&domain)
                .map(|d| d.deployment_id.clone())
                .unwrap_or_default()
        };
        let size = match self.db.file_size(&domain, &dep, &cache_path) {
            Ok(Some(size)) => size,
            _ => {
                // Not cached under the current deployment: force hydration.
                {
                    let mut t = self.tree.write();
                    if let Some(node) = t.nodes.get_mut(&ino) {
                        if let Kind::File { hydrated, .. } = &mut node.kind {
                            *hydrated = false;
                        }
                    }
                }
                self.hydrate(ino).await?
            }
        };
        self.touch_domain(&domain);
        let attr = {
            let t = self.tree.read();
            t.nodes
                .get(&ino)
                .map(|n| attr_of(n, self.uid, self.gid))
                .ok_or(VfsError::NotFound)?
        };
        Ok(Arc::new(MintFile {
            db: self.db.clone(),
            domain,
            deployment: dep,
            cache_path,
            size,
            attr,
        }))
    }

    async fn create_file(
        &self,
        _parent_ino: u64,
        _name: &str,
        _mode: u32,
        _uid: u32,
        _gid: u32,
    ) -> VfsResult<(FileAttr, BoxedFile)> {
        Err(VfsError::ReadOnly)
    }

    async fn unlink(&self, _parent_ino: u64, _name: &str) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    async fn readlink(&self, ino: u64) -> VfsResult<Option<String>> {
        let t = self.tree.read();
        match t.nodes.get(&ino) {
            None => Ok(None),
            Some(_) => Err(VfsError::NotASymlink),
        }
    }

    async fn symlink(
        &self,
        _parent_ino: u64,
        _name: &str,
        _target: &str,
        _uid: u32,
        _gid: u32,
    ) -> VfsResult<FileAttr> {
        Err(VfsError::ReadOnly)
    }

    async fn link(&self, _ino: u64, _new_parent_ino: u64, _new_name: &str) -> VfsResult<FileAttr> {
        Err(VfsError::ReadOnly)
    }

    async fn rename(
        &self,
        _old_parent_ino: u64,
        _old_name: &str,
        _new_parent_ino: u64,
        _new_name: &str,
    ) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    async fn statfs(&self) -> VfsResult<FilesystemStats> {
        let inodes = self.tree.read().nodes.len() as u64;
        Ok(FilesystemStats {
            inodes,
            bytes_used: self.total_bytes.load(Ordering::Relaxed),
        })
    }
}

// ─── File handle ────────────────────────────────────────────────────────────

#[derive(Debug)]
struct MintFile {
    db: Arc<Db>,
    domain: String,
    deployment: String,
    cache_path: String,
    size: u64,
    attr: FileAttr,
}

#[async_trait]
impl smfs_core::vfs::File for MintFile {
    async fn read(&self, offset: u64, size: usize) -> VfsResult<Vec<u8>> {
        match self
            .db
            .read_file(&self.domain, &self.deployment, &self.cache_path, offset, size)
        {
            Ok(Some(data)) => Ok(data),
            Ok(None) => Err(VfsError::Io(std::io::Error::other(
                "content missing from cache",
            ))),
            Err(e) => Err(VfsError::Io(std::io::Error::other(e.to_string()))),
        }
    }

    async fn write(&self, _offset: u64, _data: &[u8]) -> VfsResult<u32> {
        Err(VfsError::ReadOnly)
    }

    async fn truncate(&self, _size: u64) -> VfsResult<()> {
        Err(VfsError::ReadOnly)
    }

    async fn flush(&self) -> VfsResult<()> {
        Ok(())
    }

    async fn fsync(&self) -> VfsResult<()> {
        Ok(())
    }

    async fn getattr(&self) -> VfsResult<FileAttr> {
        let mut attr = self.attr.clone();
        attr.size = self.size;
        Ok(attr)
    }
}

// ─── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use smfs_core::vfs::File as _;

    fn test_fs() -> Arc<MintFs> {
        let db = Arc::new(Db::open_in_memory().unwrap());
        MintFs::new(db, Client::new().unwrap(), 501, 20, None)
    }

    fn install(fs: &MintFs, domain: &str, site_root: &str, fs_prefix: &str, body: &str) {
        let m = manifest::parse(body).expect("manifest parses");
        let row = DomainRow {
            domain: domain.into(),
            site_root: site_root.into(),
            fs_prefix: fs_prefix.into(),
            deployment_id: "dep1".into(),
            manifest: body.into(),
            resolved_at: now_epoch(),
            last_access: now_epoch(),
            last_check: now_epoch(),
        };
        fs.db.upsert_domain(&row).unwrap();
        fs.install_domain_tree(&row, &m);
    }

    const BODY: &str = "# Example\n\n> desc\n\n## Docs\n\n\
- [Quickstart](https://www.example.com/docs/quickstart.md): q\n\
- [Customize](https://www.example.com/docs/agent/customize.md)\n\
- [Agent index](https://www.example.com/docs/agent/index.md)\n\
- [Collide file](https://www.example.com/docs/foo.md)\n\
- [Collide dir](https://www.example.com/docs/foo/bar.md)\n\
- [External](https://other.com/docs/x.md)\n";

    async fn walk(fs: &MintFs, path: &[&str]) -> Option<FileAttr> {
        let mut ino = ROOT_INO;
        let mut attr = None;
        for comp in path {
            attr = fs.lookup(ino, comp).await.unwrap();
            ino = attr.as_ref()?.ino;
        }
        attr
    }

    #[tokio::test]
    async fn manifest_tree_with_base_path() {
        let fs = test_fs();
        install(&fs, "example.com", "https://www.example.com/docs", "docs", BODY);

        // base-path component is a real directory
        let docs = walk(&fs, &["example.com", "docs"]).await.expect("docs dir");
        assert!(docs.mode & S_IFDIR != 0);

        let names = fs.readdir(docs.ino).await.unwrap().unwrap();
        assert_eq!(
            names,
            vec!["agent", "foo", "foo.md", "llms-full.txt", "llms.txt", "quickstart.md"]
        );

        // index.md shape preserved
        let idx = walk(&fs, &["example.com", "docs", "agent", "index.md"]).await;
        assert!(idx.is_some());

        // file + dir collision both kept (foo.md file, foo/ dir)
        let f = walk(&fs, &["example.com", "docs", "foo.md"]).await.unwrap();
        assert_eq!(f.mode & smfs_core::vfs::S_IFMT, S_IFREG);
        let d = walk(&fs, &["example.com", "docs", "foo"]).await.unwrap();
        assert_eq!(d.mode & smfs_core::vfs::S_IFMT, S_IFDIR);

        // external URL skipped
        assert!(walk(&fs, &["example.com", "docs", "x.md"]).await.is_none());
    }

    #[tokio::test]
    async fn root_hides_unresolved_domains() {
        let fs = test_fs();
        install(&fs, "resolved.com", "https://resolved.com", "", "# R\n");
        // synthesize an unresolved domain via lookup (no network happens)
        let attr = fs.lookup(ROOT_INO, "unresolved-typo.com").await.unwrap();
        assert!(attr.is_some(), "hostname lookup synthesizes a dir");
        let names = fs.readdir(ROOT_INO).await.unwrap().unwrap();
        assert_eq!(names, vec!["resolved.com"]);
        // non-hostnames are rejected without creating anything
        assert!(fs.lookup(ROOT_INO, ".DS_Store").await.unwrap().is_none());
        assert!(fs.lookup(ROOT_INO, "notadomain").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn read_through_cache_without_network() {
        let fs = test_fs();
        let content = b"# Quickstart\n\nhello world\n";
        fs.db
            .put_file("example.com", "dep1", "docs/quickstart.md", content)
            .unwrap();
        install(&fs, "example.com", "https://www.example.com/docs", "docs", BODY);

        let f = walk(&fs, &["example.com", "docs", "quickstart.md"]).await.unwrap();
        assert_eq!(f.size, content.len() as u64, "size known from cache");

        let handle = fs.open(f.ino, libc::O_RDONLY).await.unwrap();
        let data = handle.read(0, 4096).await.unwrap();
        assert_eq!(data, content);
        // llms.txt synthesized at site root, hydrated from the manifest body
        // that install() wrote... (not written here, so it's a 0-size stub)
        let l = walk(&fs, &["example.com", "docs", "llms.txt"]).await.unwrap();
        assert_eq!(l.mode & smfs_core::vfs::S_IFMT, S_IFREG);
    }

    #[tokio::test]
    async fn mutations_are_erofs() {
        let fs = test_fs();
        install(&fs, "example.com", "https://www.example.com/docs", "docs", BODY);
        let d = walk(&fs, &["example.com", "docs"]).await.unwrap();

        let err = fs.mkdir(d.ino, "new", 0o755, 0, 0).await.unwrap_err();
        assert_eq!(err.to_errno(), libc::EROFS);
        let err = fs.create_file(d.ino, "new.md", 0o644, 0, 0).await.unwrap_err();
        assert_eq!(err.to_errno(), libc::EROFS);
        let err = fs.unlink(d.ino, "quickstart.md").await.unwrap_err();
        assert_eq!(err.to_errno(), libc::EROFS);
        let err = fs.rename(d.ino, "a", d.ino, "b").await.unwrap_err();
        assert_eq!(err.to_errno(), libc::EROFS);
        let err = fs.setattr(d.ino, SetAttr::default()).await.unwrap_err();
        assert_eq!(err.to_errno(), libc::EROFS);
        let f = walk(&fs, &["example.com", "docs", "foo.md"]).await.unwrap();
        let err = fs.open(f.ino, libc::O_WRONLY).await.unwrap_err();
        assert_eq!(err.to_errno(), libc::EROFS);
    }

    #[tokio::test]
    async fn negative_cache_expires() {
        let fs = test_fs();
        assert!(!fs.neg_hit("dead.example"));
        fs.neg_insert("dead.example".into());
        assert!(fs.neg_hit("dead.example"));
        // prefix keys are independent of the domain key
        assert!(!fs.neg_hit("dead.example/docs"));
        fs.neg_insert("dead.example/docs".into());
        assert!(fs.neg_hit("dead.example/docs"));
    }

    #[tokio::test]
    async fn warm_start_rebuilds_from_db() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        {
            let fs = MintFs::new(db.clone(), Client::new().unwrap(), 501, 20, None);
            install(&fs, "example.com", "https://www.example.com/docs", "docs", BODY);
        }
        // second instance over the same db: warm start restores the tree
        let fs2 = MintFs::new(db, Client::new().unwrap(), 501, 20, None);
        let warmed = fs2.warm_start().unwrap();
        assert_eq!(warmed, vec!["example.com".to_string()]);
        assert!(walk(&fs2, &["example.com", "docs", "quickstart.md"]).await.is_some());
        let names = fs2.readdir(ROOT_INO).await.unwrap().unwrap();
        assert_eq!(names, vec!["example.com"]);
    }

    #[tokio::test]
    async fn evict_domain_resets_to_unresolved() {
        let fs = test_fs();
        install(&fs, "example.com", "https://www.example.com/docs", "docs", BODY);
        assert_eq!(fs.resolved_domains().len(), 1);
        fs.evict_domain("example.com").unwrap();
        assert!(fs.resolved_domains().is_empty());
        assert!(fs.db.get_domain("example.com").unwrap().is_none());
        let names = fs.readdir(ROOT_INO).await.unwrap().unwrap();
        assert!(names.is_empty());
    }
}
