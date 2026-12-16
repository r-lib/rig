//! Blocked package versions of a private Package Manager instance, from its
//! API, `<ppm>/__api__/repos/<repo>/packages/<package>/history`.
//!
//! A PPM instance blocks package versions with blocklist rules, e.g. by
//! name, license, known vulnerability or age. It still lists a blocked
//! version in `PACKAGES`, but it refuses to serve its file, with HTTP 403.
//! Only a CRAN repository that serves its own extended metadata says which
//! versions it blocks, see [`crate::repos::policy`]. For all the other
//! repositories of a PPM instance rig asks the API.
//!
//! The rules themselves are not public, and they depend on data that rig
//! does not have, so rig asks about each package. The first page of the
//! history of a package, with one snapshot date, lists all its versions,
//! each with `blocked` and the `blocking_rule`, `id` and `description`.
//!
//! Every repository of a private PPM instance has a [`BlockSource`], unless
//! it serves its own extended metadata. The public P3M instance has no
//! blocklist rules, so CRAN and Bioconductor mirrors and the default feeds
//! have none, see [`crate::repos::protocol::repos_for`].
//!
//! Asking about every package the solver looks at would be a request per
//! package, one at a time. So the solver first uses what is cached, then
//! rig asks about the picked packages in parallel, and solves again if one
//! of them is blocked, see [`crate::proj::sc_proj_solve_deps`]. The answers
//! are cached in the metadata database for a day. The loader of the solver
//! adds them to the [`VersionPolicy`] of the blocked versions, so the solver
//! does not pick them and `rig audit` reports them, see
//! [`crate::repos::cranlike_metadata::DbSourcePackageLoader`]. The blocks of
//! a source only apply to the versions of its own repositories.
//!
//! `RIG_PPM_BLOCKS=false` or the `ppm-blocks` config key set to `false` turn
//! this off.

use std::collections::HashSet;
use std::error::Error;

use futures::StreamExt;
use log::debug;
use rusqlite::{params, Connection};
use serde::Deserialize;

use crate::output::OUTPUT;
use crate::ppm::api::{self, ApiError};
use crate::repos::policy::VersionPolicy;

/// The PPM repository to ask about the blocked versions of a repository.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlockSource {
    /// The root of the PPM instance, without a trailing `/`.
    pub base: String,
    /// The name of the repository.
    pub repo: String,
    /// The Bioconductor release, for a Bioconductor repository.
    pub bioc_version: Option<String>,
}

/// The `blocked` kind of the policy of a version that a blocklist rule
/// blocks. The API does not say what kind of rule it is.
pub const BLOCKLIST_KIND: &str = "blocklist";

impl BlockSource {
    pub fn new(base: &str, repo: &str, bioc_version: Option<&str>) -> BlockSource {
        BlockSource {
            base: base.trim_end_matches('/').to_string(),
            repo: repo.to_string(),
            bioc_version: bioc_version.map(|v| v.to_string()),
        }
    }

    /// The database key of the source.
    pub fn key(&self) -> String {
        match &self.bioc_version {
            None => format!("{}/__api__/repos/{}/blocks", self.base, self.repo),
            Some(v) => format!(
                "{}/__api__/repos/{}/blocks?bioc_version={}",
                self.base, self.repo, v
            ),
        }
    }

    /// Ask PPM about the versions of `package`: the blocked ones, with
    /// their policy.
    async fn fetch(&self, package: &str) -> Result<Vec<(String, VersionPolicy)>, Box<dyn Error>> {
        let mut q: api::Query = vec![("_limit".to_string(), "1".to_string())];
        if let Some(v) = &self.bioc_version {
            q.push(("bioc_version".to_string(), v.clone()));
        }
        let segments = ["repos", &self.repo, "packages", package, "history"];
        match api::get_at::<History>(&self.base, &segments, &q).await {
            Ok(h) => Ok(h.blocked()),
            Err(e) if no_blocks(e.as_ref()) => {
                debug!("No blocks of {} from {}: {}", package, self.key(), e);
                Ok(vec![])
            }
            Err(e) => Err(e),
        }
    }
}

