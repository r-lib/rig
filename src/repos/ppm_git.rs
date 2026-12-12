//! Every version of the packages of a Package Manager Git or local
//! repository.
//!
//! A Package Manager repository whose sources are all Git builds a new
//! version of a package for every new commit, and a local source gets a new
//! version with every upload. Their `PACKAGES` file only lists the latest
//! one. Package Manager keeps the older ones, and its API
//! has them:
//!
//! * `__api__/repos/<repo>/packages/<package>` is the current version, with
//!   the list of the older ones in `archived`,
//! * `__api__/repos/<repo>/packages/<package>?version=<version>` is the
//!   record of one version, with its own dependencies, the sha256 of its
//!   source package (`checksum`) and the transaction that added it
//!   (`tran_create`).
//!
//! A version's files are in the snapshot of that transaction, at
//! `<repo>/<transaction>/src/contrib/<package>_<version>.tar.gz`, and they
//! stay there, so rig locks these URLs instead of the `latest` ones, which
//! stop working after the next commit.
//!
//! A version never changes, so rig keeps their records for good, see
//! [`crate::repos::cranlike_metadata`]. It only asks about a package when
//! its current version is new.

use std::collections::HashSet;
use std::error::Error;

use futures::stream::{self, StreamExt};
use log::debug;
use serde::Deserialize;

use crate::dcf::{parse_dcf_reader, Package};
use crate::ppm::api::{api_url, query};
use crate::repos::feed::PpmRepoRef;
use crate::utils::http_client;

/// How many requests to send at the same time.
const CONCURRENCY: usize = 8;

/// The fields of a package record of the API that rig needs.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ApiRecord {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    /// The transaction that added this version.
    #[serde(default)]
    pub tran_create: i64,
    /// The transaction that archived this version, if it is archived.
    #[serde(default)]
    pub tran_archive: Option<i64>,
    /// The sha256 of the source package.
    #[serde(default)]
    pub checksum: String,
    /// The name of the source, e.g. `github`.
    pub source: Option<String>,
    /// The id of the source, to look up its type in a mixed repository, see
    /// [`fetch_sources`].
    #[serde(default)]
    pub source_id: i64,
    /// When the version was added, e.g. `2026-11-21T11:32:22.521005Z`.
    pub occurred: Option<String>,
    pub depends: Option<String>,
    pub imports: Option<String>,
    pub linking_to: Option<String>,
    pub suggests: Option<String>,
    pub enhances: Option<String>,
    pub needs_compilation: Option<String>,
    pub license: Option<String>,
    pub system_requirements: Option<String>,
    pub os_type: Option<String>,
    /// The older versions, only in the record of the current version.
    #[serde(default)]
    pub archived: Vec<ArchivedVersion>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ArchivedVersion {
    pub version: String,
}

/// The URL of the snapshot of transaction `tran` of `ppm`'s repository.
pub(crate) fn snapshot_url(ppm: &PpmRepoRef, tran: i64) -> String {
    format!("{}/{}/{}", ppm.base, ppm.repo, tran)
}

/// The transaction id in a download URL that [`ApiRecord::to_package`]
/// made, `<base>/<repo>/<tran>/src/contrib/<file>`.
pub(crate) fn transaction_of(ppm: &PpmRepoRef, url: &str) -> Option<i64> {
    let prefix = format!("{}/{}/", ppm.base, ppm.repo);
    let rest = url.strip_prefix(&prefix)?;
    let (tran, rest) = rest.split_once('/')?;
    if !rest.starts_with("src/contrib/") {
        return None;
    }
    tran.parse().ok()
}

/// A DCF field value on one line, or `None` if empty.
fn one_line(value: &Option<String>) -> Option<String> {
    let v = value.as_deref()?.split_whitespace().collect::<Vec<_>>();
    if v.is_empty() {
        None
    } else {
        Some(v.join(" "))
    }
}

