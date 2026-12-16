//! Known vulnerabilities of package versions, from the Package Manager API,
//! `<ppm>/__api__/repos/<repo>/vulns`.
//!
//! PPM serves these in the OSV format, keyed by package name. For CRAN the
//! ids are `RSEC-*`, from the R Consortium's advisory database. A
//! Bioconductor repository needs the Bioconductor release, as the
//! `bioc_version` query parameter. A repository with Git or local sources
//! does not support vulnerabilities, and PPM answers with HTTP 400.
//!
//! Every PPM repository of a solve has a [`VulnSource`], its own PPM
//! repository. A plain CRAN mirror, P3M's CRAN feed and a Bioconductor
//! mirror use the public P3M instance's `cran` and `bioconductor`
//! repositories, see [`crate::repos::protocol::repos_for`].
//!
//! The vulnerabilities are cached in the metadata database, in their own
//! tables, because several repositories share the rows of a feed, and a
//! full refresh of a feed replaces its rows. [`ensure_vulns_fresh`] updates
//! them once a day, and the loader of the solver adds them to the
//! [`VersionPolicy`] of the affected versions, see
//! [`crate::repos::cranlike_metadata::DbSourcePackageLoader`]. The
//! vulnerabilities of a source only apply to the versions of its own
//! repositories: a package of the same name in another repository, e.g. a
//! Git repository, may be a different package. A
//! vulnerability never hides a version; rig warns about it, and `rig audit`
//! reports it.
//!
//! `RIG_VULNS=false` or the `vulns` config key set to `false` turn this
//! off.

use std::collections::{BTreeMap, HashSet};
use std::error::Error;

use log::debug;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::dcf::RPackageVersion;
use crate::output::OUTPUT;
use crate::ppm::api::{self, ApiError};
use crate::repos::policy::{VersionPolicy, Vulnerability};

/// One vulnerability of a package, in the OSV format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vuln {
    pub id: String,
    #[serde(default)]
    pub summary: String,
    /// The affected versions, as keys. PPM lists the versions it knows.
    #[serde(default)]
    pub versions: BTreeMap<String, Value>,
    #[serde(default)]
    pub ranges: Vec<VulnRange>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// An OSV range of affected versions: `introduced`, `fixed` and
/// `last_affected` events, in order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VulnRange {
    #[serde(default)]
    pub events: Vec<BTreeMap<String, String>>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// The vulnerabilities of a repository, by package name.
pub type Vulns = BTreeMap<String, Vec<Vuln>>;

impl Vuln {
    /// The versions that fix the vulnerability, from the OSV ranges.
    pub fn fixed(&self) -> Vec<String> {
        self.ranges
            .iter()
            .flat_map(|r| r.events.iter())
            .filter_map(|e| e.get("fixed").cloned())
            .collect()
    }

    /// Whether the vulnerability affects `version`: it is one of the listed
    /// versions, or it is in one of the ranges. The ranges cover the
    /// versions that PPM does not list, e.g. the ones of another
    /// repository.
    pub fn affects(&self, version: &RPackageVersion) -> bool {
        self.versions.contains_key(&version.to_string())
            || self.ranges.iter().any(|r| range_affects(r, version))
    }
}

/// Whether `version` is in the OSV range `range`. The events are in order,
/// each `introduced` starts an affected interval, and the next `fixed`
/// (exclusive) or `last_affected` (inclusive) ends it. An `introduced` of
/// `0` is the first version.
fn range_affects(range: &VulnRange, version: &RPackageVersion) -> bool {
    let parse = |v: &str| RPackageVersion::from_str(v).ok();
    let mut start: Option<Option<RPackageVersion>> = None;
    for event in &range.events {
        if let Some(intro) = event.get("introduced") {
            start = Some(if intro == "0" { None } else { parse(intro) });
            continue;
        }
        let Some(from) = start.take() else {
            continue;
        };
        let after_start = from.as_ref().is_none_or(|f| version >= f);
        if let Some(fixed) = event.get("fixed").and_then(|v| parse(v)) {
            if after_start && version < &fixed {
                return true;
            }
        } else if let Some(last) = event.get("last_affected").and_then(|v| parse(v)) {
            if after_start && version <= &last {
                return true;
            }
        }
    }
    // An interval that is never closed affects every later version.
    match start {
        Some(from) => from.as_ref().is_none_or(|f| version >= f),
        None => false,
    }
}