/// Whether an error means that the repository has no such package, or no
/// history for it.
fn no_blocks(e: &(dyn Error + 'static)) -> bool {
    matches!(e.downcast_ref::<ApiError>(), Some(ae) if ae.status == 400 || ae.status == 404)
}

/// The history of a package, the part that rig needs.
#[derive(Debug, Deserialize)]
struct History {
    #[serde(default)]
    snapshots: Vec<Snapshot>,
}

#[derive(Debug, Deserialize)]
struct Snapshot {
    #[serde(default)]
    latest_version: Option<HistoryVersion>,
    #[serde(default)]
    other_versions: Vec<HistoryVersion>,
}

#[derive(Debug, Deserialize)]
struct HistoryVersion {
    version: String,
    #[serde(default)]
    blocked: bool,
    #[serde(default)]
    blocking_rule: Option<BlockingRule>,
}

#[derive(Debug, Deserialize)]
struct BlockingRule {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    description: Option<String>,
}

impl History {
    /// The blocked versions, from the newest snapshot date, which lists
    /// every version.
    fn blocked(&self) -> Vec<(String, VersionPolicy)> {
        let Some(snap) = self.snapshots.first() else {
            return vec![];
        };
        let mut out: Vec<(String, VersionPolicy)> = vec![];
        for v in snap.latest_version.iter().chain(snap.other_versions.iter()) {
            if !v.blocked || out.iter().any(|(ver, _)| ver == &v.version) {
                continue;
            }
            let rule = v.blocking_rule.as_ref();
            let policy = VersionPolicy {
                blocked: Some(BLOCKLIST_KIND.to_string()),
                blocked_rule: rule.and_then(|r| r.id).map(|id| id.to_string()),
                blocked_reason: rule
                    .and_then(|r| r.description.clone())
                    .filter(|d| !d.trim().is_empty()),
                ..VersionPolicy::default()
            };
            out.push((v.version.clone(), policy));
        }
        out
    }
}

/// `policy` with the block `block` added. A version that the repository's
/// own metadata blocks keeps that reason.
pub fn with_block(
    policy: Option<VersionPolicy>,
    block: Option<&VersionPolicy>,
) -> Option<VersionPolicy> {
    let Some(block) = block else {
        return policy;
    };
    let mut policy = policy.unwrap_or_default();
    if policy.blocked.is_none() {
        policy.blocked = block.blocked.clone();
        policy.blocked_rule = block.blocked_rule.clone();
        policy.blocked_reason = block.blocked_reason.clone();
    }
    Some(policy)
}

/// Whether rig looks up blocked versions: `RIG_PPM_BLOCKS`, or the
/// `ppm-blocks` key of the rig config, `true` by default.
pub fn enabled() -> Result<bool, Box<dyn Error>> {
    match crate::config::get_setting("RIG_PPM_BLOCKS", "ppm-blocks")? {
        None => Ok(true),
        Some(v) => match v.trim().to_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Ok(true),
            "false" | "no" | "off" | "0" => Ok(false),
            _ => bail!(
                "Invalid `ppm-blocks` setting in RIG_PPM_BLOCKS or the rig config: '{}', \
                 expected `true` or `false`",
                v
            ),
        },
    }
}

/// How long the blocks of a package are fresh, in seconds.
const BLOCKS_TTL_SECS: i64 = 24 * 60 * 60;

/// How many packages rig asks about at the same time.
const CONCURRENCY: usize = 8;

lazy_static::lazy_static! {
    /// The sources that failed to update in this process. They are not
    /// tried again, and they are only reported once.
    static ref FAILED_SOURCES: std::sync::Mutex<HashSet<String>> =
        std::sync::Mutex::new(HashSet::new());
    /// Held while updating, so that parallel solves, e.g. for several
    /// platforms, do not ask about the same packages at the same time.
    static ref UPDATING: std::sync::Mutex<()> = std::sync::Mutex::new(());
}