impl ApiRecord {
    /// The package version of this record, as the solver sees it, with its
    /// file in the snapshot of its transaction.
    pub(crate) fn to_package(&self, ppm: &PpmRepoRef) -> Result<Package, Box<dyn Error>> {
        let mut dcf = format!("Package: {}\nVersion: {}\n", self.name, self.version);
        for (field, value) in [
            ("Depends", &self.depends),
            ("Imports", &self.imports),
            ("LinkingTo", &self.linking_to),
            ("Suggests", &self.suggests),
            ("Enhances", &self.enhances),
            ("NeedsCompilation", &self.needs_compilation),
            ("License", &self.license),
            ("SystemRequirements", &self.system_requirements),
            ("OS_type", &self.os_type),
        ] {
            if let Some(v) = one_line(value) {
                dcf.push_str(&format!("{}: {}\n", field, v));
            }
        }
        let paragraphs = parse_dcf_reader(dcf.as_bytes())?;
        let para = paragraphs
            .iter()
            .next()
            .ok_or_else(|| format!("Empty record for {} {}", self.name, self.version))?;
        let mut pkg = Package::from_dcf_paragraph(para)?;
        pkg.download_url = Some(format!(
            "{}/src/contrib/{}_{}.tar.gz",
            snapshot_url(ppm, self.tran_create),
            self.name,
            self.version
        ));
        pkg.sha256sum = Some(self.checksum.clone()).filter(|c| !c.is_empty());
        pkg.snapshot = self
            .occurred
            .as_deref()
            .and_then(|o| o.get(..10))
            .map(|d| d.to_string());
        pkg.ppm_source = self
            .source
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| format!("{}::{}", ppm.kind, s));
        Ok(pkg)
    }
}

/// A source of a Package Manager repository, from
/// `__api__/repos/<repo>/sources`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RepoSource {
    pub id: i64,
    pub name: String,
    #[serde(rename = "type")]
    pub source_type: i64,
}

impl RepoSource {
    /// The kind of the source in a PPM source string, `<kind>::<name>`,
    /// see [`crate::dcf::is_cran_source`]. `cran` for a CRAN or curated
    /// CRAN source.
    pub fn kind(&self) -> &'static str {
        match self.source_type {
            1 | 2 => "cran",
            3 => "git",
            0 => "local",
            _ => "other",
        }
    }

    pub fn is_cran(&self) -> bool {
        self.kind() == "cran"
    }
}

/// The sources of `ppm`'s repository.
#[tokio::main]
pub(crate) async fn fetch_sources(ppm: &PpmRepoRef) -> Result<Vec<RepoSource>, Box<dyn Error>> {
    let client = http_client();
    let url = api_url(&ppm.base, &["repos", &ppm.repo, "sources"], &vec![])?;
    let req = crate::auth::api_request(&client, reqwest::Method::GET, url.as_str());
    let (_, body) = crate::ppm::api::send(req).await?;
    let sources: Vec<RepoSource> = serde_json::from_slice(&body)
        .map_err(|e| format!("Cannot parse Package Manager response from {}: {}", url, e))?;
    Ok(sources)
}

impl ApiRecord {
    /// The URL of the source package of this version of a mixed repository,
    /// in the snapshot of transaction `tran`, the last transaction of the
    /// repository. Not the snapshot of `tran_create`: that is a transaction
    /// of the source, and the repository may be younger than the source,
    /// then its snapshot of that transaction is empty. An archived version
    /// is in `src/contrib/Archive/<package>`.
    pub(crate) fn mixed_download_url(&self, ppm: &PpmRepoRef, tran: i64) -> String {
        let file = format!("{}_{}.tar.gz", self.name, self.version);
        match self.tran_archive {
            Some(t) if t > 0 => format!(
                "{}/src/contrib/Archive/{}/{}",
                snapshot_url(ppm, tran),
                self.name,
                file
            ),
            _ => format!("{}/src/contrib/{}", snapshot_url(ppm, tran), file),
        }
    }
}

/// What rig knows about a package already: the versions it has records of.
#[derive(Debug, Clone)]
pub(crate) struct Wanted {
    pub package: String,
    pub known: Vec<String>,
}

async fn get_record(
    client: &reqwest::Client,
    ppm: &PpmRepoRef,
    package: &str,
    version: Option<&str>,
) -> Result<ApiRecord, Box<dyn Error>> {
    let q = match version {
        Some(v) => query(&[("version", v)]),
        None => vec![],
    };
    let url = api_url(&ppm.base, &["repos", &ppm.repo, "packages", package], &q)?;
    let req = crate::auth::api_request(client, reqwest::Method::GET, url.as_str());
    let (_, body) = crate::ppm::api::send(req).await?;
    let rec: ApiRecord = serde_json::from_slice(&body)
        .map_err(|e| format!("Cannot parse Package Manager response from {}: {}", url, e))?;
    Ok(rec)
}