/// `policy` with the vulnerabilities of `vulns` that affect `version`
/// added, without duplicate ids. `None` if there are none at all.
pub fn with_vulns(
    policy: Option<VersionPolicy>,
    vulns: &[Vuln],
    version: &RPackageVersion,
) -> Option<VersionPolicy> {
    let affecting: Vec<&Vuln> = vulns.iter().filter(|v| v.affects(version)).collect();
    if affecting.is_empty() {
        return policy;
    }
    let mut policy = policy.unwrap_or_default();
    for v in affecting {
        if !policy.vulnerabilities.iter().any(|x| x.id == v.id) {
            policy.vulnerabilities.push(Vulnerability {
                id: v.id.clone(),
                score: None,
            });
        }
    }
    Some(policy)
}

/// The PPM repository to ask about the vulnerabilities of a repository.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VulnSource {
    /// The root of the PPM instance, without a trailing `/`.
    pub base: String,
    /// The name of the repository.
    pub repo: String,
    /// The Bioconductor release, for a Bioconductor repository.
    pub bioc_version: Option<String>,
}

impl VulnSource {
    pub fn new(base: &str, repo: &str, bioc_version: Option<&str>) -> VulnSource {
        VulnSource {
            base: base.trim_end_matches('/').to_string(),
            repo: repo.to_string(),
            bioc_version: bioc_version.map(|v| v.to_string()),
        }
    }

    /// The public P3M instance's CRAN repository, for the CRAN packages of
    /// repositories that are not on a PPM instance.
    pub fn public_cran() -> VulnSource {
        VulnSource::new(crate::repos::binaries::PUBLIC_PPM_URL, "cran", None)
    }

    /// The public P3M instance's Bioconductor repository, release
    /// `bioc_version`.
    pub fn public_bioc(bioc_version: &str) -> VulnSource {
        VulnSource::new(
            crate::repos::binaries::PUBLIC_PPM_URL,
            "bioconductor",
            Some(bioc_version),
        )
    }

    /// The database key of the source: the URL of the API endpoint.
    pub fn key(&self) -> String {
        match &self.bioc_version {
            None => format!("{}/__api__/repos/{}/vulns", self.base, self.repo),
            Some(v) => format!(
                "{}/__api__/repos/{}/vulns?bioc_version={}",
                self.base, self.repo, v
            ),
        }
    }

