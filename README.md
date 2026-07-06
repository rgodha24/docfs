# docfs

A read-only, lazily-populated filesystem that mounts **any docs site that
publishes [llms.txt / llms-full.txt](https://llmstxt.org) with raw-markdown
page URLs** — which includes every Mintlify-hosted site — by its public domain.
One mount, one daemon; a domain exists the moment someone paths into it and
it turns out to serve llms.txt. There is no enumeration of sites anywhere.

```console
$ docfs mount
docfs mounted at /tmp/docfs

$ ls /tmp/docfs/                      # empty (or previously-warmed domains)
$ cat /tmp/docfs/mintlify.com/docs/quickstart.md   # lazily resolves + fetches
# Quickstart
...
$ rg "agent" /tmp/docfs/mintlify.com/docs/
$ ls /tmp/docfs/docs.perplexity.ai/   # any Mintlify-hosted site works
```

## Install / build

```console
$ cargo build --release
$ ./target/release/docfs mount
```

Requires macOS (mounts via NFSv3-over-localhost using the system
`/sbin/mount_nfs` — no kernel extension, no macFUSE) or Linux (FUSE via
`fuser`; NFS backend also available). Developed and verified on macOS.

## Usage

| command | effect |
|---|---|
| `docfs mount [--path DIR] [--foreground] [--cache-cap-mb N]` | start the daemon and mount |
| `docfs unmount` | stop the daemon and release the mount |
| `docfs status` | mountpoint, pid, uptime, resolved domains, cache size |
| `docfs sync <domain>` | force a freshness check right now |
| `docfs evict <domain>` | drop all cached state for a domain |

### Default mountpoint

The default mountpoint is `/Volumes/docfs`. On modern macOS `/Volumes` is
root-owned, so when creating it fails with a permission error docfs
**automatically falls back to `/tmp/docfs`** (the fallback is noted in
`docfs mount` output and in `docfs status`). `--path` overrides everything.
If you want the `/Volumes` path: `sudo mkdir /Volumes/docfs && sudo chown
$(whoami) /Volumes/docfs` once, and docfs will use it thereafter.

## The resolution protocol

Every Mintlify-hosted site serves, at its site root (which may include a base
path such as `https://mintlify.com/docs`):

1. `<root>/.well-known/llms.txt` (also `<root>/llms.txt`) — the manifest:
   `# Title`, `> description`, then `- [Page Title](https://…/page.md): desc`
   lines. Each linked URL is the page's raw-markdown URL.
2. `<page-url>` itself (ends in `.md`) — raw markdown for any page.
3. `<root>/llms-full.txt` — all pages concatenated.
4. `<root>/sitemap.xml` — per-page lastmod timestamps (not used in v0, see
   limitations).

docfs turns this into a filesystem:

- `lookup(root, "mintlify.com")` — if the name looks like a hostname, an
  *unresolved* domain directory is synthesized instantly, **no network**.
  `ls /tmp/docfs` and typo'd lookups stay free.
- Any deeper walk (a lookup or `ls` inside the domain dir) probes candidate
  site roots **shortest-prefix-first**: `https://mintlify.com/.well-known/llms.txt`,
  then `https://mintlify.com/docs/.well-known/llms.txt`, etc. (each prefix
  also tries plain `llms.txt`). The first 200 whose body parses as llms.txt
  pins the site root; the manifest is fetched and the dentry tree built under
  it. Path components consumed by the base path become real directories.
- Redirects (http→https, apex→www) are followed; the redirect target is
  treated as the same site.
- URL→path mapping: the URL path relative to the site root becomes the
  filesystem path (`agent/customize.md` → `agent/` dir containing
  `customize.md`; `agent/index.md` stays `agent/index.md`). A page `foo.md`
  and a directory `foo/` coexist. Components are validated (no `..`, path
  separators, or control characters).
- `llms.txt` and `llms-full.txt` are synthesized as real readable files at
  each site root.
- Negative caching: prefixes that don't serve llms.txt, and domains that
  404 everywhere or fail DNS/connect, are cached as misses for ~5 minutes.
- Every request sends `User-Agent: docfs/<version>`.

### Blocking rules

- The site-boundary probe + manifest fetch, and file-content fetch on first
  open/read, **block** (bounded by a 10s HTTP timeout).
- `readdir`/`getattr` on already-resolved trees never touch the network.
- File sizes are unknown before first fetch and reported as **0** until
  hydration (documented choice, from the design brief's options). To keep
  that honest over NFS:
  - `lookup` and `getattr` of an individual not-yet-hydrated *file* hydrate
    it (blocking), so `cat some/page.md` always sees the true size;
  - `readdir` returns 0-size stubs instantly but kicks off *background*
    hydration (bounded concurrency), so a directory becomes fully readable
    seconds after the first `ls`/walk;
  - the NFS mount uses `acregmin=1,acregmax=5` so clients don't trust stale
    0 sizes for long.
  Consequence: a size-respecting tool (like `rg`, which skips empty files)
  run in the first seconds after a *cold* `ls` can miss files; it is exact on
  a warmed tree.
- Failed file fetches return EIO and are negative-cached for 30s. If a stale
  copy from a previous deployment exists, it is served instead.

### Freshness

Content is cached keyed by `(domain, deploymentId, path)`. For each domain
touched in the last 10 minutes, at most once every 60s the daemon re-fetches
`<root>/.well-known/llms.txt`; if the deployment id changed the manifest is
re-parsed and that site's tree rebuilt. Stale blobs are dropped lazily —
docfs keeps serving the old bytes until the per-file re-fetch replaces them.
Untouched domains cost zero network. `docfs sync <domain>` forces a check
immediately.

**Deployment id note (deviation):** the design brief suggested reading
`X-Served-Version` / `X-Version` / `ETag`. Live Mintlify responses (checked
2026-07-06 against mintlify.com, docs.perplexity.ai, resend.com) carry none
of these headers, so docfs uses them when present and otherwise falls back
to a hash of the llms.txt body — an equally valid whole-site generation
marker, since any deploy that changes the manifest changes the hash. (A
deploy that changes only page bodies but not the manifest is not detected;
`docfs evict <domain>` is the escape hatch.)

## What's cached where

- `~/.cache/docfs/docfs.db` (respects `$XDG_CACHE_HOME`) — SQLite:
  - `domains`: pinned site root, deployment id, raw manifest, access times;
  - `files` + `blobs`: page bodies in 4096-byte chunks keyed by
    `(domain, deployment, path)`.
- The dentry/inode tree lives in memory and is rebuilt from cached manifests
  on daemon start (warmed domains reappear in `ls` without network).
- LRU eviction by domain last-access when content exceeds the cap
  (default 2 GiB, `--cache-cap-mb`).
- `~/.cache/docfs/logs/daemon.log`, `daemon.sock`, `daemon.pid`,
  `daemon.json` — daemon control plane.

## Limitations (v0)

- **Read-only.** All mutations return `EROFS`.
- **Public sites only.** No auth. The seam for a per-domain cookie jar
  exists (`client::Client::apply_auth`); wiring the existing
  `mintlify_end_user_auth` cookie flow through it is planned.
- **Rendered-markdown view.** You see the pages the site publishes as
  markdown — not the raw repo files; no images, no `docs.json`, no snippet
  sources.
- Sites that serve an llms.txt at *both* the domain root and a base path
  (e.g. resend.com) pin at the shortest prefix, per the protocol; the tree
  is whatever that manifest lists.
- Page mtimes are resolution/fetch times; `sitemap.xml` lastmod values are
  not yet consumed.
- After a deployment-change rebuild or an evict, inode numbers below the
  domain directory change; an NFS client that cached the old inodes can see
  transient `ENOENT` for up to its attribute-cache lifetime (≤5s). The
  domain directory inode itself is always preserved.
- One mount per machine (single daemon, single control socket).

## Architecture & attribution

- The VFS trait layer and the FUSE/NFS mount adapters are **vendored from
  [smfs](https://github.com/supermemoryai/smfs) (`smfs-core`, MIT)** — see
  `crates/smfs-core/`. Upstream is not published on crates.io (verified:
  `cargo add smfs-core` finds nothing), which is why the subset is vendored
  rather than depended upon. Local modifications, each marked with a
  `docfs addition` comment: a `VfsError::ReadOnly` (→`EROFS`) variant, and
  NFS mount options (`timeo=100,retrans=3,acregmin=1,acregmax=5` instead of
  upstream's `timeo=10,retrans=2` + defaults) so the mount tolerates
  server-side hydration latency and doesn't trust stale 0 sizes.
- The lazy-materialization shape (block in lookup, negative caching,
  name-validation checklist) follows
  [ghfs](https://github.com/rgodha24/ghfs), a read-only FUSE/NFS mirror of
  GitHub repos.
- The daemonization pattern (re-exec self as a hidden `daemon-inner`
  subcommand, `setsid`, pidfile, unix-socket JSON IPC, logs under the cache
  dir) is copied from smfs's CLI.

MIT licensed; see `LICENSE` (includes the smfs attribution).