/// The records of the versions of `w.package` that are not in `w.known`,
/// the current one last. An error if any request fails, then nothing is
/// stored, and rig asks again next time. A version that the API does not
/// know is left out. If the current version comes from one of the sources
/// `cran_sources`, only that one: a package comes from one source, and the
/// CRAN packages of a mixed repository have no history.
async fn fetch_package(
    client: &reqwest::Client,
    ppm: &PpmRepoRef,
    w: &Wanted,
    cran_sources: &HashSet<i64>,
) -> Result<Vec<ApiRecord>, Box<dyn Error>> {
    let current = get_record(client, ppm, &w.package, None).await?;
    if current.version.is_empty() {
        return Err(format!("{} is not in repository {}", w.package, ppm.repo).into());
    }
    if cran_sources.contains(&current.source_id) {
        return Ok(vec![current]);
    }
    let mut out = vec![];
    for a in &current.archived {
        if w.known.contains(&a.version) || a.version == current.version {
            continue;
        }
        let rec = get_record(client, ppm, &w.package, Some(&a.version)).await?;
        if rec.version != a.version {
            debug!(
                "Package Manager has no record of {} {} in {}",
                w.package, a.version, ppm.repo
            );
            continue;
        }
        out.push(rec);
    }
    if !w.known.contains(&current.version) {
        out.push(current);
    }
    Ok(out)
}

/// The records of the versions in `wanted` that rig does not know yet, per
/// package. A package whose requests failed is left out, with a debug
/// message. For `cran_sources`, see [`fetch_package`].
#[tokio::main]
pub(crate) async fn fetch_new_versions(
    ppm: &PpmRepoRef,
    wanted: &[Wanted],
    cran_sources: &HashSet<i64>,
) -> Vec<(String, Vec<ApiRecord>)> {
    let client = http_client();
    stream::iter(wanted.iter())
        .map(|w| {
            let client = &client;
            async move {
                match fetch_package(client, ppm, w, cran_sources).await {
                    Ok(recs) => Some((w.package.clone(), recs)),
                    Err(e) => {
                        debug!(
                            "Cannot get the versions of {} from {}/{}: {}",
                            w.package, ppm.base, ppm.repo, e
                        );
                        None
                    }
                }
            }
        })
        .buffer_unordered(CONCURRENCY)
        .filter_map(|x| async move { x })
        .collect()
        .await
}

/// The URL of the Linux binary of a version, in the snapshot of its
/// transaction `tran`. `file` is the name of its source package. Package
/// Manager serves the binary for the R version and architecture of the
/// query, or the source package if it has no such binary.
///
/// The binary `PACKAGES` files of Package Manager, at
/// `bin/linux/<rver>-<distro>[-arm64]/contrib/<rver>`, are not used, as the
/// arm64 one lists the x86_64 binaries.
pub(crate) fn linux_binary_url(
    ppm: &PpmRepoRef,
    distro: &str,
    tran: i64,
    file: &str,
    r_version: &str,
    arch: &str,
) -> String {
    format!(
        "{}/{}/__linux__/{}/{}/src/contrib/{}?r_version={}&arch={}",
        ppm.base, ppm.repo, distro, tran, file, r_version, arch
    )
}

/// The `X-Package-Binary-Tag` header of a Linux binary for the R version,
/// distribution and architecture, e.g. `4.6-noble` or `4.6-noble-arm64`.
pub(crate) fn linux_binary_tag(r_version: &str, distro: &str, arch: &str) -> String {
    if arch == "x86_64" {
        format!("{}-{}", r_version, distro)
    } else {
        format!("{}-{}-{}", r_version, distro, arch)
    }
}

/// Whether the response headers of a Linux binary URL say it is a binary
/// with tag `tag`.
fn is_binary_response(headers: &reqwest::header::HeaderMap, tag: &str) -> bool {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_string())
    };
    header("x-package-type").as_deref() == Some("binary")
        && header("x-package-binary-tag").as_deref() == Some(tag)
}