    /// Ask PPM. `None` if the repository does not support vulnerabilities.
    async fn fetch(&self) -> Result<Option<Vulns>, Box<dyn Error>> {
        let q: api::Query = match &self.bioc_version {
            Some(v) => vec![("bioc_version".to_string(), v.clone())],
            None => vec![],
        };
        match api::get_at::<Vulns>(&self.base, &["repos", &self.repo, "vulns"], &q).await {
            Ok(v) => Ok(Some(v)),
            Err(e) if no_vulns(e.as_ref()) => {
                debug!("No vulnerabilities from {}: {}", self.key(), e);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

/// Whether an error means that the repository has no vulnerability data:
/// 400 for sources that do not support it, 404 for e.g. a Bioconductor
/// repository without a Bioconductor version.
pub fn no_vulns(e: &(dyn Error + 'static)) -> bool {
    matches!(e.downcast_ref::<ApiError>(), Some(ae) if ae.status == 400 || ae.status == 404)
}

/// Whether rig looks up vulnerabilities: `RIG_VULNS`, or the `vulns` key
/// of the rig config, `true` by default.
pub fn enabled() -> Result<bool, Box<dyn Error>> {
    match crate::config::get_setting("RIG_VULNS", "vulns")? {
        None => Ok(true),
        Some(v) => match v.trim().to_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Ok(true),
            "false" | "no" | "off" | "0" => Ok(false),
            _ => bail!(
                "Invalid `vulns` setting in RIG_VULNS or the rig config: '{}', \
                 expected `true` or `false`",
                v
            ),
        },
    }
}

/// How long the vulnerabilities of a source are fresh, in seconds.
const VULNS_TTL_SECS: i64 = 24 * 60 * 60;

lazy_static::lazy_static! {
    /// The sources that failed to update in this process. They are not
    /// tried again, and they are only reported once.
    static ref FAILED_SOURCES: std::sync::Mutex<HashSet<String>> =
        std::sync::Mutex::new(HashSet::new());
}

/// Create the tables of the vulnerabilities, if needed.
pub(crate) fn ensure_schema(conn: &Connection) -> Result<(), Box<dyn Error>> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS vuln_sources (
            key TEXT PRIMARY KEY,
            checked INTEGER NOT NULL,
            supported INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS vulns (
            source TEXT NOT NULL,
            package TEXT NOT NULL,
            id TEXT NOT NULL,
            data TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_vulns_lookup ON vulns (package, source);",
    )?;
    Ok(())
}

fn now_secs() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// Whether the vulnerabilities of `key` were updated in the last day.
fn is_fresh(conn: &Connection, key: &str, now: i64) -> Result<bool, Box<dyn Error>> {
    let checked: Option<i64> = conn
        .query_row(
            "SELECT checked FROM vuln_sources WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .ok();
    Ok(checked.is_some_and(|c| now - c < VULNS_TTL_SECS && c <= now))
}

/// Replace the vulnerabilities of `key` with `vulns`. `None` records that
/// the source does not support vulnerabilities.
fn store(conn: &mut Connection, key: &str, vulns: Option<&Vulns>) -> Result<(), Box<dyn Error>> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM vulns WHERE source = ?1", params![key])?;
    if let Some(vulns) = vulns {
        let mut stmt =
            tx.prepare("INSERT INTO vulns (source, package, id, data) VALUES (?1, ?2, ?3, ?4)")?;
        for (package, list) in vulns {
            for v in list {
                stmt.execute(params![key, package, v.id, serde_json::to_string(v)?])?;
            }
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO vuln_sources (key, checked, supported) VALUES (?1, ?2, ?3)",
        params![key, now_secs(), vulns.is_some()],
    )?;
    tx.commit()?;
    Ok(())
}

/// Update the cached vulnerabilities of `sources` that are older than a
/// day, in parallel. This never fails: a source that cannot be updated
/// keeps its old data, with a warning, once per process.
pub(crate) fn ensure_vulns_fresh(conn: &mut Connection, sources: &[VulnSource]) {
    if let Err(e) = ensure_vulns_fresh_(conn, sources) {
        debug!("Cannot update the vulnerabilities: {}", e);
    }
}

fn ensure_vulns_fresh_(
    conn: &mut Connection,
    sources: &[VulnSource],
) -> Result<(), Box<dyn Error>> {
    ensure_schema(conn)?;
    let now = now_secs();
    let mut todo: Vec<&VulnSource> = vec![];
    let mut seen: HashSet<String> = HashSet::new();
    for src in sources {
        let key = src.key();
        if !seen.insert(key.clone())
            || FAILED_SOURCES.lock().unwrap().contains(&key)
            || is_fresh(conn, &key, now)?
        {
            continue;
        }
        todo.push(src);
    }
    if todo.is_empty() {
        return Ok(());
    }
    OUTPUT.status("Updating known vulnerabilities");
    let results = crate::utils::block_on(async {
        futures::future::join_all(todo.iter().map(|src| src.fetch())).await
    });
    for (src, result) in todo.iter().zip(results) {
        let key = src.key();
        match result {
            Ok(vulns) => store(conn, &key, vulns.as_ref())?,
            Err(e) => {
                debug!("Cannot update the vulnerabilities from {}: {}", key, e);
                OUTPUT.warn(&format!(
                    "Cannot update the known vulnerabilities of repository {} at {}.",
                    src.repo, src.base
                ));
                FAILED_SOURCES.lock().unwrap().insert(key);
            }
        }
    }
    Ok(())
}

/// The cached vulnerabilities of `package` from the sources `keys`, without
/// duplicate ids.
pub(crate) fn cached_vulns(
    conn: &Connection,
    keys: &[String],
    package: &str,
) -> Result<Vec<Vuln>, Box<dyn Error>> {
    if keys.is_empty() {
        return Ok(vec![]);
    }
    let mut stmt =
        conn.prepare_cached("SELECT source, data FROM vulns WHERE package = ?1 ORDER BY id")?;
    let rows = stmt.query_map(params![package], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out: Vec<Vuln> = vec![];
    for row in rows {
        let (source, data) = row?;
        if !keys.contains(&source) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Vuln>(&data) else {
            continue;
        };
        if !out.iter().any(|x| x.id == v.id) {
            out.push(v);
        }
    }
    Ok(out)
}

/// The packages with cached vulnerabilities in the sources `keys`.
pub(crate) fn cached_packages(
    conn: &Connection,
    keys: &[String],
) -> Result<Vec<String>, Box<dyn Error>> {
    let mut stmt = conn.prepare_cached("SELECT DISTINCT source, package FROM vulns")?;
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

    fn ver(v: &str) -> RPackageVersion {
        RPackageVersion::from_str(v).unwrap()
    }

    fn vuln(json: serde_json::Value) -> Vuln {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn parse_vulns() {
        let json = r#"{"haven":[{"id":"RSEC-2023-5","versions":{"0.1.0":{}},"ranges":[{"type":"ECOSYSTEM","events":[{"introduced":"0.1.0"},{"fixed":"1.1.1"}]}],"summary":"Infinite loop","details":"x","modified":"2025-05-19T19:43:47Z"}]}"#;
        let v: Vulns = serde_json::from_str(json).unwrap();
        assert_eq!(v["haven"][0].fixed(), vec!["1.1.1".to_string()]);
        assert!(v["haven"][0].versions.contains_key("0.1.0"));
        let out = serde_json::to_value(&v).unwrap();
        assert_eq!(out["haven"][0]["details"], "x");
        assert_eq!(out["haven"][0]["versions"]["0.1.0"], serde_json::json!({}));
        assert_eq!(out["haven"][0]["ranges"][0]["type"], "ECOSYSTEM");
    }

    #[test]
    fn listed_versions_are_affected() {
        let v = vuln(serde_json::json!({"id": "X", "versions": {"1.0": {}}}));
        assert!(v.affects(&ver("1.0")));
        assert!(!v.affects(&ver("1.1")));
    }

    #[test]
    fn introduced_fixed_range() {
        let v = vuln(serde_json::json!({"id": "X", "ranges": [
            {"events": [{"introduced": "0.9.12"}, {"fixed": "1.8.8"}]}
        ]}));
        assert!(!v.affects(&ver("0.9.11")));
        assert!(v.affects(&ver("0.9.12")));
        assert!(v.affects(&ver("1.8.7")));
        assert!(!v.affects(&ver("1.8.8")));
        assert!(!v.affects(&ver("2.0.0")));
    }

    #[test]
    fn introduced_zero_and_last_affected() {
        let v = vuln(serde_json::json!({"id": "X", "ranges": [
            {"events": [{"introduced": "0"}, {"last_affected": "1.2"}]}
        ]}));
        assert!(v.affects(&ver("0.1")));
        assert!(v.affects(&ver("1.2")));
        assert!(!v.affects(&ver("1.2.1")));
    }

    #[test]
    fn open_range_and_several_intervals() {
        let v = vuln(serde_json::json!({"id": "X", "ranges": [
            {"events": [{"introduced": "1.0"}, {"fixed": "1.1"}, {"introduced": "2.0"}]}
        ]}));
        assert!(v.affects(&ver("1.0.5")));
        assert!(!v.affects(&ver("1.5")));
        assert!(v.affects(&ver("2.0")));
        assert!(v.affects(&ver("3.0")));
    }

    #[test]
    fn with_vulns_adds_only_affecting_ones_once() {
        let vulns = vec![
            vuln(serde_json::json!({"id": "A", "versions": {"1.0": {}}})),
            vuln(serde_json::json!({"id": "B", "versions": {"2.0": {}}})),
        ];
        assert_eq!(with_vulns(None, &vulns, &ver("3.0")), None);
        let p = with_vulns(None, &vulns, &ver("1.0")).unwrap();
        assert_eq!(p.vulnerabilities.len(), 1);
        assert_eq!(p.vulnerabilities[0].id, "A");
        assert!(!p.is_blocked());

        // An id the repository's own metadata has, with its score, stays.
        let own = VersionPolicy {
            vulnerabilities: vec![Vulnerability {
                id: "A".to_string(),
                score: Some(7.5),
            }],
            ..VersionPolicy::default()
        };
        let p = with_vulns(Some(own), &vulns, &ver("1.0")).unwrap();
        assert_eq!(p.vulnerabilities.len(), 1);
        assert_eq!(p.vulnerabilities[0].score, Some(7.5));
    }

    #[test]
    fn source_keys() {
        assert_eq!(
            VulnSource::new("https://ppm.x/", "cran", None).key(),
            "https://ppm.x/__api__/repos/cran/vulns"
        );
        assert_eq!(
            VulnSource::new("https://ppm.x", "bioc", Some("3.22")).key(),
            "https://ppm.x/__api__/repos/bioc/vulns?bioc_version=3.22"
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
                .and(path("/__api__/repos/cran/vulns"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "jsonlite": [{"id": "RSEC-2023-3", "versions": {"1.8.7": {}},
                        "ranges": [{"events": [{"introduced": "0.9.12"}, {"fixed": "1.8.8"}]}]}]
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/__api__/repos/bioc/vulns"))
                .and(query_param("bioc_version", "3.22"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "S4Vectors": [{"id": "BIOC-1", "versions": {"0.1": {}}}]
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/__api__/repos/git/vulns"))
                .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "code": 14, "error": "Vulnerabilities are not supported for source 'git'"
                })))
                .mount(&server)
                .await;
        });

        let dir = tempfile::tempdir().unwrap();
        let mut conn = Connection::open(dir.path().join("db.sqlite")).unwrap();
        let cran = VulnSource::new(&server.uri(), "cran", None);
        let bioc = VulnSource::new(&server.uri(), "bioc", Some("3.22"));
        let git = VulnSource::new(&server.uri(), "git", None);
        let sources = vec![cran.clone(), bioc.clone(), git.clone()];
        ensure_vulns_fresh(&mut conn, &sources);

        let keys: Vec<String> = sources.iter().map(|s| s.key()).collect();
        let found = cached_vulns(&conn, &keys, "jsonlite").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "RSEC-2023-3");
        assert_eq!(
            cached_vulns(&conn, &keys, "S4Vectors").unwrap()[0].id,
            "BIOC-1"
        );
        // Only the sources asked for count.
        assert!(cached_vulns(&conn, &[git.key()], "jsonlite")
            .unwrap()
            .is_empty());
        assert_eq!(
            cached_packages(&conn, &keys).unwrap(),
            vec!["S4Vectors".to_string(), "jsonlite".to_string()]
        );
        let supported: bool = conn
            .query_row(
                "SELECT supported FROM vuln_sources WHERE key = ?1",
                params![git.key()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!supported);

        // Fresh data is not fetched again.
        let requests = rt.block_on(server.received_requests()).unwrap().len();
        ensure_vulns_fresh(&mut conn, &sources);
        assert_eq!(
            rt.block_on(server.received_requests()).unwrap().len(),
            requests
        );

        // A failing update keeps the old data.
        conn.execute("UPDATE vuln_sources SET checked = 0", [])
            .unwrap();
        drop(server);
        let gone = VulnSource::new("http://127.0.0.1:9", "cran", None);
        conn.execute(
            "UPDATE vulns SET source = ?1 WHERE source = ?2",
            params![gone.key(), cran.key()],
        )
        .unwrap();
        ensure_vulns_fresh(&mut conn, std::slice::from_ref(&gone));
        assert_eq!(
            cached_vulns(&conn, &[gone.key()], "jsonlite")
                .unwrap()
                .len(),
            1
        );
    }
}