/// Create the tables of the blocks, if needed.
pub(crate) fn ensure_schema(conn: &Connection) -> Result<(), Box<dyn Error>> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS block_checks (
            source TEXT NOT NULL,
            package TEXT NOT NULL,
            checked INTEGER NOT NULL,
            PRIMARY KEY (source, package)
        );
        CREATE TABLE IF NOT EXISTS blocks (
            source TEXT NOT NULL,
            package TEXT NOT NULL,
            version TEXT NOT NULL,
            policy TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_blocks_lookup ON blocks (package, source);",
    )?;
    Ok(())
}

fn now_secs() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// Whether the blocks of `package` in `key` were updated in the last day.
fn is_fresh(conn: &Connection, key: &str, package: &str, now: i64) -> bool {
    let checked: Option<i64> = conn
        .query_row(
            "SELECT checked FROM block_checks WHERE source = ?1 AND package = ?2",
            params![key, package],
            |row| row.get(0),
        )
        .ok();
    checked.is_some_and(|c| now - c < BLOCKS_TTL_SECS && c <= now)
}

/// Replace the blocks of `package` in `key` with `blocked`.
fn store(
    conn: &mut Connection,
    key: &str,
    package: &str,
    blocked: &[(String, VersionPolicy)],
) -> Result<(), Box<dyn Error>> {
    let tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM blocks WHERE source = ?1 AND package = ?2",
        params![key, package],
    )?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO blocks (source, package, version, policy) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (version, policy) in blocked {
            stmt.execute(params![
                key,
                package,
                version,
                serde_json::to_string(policy)?
            ])?;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO block_checks (source, package, checked) VALUES (?1, ?2, ?3)",
        params![key, package, now_secs()],
    )?;
    tx.commit()?;
    Ok(())
}

/// Update the cached blocks of the packages `wanted`, each with its source,
/// that are older than a day, in parallel. Returns the number of packages
/// updated. This never fails: a source that cannot be updated keeps its old
/// data, with a warning, once per process.
pub(crate) fn ensure_blocks_fresh(
    conn: &mut Connection,
    wanted: &[(BlockSource, String)],
) -> usize {
    match ensure_blocks_fresh_(conn, wanted) {
        Ok(n) => n,
        Err(e) => {
            debug!("Cannot update the blocked versions: {}", e);
            0
        }
    }
}

fn ensure_blocks_fresh_(
    conn: &mut Connection,
    wanted: &[(BlockSource, String)],
) -> Result<usize, Box<dyn Error>> {
    let _updating = UPDATING.lock().unwrap_or_else(|e| e.into_inner());
    ensure_schema(conn)?;
    let now = now_secs();
    let mut todo: Vec<(&BlockSource, &str)> = vec![];
    let mut seen: HashSet<(String, &str)> = HashSet::new();
    for (src, package) in wanted {
        let key = src.key();
        if FAILED_SOURCES.lock().unwrap().contains(&key)
            || is_fresh(conn, &key, package, now)
            || !seen.insert((key, package.as_str()))
        {
            continue;
        }
        todo.push((src, package));
    }
    if todo.is_empty() {
        return Ok(0);
    }
    OUTPUT.status("Checking for blocked package versions");
    debug!("Checking {} packages for blocked versions", todo.len());
    let results: Vec<_> = crate::utils::block_on(async {
        futures::stream::iter(
            todo.iter()
                .map(|(src, package)| async move { (*src, *package, src.fetch(package).await) }),
        )
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await
    });
    let mut updated = 0;
    for (src, package, result) in results {
        let key = src.key();
        match result {
            Ok(blocked) => {
                store(conn, &key, package, &blocked)?;
                updated += 1;
            }
            Err(e) => {
                debug!(
                    "Cannot check {} for blocked versions at {}: {}",
                    package, key, e
                );
                if FAILED_SOURCES.lock().unwrap().insert(key) {
                    OUTPUT.warn(&format!(
                        "Cannot check for blocked package versions in repository {} at {}.",
                        src.repo, src.base
                    ));
                }
            }
        }
    }
    Ok(updated)
}