/// Whether each of `urls`, see [`linux_binary_url`], serves a binary with
/// tag `tag`, with `HEAD` requests. `None` if the request failed, e.g. a
/// network error, then the answer is unknown and should not be cached.
#[tokio::main]
pub(crate) async fn probe_linux_binaries(urls: &[String], tag: &str) -> Vec<Option<bool>> {
    let client = http_client();
    stream::iter(urls.iter())
        .map(|url| {
            let client = &client;
            async move {
                match crate::auth::head(client, url).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        Some(is_binary_response(resp.headers(), tag))
                    }
                    Ok(resp) if crate::download::is_transient_status(resp.status()) => {
                        debug!("{} returned HTTP status {}", url, resp.status());
                        None
                    }
                    Ok(resp) => {
                        debug!("{} returned HTTP status {}", url, resp.status());
                        Some(false)
                    }
                    Err(e) => {
                        debug!("Cannot reach {}: {}", url, e);
                        None
                    }
                }
            }
        })
        .buffered(CONCURRENCY)
        .collect()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ppm() -> PpmRepoRef {
        PpmRepoRef {
            base: "http://localhost:4242".to_string(),
            repo: "git".to_string(),
            kind: "git",
        }
    }

    #[test]
    fn record_to_package() {
        let json = r#"{"name":"cli","version":"3.6.6.9000.0.0.0.1795257810",
            "tran_create":9,"checksum":"abe494","source":"github",
            "occurred":"2026-11-21T11:32:22.521005Z","depends":"R (>= 3.4)",
            "imports":"utils","suggests":"callr,\n   covr","linking_to":null,
            "needs_compilation":"yes","license":"MIT + file LICENSE",
            "system_requirements":null,"is_archived":true}"#;
        let rec: ApiRecord = serde_json::from_str(json).unwrap();
        let pkg = rec.to_package(&ppm()).unwrap();
        assert_eq!(pkg.name, "cli");
        assert_eq!(pkg.version.original, "3.6.6.9000.0.0.0.1795257810");
        assert_eq!(
            pkg.download_url.as_deref(),
            Some("http://localhost:4242/git/9/src/contrib/cli_3.6.6.9000.0.0.0.1795257810.tar.gz")
        );
        assert_eq!(pkg.sha256sum.as_deref(), Some("abe494"));
        assert_eq!(pkg.snapshot.as_deref(), Some("2026-11-21"));
        assert_eq!(pkg.ppm_source.as_deref(), Some("git::github"));
        let deps = serde_json::to_string(&pkg.dependencies).unwrap();
        assert!(deps.contains("utils"));
        assert!(deps.contains("covr"));
        assert_eq!(
            transaction_of(&ppm(), pkg.download_url.as_deref().unwrap()),
            Some(9)
        );
    }

    #[test]
    fn local_record_to_package() {
        let json = r#"{"name":"crancache","version":"0.0.0.9001",
            "tran_create":30,"checksum":"2fbb52","source":"local-src",
            "occurred":"2026-11-27T09:42:26.505214Z",
            "imports":"callr, curl","needs_compilation":"no"}"#;
        let rec: ApiRecord = serde_json::from_str(json).unwrap();
        let ppm = PpmRepoRef {
            base: "http://localhost:4242".to_string(),
            repo: "local".to_string(),
            kind: "local",
        };
        let pkg = rec.to_package(&ppm).unwrap();
        assert_eq!(
            pkg.download_url.as_deref(),
            Some("http://localhost:4242/local/30/src/contrib/crancache_0.0.0.9001.tar.gz")
        );
        assert_eq!(pkg.sha256sum.as_deref(), Some("2fbb52"));
        assert_eq!(pkg.ppm_source.as_deref(), Some("local::local-src"));
        assert!(!crate::dcf::is_cran_source(pkg.ppm_source.as_deref()));
    }

    #[test]
    fn linux_binary_urls_and_tags() {
        assert_eq!(
            linux_binary_url(&ppm(), "noble", 23, "cli_1.0.tar.gz", "4.6", "arm64"),
            "http://localhost:4242/git/__linux__/noble/23/src/contrib/cli_1.0.tar.gz?r_version=4.6&arch=arm64"
        );
        assert_eq!(linux_binary_tag("4.6", "noble", "x86_64"), "4.6-noble");
        assert_eq!(linux_binary_tag("4.6", "noble", "arm64"), "4.6-noble-arm64");

        let mut h = reqwest::header::HeaderMap::new();
        h.insert("X-Package-Type", "binary".parse().unwrap());
        h.insert("X-Package-Binary-Tag", "4.6-noble-arm64".parse().unwrap());
        assert!(is_binary_response(&h, "4.6-noble-arm64"));
        assert!(!is_binary_response(&h, "4.6-noble"));
        h.insert("X-Package-Type", "source".parse().unwrap());
        assert!(!is_binary_response(&h, "4.6-noble-arm64"));
    }

    #[test]
    fn transaction_of_other_urls() {
        assert_eq!(
            transaction_of(
                &ppm(),
                "http://localhost:4242/git/latest/src/contrib/x_1.tar.gz"
            ),
            None
        );
        assert_eq!(
            transaction_of(
                &ppm(),
                "http://localhost:4242/other/9/src/contrib/x_1.tar.gz"
            ),
            None
        );
    }

    #[test]
    fn fetch_new_versions_from_the_api() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());
        let rec = |v: &str, tran: i64| {
            serde_json::json!({
                "name": "pkg", "version": v, "tran_create": tran,
                "checksum": format!("sha-{}", v), "imports": "utils"
            })
        };
        rt.block_on(async {
            let mut current = rec("3.0", 30);
            current["archived"] = serde_json::json!([
                {"version": "1.0"}, {"version": "2.0"}, {"version": "2.5"}
            ]);
            for (v, body) in [("1.0", rec("1.0", 10)), ("2.0", rec("2.0", 20))] {
                Mock::given(method("GET"))
                    .and(path("/__api__/repos/git/packages/pkg"))
                    .and(query_param("version", v))
                    .respond_with(ResponseTemplate::new(200).set_body_json(body))
                    .mount(&server)
                    .await;
            }
            // Package Manager answers with an empty record for a version it
            // does not know.
            Mock::given(method("GET"))
                .and(path("/__api__/repos/git/packages/pkg"))
                .and(query_param("version", "2.5"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"name": "", "version": ""})),
                )
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/__api__/repos/git/packages/pkg"))
                .respond_with(ResponseTemplate::new(200).set_body_json(current))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/__api__/repos/git/packages/broken"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;
        });
        let ppm = PpmRepoRef {
            base: server.uri(),
            repo: "git".to_string(),
            kind: "git",
        };
        let wanted = vec![
            Wanted {
                package: "pkg".to_string(),
                known: vec!["1.0".to_string()],
            },
            Wanted {
                package: "broken".to_string(),
                known: vec![],
            },
        ];
        // `fetch_new_versions` makes its own runtime.
        let got = std::thread::spawn(move || fetch_new_versions(&ppm, &wanted, &HashSet::new()))
            .join()
            .unwrap();
        // `broken` failed, so it is left out, to be asked again next time.
        assert_eq!(got.len(), 1);
        let (name, recs) = &got[0];
        assert_eq!(name, "pkg");
        // 1.0 is known, 2.5 is unknown to the server, the current one is
        // last.
        let versions: Vec<(&str, i64)> = recs
            .iter()
            .map(|r| (r.version.as_str(), r.tran_create))
            .collect();
        assert_eq!(versions, vec![("2.0", 20), ("3.0", 30)]);
        assert_eq!(recs[0].checksum, "sha-2.0");
    }

    #[test]
    fn sources_of_a_mixed_repository() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());
        rt.block_on(
            Mock::given(method("GET"))
                .and(path("/__api__/repos/all/sources"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": 5, "name": "github", "type": 3, "order": 1},
                    {"id": 1, "name": "cran", "type": 1, "order": 2},
                    {"id": 9, "name": "uploads", "type": 0, "order": 3},
                    {"id": 6, "name": "curated", "type": 2, "order": 4}
                ])))
                .mount(&server),
        );
        let ppm = PpmRepoRef {
            base: server.uri(),
            repo: "all".to_string(),
            kind: crate::repos::feed::PPM_MIXED_KIND,
        };
        assert!(ppm.is_mixed());
        let sources = fetch_sources(&ppm).unwrap();
        let kinds: Vec<(i64, &str, bool)> = sources
            .iter()
            .map(|s| (s.id, s.kind(), s.is_cran()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (5, "git", false),
                (1, "cran", true),
                (9, "local", false),
                (6, "cran", true)
            ]
        );
        // A record of the API has the id of its source.
        let rec: ApiRecord = serde_json::from_value(serde_json::json!({
            "name": "cli", "version": "3.6.6.9000", "source": "github", "source_id": 5,
            "tran_create": 9, "tran_archive": null
        }))
        .unwrap();
        assert_eq!(rec.source_id, 5);
        // Its file is at the last transaction of the repository, which may
        // be younger than transaction 9 of the source.
        assert_eq!(
            rec.mixed_download_url(&ppm, 42),
            format!("{}/all/42/src/contrib/cli_3.6.6.9000.tar.gz", server.uri())
        );
        let archived = ApiRecord {
            tran_archive: Some(23),
            ..rec
        };
        assert_eq!(
            archived.mixed_download_url(&ppm, 42),
            format!(
                "{}/all/42/src/contrib/Archive/cli/cli_3.6.6.9000.tar.gz",
                server.uri()
            )
        );
    }
}