/// Update the cached blocks of `packages` in every repository of `repos`
/// that has a [`BlockSource`], if rig looks them up, see
/// [`ensure_blocks_fresh`]. This never fails.
pub(crate) fn prefetch(repos: &[crate::repos::feed::PkgRepo], packages: &[String]) {
    if !enabled().unwrap_or(false) {
        return;
    }
    let sources: Vec<BlockSource> = repos.iter().filter_map(|r| r.blocks()).collect();
    if sources.is_empty() || packages.is_empty() {
        return;
    }
    let wanted: Vec<(BlockSource, String)> = sources
        .iter()
        .flat_map(|src| packages.iter().map(move |p| (src.clone(), p.clone())))
        .collect();
    match crate::repos::cranlike_metadata::open_metadata_db() {
        Ok(mut conn) => {
            ensure_blocks_fresh(&mut conn, &wanted);
        }
        Err(e) => debug!("Cannot update the blocked versions: {}", e),
    }
}

/// The cached blocked versions of `package` in the source `key`, with their
/// policies.
pub(crate) fn cached_blocks(
    conn: &Connection,
    key: &str,
    package: &str,
) -> Result<Vec<(String, VersionPolicy)>, Box<dyn Error>> {
    let mut stmt = conn
        .prepare_cached("SELECT version, policy FROM blocks WHERE package = ?1 AND source = ?2")?;
    let rows = stmt.query_map(params![package, key], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = vec![];
    for row in rows {
        let (version, policy) = row?;
        if let Ok(policy) = serde_json::from_str::<VersionPolicy>(&policy) {
            out.push((version, policy));
        }
    }
    Ok(out)
}

/// The packages with cached blocked versions in the sources `keys`.
pub(crate) fn cached_packages(
    conn: &Connection,
    keys: &[String],
) -> Result<Vec<String>, Box<dyn Error>> {
    let mut stmt = conn.prepare_cached("SELECT DISTINCT source, package FROM blocks")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out: Vec<String> = vec![];
    for row in rows {
        let (source, package) = row?;
        if keys.contains(&source) && !out.contains(&package) {
            out.push(package);
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_history() {
        let h: History = serde_json::from_value(serde_json::json!({
            "name": "cli",
            "snapshots": [{
                "date": "2026-11-27",
                "latest_version": {"version": "3.6.6", "is_latest": true},
                "other_versions": [
                    {"version": "3.0.1", "blocked": false},
                    {"version": "3.0.0", "blocked": true,
                     "blocking_rule": {"id": 2, "description": "Block cli <=3.0.0"}},
                    {"version": "2.5.0", "blocked": true}
                ]
            }, {
                "date": "2026-01-01",
                "latest_version": {"version": "3.6.5", "blocked": true}
            }]
        }))
        .unwrap();
        let blocked = h.blocked();
        assert_eq!(blocked.len(), 2);
        assert_eq!(blocked[0].0, "3.0.0");
        assert_eq!(
            blocked[0].1.block_reason(),
            "blocklist rule 2: Block cli <=3.0.0"
        );
        assert!(blocked[0].1.is_blocked());
        assert_eq!(blocked[1].0, "2.5.0");
        assert_eq!(blocked[1].1.block_reason(), "blocklist rule");

        let empty: History =
            serde_json::from_value(serde_json::json!({"name": "x", "snapshots": []})).unwrap();
        assert!(empty.blocked().is_empty());
    }

    #[test]
    fn with_block_keeps_own_reason() {
        let block = VersionPolicy {
            blocked: Some(BLOCKLIST_KIND.to_string()),
            blocked_rule: Some("1".to_string()),
            ..VersionPolicy::default()
        };
        assert_eq!(with_block(None, None), None);
        assert_eq!(with_block(None, Some(&block)), Some(block.clone()));
        let own = VersionPolicy {
            blocked: Some("license".to_string()),
            ..VersionPolicy::default()
        };
        assert_eq!(with_block(Some(own.clone()), Some(&block)), Some(own));
        let vulnerable = VersionPolicy {
            vulnerabilities: vec![crate::repos::policy::Vulnerability {
                id: "RSEC-1".to_string(),
                score: None,
            }],
            ..VersionPolicy::default()
        };
        let both = with_block(Some(vulnerable), Some(&block)).unwrap();
        assert!(both.is_blocked() && both.is_vulnerable());
    }

    #[test]
    fn source_keys() {
        assert_eq!(
            BlockSource::new("https://ppm.x/", "cran", None).key(),
            "https://ppm.x/__api__/repos/cran/blocks"
        );
        assert_eq!(
            BlockSource::new("https://ppm.x", "bioc", Some("3.22")).key(),
            "https://ppm.x/__api__/repos/bioc/blocks?bioc_version=3.22"
        );
    }

    #[test]
    fn fetch_store_and_keep_stale_data() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("GET"))
                .and(path("/__api__/repos/cran/packages/qgraph/history"))
                .and(query_param("_limit", "1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "name": "qgraph",
                    "snapshots": [{
                        "latest_version": {"version": "1.10.1", "blocked": true,
                            "blocking_rule": {"id": 1, "description": "Test block qgraph"}},
                        "other_versions": [{"version": "1.9.8", "blocked": true,
                            "blocking_rule": {"id": 1, "description": "Test block qgraph"}}]
                    }]
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/__api__/repos/cran/packages/cli/history"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "name": "cli",
                    "snapshots": [{"latest_version": {"version": "3.6.6"}}]
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/__api__/repos/bioc/packages/limma/history"))
                .and(query_param("bioc_version", "3.22"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "name": "limma",
                    "snapshots": [{"latest_version": {"version": "3.66.0", "blocked": true}}]
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/__api__/repos/cran/packages/nope/history"))
                .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "code": 4, "error": "not found"
                })))
                .mount(&server)
                .await;
        });

        let dir = tempfile::tempdir().unwrap();
        let mut conn = Connection::open(dir.path().join("db.sqlite")).unwrap();
        let cran = BlockSource::new(&server.uri(), "cran", None);
        let bioc = BlockSource::new(&server.uri(), "bioc", Some("3.22"));
        let wanted = vec![
            (cran.clone(), "qgraph".to_string()),
            (cran.clone(), "cli".to_string()),
            (cran.clone(), "nope".to_string()),
            (bioc.clone(), "limma".to_string()),
            (cran.clone(), "qgraph".to_string()),
        ];
        assert_eq!(ensure_blocks_fresh(&mut conn, &wanted), 4);

        let qgraph = cached_blocks(&conn, &cran.key(), "qgraph").unwrap();
        let mut versions: Vec<&str> = qgraph.iter().map(|(v, _)| v.as_str()).collect();
        versions.sort();
        assert_eq!(versions, vec!["1.10.1", "1.9.8"]);
        assert_eq!(
            qgraph[0].1.block_reason(),
            "blocklist rule 1: Test block qgraph"
        );
        assert!(cached_blocks(&conn, &cran.key(), "cli").unwrap().is_empty());
        assert!(cached_blocks(&conn, &cran.key(), "nope")
            .unwrap()
            .is_empty());
        assert_eq!(cached_blocks(&conn, &bioc.key(), "limma").unwrap().len(), 1);
        // Only the source asked for counts.
        assert!(cached_blocks(&conn, &bioc.key(), "qgraph")
            .unwrap()
            .is_empty());
        assert_eq!(
            cached_packages(&conn, &[cran.key()]).unwrap(),
            vec!["qgraph".to_string()]
        );

        // Fresh data is not fetched again.
        let requests = rt.block_on(server.received_requests()).unwrap().len();
        assert_eq!(ensure_blocks_fresh(&mut conn, &wanted), 0);
        assert_eq!(
            rt.block_on(server.received_requests()).unwrap().len(),
            requests
        );

        // A failing update keeps the old data.
        conn.execute("UPDATE block_checks SET checked = 0", [])
            .unwrap();
        drop(server);
        let gone = BlockSource::new("http://127.0.0.1:9", "cran", None);
        conn.execute(
            "UPDATE blocks SET source = ?1 WHERE source = ?2",
            params![gone.key(), cran.key()],
        )
        .unwrap();
        let wanted = vec![(gone.clone(), "qgraph".to_string())];
        assert_eq!(ensure_blocks_fresh(&mut conn, &wanted), 0);
        assert_eq!(
            cached_blocks(&conn, &gone.key(), "qgraph").unwrap().len(),
            2
        );
    }
}
