// `rproj.lock`: the multi-target project lockfile written by `rig proj lock`
// and read by `rig proj sync`. TOML.
//
// `rproj.lock` is not interop with anything external; it is rig's own format,
// designed to hold the solve for *several* `(R version, platform)` targets in
// one file — e.g. solving once on a laptop for both macOS and a Linux
// deployment target. A target's package list is `RprojLockPackage` entries,
// which record only what installing needs: what the package is, whether it is
// a source or a binary build, where it is downloaded from, where it is cached,
// and the provenance an installed package's `DESCRIPTION` gets.
//
// `rig proj lock` solves one target per `(R version, platform)` given with
// `--r-version`/`--platform` (repeatable, combined as a cross product), and
// `rig proj sync` picks the one target whose OS matches this machine, using
// the highest R version among the matches if there is more than one -- a
// foreign-OS target is simply inert on this machine, which is what makes
// locking for a Linux deployment target from a macOS laptop work.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};
use simple_error::SimpleError;

use crate::cache::{artifact_cache_key, target_path};
use crate::dcf::{
    DepVersionSpec, Package as DcfPackage, PackageDependencies, RDepType, RPackageVersion,
    VersionConstraint, VersionConstraintType, DEP_TYPES_SOFT,
};
use crate::exclude_newer::ExcludeNewerSpec;
use crate::install::{
    format_linkingto, REMOTE_HASH_FIELD, REMOTE_HOST_FIELD, REMOTE_LINKINGTO_FIELD,
    REMOTE_REF_FIELD, REMOTE_REPO_FIELD, REMOTE_SHA_FIELD, REMOTE_SUBDIR_FIELD, REMOTE_TYPE_FIELD,
    REMOTE_URL_FIELD, REMOTE_USERNAME_FIELD, REPO_BUILT_FIELD,
};
use crate::output::OUTPUT;
use crate::pkgsource::lock::LockSource;
use crate::proj::BASE_PKGS;
use crate::repos::cranlike_metadata::minor_r_version;
use crate::repos::detect::RepoType;
use crate::rvenv::RPROJ_LOCK_FILE;
use crate::solver::{RPackageRegistry, RegistrySolution};
use crate::utils::is_r_package_name;

pub const RPROJ_LOCK_VERSION: usize = 8;

/// The last lockfile version that names platforms by their P3M target
/// (`macos-arm64`, `jammy-x86_64`) instead of their canonical platform string
/// (`aarch64-apple-darwin`, `x86_64-unknown-linux-gnu-ubuntu-22.04`). rig
/// still reads it, see [`RprojLock::parse`].
const RPROJ_LOCK_VERSION_P3M_PLATFORMS: usize = 5;

/// The last lockfile version whose git/GitHub/url/local packages are
/// installed from their `Remote*` `metadata`, instead of from a `sources`
/// entry that names the commit (or archive sha256) and subdir, see
/// [`LockSource`]. rig still reads it, see [`RprojLock::parse`].
const RPROJ_LOCK_VERSION_METADATA_SOURCES: usize = 6;

/// The last lockfile version that spells the generic glibc Linux platform
/// `<arch>-unknown-linux-gnu`, instead of
/// `<arch>-unknown-linux-gnu-manylinux_2_28`, the spelling of Tidyup 12. rig
/// still reads it, see [`RprojLock::parse`].
const RPROJ_LOCK_VERSION_PLAIN_GNU: usize = 7;

// `rproj.toml`: the project/package manifest (see the design doc). This is the
// *requirements* file a human edits, as opposed to `rproj.lock` (the solved
// output above). rig owns the schema; a `DESCRIPTION` can be generated from it
// (follow-up work). For now the model round-trips through TOML and backs
// `rig proj init`.
pub const RPROJ_MANIFEST_FILE: &str = "rproj.toml";

/// The DCF field rig writes into every generated `DESCRIPTION` (see
/// [`Rproj::to_description`]) to mark the file as rig-generated. `rig proj
/// export` uses its presence to overwrite such a file without `--force`.
pub const DESCRIPTION_RIG_NOTE_FIELD: &str = "Config/rig/note";

/// The `[tool.rig]` key that records the field order of the `DESCRIPTION`
/// file `rig proj import` read, see [`Rproj::description_field_order`].
pub const DESCRIPTION_FIELD_ORDER_KEY: &str = "description-field-order";

/// Put the `(name, text)` fields of a generated `DESCRIPTION` into the
/// recorded field `order`. Only the fields named in `order` move: they swap
/// places among themselves, filling the positions they already have, in
/// `order`'s order. Every other field, e.g. one added to `rproj.toml` after
/// the import, keeps its position.
pub(crate) fn apply_description_field_order(
    fields: Vec<(String, String)>,
    order: &[String],
) -> Vec<(String, String)> {
    let mut rank: HashMap<&str, usize> = HashMap::new();
    for (i, name) in order.iter().enumerate() {
        rank.entry(name.as_str()).or_insert(i);
    }
    let mut ranked: Vec<(usize, usize)> = fields
        .iter()
        .enumerate()
        .filter_map(|(i, (name, _))| rank.get(name.as_str()).map(|r| (*r, i)))
        .collect();
    ranked.sort();
    // `sources[i]` is the index of the field that goes to position `i`.
    let mut moved = ranked.into_iter().map(|(_, i)| i);
    let sources: Vec<usize> = fields
        .iter()
        .enumerate()
        .map(|(i, (name, _))| match rank.contains_key(name.as_str()) {
            true => moved.next().unwrap_or(i),
            false => i,
        })
        .collect();
    let mut slots: Vec<Option<(String, String)>> = fields.into_iter().map(Some).collect();
    sources
        .into_iter()
        .map(|i| slots[i].take().expect("each field is used once"))
        .collect()
}

/// The dependency groups that map onto a `DESCRIPTION` dependency field
/// instead of onto a `Config/Needs/*` field: `dev` is `Suggests` and
/// `enhances` is `Enhances` (see [`Rproj::merge_description`]). Every other
/// group is a `Config/Needs/<group>` field (see
/// [`Rproj::merge_config_needs`]).
const DESCRIPTION_DEP_GROUPS: [&str; 2] = ["dev", "enhances"];

/// How many of the newest versions of a package `--prefer-binary` (and
/// `prefer-binary = true` in `[tool.rig]`) considers, if not given.
pub const PREFER_BINARY_DEFAULT: usize = 3;

/// A `--prefer-binary=<n>` / `prefer-binary = <n>` number as the solver's
/// lookback: `0` turns it off, so it can override a manifest's setting.
pub fn prefer_binary_lookback(n: usize) -> Option<usize> {
    (n > 0).then_some(n)
}

/// The `prefer-binary` user setting, from `RIG_PREFER_BINARY` or the
/// `prefer-binary` key of the rig config, as the solver's lookback. It is
/// used if neither the command line nor the project manifest sets it.
pub fn config_prefer_binary() -> Result<Option<usize>, Box<dyn Error>> {
    match crate::config::get_setting("RIG_PREFER_BINARY", "prefer-binary")? {
        Some(value) => parse_prefer_binary_setting(&value),
        None => Ok(None),
    }
}

/// Parse a `prefer-binary` user setting: `true` is the default number,
/// [`PREFER_BINARY_DEFAULT`], `false` or `0` turns it off, a number is the
/// lookback.
fn parse_prefer_binary_setting(value: &str) -> Result<Option<usize>, Box<dyn Error>> {
    match value.to_lowercase().as_str() {
        "true" | "yes" | "on" => Ok(Some(PREFER_BINARY_DEFAULT)),
        "false" | "no" | "off" => Ok(None),
        other => match other.parse::<usize>() {
            Ok(n) => Ok(prefer_binary_lookback(n)),
            Err(_) => bail!(
                "Invalid `prefer-binary` setting in RIG_PREFER_BINARY or the \
                 rig config: '{}', expected `true`, `false` or a non-negative \
                 number",
                value
            ),
        },
    }
}

/// The `prefer-binary` value of `[tool.rig]` for a `--prefer-binary=<n>`
/// number: `true` for the default, `false` for `0`, the number otherwise.
pub fn prefer_binary_toml_value(n: usize) -> toml::Value {
    match n {
        0 => toml::Value::Boolean(false),
        PREFER_BINARY_DEFAULT => toml::Value::Boolean(true),
        n => toml::Value::Integer(n as i64),
    }
}

/// A parsed `rproj.toml` manifest.
///
/// Key ordering is not significant, so dependency tables use `BTreeMap` (they
/// round-trip deterministically, sorted). All top-level fields are tables or
/// arrays-of-tables, so TOML's "values before tables" rule is never at risk.
#[derive(Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct Rproj {
    pub project: Project,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dependencies: BTreeMap<String, Dependency>,
    #[serde(
        rename = "linking-dependencies",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub linking_dependencies: BTreeMap<String, Dependency>,
    #[serde(
        rename = "optional-dependencies",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub optional_dependencies: BTreeMap<String, BTreeMap<String, Dependency>>,
    #[serde(
        rename = "dependency-groups",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub dependency_groups: BTreeMap<String, Group>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repository: Vec<Repository>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<Build>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bin: Vec<Bin>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub config: BTreeMap<String, toml::Table>,
    // `[description]` escape hatch: raw DESCRIPTION fields with no structured
    // home (e.g. `License_is_FOSS`), passed through verbatim.
    #[serde(default, skip_serializing_if = "toml::Table::is_empty")]
    pub description: toml::Table,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<Workspace>,
    // `[tool.<name>]`: settings of a specific tool, e.g. `[tool.rig]`, kept
    // out of the generic manifest. Never written to DESCRIPTION. Tables of
    // other tools are passed through verbatim.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool: BTreeMap<String, toml::Table>,
}

/// `[project]` — identity/metadata. Scalar fields serialize before `urls`
/// (a sub-table), keeping TOML happy.
#[derive(Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct Project {
    pub name: String,
    pub version: String,
    // `Type:` in DESCRIPTION. Manifest default is "project" (not built).
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub type_: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keywords: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<Author>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub urls: BTreeMap<String, String>,
}

impl Project {
    /// Whether this project builds an installable R package, i.e. its `Type:`
    /// in DESCRIPTION would be "Package". An absent `type_` defaults to
    /// "package", same as [`Rproj::to_description`].
    pub fn is_package(&self) -> bool {
        self.type_
            .as_deref()
            .unwrap_or("package")
            .eq_ignore_ascii_case("package")
    }
}

/// One `authors = [...]` entry; generates a `person()` in `Authors@R`.
/// The name fields follow R's `person()` signature: `given`, `family` and
/// `middle` (`person()`'s `first` and `last` are stored as `given` and
/// `family`).
#[derive(Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct Author {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub given: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub middle: Option<String>,
    /// A single combined name, as written by rig 0.11 before `given` and
    /// `family` were separate. Only used when none of `given`, `family` and
    /// `middle` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orcid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ror: Option<String>,
    /// The rest of `person()`'s `comment`, other than `ORCID` and `ROR`,
    /// which are kept in `orcid` and `ror`, see [`AuthorComment`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<AuthorComment>,
}

/// One string or a list of strings.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum StringOrList {
    One(String),
    Many(Vec<String>),
}

impl StringOrList {
    fn from_vec(mut values: Vec<String>) -> StringOrList {
        if values.len() == 1 {
            StringOrList::One(values.remove(0))
        } else {
            StringOrList::Many(values)
        }
    }

    fn as_slice(&self) -> &[String] {
        match self {
            StringOrList::One(value) => std::slice::from_ref(value),
            StringOrList::Many(values) => values,
        }
    }
}

/// An author's `comment`, without `ORCID` and `ROR`. R's `comment` is a
/// character vector, where each entry may have a name. Without names it is
/// a string, `comment = "xoshiro256++"`, or a list of strings. With names
/// it is a table, `comment = { text = "Wrote the C code", affiliation =
/// "Uni X" }`, where `text` holds the entries without a name.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum AuthorComment {
    Text(String),
    List(Vec<String>),
    Table(BTreeMap<String, StringOrList>),
}

/// The key of [`AuthorComment::Table`] that holds the unnamed entries.
const AUTHOR_COMMENT_TEXT_KEY: &str = "text";

impl AuthorComment {
    /// Build the simplest form for the unnamed entries `text` and the named
    /// entries `named`, or `None` if both are empty.
    fn from_entries(text: Vec<String>, named: Vec<(String, String)>) -> Option<AuthorComment> {
        if named.is_empty() {
            return match text.len() {
                0 => None,
                1 => Some(AuthorComment::Text(text.into_iter().next().unwrap())),
                _ => Some(AuthorComment::List(text)),
            };
        }
        let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if !text.is_empty() {
            grouped.insert(AUTHOR_COMMENT_TEXT_KEY.to_string(), text);
        }
        for (key, value) in named {
            grouped.entry(key).or_default().push(value);
        }
        Some(AuthorComment::Table(
            grouped
                .into_iter()
                .map(|(key, values)| (key, StringOrList::from_vec(values)))
                .collect(),
        ))
    }

    /// The entries as R code for `c(...)`: the unnamed ones, e.g.
    /// `"xoshiro256++"`, and the named ones, e.g. `affiliation = "Uni X"`.
    fn to_r_entries(&self) -> (Vec<String>, Vec<String>) {
        let quote = |value: &String| format!("\"{}\"", escape_r_string(value));
        match self {
            AuthorComment::Text(value) => (vec![quote(value)], vec![]),
            AuthorComment::List(values) => (values.iter().map(quote).collect(), vec![]),
            AuthorComment::Table(table) => {
                let text: Vec<String> = table
                    .get(AUTHOR_COMMENT_TEXT_KEY)
                    .map(|text| text.as_slice().iter().map(quote).collect())
                    .unwrap_or_default();
                let mut named = vec![];
                for (key, values) in table {
                    if key == AUTHOR_COMMENT_TEXT_KEY {
                        continue;
                    }
                    for value in values.as_slice() {
                        named.push(format!("{} = {}", r_arg_name(key), quote(value)));
                    }
                }
                (text, named)
            }
        }
    }
}

/// `name` as the name of an R argument: as is if it is a syntactic R name,
/// otherwise quoted, e.g. `"first name"`.
fn r_arg_name(name: &str) -> String {
    let mut chars = name.chars();
    let syntactic = match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => true,
        Some('.') => !name[1..].starts_with(|c: char| c.is_ascii_digit()),
        _ => false,
    } && name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
    if syntactic {
        name.to_string()
    } else {
        format!("\"{}\"", escape_r_string(name))
    }
}

impl Author {
    /// Best-effort parser for an `Authors@R` field's R source, e.g.
    /// `c(person("Jane", "Doe", email = "jane@x.com", role = c("aut", "cre")))`.
    /// Returns authors in the order their `person(...)` calls appear in `raw`.
    /// A `person(...)` call that cannot be parsed is skipped (logged), not a
    /// hard error: this is not a real R parser, just a scanner for the
    /// common cases.
    pub fn from_authors_r(raw: &str) -> Vec<Author> {
        extract_calls(raw, "person")
            .iter()
            .filter_map(|args| match parse_person_call(args) {
                Ok(author) => Some(author),
                Err(err) => {
                    OUTPUT.warn(&format!("Skipping unparseable Authors@R person(): {}", err));
                    None
                }
            })
            .collect()
    }

    /// Build one `person(...)` call for `Authors@R`, the inverse of
    /// [`Author::from_authors_r`]'s per-call parsing. `given` and `family`
    /// are written positionally, e.g. `person("Jane", "Doe", ...)`, and
    /// `middle` by name. A manifest written by rig 0.11 only has the
    /// combined `name`, see [`Author::legacy_name_parts`] for how that is
    /// split.
    pub fn to_person_r(&self) -> String {
        let (given, family, middle) =
            if self.given.is_some() || self.family.is_some() || self.middle.is_some() {
                (self.given.clone(), self.family.clone(), self.middle.clone())
            } else {
                let (given, family) = self.legacy_name_parts();
                (given, family, None)
            };
        let mut parts = vec![];
        if let Some(given) = &given {
            parts.push(format!("\"{}\"", escape_r_string(given)));
        }
        if let Some(family) = &family {
            if given.is_some() {
                parts.push(format!("\"{}\"", escape_r_string(family)));
            } else {
                parts.push(format!("family = \"{}\"", escape_r_string(family)));
            }
        }
        if let Some(middle) = &middle {
            parts.push(format!("middle = \"{}\"", escape_r_string(middle)));
        }
        if let Some(email) = &self.email {
            parts.push(format!("email = \"{}\"", escape_r_string(email)));
        }
        if !self.roles.is_empty() {
            let roles = self
                .roles
                .iter()
                .map(|r| format!("\"{}\"", escape_r_string(r)))
                .collect::<Vec<_>>()
                .join(", ");
            if self.roles.len() == 1 {
                parts.push(format!("role = {}", roles));
            } else {
                parts.push(format!("role = c({})", roles));
            }
        }
        // The unnamed entries, then ORCID and ROR, then the other named ones.
        let (text, other) = self
            .comment
            .as_ref()
            .map(AuthorComment::to_r_entries)
            .unwrap_or_default();
        let named_comment = self.orcid.is_some() || self.ror.is_some() || !other.is_empty();
        let mut comment = text;
        if let Some(orcid) = &self.orcid {
            comment.push(format!("ORCID = \"{}\"", escape_r_string(orcid)));
        }
        if let Some(ror) = &self.ror {
            comment.push(format!("ROR = \"{}\"", escape_r_string(ror)));
        }
        comment.extend(other);
        if comment.len() == 1 && !named_comment {
            parts.push(format!("comment = {}", comment[0]));
        } else if !comment.is_empty() {
            parts.push(format!("comment = c({})", comment.join(", ")));
        }
        format!("person({})", parts.join(", "))
    }

    /// Split the rig 0.11 combined `name` into `(given, family)`: the last
    /// word is `family` and the rest is `given`. A one-word name, or one
    /// that looks like an organization, is `given` alone. An organization's
    /// name usually has a comma (`"Posit Software, PBC"`), or its only roles
    /// are copyright holder and/or funder.
    fn legacy_name_parts(&self) -> (Option<String>, Option<String>) {
        let name = self.name.as_deref().unwrap_or("").trim();
        if name.is_empty() {
            return (None, None);
        }
        let is_organization = name.contains(',')
            || (!self.roles.is_empty() && self.roles.iter().all(|r| r == "cph" || r == "fnd"));
        match name.rsplit_once(char::is_whitespace) {
            Some((given, family)) if !is_organization => {
                (Some(given.trim_end().to_string()), Some(family.to_string()))
            }
            _ => (Some(name.to_string()), None),
        }
    }

    /// The full name, `given`, `middle` and `family` joined with spaces (or
    /// the rig 0.11 combined `name`).
    #[cfg(test)]
    pub fn full_name(&self) -> String {
        let parts = [&self.given, &self.middle, &self.family]
            .into_iter()
            .flatten()
            .map(|part| part.trim())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        if parts.is_empty() {
            self.name.clone().unwrap_or_default()
        } else {
            parts.join(" ")
        }
    }

    /// Fallback when `Authors@R` is absent: parses DESCRIPTION's
    /// `Maintainer: Name <email>` into a single author with role `cre`.
    /// Like R's `as.person()`, the last word of the name is `family` and
    /// the rest is `given`.
    pub fn from_maintainer(raw: &str) -> Option<Author> {
        let raw = raw.trim();
        let (name, email) = match (raw.find('<'), raw.find('>')) {
            (Some(open), Some(close)) if open < close => (
                raw[..open].trim().to_string(),
                Some(raw[open + 1..close].trim().to_string()),
            ),
            _ => (raw.to_string(), None),
        };
        if name.is_empty() {
            return None;
        }
        let (given, family) = match name.rsplit_once(char::is_whitespace) {
            Some((given, family)) => (Some(given.trim_end().to_string()), Some(family.to_string())),
            None => (Some(name), None),
        };
        Some(Author {
            given,
            family,
            email,
            roles: vec!["cre".to_string()],
            ..Default::default()
        })
    }
}

/// Find every top-level call `name(...)` in `src` and return each call's
/// argument text (the content between the outer parens), in the order they
/// appear. Quote-aware, so a `(` or `)` inside a string literal does not
/// confuse the paren matching.
fn extract_calls(src: &str, name: &str) -> Vec<String> {
    let chars: Vec<char> = src.chars().collect();
    let needle: Vec<char> = name.chars().collect();
    let mut calls = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let is_match =
            chars[i..].starts_with(&needle[..]) && chars.get(i + needle.len()) == Some(&'(');
        // Skip a suffix match, e.g. "myperson(" should not match "person(".
        let prev_is_ident =
            i > 0 && matches!(chars[i - 1], c if c.is_alphanumeric() || c == '_' || c == '.');
        if is_match && !prev_is_ident {
            let open = i + needle.len();
            if let Some(close) = matching_paren(&chars, open) {
                calls.push(chars[open + 1..close].iter().collect());
                i = close + 1;
                continue;
            }
        }
        i += 1;
    }
    calls
}

/// Index of the `)` matching the `(` at `open`, quote-aware.
fn matching_paren(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_string: Option<char> = None;
    let mut i = open;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = in_string {
            if c == '\\' {
                i += 1;
            } else if c == q {
                in_string = None;
            }
        } else {
            match c {
                '"' | '\'' => in_string = Some(c),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Split `args` on top-level commas (quote/paren/bracket-aware), dropping
/// empty arguments. Use [`split_top_level_commas_keep_empty`] when the
/// position of each argument matters.
fn split_top_level_commas(args: &str) -> Vec<String> {
    split_top_level_commas_keep_empty(args)
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect()
}

/// Split `args` on top-level commas (quote/paren/bracket-aware), keeping
/// empty arguments. R allows an argument to be left out entirely, e.g. the
/// `middle` in `person("Jane", "Doe", , "jane@x.com")`, and such a hole still
/// counts when matching the remaining arguments to `person()`'s parameters.
fn split_top_level_commas_keep_empty(args: &str) -> Vec<String> {
    let chars: Vec<char> = args.chars().collect();
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut in_string: Option<char> = None;
    let mut start = 0;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = in_string {
            if c == '\\' {
                i += 1;
            } else if c == q {
                in_string = None;
            }
        } else {
            match c {
                '"' | '\'' => in_string = Some(c),
                '(' | '[' => depth += 1,
                ')' | ']' => depth -= 1,
                ',' if depth == 0 => {
                    parts.push(chars[start..i].iter().collect::<String>());
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    parts.push(chars[start..].iter().collect::<String>());
    parts.into_iter().map(|s| s.trim().to_string()).collect()
}

/// Split `s` on the first top-level `key = value` assignment (not `==`, and
/// not inside a string literal, nor inside parens or brackets, so a nested
/// call's own named arguments do not count). Returns `None` if there isn't
/// one.
fn split_top_level_eq(s: &str) -> Option<(String, String)> {
    let chars: Vec<char> = s.chars().collect();
    let mut in_string: Option<char> = None;
    let mut depth = 0i32;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = in_string {
            if c == '\\' {
                i += 1;
            } else if c == q {
                in_string = None;
            }
        } else if c == '"' || c == '\'' {
            in_string = Some(c);
        } else if c == '(' || c == '[' {
            depth += 1;
        } else if c == ')' || c == ']' {
            depth -= 1;
        } else if c == '=' && depth == 0 {
            let next_is_eq = chars.get(i + 1) == Some(&'=');
            let prev_is_cmp = i > 0 && matches!(chars[i - 1], '!' | '<' | '>' | '=');
            if !next_is_eq && !prev_is_cmp {
                return Some((chars[..i].iter().collect(), chars[i + 1..].iter().collect()));
            }
        }
        i += 1;
    }
    None
}

/// Unquote a simple R string literal (`"foo"` or `'foo'`), or `None` if `s`
/// (after trimming) isn't one.
fn unquote(s: &str) -> Option<String> {
    let s = s.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let q = bytes[0] as char;
    if (q == '"' || q == '\'') && bytes[bytes.len() - 1] as char == q {
        let inner = &s[1..s.len() - 1];
        return Some(
            inner
                .replace(&format!("\\{}", q), &q.to_string())
                .replace("\\\\", "\\"),
        );
    }
    None
}

/// Parse a `role = ...` value: a single quoted string, or `c("aut", "cre")`.
fn parse_string_list(value: &str) -> Vec<String> {
    let value = value.trim();
    if let Some(inner) = value.strip_prefix("c(").and_then(|v| v.strip_suffix(')')) {
        split_top_level_commas(inner)
            .iter()
            .filter_map(|p| unquote(p))
            .collect()
    } else if let Some(s) = unquote(value) {
        vec![s]
    } else {
        vec![]
    }
}

/// The parts of a `person()` `comment`, see [`parse_comment`].
#[derive(Debug, Default, PartialEq)]
struct PersonComment {
    orcid: Option<String>,
    ror: Option<String>,
    rest: Option<AuthorComment>,
}

/// Parse a `comment = ...` value: a plain string, `c(ORCID = "...")`, a bare
/// `ORCID = "..."`, or a mix, e.g. `c("Author of x", ORCID = "...",
/// affiliation = "Uni X")`. `ORCID` and `ROR` go to their own fields, all
/// other entries to [`AuthorComment`]. Only an entry that is not a string
/// literal is dropped, with a warning.
fn parse_comment(value: &str) -> PersonComment {
    let value = value.trim();
    let inner = value
        .strip_prefix("c(")
        .and_then(|v| v.strip_suffix(')'))
        .unwrap_or(value);
    let mut result = PersonComment::default();
    let mut text: Vec<String> = vec![];
    let mut named: Vec<(String, String)> = vec![];
    for part in split_top_level_commas(inner) {
        let (key, val) = match split_top_level_eq(&part) {
            Some((key, val)) => {
                let key = key.trim();
                let key = unquote(key)
                    .or_else(|| key.strip_prefix('`')?.strip_suffix('`').map(str::to_string))
                    .unwrap_or_else(|| key.to_string());
                (Some(key), val)
            }
            None => (None, part.clone()),
        };
        let Some(val) = unquote(&val) else {
            OUTPUT.warn(&format!(
                "Dropping Authors@R comment entry `{}`, it is not a string",
                part
            ));
            continue;
        };
        match key {
            None => text.push(val),
            Some(key) => match key.to_uppercase().as_str() {
                "ORCID" if result.orcid.is_none() => result.orcid = Some(val),
                "ROR" if result.ror.is_none() => result.ror = Some(val),
                _ => named.push((key, val)),
            },
        }
    }
    result.rest = AuthorComment::from_entries(text, named);
    result
}

/// R's `person()` parameters, in signature order. Positional arguments are
/// matched against the ones that were not supplied by name, so
/// `person("Jane", "Doe", , "jane@x.com", role = "cre")` puts `"jane@x.com"`
/// in `email`: `role` is named, and the empty third argument uses up
/// `middle`.
const PERSON_PARAMS: [&str; 8] = [
    "given", "family", "middle", "email", "role", "comment", "first", "last",
];

/// Parse one `person(...)` call's argument text into an [`Author`].
fn parse_person_call(args: &str) -> Result<Author, String> {
    let mut given: Option<String> = None;
    let mut family: Option<String> = None;
    let mut middle: Option<String> = None;
    let mut email: Option<String> = None;
    let mut roles: Vec<String> = vec![];
    let mut orcid: Option<String> = None;
    let mut ror: Option<String> = None;
    let mut comment: Option<AuthorComment> = None;
    let mut named: Vec<(String, String)> = vec![];
    // `None` for an argument that was left out, e.g. the `middle` in
    // `person("Jane", "Doe", , "jane@x.com")`. It still uses up a position.
    let mut positional: Vec<Option<String>> = vec![];

    for part in split_top_level_commas_keep_empty(args) {
        if part.is_empty() {
            positional.push(None);
        } else if let Some((key, value)) = split_top_level_eq(&part) {
            named.push((key.trim().to_string(), value.trim().to_string()));
        } else {
            positional.push(Some(part));
        }
    }

    // Match the positional arguments to the parameters that no named
    // argument claimed, in signature order.
    let mut matched = named.clone();
    let mut positional = positional.into_iter();
    for param in PERSON_PARAMS {
        if named.iter().any(|(key, _)| key == param) {
            continue;
        }
        match positional.next() {
            Some(Some(value)) => matched.push((param.to_string(), value)),
            Some(None) => {}
            None => break,
        }
    }

    for (key, value) in matched {
        match key.as_str() {
            "given" | "first" => given = unquote(&value),
            "family" | "last" => family = unquote(&value),
            "middle" => middle = unquote(&value),
            "email" => email = unquote(&value),
            "role" => roles = parse_string_list(&value),
            "comment" => {
                let parsed = parse_comment(&value);
                orcid = orcid.or(parsed.orcid);
                ror = ror.or(parsed.ror);
                comment = comment.or(parsed.rest);
            }
            _ => {}
        }
    }

    let non_empty = |part: Option<String>| part.filter(|p| !p.trim().is_empty());
    let (given, family, middle) = (non_empty(given), non_empty(family), non_empty(middle));
    if given.is_none() && family.is_none() && middle.is_none() {
        return Err(format!("no name found in person({})", args));
    }

    Ok(Author {
        given,
        family,
        middle,
        name: None,
        email,
        roles,
        orcid,
        ror,
        comment,
    })
}

/// A dependency value: either a bare version string (`"^1.2"`) or a table with
/// a source/flags. Untagged so both spellings parse.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum Dependency {
    Version(String),
    Detailed(Box<DepTable>),
}

/// The table form of a dependency (`{ version = ..., git = ..., attach = ... }`).
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct DepTable {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    // A direct http(s) link to a package source archive (`.tar.gz`/`.tgz`/
    // `.zip`), downloaded and extracted instead of cloned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    // The expected sha256 of a `url` dependency's downloaded archive, for
    // integrity verification and reproducibility -- a URL, unlike a git
    // commit, is not inherently content-addressed. Optional; when absent,
    // whatever the URL currently serves is trusted and its sha256 is
    // recorded in the lockfile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    // The package reference, kept verbatim, in whatever syntax it was written
    // in (`tidyverse/tidytemplate`, `gitlab::group/project`, `url::https://...`).
    // Written by the `Config/Needs/*` import, which has no way to tell what
    // kind of reference an entry is, and written back out unchanged by
    // `rig proj export`.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub ref_: Option<String>,
    // A subdirectory of `git`/`url` the package lives in, e.g. a monorepo
    // package at `<repo>/subdir`, or a package archive wrapped in a
    // differently-named top-level directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdir: Option<String>,
    // A GitHub pull request number (`owner/repo#41`). GitHub sources only,
    // resolved to a commit at fetch time; kept here so a later re-lock can
    // re-resolve the PR's current head instead of the sha it last resolved to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u32>,
    // `owner/repo@*release`: track the repository's latest release instead of
    // a fixed ref. GitHub sources only, same re-resolution reasoning as `pr`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enhances: Option<bool>,
    #[serde(
        rename = "vignette-builder",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub vignette_builder: Option<bool>,
}

impl DepTable {
    /// Whether the package comes from git, a URL or a local path, instead of
    /// a package repository.
    pub fn has_other_source(&self) -> bool {
        self.git.is_some() || self.url.is_some() || self.path.is_some()
    }
}

/// A `[dependency-groups.<name>]` entry: package specs plus an optional
/// `include-groups` list that pulls in other groups.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct Group {
    #[serde(
        rename = "include-groups",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub include_groups: Vec<String>,
    #[serde(flatten)]
    pub dependencies: BTreeMap<String, Dependency>,
}

/// One `[[repository]]`. Array order is precedence (first = highest).
///
/// An entry is a CRAN-like package repository at `url`, or one of the two
/// built-in repositories: CRAN, named [`CRAN_REPOSITORY_NAME`], and
/// Bioconductor, named [`BIOC_REPOSITORY_NAME`]. Both are on without an
/// entry, an entry turns one off with `enabled = false`, pins
/// Bioconductor's `version`, puts the built-in repository at its place in
/// the order, or gives it a `url`, e.g. of an internal Package Manager, that
/// is used instead of the public one. `explicit = true` makes a
/// repository serve only the dependencies pinned to it with
/// `{ repository = "<name>" }`. `type` gives the type of a repository with a
/// `url`, it is detected if not given, and `extend = false` turns off the
/// extended metadata of a repository. See [`Rproj::check_repositories`].
#[derive(Serialize, Deserialize, Debug, Default, Clone, PartialEq)]
pub struct Repository {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub repo_type: Option<RepoType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extend: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit: Option<bool>,
}

/// The name of the built-in Bioconductor entry of `[[repository]]`.
pub const BIOC_REPOSITORY_NAME: &str = "bioc";

/// The name of the built-in CRAN entry of `[[repository]]`.
pub const CRAN_REPOSITORY_NAME: &str = "cran";

impl Repository {
    /// A package repository at `url`.
    pub fn at_url(name: &str, url: &str) -> Repository {
        Repository {
            name: name.to_string(),
            url: Some(url.to_string()),
            ..Default::default()
        }
    }

    /// The entry of a built-in repository, with no settings.
    pub fn builtin(name: &str) -> Repository {
        Repository {
            name: name.to_string(),
            ..Default::default()
        }
    }

    /// The entry of a built-in repository, turned off.
    pub fn disabled(name: &str) -> Repository {
        Repository {
            enabled: Some(false),
            ..Repository::builtin(name)
        }
    }

    /// Whether this is the built-in Bioconductor entry.
    pub fn is_bioc(&self) -> bool {
        self.name.eq_ignore_ascii_case(BIOC_REPOSITORY_NAME)
    }

    /// Whether this is the built-in CRAN entry.
    pub fn is_cran(&self) -> bool {
        self.name.eq_ignore_ascii_case(CRAN_REPOSITORY_NAME)
    }

    /// Whether this is one of the built-in entries, CRAN or Bioconductor.
    pub fn is_builtin(&self) -> bool {
        self.is_cran() || self.is_bioc()
    }

    /// Whether the repository is used, i.e. not turned off.
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Whether the repository only serves the dependencies pinned to it.
    pub fn is_explicit(&self) -> bool {
        self.explicit.unwrap_or(false)
    }

    /// Whether the extended metadata of the repository is used, if it has
    /// one.
    pub fn is_extended(&self) -> bool {
        self.extend.unwrap_or(true)
    }
}

/// `[build]` — package build flags.
#[derive(Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct Build {
    #[serde(
        rename = "byte-compile",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub byte_compile: Option<bool>,
    #[serde(
        rename = "needs-compilation",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub needs_compilation: Option<bool>,
    #[serde(rename = "lazy-data", default, skip_serializing_if = "Option::is_none")]
    pub lazy_data: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub biarch: Option<bool>,
    #[serde(
        rename = "keep-source",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub keep_source: Option<bool>,
}

impl Build {
    /// The `DESCRIPTION` field of each `[build]` flag, in the order
    /// `rig proj export` writes them.
    pub const DESCRIPTION_FIELDS: [&'static str; 5] = [
        "ByteCompile",
        "NeedsCompilation",
        "LazyData",
        "Biarch",
        "KeepSource",
    ];

    fn flag_mut(&mut self, field: &str) -> Option<&mut Option<bool>> {
        match field {
            "ByteCompile" => Some(&mut self.byte_compile),
            "NeedsCompilation" => Some(&mut self.needs_compilation),
            "LazyData" => Some(&mut self.lazy_data),
            "Biarch" => Some(&mut self.biarch),
            "KeepSource" => Some(&mut self.keep_source),
            _ => None,
        }
    }

    /// The set flags as `DESCRIPTION` fields, e.g. `("LazyData", "true")`.
    /// `NeedsCompilation` is written as `yes`/`no`, like `R CMD build`
    /// does, the others as `true`/`false`.
    pub fn description_fields(&self) -> Vec<(&'static str, &'static str)> {
        let flags = [
            self.byte_compile,
            self.needs_compilation,
            self.lazy_data,
            self.biarch,
            self.keep_source,
        ];
        Self::DESCRIPTION_FIELDS
            .iter()
            .zip(flags)
            .filter_map(|(&field, flag)| {
                let value = match (field, flag?) {
                    ("NeedsCompilation", true) => "yes",
                    ("NeedsCompilation", false) => "no",
                    (_, true) => "true",
                    (_, false) => "false",
                };
                Some((field, value))
            })
            .collect()
    }

    /// Set the flag of `DESCRIPTION` field `field` from its `value`. R
    /// reads these as logicals, so `yes`/`no` and `true`/`false` are
    /// accepted, in any case. Returns `false`, and changes nothing, if
    /// `field` is not a build flag or `value` is not a logical.
    pub fn set_description_field(&mut self, field: &str, value: &str) -> bool {
        let value = match value.trim().to_lowercase().as_str() {
            "yes" | "true" => true,
            "no" | "false" => false,
            _ => return false,
        };
        match self.flag_mut(field) {
            Some(flag) => {
                *flag = Some(value);
                true
            }
            None => false,
        }
    }
}

/// One `[[bin]]` — a named entry-point script run via `rig run <name>`.
#[derive(Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct Bin {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// `[workspace]` — a cargo-style monorepo of member manifests.
#[derive(Serialize, Deserialize, Debug, Default, PartialEq)]
pub struct Workspace {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dependencies: BTreeMap<String, Dependency>,
}

impl Rproj {
    /// The minimal skeleton written by `rig proj init`: a `[project]` with the
    /// given name and a single R dependency.
    pub fn minimal(name: &str) -> Self {
        let mut dependencies = BTreeMap::new();
        dependencies.insert("R".to_string(), Dependency::Version(">= 4.1".to_string()));
        Rproj {
            project: Project {
                name: name.to_string(),
                version: "0.1.0".to_string(),
                type_: Some("project".to_string()),
                ..Default::default()
            },
            dependencies,
            ..Default::default()
        }
    }

    /// Same as [`Rproj::minimal`], but with the R requirement taken from the
    /// R version the project is being created for.
    ///
    /// The requirement is `>= <major>.<minor>`, not the patch level: a
    /// project practically never means "at least this patch release", and
    /// `rproj.lock` records the exact version anyway.
    pub fn minimal_for_r(name: &str, r_version: &str) -> Result<Self, Box<dyn Error>> {
        let minor = minor_r_version(r_version)?;
        let mut manifest = Rproj::minimal(name);
        manifest.dependencies.insert(
            "R".to_string(),
            Dependency::Version(format!(">= {}", minor)),
        );
        Ok(manifest)
    }

    /// Merge a DESCRIPTION-derived `Package`'s dependencies into this
    /// manifest, upserting entries (an existing entry for the same package
    /// name is overwritten). `Depends`/`Imports` land in `[dependencies]`
    /// (`Depends` marked with `attach = true`, except for `R` itself, which
    /// stays a plain version string); `LinkingTo` also lands in
    /// `[linking-dependencies]` (a package can be in both tables at once,
    /// e.g. `Rcpp` in both `Imports` and `LinkingTo`); `Suggests`/`Enhances`
    /// land in `[dependency-groups.dev]` / `[dependency-groups.enhances]`.
    pub fn merge_description(&mut self, pkg: &DcfPackage) {
        for dep in pkg.dependencies.dependencies.iter() {
            let version_str = format_constraints(&dep.constraints);
            let hard = dep.types.contains(&RDepType::Depends)
                || dep.types.contains(&RDepType::Imports)
                || dep.types.contains(&RDepType::LinkingTo);

            if dep.types.contains(&RDepType::Depends) || dep.types.contains(&RDepType::Imports) {
                let value = if dep.name != "R" && dep.types.contains(&RDepType::Depends) {
                    Dependency::Detailed(Box::new(DepTable {
                        version: Some(version_str.clone()),
                        attach: Some(true),
                        ..Default::default()
                    }))
                } else {
                    Dependency::Version(version_str.clone())
                };
                self.dependencies.insert(dep.name.clone(), value);
            }

            if dep.types.contains(&RDepType::LinkingTo) {
                self.linking_dependencies
                    .insert(dep.name.clone(), Dependency::Version(version_str.clone()));
            }

            if !hard {
                if dep.types.contains(&RDepType::Suggests) {
                    self.dependency_groups
                        .entry("dev".to_string())
                        .or_default()
                        .dependencies
                        .insert(dep.name.clone(), Dependency::Version(version_str.clone()));
                }
                if dep.types.contains(&RDepType::Enhances) {
                    self.dependency_groups
                        .entry("enhances".to_string())
                        .or_default()
                        .dependencies
                        .insert(dep.name.clone(), Dependency::Version(version_str.clone()));
                }
            }
        }
    }

    /// Check the `[[repository]]` entries: the built-in
    /// [`CRAN_REPOSITORY_NAME`] and [`BIOC_REPOSITORY_NAME`] entries may have
    /// a `url`, only the Bioconductor entry has a `version`, every other entry
    /// has a `url` and no `version` or `enabled`. No `url` has a password.
    /// Names are unique. A dependency with a `repository` pin has no git,
    /// URL or local source.
    /// Whether the pinned repository exists is checked later, see
    /// [`crate::proj_repos::ProjRepos`]: in a workspace the repositories are
    /// the root's.
    pub fn check_repositories(&self) -> Result<(), Box<dyn Error>> {
        let mut seen: Vec<&str> = vec![];
        for repo in &self.repository {
            if seen.iter().any(|n| n.eq_ignore_ascii_case(&repo.name)) {
                bail!("`[[repository]]` `{}` appears more than once", repo.name);
            }
            seen.push(&repo.name);
            if repo
                .url
                .as_deref()
                .is_some_and(crate::auth::url_has_password)
            {
                bail!(
                    "the `url` of `[[repository]]` `{}` must not include a password, \
                     see `rig auth --help` for other ways to give one",
                    repo.name
                );
            }
            if repo.is_builtin() {
                if repo.is_cran() && repo.version.is_some() {
                    bail!(
                        "`[[repository]]` `{}` cannot have a `version`, only the `{}` entry can",
                        repo.name,
                        BIOC_REPOSITORY_NAME
                    );
                }
            } else {
                if repo.url.is_none() {
                    bail!("`[[repository]]` `{}` needs a `url`", repo.name);
                }
                if repo.version.is_some() || repo.enabled.is_some() {
                    bail!(
                        "`[[repository]]` `{}` cannot have a `version` or `enabled`, \
                         only the `{}` and `{}` entries can",
                        repo.name,
                        CRAN_REPOSITORY_NAME,
                        BIOC_REPOSITORY_NAME
                    );
                }
            }
        }
        for (pkg, table) in self.dependency_tables() {
            if table.repository.is_none() {
                continue;
            }
            if table.has_other_source() {
                bail!(
                    "Dependency `{}` has both a `repository` and a git, URL or local source",
                    pkg
                );
            }
        }
        Ok(())
    }

    /// Every dependency table of the manifest, with the name of its package:
    /// `[dependencies]`, `[linking-dependencies]`, every
    /// `[dependency-groups.*]` and every `[optional-dependencies.*]`. Only the
    /// table form, a bare version string has no settings.
    pub fn dependency_tables(&self) -> Vec<(&String, &DepTable)> {
        std::iter::once(&self.dependencies)
            .chain(std::iter::once(&self.linking_dependencies))
            .chain(self.dependency_groups.values().map(|g| &g.dependencies))
            .chain(self.optional_dependencies.values())
            .flat_map(|deps| deps.iter())
            .filter_map(|(name, dep)| match dep {
                Dependency::Detailed(table) => Some((name, &**table)),
                Dependency::Version(_) => None,
            })
            .collect()
    }

    /// The dependencies pinned to a repository with `{ repository = "<name>" }`,
    /// package name to repository name. A package pinned in more than one
    /// table to different repositories is an error.
    pub fn repository_pins(&self) -> Result<BTreeMap<String, String>, Box<dyn Error>> {
        let mut pins: BTreeMap<String, String> = BTreeMap::new();
        for (pkg, table) in self.dependency_tables() {
            let Some(name) = &table.repository else {
                continue;
            };
            if let Some(other) = pins.get(pkg) {
                if !other.eq_ignore_ascii_case(name) {
                    bail!(
                        "Dependency `{}` is pinned to two repositories, `{}` and `{}`",
                        pkg,
                        other,
                        name
                    );
                }
                continue;
            }
            pins.insert(pkg.clone(), name.clone());
        }
        Ok(pins)
    }

    /// The `exclude-newer` setting of `[tool.rig]`: hide CRAN versions
    /// published after this date (or span) from the solver, see
    /// [`crate::exclude_newer`].
    pub fn exclude_newer(&self) -> Result<Option<ExcludeNewerSpec>, Box<dyn Error>> {
        let Some(value) = self.tool.get("rig").and_then(|t| t.get("exclude-newer")) else {
            return Ok(None);
        };
        let Some(value) = value.as_str() else {
            bail!("`exclude-newer` in `[tool.rig]` must be a string, e.g. \"2025-06-01\"");
        };
        Ok(Some(value.parse()?))
    }

    /// The `exclude-newer` setting of `[tool.rig]` if it is set, else the
    /// user setting, see [`crate::exclude_newer::config_exclude_newer`].
    pub fn exclude_newer_or_config(&self) -> Result<Option<ExcludeNewerSpec>, Box<dyn Error>> {
        match self.exclude_newer()? {
            Some(spec) => Ok(Some(spec)),
            None => crate::exclude_newer::config_exclude_newer(),
        }
    }

    /// The `platforms` setting of `[tool.rig]`: the platforms `rig proj lock`
    /// solves for, instead of the default set. Each one is a platform string,
    /// see [`crate::platform::parse_platform_string`], or `source`.
    pub fn platforms(&self) -> Result<Option<Vec<String>>, Box<dyn Error>> {
        let Some(value) = self.tool.get("rig").and_then(|t| t.get("platforms")) else {
            return Ok(None);
        };
        let must = "`platforms` in `[tool.rig]` must be a list of platform \
                    strings, e.g. [\"aarch64-apple-darwin\", \"x86_64-w64-mingw32\"]";
        let Some(list) = value.as_array() else {
            bail!("{}", must);
        };
        let mut platforms = vec![];
        for item in list {
            let Some(platform) = item.as_str() else {
                bail!("{}", must);
            };
            if platform != "source" {
                if let Err(e) = crate::platform::parse_platform_string(platform) {
                    bail!("Invalid platform in `platforms` in `[tool.rig]`: {}", e);
                }
            }
            platforms.push(platform.to_string());
        }
        Ok(Some(platforms))
    }

    /// The `r-versions` setting of `[tool.rig]`: the R versions `rig proj
    /// lock` solves for, instead of picking one. Each one is anything
    /// `--r-version` takes, e.g. `4.5`, `4.5.1` or `release`.
    pub fn r_versions(&self) -> Result<Option<Vec<String>>, Box<dyn Error>> {
        let Some(value) = self.tool.get("rig").and_then(|t| t.get("r-versions")) else {
            return Ok(None);
        };
        let must = "`r-versions` in `[tool.rig]` must be a non-empty list of R \
                    versions, e.g. [\"4.5\", \"4.6\"]";
        let Some(list) = value.as_array() else {
            bail!("{}", must);
        };
        let mut versions = vec![];
        for item in list {
            match item.as_str() {
                Some(version) if !version.trim().is_empty() => {
                    versions.push(version.trim().to_string())
                }
                _ => bail!("{}", must),
            }
        }
        if versions.is_empty() {
            bail!("{}", must);
        }
        Ok(Some(versions))
    }

    /// Set `platforms` in `[tool.rig]`, see [`Rproj::platforms`].
    pub fn set_platforms(&mut self, platforms: &[String]) {
        let list = platforms
            .iter()
            .map(|p| toml::Value::String(p.clone()))
            .collect();
        self.tool
            .entry("rig".to_string())
            .or_default()
            .insert("platforms".to_string(), toml::Value::Array(list));
    }

    /// Set `r-versions` in `[tool.rig]`, see [`Rproj::r_versions`].
    pub fn set_r_versions(&mut self, versions: &[String]) {
        let list = versions
            .iter()
            .map(|v| toml::Value::String(v.clone()))
            .collect();
        self.tool
            .entry("rig".to_string())
            .or_default()
            .insert("r-versions".to_string(), toml::Value::Array(list));
    }

    /// The `prefer-binary` setting of `[tool.rig]`, as the number of newest
    /// versions the solver considers, like `--prefer-binary=<n>`: `true` is
    /// the default number, [`PREFER_BINARY_DEFAULT`], `false` or `0` turns it
    /// off (`None`).
    pub fn prefer_binary(&self) -> Result<Option<usize>, Box<dyn Error>> {
        let Some(value) = self.tool.get("rig").and_then(|t| t.get("prefer-binary")) else {
            return Ok(None);
        };
        match value {
            toml::Value::Boolean(true) => Ok(Some(PREFER_BINARY_DEFAULT)),
            toml::Value::Boolean(false) => Ok(None),
            toml::Value::Integer(n) if *n >= 0 => Ok(prefer_binary_lookback(*n as usize)),
            _ => bail!(
                "`prefer-binary` in `[tool.rig]` must be `true`, `false` or a \
                 non-negative number, e.g. 5"
            ),
        }
    }

    /// Whether `[tool.rig]` has a `prefer-binary` setting, even `false`.
    pub fn sets_prefer_binary(&self) -> bool {
        self.tool
            .get("rig")
            .and_then(|t| t.get("prefer-binary"))
            .is_some()
    }

    /// The `prefer-binary` setting of `[tool.rig]` if it is set, else the
    /// user setting, see [`config_prefer_binary`]. So `prefer-binary =
    /// false` in the manifest turns off a user setting.
    pub fn prefer_binary_or_config(&self) -> Result<Option<usize>, Box<dyn Error>> {
        if self.sets_prefer_binary() {
            self.prefer_binary()
        } else {
            config_prefer_binary()
        }
    }

    /// The `description-field-order` setting of `[tool.rig]`: the order of
    /// the fields of the `DESCRIPTION` file `rig proj import` read, which
    /// [`Rproj::to_description`] restores. Empty if it is not set. A value
    /// that is not a list of strings is ignored with a warning, since it only
    /// affects the look of the generated `DESCRIPTION`.
    pub fn description_field_order(&self) -> Vec<String> {
        let Some(value) = self
            .tool
            .get("rig")
            .and_then(|t| t.get(DESCRIPTION_FIELD_ORDER_KEY))
        else {
            return vec![];
        };
        let fields: Option<Vec<String>> = value
            .as_array()
            .and_then(|list| list.iter().map(|v| v.as_str().map(String::from)).collect());
        fields.unwrap_or_else(|| {
            OUTPUT.warn(&format!(
                "Ignoring `{}` in `[tool.rig]`, it must be a list of DESCRIPTION field names",
                DESCRIPTION_FIELD_ORDER_KEY
            ));
            vec![]
        })
    }

    /// Set `description-field-order` in `[tool.rig]`, see
    /// [`Rproj::description_field_order`].
    pub fn set_description_field_order(&mut self, fields: &[String]) {
        let list = fields
            .iter()
            .map(|f| toml::Value::String(f.clone()))
            .collect();
        self.tool.entry("rig".to_string()).or_default().insert(
            DESCRIPTION_FIELD_ORDER_KEY.to_string(),
            toml::Value::Array(list),
        );
    }

    /// Set `prefer-binary` in `[tool.rig]`, from a `--prefer-binary=<n>`
    /// number, see [`prefer_binary_toml_value`].
    pub fn set_prefer_binary(&mut self, n: usize) {
        self.tool
            .entry("rig".to_string())
            .or_default()
            .insert("prefer-binary".to_string(), prefer_binary_toml_value(n));
    }

    /// [`Rproj::set_prefer_binary`] on the ORIGINAL on-disk document, see
    /// [`Rproj::doc_set_dependency`].
    pub fn doc_set_prefer_binary(doc: &mut toml_edit::DocumentMut, n: usize) {
        let item = Self::config_value_to_item(&prefer_binary_toml_value(n));
        Self::doc_get_or_create_table(doc, &["tool", "rig"]).insert("prefer-binary", item);
    }

    /// Merge a DESCRIPTION's `Config/Needs/*` fields into this manifest's
    /// dependency groups: `Config/Needs/website` becomes
    /// `[dependency-groups.website]`. `needs` holds one `(group name, raw
    /// field value)` pair per field, the group name being what follows
    /// `Config/Needs/`.
    ///
    /// A field's value is a comma-separated list of package references, and
    /// unlike a `DESCRIPTION` dependency field it is not restricted to
    /// package names: `tidyverse/tidytemplate` and other `pak` reference
    /// syntaxes are common. An entry that is a plain package name (with an
    /// optional version constraint) becomes an ordinary version requirement.
    /// A `git`/GitHub reference (the same syntax `Remotes:` uses, see
    /// [`crate::pkgsource::parse_pkg_source`]) becomes a [`DepTable`] with a
    /// `git` field, exactly like [`crate::proj::dep_table_from_remote`] builds
    /// for a `Remotes:` entry. A `bioc::<package>` entry is the same as
    /// `<package>`, see [`crate::pkgsource::strip_bioc_prefix`]. Anything
    /// else (`bitbucket::`,
    /// `gitlab::`, ...) is not a reference this crate resolves, so it is kept
    /// verbatim in [`DepTable::ref_`], and [`Rproj::to_description`] writes it
    /// back unchanged.
    ///
    /// A field with an empty value creates an empty group, so that it, too,
    /// round-trips.
    ///
    /// This only ever handles a plain `Config/Needs/<name>` field, i.e. one
    /// that maps to `[dependency-groups.<name>]`. `Config/Needs/Optional/<name>`
    /// -- which maps to `[optional-dependencies.<name>]` instead -- is
    /// handled separately by [`Rproj::merge_optional_dependencies`].
    pub fn merge_config_needs(&mut self, needs: &[(String, String)]) {
        for (group_name, value) in needs.iter() {
            if DESCRIPTION_DEP_GROUPS.contains(&group_name.as_str()) {
                OUTPUT.warn(&format!(
                    "Config/Needs/{} is merged into the `{}` dependency group, \
                     which `rig proj export` writes as a DESCRIPTION dependency \
                     field, not as Config/Needs/{}",
                    group_name, group_name, group_name
                ));
            }
            let group = self
                .dependency_groups
                .entry(group_name.clone())
                .or_default();
            for entry in value.split(',') {
                let entry = entry.trim();
                if entry.is_empty() {
                    continue;
                }
                let (name, dep) = config_needs_entry(entry);
                group.dependencies.insert(name, dep);
            }
        }
    }

    /// Merge a DESCRIPTION's `Config/Needs/Optional/*` fields into this
    /// manifest's `[optional-dependencies.*]` extras: `Config/Needs/Optional/viz`
    /// becomes `[optional-dependencies.viz]`. Otherwise identical to
    /// [`Rproj::merge_config_needs`] -- see its docs for `needs`'s shape and
    /// how each entry's value is parsed -- just targeting
    /// `optional_dependencies` instead of `dependency_groups`.
    pub fn merge_optional_dependencies(&mut self, needs: &[(String, String)]) {
        for (group_name, value) in needs.iter() {
            if DESCRIPTION_DEP_GROUPS.contains(&group_name.as_str()) {
                OUTPUT.warn(&format!(
                    "Config/Needs/Optional/{} is merged into the `{}` \
                     dependency group, which `rig proj export` writes as a \
                     DESCRIPTION dependency field, not as \
                     Config/Needs/Optional/{}",
                    group_name, group_name, group_name
                ));
            }
            let group = self
                .optional_dependencies
                .entry(group_name.clone())
                .or_default();
            for entry in value.split(',') {
                let entry = entry.trim();
                if entry.is_empty() {
                    continue;
                }
                let (name, dep) = config_needs_entry(entry);
                group.insert(name, dep);
            }
        }
    }

    /// Merge a DESCRIPTION's `Config/<group>/<key>` fields, other than
    /// `Config/Needs/*` (handled by [`Rproj::merge_config_needs`] instead),
    /// into `[config.<group>]` tables: `Config/testthat/edition: 3` becomes
    /// `edition = 3` under `[config.testthat]`. `entries` holds one `(group,
    /// key, raw field value)` triple per field.
    ///
    /// A value that parses as an integer or as `true`/`false` becomes a TOML
    /// integer or boolean; anything else is kept as a string.
    pub fn merge_config(&mut self, entries: &[(String, String, String)]) {
        for (group, key, value) in entries.iter() {
            self.config
                .entry(group.clone())
                .or_default()
                .insert(key.clone(), parse_config_value(value));
        }
    }

    /// Add a dependency to the manifest, or update it if the manifest lists it
    /// already. `dev` puts it in the `dev` dependency group (the group
    /// `rig proj import` imports `Suggests` into) instead of
    /// `[dependencies]`.
    ///
    /// Returns the version requirement the entry had before, if any, so the
    /// caller can tell "added" from "updated". An entry that names a source
    /// (`{ git = ... }`) or sets a flag (`attach = true`) keeps those, only
    /// its version requirement is replaced.
    pub fn add_dependency(&mut self, name: &str, version: &str, dev: bool) -> Option<String> {
        let table = if dev {
            &mut self
                .dependency_groups
                .entry("dev".to_string())
                .or_default()
                .dependencies
        } else {
            &mut self.dependencies
        };

        let (previous, value) = match table.get(name) {
            Some(Dependency::Version(old)) => {
                (Some(old.clone()), Dependency::Version(version.to_string()))
            }
            Some(Dependency::Detailed(old)) => {
                let mut new = old.clone();
                new.version = Some(version.to_string());
                (
                    Some(old.version.clone().unwrap_or_else(|| "*".to_string())),
                    Dependency::Detailed(new),
                )
            }
            None => (None, Dependency::Version(version.to_string())),
        };

        table.insert(name.to_string(), value);
        previous
    }

    /// Add (or replace) a git/GitHub/url-sourced dependency: a [`DepTable`]
    /// with `git` or `url` set, pinned by commit or archive rather than by
    /// version range. Mirrors [`Rproj::add_dependency`]'s dev/group
    /// placement.
    ///
    /// If the manifest already lists this package, its version requirement
    /// (e.g. `Imports: pkgcache (>= 2.2.0)`) and, for a `Dependency::Detailed`
    /// entry (e.g. `merge_description` set `attach = true` for a `Depends`
    /// entry), its `attach`/`enhances`/`vignette-builder` flags are kept --
    /// switching a dependency's source shouldn't drop its version constraint
    /// or reset those flags.
    pub fn add_remote_dependency(&mut self, name: &str, mut table: DepTable, dev: bool) {
        let group = if dev {
            &mut self
                .dependency_groups
                .entry("dev".to_string())
                .or_default()
                .dependencies
        } else {
            &mut self.dependencies
        };
        match group.get(name) {
            Some(Dependency::Detailed(old)) => {
                table.version = old.version.clone();
                table.attach = old.attach;
                table.enhances = old.enhances;
                table.vignette_builder = old.vignette_builder;
            }
            Some(Dependency::Version(old)) => {
                table.version = Some(old.clone());
            }
            None => {}
        }
        group.insert(name.to_string(), Dependency::Detailed(Box::new(table)));
    }

    /// Pin the dependency `name` to repository `repository`, see
    /// [`DepTable::repository`]. `dev` is the same as for
    /// [`Rproj::add_dependency`]. Nothing happens if there is no such
    /// dependency.
    pub fn pin_dependency(&mut self, name: &str, dev: bool, repository: &str) {
        let table = if dev {
            match self.dependency_groups.get_mut("dev") {
                Some(group) => &mut group.dependencies,
                None => return,
            }
        } else {
            &mut self.dependencies
        };
        if let Some(dep) = table.get_mut(name) {
            let mut new = match dep {
                Dependency::Version(v) => DepTable {
                    version: Some(v.clone()),
                    ..Default::default()
                },
                Dependency::Detailed(t) => (**t).clone(),
            };
            new.repository = Some(repository.to_string());
            *dep = Dependency::Detailed(Box::new(new));
        }
    }

    /// Append `repo` to the `[[repository]]` entries of the ORIGINAL on-disk
    /// document, mirroring a push to [`Rproj::repository`], so that the rest
    /// of the file stays as it is.
    pub fn doc_add_repository(
        doc: &mut toml_edit::DocumentMut,
        repo: &Repository,
    ) -> Result<(), Box<dyn Error>> {
        let item =
            doc.as_table_mut()
                .entry("repository")
                .or_insert(toml_edit::Item::ArrayOfTables(
                    toml_edit::ArrayOfTables::new(),
                ));
        let Some(array) = item.as_array_of_tables_mut() else {
            bail!("`repository` must be an array of tables, `[[repository]]`");
        };
        let mut table = toml_edit::Table::new();
        table.insert("name", toml_edit::value(repo.name.clone()));
        if let Some(url) = &repo.url {
            table.insert("url", toml_edit::value(url.clone()));
        }
        array.push(table);
        Ok(())
    }

    /// Whether the manifest lists a dependency by this name anywhere:
    /// `[dependencies]`, `[linking-dependencies]`, or any
    /// `[dependency-groups.*]` table.
    pub fn has_dependency(&self, name: &str) -> bool {
        self.dependencies.contains_key(name)
            || self.linking_dependencies.contains_key(name)
            || self
                .dependency_groups
                .values()
                .any(|group| group.dependencies.contains_key(name))
    }

    /// Remove a dependency from the manifest, wherever it is listed:
    /// `[dependencies]`, `[linking-dependencies]`, or any
    /// `[dependency-groups.*]` table.
    ///
    /// Returns the removed entry, if the name was found anywhere.
    pub fn remove_dependency(&mut self, name: &str) -> Option<Dependency> {
        if let Some(dep) = self.dependencies.remove(name) {
            return Some(dep);
        }
        if let Some(dep) = self.linking_dependencies.remove(name) {
            return Some(dep);
        }
        for group in self.dependency_groups.values_mut() {
            if let Some(dep) = group.dependencies.remove(name) {
                return Some(dep);
            }
        }
        None
    }

    /// Returns the table at `path` inside `doc` (e.g. `&["dependencies"]`,
    /// `&["dependency-groups", "dev"]`, `&["config", "testthat"]`),
    /// creating any missing table along the way. A newly created table that
    /// isn't the last path segment -- a grouping table like
    /// `dependency-groups` or `config`, which only ever holds named
    /// sub-tables -- is marked `set_implicit(true)` so it doesn't print its
    /// own redundant header, matching how `toml::to_string_pretty` already
    /// renders those tables.
    fn doc_get_or_create_table<'a>(
        doc: &'a mut toml_edit::DocumentMut,
        path: &[&str],
    ) -> &'a mut toml_edit::Table {
        let mut table: &mut toml_edit::Table = doc.as_table_mut();
        for (i, segment) in path.iter().enumerate() {
            let is_new = !table.contains_key(segment);
            let item = table
                .entry(segment)
                .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
            table = item
                .as_table_mut()
                .expect("dependency/config table path segments are always tables");
            if is_new && i + 1 < path.len() {
                table.set_implicit(true);
            }
        }
        table
    }

    /// Render a resolved [`Dependency`] the way [`Rproj::inline_dependencies`]
    /// renders one when regenerating the whole file: a bare value for
    /// `Version`, a one-line inline table for `Detailed`.
    fn dependency_to_item(dep: &Dependency) -> Result<toml_edit::Item, Box<dyn Error>> {
        match dep {
            Dependency::Version(v) => Ok(toml_edit::value(v.clone())),
            Dependency::Detailed(table) => {
                let mut tmp: toml_edit::DocumentMut = toml::to_string(table)?.parse()?;
                let mut inline = tmp.as_table_mut().clone().into_inline_table();
                inline.decor_mut().clear();
                for (mut k, v) in inline.iter_mut() {
                    k.leaf_decor_mut().clear();
                    v.decor_mut().clear();
                }
                Ok(toml_edit::value(inline))
            }
        }
    }

    /// Convert a scalar `[config.*]` value (string/int/bool; see
    /// [`parse_config_value`]) into a `toml_edit::Item`.
    fn config_value_to_item(value: &toml::Value) -> toml_edit::Item {
        match value {
            toml::Value::Integer(i) => toml_edit::value(*i),
            toml::Value::Boolean(b) => toml_edit::value(*b),
            toml::Value::String(s) => toml_edit::value(s.clone()),
            other => toml_edit::value(other.to_string()),
        }
    }

    /// Insert or update `name` in the document-level table at `path`
    /// (`&["dependencies"]`, `&["dependency-groups", "dev"]`, ...),
    /// mirroring [`Rproj::add_dependency`]/[`Rproj::add_remote_dependency`]
    /// on the ORIGINAL on-disk document, so any comment, blank-line
    /// grouping, or unmodeled table elsewhere in the file survives. A
    /// brand-new key is appended at the end of its table rather than
    /// inserted alphabetically (matching `BTreeMap` order would require
    /// moving existing keys, risking a misattached comment).
    pub fn doc_set_dependency(
        doc: &mut toml_edit::DocumentMut,
        path: &[&str],
        name: &str,
        value: &Dependency,
    ) -> Result<(), Box<dyn Error>> {
        let item = Self::dependency_to_item(value)?;
        Self::doc_get_or_create_table(doc, path).insert(name, item);
        Ok(())
    }

    /// Insert or update `key` in `[config.<group>]` of the ORIGINAL on-disk
    /// document, mirroring [`Rproj::merge_config`].
    pub fn doc_set_config(
        doc: &mut toml_edit::DocumentMut,
        group: &str,
        key: &str,
        value: &toml::Value,
    ) {
        let item = Self::config_value_to_item(value);
        Self::doc_get_or_create_table(doc, &["config", group]).insert(key, item);
    }

    /// Remove `name` from whichever of `[dependencies]`,
    /// `[linking-dependencies]`, or any `[dependency-groups.*]` table has it
    /// in the ORIGINAL on-disk document, mirroring
    /// [`Rproj::remove_dependency`]. Returns whether it was found and
    /// removed. A comment directly above the removed key is that key's
    /// leading decor in `toml_edit` and is removed along with it.
    pub fn doc_remove_dependency(doc: &mut toml_edit::DocumentMut, name: &str) -> bool {
        let root = doc.as_table_mut();
        if let Some(deps) = root.get_mut("dependencies").and_then(|t| t.as_table_mut()) {
            if deps.remove(name).is_some() {
                return true;
            }
        }
        if let Some(deps) = root
            .get_mut("linking-dependencies")
            .and_then(|t| t.as_table_mut())
        {
            if deps.remove(name).is_some() {
                return true;
            }
        }
        if let Some(groups) = root
            .get_mut("dependency-groups")
            .and_then(|t| t.as_table_mut())
        {
            for (_, group) in groups.iter_mut() {
                if let Some(group) = group.as_table_mut() {
                    if group.remove(name).is_some() {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Every dependency, anywhere in the manifest (`[dependencies]`,
    /// `[linking-dependencies]`, any `[dependency-groups.*]`), that has
    /// `git`, `url` or `path` set: the git/GitHub/url/local-sourced packages,
    /// for the pre-solve fetch that registers their real name/version/deps
    /// with the solver (see `crate::proj::register_git_sources`).
    ///
    /// A `path` is stored in `rproj.toml` relative to `root` (the manifest's
    /// own directory), so that the file stays portable when committed and
    /// checked out elsewhere -- see `crate::proj::relativize_to_root`. It is
    /// resolved back to an absolute path here, against `root`, before
    /// anything downstream (`crate::proj::resolve_git_sources`) reads it, so
    /// that code never has to know rig's working directory either.
    pub fn git_dependencies(&self, root: &Path) -> Vec<(String, DepTable)> {
        let mut out = vec![];
        let tables = std::iter::once(&self.dependencies)
            .chain(std::iter::once(&self.linking_dependencies))
            .chain(self.dependency_groups.values().map(|g| &g.dependencies))
            .chain(self.optional_dependencies.values());
        for table in tables {
            for (name, dep) in table.iter() {
                if let Dependency::Detailed(t) = dep {
                    if t.has_other_source() {
                        let mut t = (**t).clone();
                        if let Some(path) = &t.path {
                            let path = Path::new(path);
                            if path.is_relative() {
                                // Canonical, so it is the same path after a
                                // round trip through `rproj.lock`, which
                                // records it relative to the lock file, see
                                // `crate::proj::relative_local_paths`.
                                let joined = root.join(path);
                                let resolved = joined.canonicalize().unwrap_or(joined);
                                t.path = Some(resolved.display().to_string());
                            }
                        }
                        out.push((name.clone(), t));
                    }
                }
            }
        }
        out
    }

    /// The names of the `path` dependencies whose path is relative, so
    /// `rproj.lock` records them relative, too, see
    /// `crate::proj::relative_local_paths`.
    pub fn relative_path_dependencies(&self) -> Vec<String> {
        std::iter::once(&self.dependencies)
            .chain(std::iter::once(&self.linking_dependencies))
            .chain(self.dependency_groups.values().map(|g| &g.dependencies))
            .chain(self.optional_dependencies.values())
            .flat_map(|table| table.iter())
            .filter_map(|(name, dep)| match dep {
                Dependency::Detailed(t) => t
                    .path
                    .as_ref()
                    .filter(|p| Path::new(p).is_relative())
                    .map(|_| name.clone()),
                _ => None,
            })
            .collect()
    }

    /// The git/GitHub/url/local-sourced dependencies that end up in a
    /// DESCRIPTION dependency field (`Depends`/`Imports`/`LinkingTo`/
    /// `Suggests`/`Enhances`), for [`Rproj::to_description`]'s `Remotes:`
    /// field. Scoped the same way as [`Rproj::to_dep_version_specs`] --
    /// `[dependencies]`, `[linking-dependencies]`, the `dev`/`enhances`
    /// dependency groups, and the `dev`/`enhances` `[optional-dependencies.*]`
    /// extras -- unlike [`Rproj::git_dependencies`], which also sweeps
    /// arbitrary `Config/Needs/*` groups that already carry their own pak-ref
    /// entries and must not duplicate into `Remotes:`. A non-reserved
    /// `[optional-dependencies.*]` extra is excluded the same way a
    /// non-reserved `[dependency-groups.*]` one is: its git/url/path-sourced
    /// entries are written into their own `Config/Needs/Optional/<name>`
    /// field instead (see [`Rproj::to_description`]), so must not also show
    /// up under `Remotes:`. Unlike `git_dependencies`, a `path` here is kept
    /// exactly as stored in the manifest (relative to its directory), since
    /// `DESCRIPTION` is written into that same directory, so the relative
    /// path is exactly as usable from there.
    fn description_git_dependencies(&self) -> Vec<(String, DepTable)> {
        let mut out = vec![];
        let tables = std::iter::once(&self.dependencies)
            .chain(std::iter::once(&self.linking_dependencies))
            .chain(DESCRIPTION_DEP_GROUPS.iter().filter_map(|group_name| {
                self.dependency_groups
                    .get(*group_name)
                    .map(|g| &g.dependencies)
            }))
            .chain(
                DESCRIPTION_DEP_GROUPS
                    .iter()
                    .filter_map(|group_name| self.optional_dependencies.get(*group_name)),
            );
        for table in tables {
            for (name, dep) in table.iter() {
                if let Dependency::Detailed(t) = dep {
                    if t.has_other_source() {
                        out.push((name.clone(), (**t).clone()));
                    }
                }
            }
        }
        out
    }

    /// The manifest's dependencies as the solver's [`PackageDependencies`], the
    /// inverse of [`Rproj::merge_description`]: `[dependencies]` becomes
    /// `Depends` (entries marked `attach = true`, and `R` itself) or `Imports`,
    /// `[linking-dependencies]` becomes `LinkingTo`, and the `dev` / `enhances`
    /// dependency groups become `Suggests` / `Enhances`. Every other
    /// `[dependency-groups.*]` table -- an arbitrary `Config/Needs/*` list,
    /// see [`Rproj::merge_config_needs`] -- is folded in as `Suggests` too,
    /// the same as every `[optional-dependencies.*]` extra: none of these
    /// have their own DESCRIPTION dependency type, but they are still solved
    /// alongside everything else rather than left out or solved on their own.
    ///
    /// Soft dependencies are dropped unless `dev`; a package that is also a hard
    /// dependency stays, because it needs to be installed either way.
    pub fn to_dep_version_specs(&self, dev: bool) -> Result<PackageDependencies, Box<dyn Error>> {
        self.to_dep_version_specs_impl(dev, true)
    }

    /// [`Rproj::to_dep_version_specs`], but with a switch for whether
    /// `[dependency-groups.*]` groups other than `dev`/`enhances` are folded
    /// in as `Suggests`. [`Rproj::to_description`] needs that switched off:
    /// those groups are rendered into their own `Config/Needs/<group>` field
    /// instead (see its loop over [`Rproj::dependency_groups`]), and must not
    /// also show up under `Suggests:`, or they would be listed, and
    /// installed, twice over. Every other caller solves and installs the
    /// manifest's full dependency set, so [`Rproj::to_dep_version_specs`]
    /// leaves the switch on.
    ///
    /// The switch does *not* apply to `[optional-dependencies.*]` extras:
    /// those always fold into `Suggests`, even from [`Rproj::to_description`]
    /// (which also writes each one into its own
    /// `Config/Needs/Optional/<name>` field, see
    /// [`Rproj::merge_optional_dependencies`]) -- an optional dependency has
    /// to be `Suggests`-listed for `R CMD check` to allow using it
    /// conditionally, unlike an arbitrary `Config/Needs/*` group, which has
    /// no such requirement.
    fn to_dep_version_specs_impl(
        &self,
        dev: bool,
        other_groups: bool,
    ) -> Result<PackageDependencies, Box<dyn Error>> {
        let mut deps: Vec<DepVersionSpec> = Vec::new();

        for (name, dep) in self.dependencies.iter() {
            let dep_type = if name == "R" || dep_attach(dep) {
                RDepType::Depends
            } else {
                RDepType::Imports
            };
            deps.push(dep_spec(name, dep, dep_type)?);
        }

        for (name, dep) in self.linking_dependencies.iter() {
            deps.push(dep_spec(name, dep, RDepType::LinkingTo)?);
        }

        let resolved_groups = self.resolved_dependency_groups()?;
        // A group can also declare packages by naming, not owning, them --
        // via `include-groups` -- so build a lookup from package name to
        // whichever group actually owns its `Dependency`/version spec, for
        // the inherited names below.
        let mut owner: HashMap<&str, &Dependency> = HashMap::new();
        for group in self.dependency_groups.values() {
            for (name, dep) in group.dependencies.iter() {
                owner.insert(name.as_str(), dep);
            }
        }
        for (group_name, group) in self.dependency_groups.iter() {
            let dep_type = match group_name.as_str() {
                "dev" => RDepType::Suggests,
                "enhances" => RDepType::Enhances,
                _ if other_groups => RDepType::Suggests,
                _ => continue,
            };
            for (name, dep) in group.dependencies.iter() {
                deps.push(dep_spec(name, dep, dep_type.clone())?);
            }
            // Packages inherited through `include-groups`, not declared
            // directly in this group: same dep_type as this group's own
            // packages, since they are just as much this group's concern.
            if let Some(resolved) = resolved_groups.get(group_name) {
                for name in resolved {
                    if group.dependencies.contains_key(name) {
                        continue;
                    }
                    if let Some(dep) = owner.get(name.as_str()) {
                        deps.push(dep_spec(name, dep, dep_type.clone())?);
                    }
                }
            }
        }

        for extra in self.optional_dependencies.values() {
            for (name, dep) in extra.iter() {
                deps.push(dep_spec(name, dep, RDepType::Suggests)?);
            }
        }

        let mut pkg_deps = PackageDependencies { dependencies: deps };
        pkg_deps.simplify();

        if !dev {
            pkg_deps
                .dependencies
                .retain(|dep| !dep.types.iter().all(|t| DEP_TYPES_SOFT.contains(t)));
        }

        Ok(pkg_deps)
    }

    /// One `[dependency-groups.<name>]` table's effective package names:
    /// its own `dependencies`, plus every group named in its
    /// `include-groups`, resolved the same way (recursively). `visiting`
    /// tracks the names currently being resolved, to catch a group that
    /// includes itself, directly or through others, as an error rather
    /// than infinite recursion. `cache` memoizes groups already resolved,
    /// since the same group can be included from several places.
    fn resolve_group(
        &self,
        name: &str,
        visiting: &mut Vec<String>,
        cache: &mut HashMap<String, Vec<String>>,
    ) -> Result<Vec<String>, Box<dyn Error>> {
        if let Some(resolved) = cache.get(name) {
            return Ok(resolved.clone());
        }
        if visiting.iter().any(|n| n == name) {
            let mut path = visiting.clone();
            path.push(name.to_string());
            bail!("dependency group cycle: {}", path.join(" -> "));
        }
        let group = match self.dependency_groups.get(name) {
            Some(group) => group,
            None => bail!(
                "`include-groups` names \"{}\", which is not a\n\
                `[dependency-groups.{}]` table",
                name,
                name
            ),
        };

        visiting.push(name.to_string());
        let mut resolved: Vec<String> = group.dependencies.keys().cloned().collect();
        for included in group.include_groups.iter() {
            resolved.extend(self.resolve_group(included, visiting, cache)?);
        }
        visiting.pop();

        resolved.sort();
        resolved.dedup();
        cache.insert(name.to_string(), resolved.clone());
        Ok(resolved)
    }

    /// Every `[dependency-groups.*]` table's effective package names,
    /// `include-groups` resolved all the way through: a group's set is its
    /// own packages plus every included group's set, recursively. Errors on
    /// a cycle, or on `include-groups` naming a group that does not exist.
    pub fn resolved_dependency_groups(
        &self,
    ) -> Result<HashMap<String, Vec<String>>, Box<dyn Error>> {
        let mut cache = HashMap::new();
        let mut out = HashMap::new();
        for name in self.dependency_groups.keys() {
            let mut visiting = vec![];
            let resolved = self.resolve_group(name, &mut visiting, &mut cache)?;
            out.insert(name.clone(), resolved);
        }
        Ok(out)
    }

    /// Every `[optional-dependencies.*]` extra's package names, under its
    /// own name. Unlike [`Rproj::resolved_dependency_groups`], extras have no
    /// `include-groups` of their own, so this is a direct lookup.
    pub fn optional_dependency_roots(&self) -> HashMap<String, Vec<String>> {
        self.optional_dependencies
            .iter()
            .map(|(name, extra)| (name.clone(), extra.keys().cloned().collect()))
            .collect()
    }

    /// `"main"`, the hard `[dependencies]`/`[linking-dependencies]` names --
    /// shared by [`Rproj::dependency_group_roots`] and
    /// [`Rproj::main_and_group_roots`].
    fn main_roots(&self) -> Vec<String> {
        self.dependencies
            .keys()
            .chain(self.linking_dependencies.keys())
            .cloned()
            .collect()
    }

    /// `"main"` plus every `[dependency-groups.*]` table under its own name
    /// (`include-groups` resolved, see [`Rproj::resolved_dependency_groups`]),
    /// without the `[optional-dependencies.*]` extras --
    /// [`rig proj sync`](crate::proj)'s `--group`/`--all-groups`/`--no-dev`
    /// selection is scoped to this set, kept apart from extras so
    /// `--all-groups` and `--all-extras` mean different things.
    pub fn main_and_group_roots(&self) -> Result<HashMap<String, Vec<String>>, Box<dyn Error>> {
        let mut roots: HashMap<String, Vec<String>> = HashMap::new();
        roots.insert("main".to_string(), self.main_roots());
        roots.extend(self.resolved_dependency_groups()?);
        Ok(roots)
    }

    /// The manifest's solvable dependency groups, as direct dependency names,
    /// for classifying a solved package graph by which group(s) need it:
    /// `"main"` for the hard `[dependencies]`/`[linking-dependencies]`, every
    /// `[dependency-groups.*]` table under its own name (`include-groups`
    /// resolved, see [`Rproj::resolved_dependency_groups`]), and every
    /// `[optional-dependencies.*]` extra under its own name -- the same set
    /// [`Rproj::to_dep_version_specs`] solves for, so a package this returns
    /// can always be found among that method's output. For solving/tagging
    /// purposes where groups and extras must stay distinguishable, use
    /// [`Rproj::main_and_group_roots`] and [`Rproj::optional_dependency_roots`]
    /// instead; this merged view is for display (`rig proj status`).
    pub fn dependency_group_roots(&self) -> Result<HashMap<String, Vec<String>>, Box<dyn Error>> {
        let mut roots = self.main_and_group_roots()?;
        roots.extend(self.optional_dependency_roots());
        Ok(roots)
    }

    /// Replace every `{ workspace = true }` dependency with the workspace
    /// root's `[workspace.dependencies]` entry of the same name, so that the
    /// rest of the code never has to know the constraint was inherited.
    ///
    /// This is a pass over a member manifest, not part of
    /// [`Rproj::to_dep_version_specs`], because that one is also called for a
    /// single project (`rig proj deps`, `rig proj tree`, `rig proj export`,
    /// `rig proj renv import`), which has no workspace to inherit from.
    ///
    /// `origin` is the member's manifest path, for the error message when the
    /// name is not in `[workspace.dependencies]`.
    pub fn inherit_workspace_deps(
        &mut self,
        ws: &Workspace,
        origin: &Path,
    ) -> Result<(), Box<dyn Error>> {
        let mut tables: Vec<&mut BTreeMap<String, Dependency>> =
            vec![&mut self.dependencies, &mut self.linking_dependencies];
        tables.extend(self.optional_dependencies.values_mut());
        tables.extend(
            self.dependency_groups
                .values_mut()
                .map(|group| &mut group.dependencies),
        );

        for table in tables {
            for (name, dep) in table.iter_mut() {
                let local = match dep {
                    Dependency::Detailed(t) if t.workspace == Some(true) => (**t).clone(),
                    _ => continue,
                };
                let shared = match ws.dependencies.get(name) {
                    Some(shared) => shared,
                    None => bail!(
                        "{} = {{ workspace = true }} in {}, but there is no \
                         [workspace.dependencies] entry for {}",
                        name,
                        origin.display(),
                        name
                    ),
                };
                *dep = inherit_dep(shared, &local);
            }
        }

        Ok(())
    }

    /// Render this manifest as a `DESCRIPTION` file, the inverse of
    /// [`Rproj::merge_description`] plus the `[project]` metadata mapping
    /// `rig proj import` reads (`Package`/`Version`/`Title`/`Description`/
    /// `License`/`Type`/`Authors@R`/`URL`/`BugReports`). Returns the text
    /// plus the names of any dependencies that had an upper version bound
    /// dropped (DESCRIPTION's `pkg (>= 1.2.3)` syntax has no room for a
    /// two-sided range, so only the lower bound, if any, survives).
    pub fn to_description(&self) -> Result<(String, Vec<String>), Box<dyn Error>> {
        // Each field is collected as `(name, rendered text)` first, so that
        // they can be put into the order recorded at `rig proj import`, see
        // [`apply_description_field_order`].
        let mut fields: Vec<(String, String)> = Vec::new();
        let mut dropped: Vec<String> = Vec::new();

        fn push(fields: &mut Vec<(String, String)>, name: &str, text: String) {
            fields.push((name.to_string(), text));
        }
        push(
            &mut fields,
            DESCRIPTION_RIG_NOTE_FIELD,
            format!(
                "{}: This file was created by rig, do not edit it manually",
                DESCRIPTION_RIG_NOTE_FIELD
            ),
        );
        push(
            &mut fields,
            "Package",
            format!("Package: {}", self.project.name),
        );
        if !self.project.is_package() {
            push(
                &mut fields,
                "Type",
                format!(
                    "Type: {}",
                    title_case(self.project.type_.as_deref().unwrap_or("package"))
                ),
            );
        }
        if let Some(title) = &self.project.title {
            push(&mut fields, "Title", fold_dcf_prose("Title", title, 75));
        }
        push(
            &mut fields,
            "Version",
            format!("Version: {}", self.project.version),
        );
        if !self.project.authors.is_empty() {
            push(
                &mut fields,
                "Authors@R",
                format!("Authors@R: {}", format_authors_r(&self.project.authors)),
            );
        }
        if let Some(description) = &self.project.description {
            push(
                &mut fields,
                "Description",
                crate::textfmt::text_to_dcf_field("Description", description),
            );
        }
        if let Some(license) = &self.project.license {
            push(&mut fields, "License", format!("License: {}", license));
        }
        let mut urls: Vec<&str> = vec![];
        if let Some(homepage) = self.project.urls.get("homepage") {
            urls.push(homepage);
        }
        if let Some(source) = self.project.urls.get("source") {
            urls.push(source);
        }
        // Any other label, e.g. the `url-3` that `rig proj import` uses for
        // the third URL, goes to `URL:` as well, after these two. The
        // numbered labels come first, in numeric order, so `url-10` comes
        // after `url-9`, then the others, by label.
        let mut extra: Vec<(&String, &String)> = self
            .project
            .urls
            .iter()
            .filter(|(label, _)| !matches!(label.as_str(), "homepage" | "source" | "bugreports"))
            .collect();
        extra.sort_by_key(|(label, _)| {
            match label
                .strip_prefix("url-")
                .and_then(|n| n.parse::<u32>().ok())
            {
                Some(n) => (0, n, label.as_str()),
                None => (1, 0, label.as_str()),
            }
        });
        urls.extend(extra.into_iter().map(|(_, url)| url.as_str()));
        if !urls.is_empty() {
            // One line if it fits in 75 columns, otherwise one URL per line.
            let one_line = format!("URL: {}", urls.join(", "));
            let field = if one_line.chars().count() <= 75 {
                one_line
            } else {
                format!("URL: {}", urls.join(",\n    "))
            };
            push(&mut fields, "URL", field);
        }
        if let Some(bugreports) = self.project.urls.get("bugreports") {
            push(
                &mut fields,
                "BugReports",
                format!("BugReports: {}", bugreports),
            );
        }
        let pkg_deps = self.to_dep_version_specs_impl(true, false)?;
        for dep_type in RDepType::all() {
            let mut entries: Vec<&DepVersionSpec> = pkg_deps
                .dependencies
                .iter()
                .filter(|d| d.types.contains(dep_type))
                .collect();
            entries.sort_by(|a, b| cmp_pkg_names(&a.name, &b.name));
            if entries.is_empty() {
                continue;
            }
            let items: Vec<String> = entries
                .iter()
                .map(|dep| {
                    let (item, was_dropped) = format_dep_entry(dep);
                    if was_dropped {
                        dropped.push(dep.name.clone());
                    }
                    item
                })
                .collect();
            push(
                &mut fields,
                &dep_type.to_string(),
                format!("{}:{}", dep_type, fold_dcf_list(&items)),
            );
        }

        let mut git_deps = self.description_git_dependencies();
        if !git_deps.is_empty() {
            git_deps.sort_by(|a, b| cmp_pkg_names(&a.0, &b.0));
            let items: Vec<String> = git_deps
                .iter()
                .map(|(name, table)| dep_table_to_pak_ref(name, table))
                .collect();
            push(
                &mut fields,
                "Remotes",
                format!("Remotes:{}", fold_dcf_list(&items)),
            );
        }

        if let Some(build) = &self.build {
            for (field, value) in build.description_fields() {
                push(&mut fields, field, format!("{}: {}", field, value));
            }
        }

        for (group_name, group) in self.dependency_groups.iter() {
            if DESCRIPTION_DEP_GROUPS.contains(&group_name.as_str()) {
                continue;
            }
            let mut deps: Vec<(&String, &Dependency)> = group.dependencies.iter().collect();
            deps.sort_by(|a, b| cmp_pkg_names(a.0, b.0));
            let mut items: Vec<String> = Vec::new();
            for (name, dep) in deps {
                let (item, was_dropped) = format_group_entry(name, dep)?;
                if was_dropped {
                    dropped.push(name.clone());
                }
                items.push(item);
            }
            let name = format!("Config/Needs/{}", group_name);
            let text = format!("{}:{}", name, fold_dcf_list(&items));
            push(&mut fields, &name, text);
        }

        for (group_name, extra) in self.optional_dependencies.iter() {
            if DESCRIPTION_DEP_GROUPS.contains(&group_name.as_str()) {
                continue;
            }
            let mut deps: Vec<(&String, &Dependency)> = extra.iter().collect();
            deps.sort_by(|a, b| cmp_pkg_names(a.0, b.0));
            let mut items: Vec<String> = Vec::new();
            for (name, dep) in deps {
                let (item, was_dropped) = format_group_entry(name, dep)?;
                if was_dropped {
                    dropped.push(name.clone());
                }
                items.push(item);
            }
            let name = format!("Config/Needs/Optional/{}", group_name);
            let text = format!("{}:{}", name, fold_dcf_list(&items));
            push(&mut fields, &name, text);
        }

        for (group, table) in self.config.iter() {
            for (key, value) in table.iter() {
                let name = format!("Config/{}/{}", group, key);
                let text = format!("{}: {}", name, format_config_value(value));
                push(&mut fields, &name, text);
            }
        }

        // The `[description]` escape hatch has no structured place in
        // DESCRIPTION's field order, so it goes last, unless the recorded
        // field order says otherwise.
        for (key, value) in self.description.iter() {
            push(
                &mut fields,
                key,
                format!("{}: {}", key, format_config_value(value)),
            );
        }

        let order = self.description_field_order();
        let mut out = String::new();
        for (_, text) in apply_description_field_order(fields, &order) {
            writeln!(out, "{}", text)?;
        }
        Ok((out, dropped))
    }

    /// Render the manifest as the TOML text of `Rproj.toml`.
    ///
    /// A dependency with extra fields (`git`, `path`, ...) is a `DepTable`,
    /// which the plain serializer writes as its own `[dependencies.pkg]`
    /// section. Writing it as an inline table instead keeps one dependency to
    /// one line, the same trick already used for `metadata` in
    /// [`RprojLock::to_toml`].
    pub fn to_toml(&self) -> Result<String, Box<dyn Error>> {
        let mut doc: toml_edit::DocumentMut = toml::to_string_pretty(self)?.parse()?;

        if let Some(deps) = doc.get_mut("dependencies").and_then(|t| t.as_table_mut()) {
            Self::inline_dependencies(deps);
        }
        if let Some(deps) = doc
            .get_mut("linking-dependencies")
            .and_then(|t| t.as_table_mut())
        {
            Self::inline_dependencies(deps);
        }
        if let Some(groups) = doc
            .get_mut("optional-dependencies")
            .and_then(|t| t.as_table_mut())
        {
            for (_, group) in groups.iter_mut() {
                if let Some(group) = group.as_table_mut() {
                    Self::inline_dependencies(group);
                }
            }
        }
        if let Some(groups) = doc
            .get_mut("dependency-groups")
            .and_then(|t| t.as_table_mut())
        {
            for (_, group) in groups.iter_mut() {
                if let Some(group) = group.as_table_mut() {
                    Self::inline_dependencies(group);
                }
            }
        }
        if let Some(deps) = doc
            .get_mut("workspace")
            .and_then(|t| t.as_table_mut())
            .and_then(|t| t.get_mut("dependencies"))
            .and_then(|t| t.as_table_mut())
        {
            Self::inline_dependencies(deps);
        }
        if let (Some(description), Some(project)) = (
            self.project.description.as_deref(),
            doc.get_mut("project").and_then(|t| t.as_table_mut()),
        ) {
            // A multi-paragraph description needs real line breaks in the
            // file, not `toml`'s default `"line1\nline2"` escaping; a TOML
            // literal string (`'''...'''`) renders those verbatim. Skip the
            // (very unlikely) case where the text itself contains `'''`,
            // which can't be represented that way, and fall back to the
            // default escaped single-line string.
            if description.contains('\n') && !description.contains("'''") {
                // A newline right after the opening delimiter is trimmed by
                // the TOML parser, but nothing trims one before the closing
                // delimiter, so the closing `'''` goes straight after the
                // text to avoid adding a trailing blank line.
                let literal = format!("'''\n{}'''", description);
                if let Ok(value) = literal.parse::<toml_edit::Value>() {
                    project.insert("description", toml_edit::Item::Value(value));
                }
            }
        }

        Ok(doc.to_string())
    }

    /// Turn every package entry of `table` that serialized as a full
    /// `[table.pkg]` section into an inline table.
    fn inline_dependencies(table: &mut toml_edit::Table) {
        let keys: Vec<String> = table
            .iter()
            .filter(|(_, item)| item.is_table())
            .map(|(key, _)| key.to_string())
            .collect();
        for key in keys {
            let Some(toml_edit::Item::Table(dep)) = table.remove(&key) else {
                continue;
            };
            let mut dep = dep.into_inline_table();
            // `into_inline_table()` keeps the decorations of the section the
            // table came from, i.e. the blank line before its header.
            dep.decor_mut().clear();
            for (mut k, v) in dep.iter_mut() {
                k.leaf_decor_mut().clear();
                v.decor_mut().clear();
            }
            table.insert(&key, toml_edit::value(dep));
        }
    }
}

/// Format `Authors@R`'s value: one `person(...)` call per line when there is
/// more than one author, indented 4 spaces under `c(` and closed with `)` on
/// its own line, e.g.:
///
/// ```text
/// Authors@R: c(
///     person("Jane Doe", email = "jane@x.com", role = c("aut", "cre")),
///     person("Rich Contributor", role = "ctb")
///   )
/// ```
///
/// A single author is written as a bare call with no `c(...)`. Either way,
/// each call that would otherwise exceed 75 columns wraps its arguments
/// across further lines (see [`wrap_person_call`]).
fn format_authors_r(authors: &[Author]) -> String {
    let calls: Vec<String> = authors.iter().map(Author::to_person_r).collect();
    if calls.len() == 1 {
        return wrap_person_call(&calls[0], "Authors@R: ".len(), 4);
    }
    let last = calls.len() - 1;
    let mut out = "c(".to_string();
    for (i, call) in calls.iter().enumerate() {
        out.push_str("\n    ");
        out.push_str(&wrap_person_call(call, 4, 11));
        if i != last {
            out.push(',');
        }
    }
    out.push_str("\n  )");
    out
}

/// Wrap one `person(...)` call (as built by [`Author::to_person_r`]) so no
/// line exceeds 75 columns, breaking at top-level commas between its
/// arguments. `first_line_indent` is the number of columns already used
/// before the call starts (e.g. the length of `"Authors@R: "`, or of the
/// 4-space indent before a call in a `c(...)` list); continuation lines are
/// indented by `continuation_indent` spaces, which
/// [`format_authors_r`] sets to align under the call's opening paren.
fn wrap_person_call(call: &str, first_line_indent: usize, continuation_indent: usize) -> String {
    let (Some(open), Some(close)) = (call.find('('), call.rfind(')')) else {
        return call.to_string();
    };
    let prefix = &call[..=open];
    let inner = &call[open + 1..close];
    let args = split_top_level_commas(inner);

    let mut lines: Vec<String> = Vec::new();
    let mut cur = prefix.to_string();
    let mut indent = first_line_indent;
    let mut cur_has_arg = false;
    for (i, arg) in args.iter().enumerate() {
        let comma = if i + 1 < args.len() { "," } else { "" };
        let piece = format!("{}{}", arg.trim(), comma);
        if cur_has_arg {
            let tentative_len = indent + cur.chars().count() + 1 + piece.chars().count();
            if tentative_len > 75 {
                lines.push(cur);
                indent = continuation_indent;
                cur = piece;
                continue;
            }
            cur.push(' ');
            cur.push_str(&piece);
        } else {
            cur.push_str(&piece);
            cur_has_arg = true;
        }
    }
    cur.push(')');
    lines.push(cur);

    lines.join(&format!("\n{}", " ".repeat(continuation_indent)))
}

/// Title-case a single word, e.g. `"package"` -> `"Package"`, for the
/// `Type:` field (`rproj.toml`'s `[project].type` is lowercase by
/// convention, DESCRIPTION's `Type:` is not).
fn title_case(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Escape a string for use inside an R string literal (`"..."`).
fn escape_r_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Format one dependency as a DCF entry, e.g. `"dplyr"` or
/// `"dplyr (>= 1.1.0)"`. [`parse_constraints`]/[`expand_version_req`] always
/// build the lower bound first, so `constraints[0]` is the lower bound
/// whenever there is one; any further constraint (an upper bound) has no
/// place in DESCRIPTION's single-comparison syntax and is dropped, which the
/// second return value flags.
fn format_dep_entry(dep: &DepVersionSpec) -> (String, bool) {
    match dep.constraints.first() {
        None => (dep.name.clone(), false),
        Some(c) => (
            format!(
                "{} ({} {})",
                dep.name,
                description_operator(&c.constraint_type),
                c.version
            ),
            dep.constraints.len() > 1,
        ),
    }
}

/// The operator R accepts in a DESCRIPTION dependency entry. This differs
/// from [`VersionConstraintType`]'s `Display` (used for `rproj.toml`) for
/// equality, which R spells `==` (a single `=` is not supported), and for
/// strict comparisons, which R spells `>`/`<`, not `>>`/`<<`.
fn description_operator(op: &VersionConstraintType) -> &'static str {
    match op {
        VersionConstraintType::GreaterOrEqual => ">=",
        VersionConstraintType::LessOrEqual => "<=",
        VersionConstraintType::Equal => "==",
        VersionConstraintType::Greater => ">",
        VersionConstraintType::Less => "<",
    }
}

/// Order package names case insensitively, the way R users expect a
/// `DESCRIPTION` dependency list to be sorted. Names that only differ in
/// case fall back to a case sensitive comparison, so the order is stable.
fn cmp_pkg_names(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

/// Format one dependency-group entry as a `Config/Needs/*` entry. An entry
/// that kept its reference verbatim (see [`Rproj::merge_config_needs`]) is
/// written back as it came in; a `git`/`url`/`path`-sourced entry goes
/// through [`dep_table_to_pak_ref`], which rebuilds a `pak` reference from
/// its `DepTable` fields; anything else goes through [`format_dep_entry`],
/// so it looks like a DESCRIPTION dependency entry.
fn format_group_entry(name: &str, dep: &Dependency) -> Result<(String, bool), Box<dyn Error>> {
    if let Dependency::Detailed(table) = dep {
        if let Some(ref_) = &table.ref_ {
            return Ok((ref_.clone(), false));
        }
        if table.has_other_source() {
            return Ok((dep_table_to_pak_ref(name, table), false));
        }
    }
    let spec = dep_spec(name, dep, RDepType::Suggests)?;
    Ok(format_dep_entry(&spec))
}

/// The inverse of [`crate::proj::dep_table_from_remote`]/
/// [`crate::proj::dep_table_from_url`]/[`crate::proj::dep_table_from_local`]:
/// rebuild a `pak` package reference from a `git`-, `url`- or `path`-sourced
/// [`DepTable`], for writing a `Remotes:`/`Config/Needs/*` entry back to
/// `DESCRIPTION`.
///
/// If `table.ref_` is set (the normal case: it is filled in by
/// [`crate::proj::dep_table_from_remote`] with the original reference text),
/// that text is written back verbatim -- this is what makes a `gitlab::`
/// reference (any host, with a subdir) and a GitHub reference's original
/// spelling round-trip losslessly, since a git URL alone cannot always be
/// reconstructed back into its source syntax. Otherwise (a `DepTable` built
/// by hand, e.g. a `git = "..."`/`url = "..."` entry written directly into
/// `rproj.toml`, which never went through `dep_table_from_remote`), fall
/// back to rebuilding a reference from the structured fields: `<owner>/<repo>
/// [/<subdir>][@<ref>|#<pr>|@*release]` for a GitHub URL, `git::<url>[@<rev>]`
/// for another git URL, or `url::<url>` for a `url` dependency. Either way,
/// `name` is prefixed on with `<name>=` only when it does not match the name
/// the reference itself implies (see [`pak_ref_name`]).
fn dep_table_to_pak_ref(name: &str, table: &DepTable) -> String {
    if let Some(entry) = &table.ref_ {
        return match pak_ref_name(entry) {
            Some(implied) if implied == name => entry.clone(),
            _ => format!("{}={}", name, entry),
        };
    }

    if let Some(url) = &table.url {
        let entry = format!("url::{}", url);
        return format!("{}={}", name, entry);
    }

    if let Some(path) = &table.path {
        let entry = format!("local::{}", path);
        return match pak_ref_name(&entry) {
            Some(implied) if implied == name => entry,
            _ => format!("{}={}", name, entry),
        };
    }

    let git_url = table.git.as_deref().unwrap_or_default();

    let detail = if let Some(pr) = table.pr {
        format!("#{}", pr)
    } else if table.release == Some(true) {
        "@*release".to_string()
    } else if let Some(r) = table
        .rev
        .as_deref()
        .or(table.branch.as_deref())
        .or(table.tag.as_deref())
    {
        format!("@{}", r)
    } else {
        String::new()
    };

    let path = match crate::proj::github_owner_repo(git_url) {
        Some((owner, repo)) => {
            let mut path = format!("{}/{}", owner, repo);
            if let Some(subdir) = &table.subdir {
                path.push('/');
                path.push_str(subdir);
            }
            path
        }
        None => format!("git::{}", git_url),
    };

    let entry = format!("{}{}", path, detail);
    match pak_ref_name(&entry) {
        Some(implied) if implied == name => entry,
        _ => format!("{}={}", name, entry),
    }
}

/// One entry of a `Config/Needs/*` field as a dependency-group entry: the
/// package name to key it under, and the dependency itself. A plain package
/// name, with an optional version constraint, becomes a version requirement;
/// anything else is a package reference in one of `pak`'s syntaxes, kept
/// verbatim under the package name the reference implies.
/// Parse a `Config/<group>/<key>` DESCRIPTION field value for
/// [`Rproj::merge_config`]: an integer or `true`/`false` string becomes the
/// matching TOML type, anything else stays a string.
fn parse_config_value(value: &str) -> toml::Value {
    if let Ok(i) = value.parse::<i64>() {
        toml::Value::Integer(i)
    } else if value.eq_ignore_ascii_case("true") {
        toml::Value::Boolean(true)
    } else if value.eq_ignore_ascii_case("false") {
        toml::Value::Boolean(false)
    } else {
        toml::Value::String(value.to_string())
    }
}

/// Format a `[config.<group>]` value back as a DESCRIPTION field value, the
/// inverse of [`parse_config_value`].
fn format_config_value(value: &toml::Value) -> String {
    match value {
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::Boolean(b) => b.to_string(),
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn config_needs_entry(entry: &str) -> (String, Dependency) {
    let entry = crate::pkgsource::strip_bioc_prefix(entry);
    if let Ok(spec) = DepVersionSpec::parse(entry, "Suggests") {
        if is_r_package_name(&spec.name) {
            return (
                spec.name,
                Dependency::Version(format_constraints(&spec.constraints)),
            );
        }
    }

    match crate::pkgsource::parse_pkg_source(entry) {
        Ok(crate::pkgsource::PkgSource::Remote(r)) => {
            if let Some(name) = pak_ref_name(entry) {
                return (
                    name,
                    Dependency::Detailed(Box::new(crate::proj::dep_table_from_remote(&r, entry))),
                );
            }
        }
        Ok(crate::pkgsource::PkgSource::Url(u)) => {
            // `pak_ref_name`'s "last path segment, minus one extension"
            // heuristic misreads a versioned archive file name (e.g.
            // `mypkg_1.0.0.tar.gz` -> `mypkg_1`), so a `url::` entry always
            // needs its own `<name>=` override to be usable here.
            if let Some(name) = &u.name_override {
                return (
                    name.clone(),
                    Dependency::Detailed(Box::new(crate::proj::dep_table_from_url(&u))),
                );
            }
        }
        Ok(crate::pkgsource::PkgSource::Cran)
        | Ok(crate::pkgsource::PkgSource::Local(_))
        | Err(_) => {}
    }

    let name = match pak_ref_name(entry) {
        Some(name) => name,
        None => {
            OUTPUT.warn(&format!(
                "Cannot tell which package `{}` refers to, keeping it as is",
                entry
            ));
            entry.to_string()
        }
    };
    (
        name,
        Dependency::Detailed(Box::new(DepTable {
            ref_: Some(entry.to_string()),
            ..Default::default()
        })),
    )
}

/// The package name a `pak` package reference implies, e.g. `tidytemplate`
/// for `tidyverse/tidytemplate@main`. `pak` reference syntax is
/// `[<name>=][<type>::]<ref>`, so an explicit name wins; otherwise the name
/// is the last path component of the reference, without its `@<tag>` /
/// `#<pull request>` suffix. A git URL also loses its `.git` suffix, and a
/// `url::`/`local::` reference its archive extension (`.tar.gz`, `.tgz`,
/// `.tar`, `.zip`); an `owner/repo` name is kept as is. `None` if that does
/// not leave a valid package name behind.
pub(crate) fn pak_ref_name(entry: &str) -> Option<String> {
    if let Some((name, _)) = entry.split_once('=') {
        let name = name.trim();
        if is_r_package_name(name) {
            return Some(name.to_string());
        }
    }

    // A GitHub/GitLab reference with a subdirectory, e.g.
    // `apache/arrow/r@apache-arrow-15.0.2` or `gitlab::group/project/-/pkg`,
    // names the repository, not the subdirectory, like pak does: the last
    // path component would be `r` or `pkg` here.
    if let Ok(crate::pkgsource::PkgSource::Remote(r)) = crate::pkgsource::parse_pkg_source(entry) {
        if r.subdir.is_some() {
            let last = r.git.trim_end_matches('/').rsplit('/').next()?;
            let last = last.strip_suffix(".git").unwrap_or(last);
            return is_r_package_name(last).then(|| last.to_string());
        }
    }

    let (type_, ref_) = match entry.split_once("::") {
        Some((type_, ref_)) => (Some(type_), ref_),
        None => (None, entry),
    };
    let ref_ = ref_.split(['@', '#']).next().unwrap_or(ref_);
    let last = ref_.trim_end_matches('/').rsplit('/').next()?;
    // Package names may contain dots (`data.table`), so only strip a known
    // extension, not everything after the first dot. Archive extensions
    // only make sense for `url::`/`local::` references, and `.git` only for
    // a git URL. An `owner/repo` name is kept as is, even `owner/repo.git`.
    let exts: &[&str] = match type_ {
        Some("url") | Some("local") => &[".tar.gz", ".tgz", ".tar", ".zip"],
        Some("git") => &[".git"],
        _ if ref_.contains("://") => &[".git"],
        _ => &[],
    };
    let last = exts
        .iter()
        .find_map(|ext| last.strip_suffix(ext))
        .unwrap_or(last);
    if is_r_package_name(last) {
        Some(last.to_string())
    } else {
        None
    }
}

/// Write comma-joined `items` (each already formatted, e.g.
/// `"dplyr (>= 1.1.0)"`) one per line, on DCF continuation lines indented by
/// four spaces. The returned string starts with a newline, so the caller
/// writes it right after the field name and colon.
fn fold_dcf_list(items: &[String]) -> String {
    let mut out = String::new();
    for (i, item) in items.iter().enumerate() {
        out.push_str("\n    ");
        out.push_str(item);
        if i + 1 < items.len() {
            out.push(',');
        }
    }
    out
}

/// Wrap a prose field (`Title`/`Description`) to at most `width` columns,
/// counting the `Key: ` prefix on the first line and the DCF 4-space
/// continuation indent on the rest, so no rendered line is longer than
/// `width`. Returns the whole field, prefix included.
fn fold_dcf_prose(key: &str, value: &str, width: usize) -> String {
    const INDENT: &str = "    ";
    let first_width = width.saturating_sub(key.len() + 2);
    let rest_width = width.saturating_sub(INDENT.len());

    let mut out = format!("{}:", key);
    let mut line = String::new();
    let mut first = true;
    let flush = |out: &mut String, line: &mut String, first: &mut bool| {
        if *first {
            out.push(' ');
            *first = false;
        } else {
            out.push('\n');
            out.push_str(INDENT);
        }
        out.push_str(line);
        line.clear();
    };
    for word in value.split_whitespace() {
        let avail = if first { first_width } else { rest_width };
        if line.is_empty() {
            line.push_str(word);
        } else if line.len() + 1 + word.len() <= avail {
            line.push(' ');
            line.push_str(word);
        } else {
            flush(&mut out, &mut line, &mut first);
            line.push_str(word);
        }
    }
    if !line.is_empty() || first {
        flush(&mut out, &mut line, &mut first);
    }
    out
}

/// Whether a dependency is attached (`Depends:` rather than `Imports:`).
fn dep_attach(dep: &Dependency) -> bool {
    match dep {
        Dependency::Version(_) => false,
        Dependency::Detailed(t) => t.attach == Some(true),
    }
}

/// One `{ workspace = true }` entry resolved against the workspace root's
/// `[workspace.dependencies]` entry of the same name, for
/// [`Rproj::inherit_workspace_deps`].
///
/// The version and the source come from the shared entry, which is the point
/// of inheriting it. The `attach` / `enhances` / `vignette-builder` flags stay
/// the member's own: how a member uses a package says nothing about how the
/// workspace pins it, and the shared entry has no business attaching a package
/// in a member that only imports it.
fn inherit_dep(shared: &Dependency, local: &DepTable) -> Dependency {
    let mut table = match shared {
        Dependency::Version(v) => DepTable {
            version: Some(v.clone()),
            ..Default::default()
        },
        Dependency::Detailed(t) => (**t).clone(),
    };
    table.workspace = None;
    table.attach = local.attach.or(table.attach);
    table.enhances = local.enhances.or(table.enhances);
    table.vignette_builder = local.vignette_builder.or(table.vignette_builder);
    Dependency::Detailed(Box::new(table))
}

/// One manifest dependency entry as a solver [`DepVersionSpec`]. A dependency
/// with no version (a bare `"*"`, or a table that only names a source, e.g.
/// `git = ...`) has no constraints.
fn dep_spec(
    name: &str,
    dep: &Dependency,
    dep_type: RDepType,
) -> Result<DepVersionSpec, Box<dyn Error>> {
    let version = match dep {
        Dependency::Version(v) => Some(v.as_str()),
        Dependency::Detailed(t) => t.version.as_deref(),
    };
    Ok(DepVersionSpec {
        name: name.to_string(),
        types: vec![dep_type],
        constraints: parse_constraints(version.unwrap_or("*"))?,
    })
}

/// Parse a `rig proj add` package specification into a package name and the
/// version requirement to write into the manifest.
///
/// The syntax is `<package>` or `<package>@<requirement>`: `dplyr`,
/// `dplyr@1.1.0`, `cli@>= 3.6`, `rlang@>= 1.0, < 2.0`. A specification with no
/// requirement means any version (`"*"`), and a bare version is normalized to
/// its explicit caret spelling, so `dplyr@1.1.0` becomes `^1.1.0` in the
/// manifest — the same requirement, but readable without knowing that a bare
/// version means caret.
///
/// The requirement is parsed to validate it, so an unusable one is rejected
/// here rather than written into the manifest.
pub fn parse_add_spec(spec: &str) -> Result<(String, String), Box<dyn Error>> {
    let spec = spec.trim();
    let (name, version) = match spec.split_once('@') {
        Some((name, version)) => (name.trim(), version.trim()),
        None => (spec, "*"),
    };

    if name.is_empty() {
        bail!("Invalid package `{}`: the package name is missing", spec);
    }
    if name.contains(|c: char| c.is_whitespace() || c == '(' || c == ')') {
        bail!(
            "Invalid package name `{}`, expected `<package>` or `<package>@<version>`, \
             e.g. `dplyr@>= 1.1.0`",
            name
        );
    }
    if version.is_empty() {
        bail!(
            "Invalid package `{}`: the version requirement after `@` is missing",
            spec
        );
    }

    let version = match version.strip_prefix('^') {
        Some(_) => version.to_string(),
        None if version.starts_with(|c: char| c.is_ascii_digit()) => format!("^{}", version),
        None => version.to_string(),
    };

    parse_constraints(&version).map_err(|err| {
        SimpleError::new(format!(
            "Invalid version requirement `{}` for package `{}`: {}",
            version, name, err
        ))
    })?;

    Ok((name.to_string(), version))
}

/// Parse an `rproj.toml` version string, e.g. `">= 1.0, < 2.0"`, into version
/// constraints. Comma means AND, `"*"` (or an empty string) means no
/// constraint, and each piece goes through [`expand_version_req`], so the
/// caret/tilde/bare forms are understood as well. The inverse of
/// [`format_constraints`] for the plain-operator forms.
pub fn parse_constraints(version: &str) -> Result<Vec<VersionConstraint>, Box<dyn Error>> {
    let version = version.trim();
    if version.is_empty() || version == "*" {
        return Ok(vec![]);
    }
    let mut constraints = Vec::new();
    for piece in version.split(',') {
        constraints.extend(expand_version_req(piece.trim())?);
    }
    Ok(constraints)
}

/// One version requirement as version constraints. A plain operator form
/// (`">= 1.0"`) is a single constraint; the caret, tilde and bare forms lower
/// onto a pair of them:
///
/// - `^1.2.3` (and the bare `1.2.3`, which means the same) is *compatible
///   with*: `>= 1.2.3, < 2.0.0`.
/// - `~1.2.3` allows the last component to move only: `>= 1.2.3, < 1.3.0`.
///
/// R versions are not semver — they can have any number of components
/// (`1.1`, `1.1.0.9000`) — so both forms are defined over the component
/// vector rather than over major/minor/patch. The upper bound bumps one
/// component and zeroes the ones after it: for a caret the leftmost non-zero
/// component (cargo's zero nuance: `^0.2.3` is `< 0.3.0`, `^0.0.3` is
/// `< 0.0.4`), or the last one if every component is zero; for a tilde the
/// second component, or the first if that is all there is.
fn expand_version_req(req: &str) -> Result<Vec<VersionConstraint>, Box<dyn Error>> {
    let (version_str, tilde) = match req.strip_prefix('^') {
        Some(rest) => (rest.trim(), false),
        None => match req.strip_prefix('~') {
            Some(rest) => (rest.trim(), true),
            // A bare version, i.e. one that starts with a digit, means the
            // same as the caret form. Anything else is an operator form.
            None if req.starts_with(|c: char| c.is_ascii_digit()) => (req, false),
            None => return Ok(vec![VersionConstraint::from_str(req)?]),
        },
    };

    let version = RPackageVersion::from_str(version_str)?;
    if version.components.is_empty() {
        bail!("Invalid version constraint: {}", req);
    }

    let bump = if tilde {
        // `~1.2.3` and `~1.2` bump the second component, `~1` the first.
        std::cmp::min(1, version.components.len() - 1)
    } else {
        // The leftmost non-zero component, or the last one if all are zero.
        version
            .components
            .iter()
            .position(|c| *c > 0)
            .unwrap_or(version.components.len() - 1)
    };

    let mut upper: Vec<u32> = version.components.clone();
    upper[bump] += 1;
    for c in upper.iter_mut().skip(bump + 1) {
        *c = 0;
    }

    Ok(vec![
        VersionConstraint {
            constraint_type: VersionConstraintType::GreaterOrEqual,
            version,
        },
        VersionConstraint {
            constraint_type: VersionConstraintType::Less,
            version: RPackageVersion {
                original: upper
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join("."),
                components: upper,
            },
        },
    ])
}

/// Format a dependency's version constraints as an `rproj.toml` version
/// string, e.g. `">= 1.0, < 2.0"`, or `"*"` if there are none.
pub(crate) fn format_constraints(constraints: &[VersionConstraint]) -> String {
    if constraints.is_empty() {
        return "*".to_string();
    }
    constraints
        .iter()
        .map(|c| format!("{} {}", c.constraint_type, c.version))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Serialize, Deserialize, Debug)]
pub struct RprojLock {
    pub version: usize,
    /// Tool-specific settings, e.g. the solver options rig solved with.
    /// Absent (default) in a lockfile solved without any, including every one
    /// written before this field existed.
    #[serde(default, skip_serializing_if = "RprojLockTool::is_empty")]
    pub tool: RprojLockTool,
    pub targets: Vec<RprojLockTarget>,
}

/// `[tool.<name>]` of `rproj.lock`: tool-specific settings, kept out of the
/// generic lock format, like `[tool.<name>]` in `rproj.toml`. Only rig's own
/// table is read; rig rewrites the whole lock file, so it does not keep other
/// tools' tables.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct RprojLockTool {
    #[serde(default, skip_serializing_if = "RprojLockOptions::is_empty")]
    pub rig: RprojLockOptions,
}

impl RprojLockTool {
    pub fn is_empty(&self) -> bool {
        self.rig.is_empty()
    }
}

/// `[tool.rig]` of `rproj.lock`: the solver options that change which
/// versions a solve can pick, so that a later `rig proj lock` re-solves when
/// they change instead of reusing the lock.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct RprojLockOptions {
    /// The `--exclude-newer` cutoff day, `YYYY-MM-DD`.
    #[serde(
        rename = "exclude-newer",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub exclude_newer: Option<String>,
    /// The `--exclude-newer` span, as written, if it was a relative one, e.g.
    /// `7 days`. `exclude_newer` is the day it resolved to at lock time.
    #[serde(
        rename = "exclude-newer-span",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub exclude_newer_span: Option<String>,
    /// The `--prefer-binary` lookback, see [`Rproj::prefer_binary`].
    #[serde(
        rename = "prefer-binary",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub prefer_binary: Option<usize>,
    /// The repositories the lock was solved with, in order of precedence,
    /// after the `--with-repos` and `--without-repos` arguments. Only the
    /// ones that are on.
    #[serde(rename = "repository", default, skip_serializing_if = "Vec::is_empty")]
    pub repositories: Vec<LockRepository>,
}

/// One repository of [`RprojLockOptions::repositories`].
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct LockRepository {
    pub name: String,
    /// Absent for the built-in repositories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The base URL of the extended metadata of the built-in repositories,
    /// with `%v` for the Bioconductor version. Absent for the others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<String>,
    /// The type of a repository with a `url`, declared or detected when the
    /// lock file was made. Locking again uses this instead of detecting the
    /// type again, as long as the URL is the same.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub repo_type: Option<RepoType>,
    /// `false` if the extended metadata of the repository is turned off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extend: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit: bool,
    /// The kind of a curated PPM CRAN repository, if known.
    #[serde(
        rename = "curated-mode",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub curated_mode: Option<crate::repos::detect::CuratedMode>,
    /// The transaction of a curated PPM CRAN repository that the lock was
    /// solved at. If the `url` is at `latest`, locking again keeps this
    /// transaction, as long as the name and URL are the same, until
    /// `rig proj lock --upgrade`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction: Option<i64>,
    /// The URL of a curated PPM CRAN repository at `transaction`.
    #[serde(
        rename = "snapshot-url",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub snapshot_url: Option<String>,
}

impl LockRepository {
    /// Whether this is the built-in Bioconductor entry.
    pub fn is_bioc(&self) -> bool {
        self.name.eq_ignore_ascii_case(BIOC_REPOSITORY_NAME)
    }

    /// Whether this is the built-in CRAN entry.
    pub fn is_cran(&self) -> bool {
        self.name.eq_ignore_ascii_case(CRAN_REPOSITORY_NAME)
    }
}

impl RprojLockOptions {
    pub fn is_empty(&self) -> bool {
        *self == RprojLockOptions::default()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RprojLockTarget {
    pub r_version: String,
    pub platform: String,
    /// Fingerprint of the manifest's own direct dependency requirements this
    /// target was solved against: one entry per name in `solve.merged`
    /// (minus `"R"` and the base packages, same as `packages` below), each
    /// with its version requirement formatted the same way
    /// [`format_constraints`] writes it into `rproj.toml`. Filled in by
    /// `proj_lock` after the solve, the same way `groups` is on
    /// [`RprojLockPackage`] -- it needs the manifest's roots, not just the
    /// solution, so [`RprojLockTarget::from_solution`] leaves it empty.
    ///
    /// This is what lets a later `rig proj lock` run tell whether this target
    /// still satisfies the manifest without re-solving: compare this list's
    /// names against the manifest's current direct dependencies (catches an
    /// added or removed dependency), and each entry's requirement against the
    /// version actually pinned in `packages` (catches a tightened
    /// constraint) -- see `lock_target_satisfies` in `src/proj.rs`.
    pub direct_dependencies: Vec<LockDirectDependency>,
    /// The Bioconductor release this target was solved with, besides CRAN,
    /// e.g. `3.22`. Absent if it was solved with CRAN only.
    #[serde(
        rename = "bioc-version",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub bioc_version: Option<String>,
    pub packages: Vec<RprojLockPackage>,
}

/// One entry of [`RprojLockTarget::direct_dependencies`]: a manifest direct
/// dependency's name and the version requirement it was solved against, e.g.
/// `{ name: "dplyr", constraint: ">= 1.1.0" }`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LockDirectDependency {
    pub name: String,
    pub constraint: String,
}

/// One solved package of one target, i.e. one file to install.
///
/// Every field here is read when installing; nothing is recorded for the
/// record's sake. `platform` is the binary platform the file was built for, or
/// `"source"`, which is not the same thing as the target's `platform`: a target
/// can mix binary and source packages.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RprojLockPackage {
    pub package: String,
    pub version: String,
    pub binary: bool,
    pub platform: String,
    pub dependencies: Vec<String>,
    /// `RemoteHash` and `RemoteLinkingToHashes`, i.e. what a direct install
    /// writes into the installed package's `DESCRIPTION`.
    pub metadata: HashMap<String, String>,
    /// Where the file is downloaded from, first one that works.
    pub sources: Vec<String>,
    /// Where the file is cached, relative to the package cache.
    pub target: String,
    /// Which dependency group(s) require this package: `"main"` for a hard
    /// `[dependencies]`/`[linking-dependencies]` requirement, plus the name
    /// of every `[dependency-groups.*]` table that (transitively) needs it.
    /// Filled in by `proj_lock` after the solve, not by [`Self::from_solution`]
    /// itself, since it needs the whole package graph, not just one entry.
    /// Kept separate from [`Self::extra_groups`] so `rig proj sync`'s
    /// `--group`/`--all-groups` and `--extra`/`--all-extras` mean different
    /// things.
    pub groups: Vec<String>,
    /// Which `[optional-dependencies.*]` extra(s) (transitively) need this
    /// package. See [`Self::groups`]. Absent (empty) in a lockfile written
    /// before this field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_groups: Vec<String>,
    /// Whether this is the project's own package (`type = "package"` in
    /// `rproj.toml`), installed from the project root itself -- see
    /// `ProjectSolve::self_alias` in `src/proj.rs` -- rather than downloaded.
    /// Lets `rig proj sync --no-install-project` find it, and tells it apart
    /// from an ordinary same-named `path` dependency. Absent (false) in a
    /// lockfile written before this existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_project: bool,
    /// The repository the package comes from, `bioc/<version>` for a
    /// Bioconductor package, the name of the repository for a package of a
    /// CRAN-like repository. Absent for CRAN and non-repository (git, URL,
    /// local) packages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// The package's `SystemRequirements`, with its whitespace collapsed.
    /// `rig proj sync` matches it against the r-system-requirements rules to
    /// install the OS packages it needs on Linux. Only recorded where it can
    /// matter, see [`lock_needs_system_requirements`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_requirements: Option<String>,
    /// The package's `OS_type`, `unix` or `windows`, if it only works on
    /// that OS. `rig proj sync` skips it on the other OS. This matters for a
    /// source-only target, which may be installed anywhere; the solve of a
    /// platform's target already left out the packages of the other OS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_type: Option<String>,
}

/// Whether a lockfile entry records its `SystemRequirements`.
///
/// A package needs OS packages only on Linux, and not when it is a manylinux
/// binary, which bundles its libraries. This goes by the lock *target's*
/// platform, `None` for a source-only target, not by the machine rig runs
/// on, so a lockfile solved on macOS for a Linux target is the same as one
/// solved on Linux. A source-only target can be installed anywhere, Linux
/// included, so it keeps the field.
pub fn lock_needs_system_requirements(target_platform: Option<&str>, binary: bool) -> bool {
    let Some(platform) = target_platform else {
        return true;
    };
    match crate::platform::parse_platform_string(platform) {
        Ok(p) if p.os.starts_with("darwin") || p.os.ends_with("mingw32") => false,
        // The generic glibc Linux target, with no distro.
        Ok(p) if p.os.starts_with("linux") && p.distro.is_none() => !binary,
        _ => true,
    }
}

impl RprojLockTarget {
    /// Turn one solve into one lockfile target.
    pub fn from_solution(
        registry: &RPackageRegistry,
        solution: &RegistrySolution,
    ) -> RprojLockTarget {
        let r_version = solution
            .get(&"R".to_string())
            .map(|r| r.version.to_string())
            .unwrap_or_default();
        let platform = registry.binary_target();
        let mut pkgs = vec![];
        for (k, v) in solution.iter() {
            // A local package -- a workspace member, or the synthetic solve
            // root -- has no artifact to install, and R and the base packages
            // come with R itself.
            if k == "R" || registry.is_local(k) || BASE_PKGS.contains(&k.as_str()) {
                continue;
            }
            let deps: Vec<String> = registry
                .get_dependency_summary(k, v)
                .unwrap()
                .into_iter()
                .filter(|dep| dep != "R" && !BASE_PKGS.contains(&dep.as_str()))
                .collect();

            // A git/GitHub/url-sourced package has no repository artifact at
            // all: record its `Remote*` provenance instead of a CRAN download
            // URL, and skip the source/binary-artifact bookkeeping below
            // entirely.
            if let Some(git) = registry.git_source(k, v) {
                let mut metadata: HashMap<String, String> = HashMap::new();
                metadata.insert(REMOTE_TYPE_FIELD.to_string(), git.remote_type.to_string());
                metadata.insert(REMOTE_URL_FIELD.to_string(), git.url.clone());
                if let Some(host) = &git.host {
                    metadata.insert(REMOTE_HOST_FIELD.to_string(), host.clone());
                }
                if let Some(repo) = &git.repo {
                    metadata.insert(REMOTE_REPO_FIELD.to_string(), repo.clone());
                }
                if let Some(username) = &git.username {
                    metadata.insert(REMOTE_USERNAME_FIELD.to_string(), username.clone());
                }
                if let Some(subdir) = &git.subdir {
                    metadata.insert(REMOTE_SUBDIR_FIELD.to_string(), subdir.clone());
                }
                if let Some(ref_) = &git.ref_ {
                    metadata.insert(REMOTE_REF_FIELD.to_string(), ref_.clone());
                }
                // A local source has no commit and no content hash: the path
                // it was installed from is its whole provenance.
                if !git.sha.is_empty() {
                    metadata.insert(REMOTE_SHA_FIELD.to_string(), git.sha.clone());
                }

                // `sources` holds everything the installer needs: where to
                // fetch from, the pinned commit or archive sha256, and the
                // subdir, see `LockSource`. `metadata` above is provenance
                // only. `target` is a directory for all of these: a git
                // checkout or an extracted archive. A local source has no
                // `target`, it is installed from where it is.
                let source = LockSource::from_remote(
                    git.remote_type,
                    &git.url,
                    &git.sha,
                    git.subdir.as_deref(),
                );
                let sources = source.iter().map(|s| s.to_string()).collect();
                let target = match git.remote_type {
                    "github" => format!(
                        "git/github/{}/{}",
                        git.repo.clone().unwrap_or_default(),
                        git.sha
                    ),
                    "url" => format!("url/{}", git.sha),
                    "local" => String::new(),
                    _ => format!("git/git/{}", git.sha),
                };

                let system_requirements = registry
                    .system_requirements(k, &v.version)
                    .filter(|_| lock_needs_system_requirements(platform.as_deref(), git.binary));
                pkgs.push(RprojLockPackage {
                    package: k.to_string(),
                    version: v.version.to_string(),
                    binary: git.binary,
                    platform: if git.binary {
                        platform.clone().unwrap_or_else(|| "source".to_string())
                    } else {
                        "source".to_string()
                    },
                    dependencies: deps,
                    metadata,
                    sources,
                    target,
                    groups: vec![],
                    extra_groups: vec![],
                    is_project: false,
                    repository: None,
                    system_requirements,
                    os_type: registry.os_type(k, &v.version),
                });
                continue;
            }

            let binary = v.artifact.is_binary();
            // Provenance of the artifact, so that a lockfile install records the
            // same `RemoteHash` / `RemoteLinkingToHashes` a direct install does.
            // A binary knows what it was compiled against; a source build is
            // compiled against whatever the solve picked, so its provenance is
            // read off the solution.
            let mut metadata: HashMap<String, String> = HashMap::new();
            if let Some(sha) = registry.artifact_sha256(k, v) {
                metadata.insert(REMOTE_HASH_FIELD.to_string(), sha);
            }
            if let Some(built) = registry.artifact_built(k, v) {
                metadata.insert(REPO_BUILT_FIELD.to_string(), built);
            }
            let linkingto = if binary {
                registry.artifact_linkingto(k, v)
            } else {
                registry
                    .linkingto_names(k, v)
                    .into_iter()
                    .filter_map(|dep| {
                        let dv = solution.get(&dep)?;
                        let sha = registry.artifact_sha256(&dep, dv)?;
                        Some((dep, dv.version.to_string(), sha))
                    })
                    .collect()
            };
            if !linkingto.is_empty() {
                metadata.insert(
                    REMOTE_LINKINGTO_FIELD.to_string(),
                    format_linkingto(&linkingto),
                );
            }
            // The index's (or the metadata's) URL is snapshot-pinned; the CRAN
            // ones are guesses, and there are two of them because a version
            // that has been superseded has moved into the archive.
            let filename = format!("{}_{}.tar.gz", k, v.version);
            let repository = registry.artifact_repository(k, v);
            let in_cran_layout = |base: &str| {
                vec![
                    format!("{}/src/contrib/{}", base, filename),
                    format!("{}/src/contrib/Archive/{}/{}", base, k, filename),
                ]
            };
            let mut sources = match registry.artifact_url(k, v) {
                Some(url) => vec![url],
                None => in_cran_layout("https://cloud.r-project.org"),
            };
            // The cache file is named after the feed's URL, wherever the
            // file is downloaded from.
            let primary_url = sources[0].clone();
            // A source package of a feed with a mirror, e.g. CRAN's feed for
            // a CRAN mirror, comes from the mirror first, and from the feed's
            // URL if the mirror does not have it. A binary package always
            // comes from the feed's URL.
            if let Some(mirror) = repository
                .as_ref()
                .filter(|_| !binary)
                .and_then(|r| registry.mirror(r))
            {
                let mut mirrored = in_cran_layout(mirror);
                mirrored.retain(|u| !sources.contains(u));
                mirrored.append(&mut sources);
                sources = mirrored;
            }
            // A package of an r-universe repository: the commit it was built
            // from, and that commit as the last source, so that it can be
            // built from git once r-universe replaces the file. There is no
            // `RemoteType`, which would make it a git package.
            if let Some(remote) = registry.r_universe_remote(k, v) {
                metadata.insert(REMOTE_SHA_FIELD.to_string(), remote.sha.clone());
                metadata.insert(REMOTE_URL_FIELD.to_string(), remote.url.clone());
                if let Some(subdir) = &remote.subdir {
                    metadata.insert(REMOTE_SUBDIR_FIELD.to_string(), subdir.clone());
                }
                if let Some(ref_) = &remote.ref_ {
                    metadata.insert(REMOTE_REF_FIELD.to_string(), ref_.clone());
                }
                sources.push(
                    LockSource::Git {
                        url: remote.url,
                        commit: remote.sha,
                        subdir: remote.subdir,
                    }
                    .to_string(),
                );
            }
            // The cache file name has to tell two builds of one version apart,
            // and the repository path does not: several binaries share it.
            // A package of a CRAN-like repository without checksums has no
            // hash, so its URL tells it apart from the same version in
            // another repository.
            let cranlike_url = repository
                .as_ref()
                .filter(|r| r.is_cranlike())
                .map(|_| primary_url.as_str());
            let key = artifact_cache_key(
                metadata
                    .get(REMOTE_HASH_FIELD)
                    .map(|s| s.as_str())
                    .or(cranlike_url),
                if binary {
                    metadata.get(REMOTE_LINKINGTO_FIELD).map(|s| s.as_str())
                } else {
                    None
                },
            );
            let target = target_path(&primary_url, &format!("src/{}", filename), key.as_deref());
            let system_requirements = registry
                .system_requirements(k, &v.version)
                .filter(|_| lock_needs_system_requirements(platform.as_deref(), binary));
            pkgs.push(RprojLockPackage {
                package: k.to_string(),
                version: v.version.to_string(),
                binary,
                platform: if binary {
                    platform.clone().unwrap_or_else(|| "source".to_string())
                } else {
                    "source".to_string()
                },
                dependencies: deps,
                metadata,
                sources,
                target,
                groups: vec![],
                extra_groups: vec![],
                is_project: false,
                repository: registry.lock_repository(k, v),
                system_requirements,
                os_type: registry.os_type(k, &v.version),
            });
        }

        RprojLockTarget {
            r_version,
            platform: platform.unwrap_or_else(|| "source".to_string()),
            direct_dependencies: vec![],
            bioc_version: registry.bioc_version().map(|v| v.to_string()),
            packages: pkgs,
        }
    }
}

/// Just the `version` of a lockfile, to read it without the rest.
#[derive(Deserialize)]
struct RprojLockVersion {
    version: usize,
}

impl RprojLock {
    /// Parse the text of `rproj.lock`, after checking its version, see
    /// [`RprojLock::check_version`].
    ///
    /// Version 5, 6 and 7 lockfiles are read too. Version 5 spells platforms
    /// differently, and they are brought into their canonical spelling here,
    /// in memory. Versions 5 to 7 spell the generic glibc Linux platform
    /// without its glibc version, see
    /// [`RprojLock::upgrade_manylinux_platforms`]. Versions 5 and 6 keep
    /// what is needed to install a remote package in its `metadata`, and its
    /// `sources` are rebuilt from that, see
    /// [`RprojLock::upgrade_remote_sources`]. The next `rig proj lock` writes
    /// the current version.
    pub fn parse(text: &str) -> Result<RprojLock, Box<dyn Error>> {
        let found: RprojLockVersion = toml::from_str(text)?;
        if (RPROJ_LOCK_VERSION_P3M_PLATFORMS..=RPROJ_LOCK_VERSION_PLAIN_GNU)
            .contains(&found.version)
        {
            let mut lock: RprojLock = toml::from_str(text)?;
            if found.version == RPROJ_LOCK_VERSION_P3M_PLATFORMS {
                if let Err(e) = lock.normalize_platforms() {
                    bail!(
                        "This {} is version {}, written by an older rig, and its \
                         platforms cannot be read: {}. Run `rig proj lock` to \
                         write it again.",
                        RPROJ_LOCK_FILE,
                        found.version,
                        e
                    );
                }
            }
            lock.upgrade_manylinux_platforms();
            if found.version <= RPROJ_LOCK_VERSION_METADATA_SOURCES {
                lock.upgrade_remote_sources();
            }
            lock.version = RPROJ_LOCK_VERSION;
            return Ok(lock);
        }
        Self::check_version(text)?;
        Ok(toml::from_str(text)?)
    }

    /// Rebuild the `sources` of every git/GitHub/url package from its
    /// `Remote*` `metadata`, see [`LockSource::from_remote`]. An older
    /// lockfile wrote `sources` that the installer never read for these
    /// packages (a codeload tarball for GitHub, `git+<url>#<sha>` without
    /// the subdir, the bare URL of an archive). A local package keeps its
    /// `sources` if it has any: the project's own entry already holds its
    /// `file://` URL.
    fn upgrade_remote_sources(&mut self) {
        for package in self.targets.iter_mut().flat_map(|t| t.packages.iter_mut()) {
            let get = |field: &str| package.metadata.get(field).map(|s| s.as_str());
            let Some(remote_type) = get(REMOTE_TYPE_FIELD) else {
                continue;
            };
            let url = get(REMOTE_URL_FIELD).unwrap_or_default();
            let sha = get(REMOTE_SHA_FIELD).unwrap_or_default();
            if remote_type == "local" {
                if !package.sources.is_empty() {
                    continue;
                }
            } else if url.is_empty() || sha.is_empty() {
                continue;
            }
            let source = LockSource::from_remote(remote_type, url, sha, get(REMOTE_SUBDIR_FIELD));
            if let Some(source) = source {
                package.sources = vec![source.to_string()];
            }
        }
    }

    /// Rewrite the generic glibc Linux platform of every target and package,
    /// `<arch>-unknown-linux-gnu`, into its current spelling,
    /// `<arch>-unknown-linux-gnu-manylinux_2_28`.
    fn upgrade_manylinux_platforms(&mut self) {
        let upgrade = |platform: &mut String| {
            for arch in ["x86_64", "aarch64"] {
                if *platform == format!("{}-unknown-linux-gnu", arch) {
                    *platform = format!(
                        "{}-unknown-linux-gnu-{}",
                        arch,
                        crate::repos::binaries::MANYLINUX
                    );
                }
            }
        };
        for target in &mut self.targets {
            upgrade(&mut target.platform);
            for package in &mut target.packages {
                upgrade(&mut package.platform);
            }
        }
    }

    /// Rewrite the platform of every target and package into its canonical
    /// spelling, see [`crate::platform::normalize_platform`].
    fn normalize_platforms(&mut self) -> Result<(), Box<dyn Error>> {
        let mut seen: HashMap<String, String> = HashMap::new();
        let mut normalize = |platform: &mut String| -> Result<(), Box<dyn Error>> {
            if !seen.contains_key(platform.as_str()) {
                let canonical = crate::platform::normalize_platform(platform)?;
                seen.insert(platform.clone(), canonical);
            }
            *platform = seen[platform.as_str()].clone();
            Ok(())
        };
        for target in &mut self.targets {
            normalize(&mut target.platform)?;
            for package in &mut target.packages {
                normalize(&mut package.platform)?;
            }
        }
        Ok(())
    }

    /// Fail on lockfile text that is not the version rig reads.
    ///
    /// Every field of a package entry is required, so a lockfile of another
    /// version usually fails to deserialize anyway, but with a serde message
    /// about a missing field that says nothing about what to do. The version
    /// is read on its own, and first, so that the message can.
    pub fn check_version(text: &str) -> Result<(), Box<dyn Error>> {
        let found: RprojLockVersion = toml::from_str(text)?;
        if found.version > RPROJ_LOCK_VERSION {
            bail!(
                "This {} is version {}, and this rig reads version {}. \
                 Update rig to use it.",
                RPROJ_LOCK_FILE,
                found.version,
                RPROJ_LOCK_VERSION
            );
        }
        if found.version < RPROJ_LOCK_VERSION {
            bail!(
                "This {} is version {}, written by an older rig, and this rig \
                 reads version {}. Run `rig proj lock` to write it again.",
                RPROJ_LOCK_FILE,
                found.version,
                RPROJ_LOCK_VERSION
            );
        }
        Ok(())
    }

    /// Render the lockfile as the TOML text of `rproj.lock`.
    ///
    /// A package's `metadata` map is a table, so the plain serializer writes it
    /// as a `[targets.packages.metadata]` section of its own, which pushes a
    /// handful of `Remote*` fields into a block as tall as the package entry
    /// itself. Writing it as an inline table keeps one package to one block,
    /// and its keys are sorted, because the map is a `HashMap` and would
    /// otherwise land in a different order in every rewrite.
    pub fn to_toml(&self) -> Result<String, Box<dyn Error>> {
        let mut doc: toml_edit::DocumentMut = toml::to_string_pretty(self)?.parse()?;
        let targets = doc
            .get_mut("targets")
            .and_then(|t| t.as_array_of_tables_mut());
        for target in targets.into_iter().flat_map(|ts| ts.iter_mut()) {
            let packages = target
                .get_mut("packages")
                .and_then(|p| p.as_array_of_tables_mut());
            for package in packages.into_iter().flat_map(|ps| ps.iter_mut()) {
                let Some(toml_edit::Item::Table(metadata)) = package.remove("metadata") else {
                    continue;
                };
                let mut metadata = metadata.into_inline_table();
                metadata.sort_values();
                // `into_inline_table()` keeps the decorations of the section
                // the table came from, i.e. the blank line before its header.
                metadata.decor_mut().clear();
                for (mut key, value) in metadata.iter_mut() {
                    key.leaf_decor_mut().clear();
                    value.decor_mut().clear();
                }
                package.insert("metadata", toml_edit::value(metadata));
            }
        }
        Ok(doc.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dcf::{DepVersionSpec, RPackageVersion, VersionConstraintType};
    use std::collections::HashMap;

    fn spec(name: &str, types: &[RDepType], constraints: Vec<VersionConstraint>) -> DepVersionSpec {
        DepVersionSpec {
            name: name.to_string(),
            types: types.to_vec(),
            constraints,
        }
    }

    fn constraint(op: VersionConstraintType, version: &str) -> VersionConstraint {
        VersionConstraint {
            constraint_type: op,
            version: RPackageVersion::from_str(version).unwrap(),
        }
    }

    fn package(deps: Vec<DepVersionSpec>) -> DcfPackage {
        DcfPackage::from_crandb(
            "mypkg".to_string(),
            RPackageVersion::from_str("1.0.0").unwrap(),
            deps,
        )
    }

    fn sample_package() -> RprojLockPackage {
        RprojLockPackage {
            package: "cli".to_string(),
            version: "3.6.0".to_string(),
            binary: true,
            platform: "aarch64-apple-darwin".to_string(),
            dependencies: vec!["rlang".to_string()],
            metadata: HashMap::from([("RemoteSha".to_string(), "abc123".to_string())]),
            sources: vec!["https://example.com/cli.tgz".to_string()],
            target: "cli.tgz".to_string(),
            groups: vec!["main".to_string()],
            extra_groups: vec![],
            is_project: false,
            repository: None,
            system_requirements: None,
            os_type: None,
        }
    }

    fn dep(v: &str) -> Dependency {
        Dependency::Version(v.to_string())
    }

    #[test]
    fn minimal_manifest_serializes_expected() {
        let text = toml::to_string_pretty(&Rproj::minimal("mypkg")).unwrap();
        assert_eq!(
            text,
            "[project]\n\
             name = \"mypkg\"\n\
             version = \"0.1.0\"\n\
             type = \"project\"\n\
             \n\
             [dependencies]\n\
             R = \">= 4.1\"\n"
        );
        // and it parses back to the same value
        let parsed: Rproj = toml::from_str(&text).unwrap();
        assert_eq!(parsed, Rproj::minimal("mypkg"));
    }

    #[test]
    fn minimal_manifest_records_the_projects_r_version() {
        // The patch level is dropped: a project practically never means "at
        // least this patch release".
        let m = Rproj::minimal_for_r("mypkg", "4.6.1").unwrap();
        assert_eq!(
            m.dependencies.get("R"),
            Some(&Dependency::Version(">= 4.6".to_string()))
        );
        // A two-part version is fine, too.
        let m2 = Rproj::minimal_for_r("mypkg", "4.6").unwrap();
        assert_eq!(m2, m);
        // and it round-trips
        let text = toml::to_string_pretty(&m).unwrap();
        assert_eq!(toml::from_str::<Rproj>(&text).unwrap(), m);

        assert!(Rproj::minimal_for_r("mypkg", "devel").is_err());
    }

    #[test]
    fn full_manifest_roundtrips_through_toml() {
        let mut m = Rproj::minimal("mypkg");
        m.project.type_ = Some("package".to_string());
        m.project.title = Some("A Modern Thing".to_string());
        m.project.license = Some("MIT + file LICENSE".to_string());
        m.project.keywords = Some(vec!["cli".to_string()]);
        m.project.authors = vec![Author {
            given: Some("Gábor".to_string()),
            family: Some("Csárdi".to_string()),
            middle: None,
            name: None,
            email: Some("gabor@posit.co".to_string()),
            roles: vec!["aut".to_string(), "cre".to_string()],
            orcid: Some("0000-0001-7098-9676".to_string()),
            ror: None,
            comment: None,
        }];
        m.project
            .urls
            .insert("homepage".to_string(), "https://example.org".to_string());

        m.dependencies.insert("cli".to_string(), dep(">= 3.6.5"));
        m.dependencies.insert(
            "ts".to_string(),
            Dependency::Detailed(Box::new(DepTable {
                git: Some("https://github.com/gaborcsardi/ts".to_string()),
                branch: Some("main".to_string()),
                ..Default::default()
            })),
        );
        m.linking_dependencies
            .insert("Rcpp".to_string(), dep(">= 1.0"));

        let mut viz = BTreeMap::new();
        viz.insert("ggplot2".to_string(), dep("*"));
        m.optional_dependencies.insert("viz".to_string(), viz);

        let mut test_deps = BTreeMap::new();
        test_deps.insert("testthat".to_string(), dep(">= 3.0"));
        m.dependency_groups.insert(
            "test".to_string(),
            Group {
                include_groups: vec![],
                dependencies: test_deps,
            },
        );
        m.dependency_groups.insert(
            "extra".to_string(),
            Group {
                include_groups: vec!["test".to_string()],
                dependencies: BTreeMap::from([("lintr".to_string(), dep("*"))]),
            },
        );

        m.repository = vec![Repository::at_url("CRAN", "https://cran.r-project.org")];
        m.build = Some(Build {
            byte_compile: Some(true),
            needs_compilation: Some(true),
            lazy_data: None,
            biarch: None,
            keep_source: Some(false),
        });
        m.bin = vec![Bin {
            name: "report".to_string(),
            path: "scripts/report.R".to_string(),
            description: Some("Build the report".to_string()),
        }];
        m.config.insert(
            "testthat".to_string(),
            toml::Table::from_iter([("edition".to_string(), toml::Value::Integer(3))]),
        );
        m.description.insert(
            "License_is_FOSS".to_string(),
            toml::Value::String("yes".to_string()),
        );
        m.workspace = Some(Workspace {
            members: vec!["packages/*".to_string()],
            exclude: vec![],
            dependencies: BTreeMap::from([("cli".to_string(), dep(">= 3.6.5"))]),
        });

        let text = toml::to_string_pretty(&m).unwrap();
        let parsed: Rproj = toml::from_str(&text).unwrap();
        assert_eq!(parsed, m);
    }

    #[test]
    fn roundtrips_through_toml() {
        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: Default::default(),
            targets: vec![RprojLockTarget {
                r_version: "4.6".to_string(),
                platform: "aarch64-apple-darwin".to_string(),
                direct_dependencies: vec![],
                bioc_version: None,
                packages: vec![sample_package()],
            }],
        };
        let text = lock.to_toml().unwrap();
        let parsed: RprojLock = toml::from_str(&text).unwrap();
        assert_eq!(parsed.version, RPROJ_LOCK_VERSION);
        assert_eq!(parsed.targets.len(), 1);
        assert_eq!(parsed.targets[0].r_version, "4.6");
        assert_eq!(parsed.targets[0].packages[0].package, "cli");
        assert_eq!(
            parsed.targets[0].packages[0].metadata.get("RemoteSha"),
            Some(&"abc123".to_string())
        );
    }

    #[test]
    fn os_type_roundtrips_and_is_omitted_when_unset() {
        let mut rdesk = sample_package();
        rdesk.package = "RDesk".to_string();
        rdesk.os_type = Some("windows".to_string());
        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: Default::default(),
            targets: vec![RprojLockTarget {
                r_version: "4.6".to_string(),
                platform: "source".to_string(),
                direct_dependencies: vec![],
                bioc_version: None,
                packages: vec![sample_package(), rdesk],
            }],
        };
        let text = lock.to_toml().unwrap();
        assert_eq!(text.matches("os_type").count(), 1);
        let parsed: RprojLock = toml::from_str(&text).unwrap();
        let packages = &parsed.targets[0].packages;
        assert_eq!(packages[0].os_type, None);
        assert_eq!(packages[1].os_type.as_deref(), Some("windows"));
    }

    #[test]
    fn roundtrips_several_targets_through_toml() {
        let mut linux_package = sample_package();
        linux_package.platform = "x86_64-pc-linux-gnu".to_string();

        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: Default::default(),
            targets: vec![
                RprojLockTarget {
                    r_version: "4.5".to_string(),
                    platform: "x86_64-pc-linux-gnu".to_string(),
                    direct_dependencies: vec![],
                    bioc_version: None,
                    packages: vec![linux_package],
                },
                RprojLockTarget {
                    r_version: "4.6".to_string(),
                    platform: "aarch64-apple-darwin".to_string(),
                    direct_dependencies: vec![],
                    bioc_version: None,
                    packages: vec![sample_package()],
                },
            ],
        };
        let text = lock.to_toml().unwrap();
        let parsed: RprojLock = toml::from_str(&text).unwrap();
        assert_eq!(parsed.targets.len(), 2);
        assert_eq!(parsed.targets[0].r_version, "4.5");
        assert_eq!(parsed.targets[0].platform, "x86_64-pc-linux-gnu");
        assert_eq!(parsed.targets[1].r_version, "4.6");
        assert_eq!(parsed.targets[1].platform, "aarch64-apple-darwin");
    }

    #[test]
    fn package_metadata_is_written_as_a_sorted_inline_table() {
        let mut package = sample_package();
        package.metadata = HashMap::from([
            ("RemoteType".to_string(), "github".to_string()),
            ("RemoteSha".to_string(), "abc123".to_string()),
            ("RemoteRepo".to_string(), "cli".to_string()),
        ]);
        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: Default::default(),
            targets: vec![RprojLockTarget {
                r_version: "4.6".to_string(),
                platform: "aarch64-apple-darwin".to_string(),
                direct_dependencies: vec![],
                bioc_version: None,
                packages: vec![package],
            }],
        };
        let text = lock.to_toml().unwrap();
        assert!(text.contains(
            "metadata = { RemoteRepo = \"cli\", RemoteSha = \"abc123\", RemoteType = \"github\" }\n"
        ));
        assert!(!text.contains("[targets.packages.metadata]"));

        let parsed: RprojLock = toml::from_str(&text).unwrap();
        assert_eq!(
            parsed.targets[0].packages[0].metadata.get("RemoteType"),
            Some(&"github".to_string())
        );
    }

    #[test]
    fn merge_description_imports_go_to_dependencies() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.clear();
        let pkg = package(vec![spec(
            "cli",
            &[RDepType::Imports],
            vec![constraint(VersionConstraintType::GreaterOrEqual, "3.6.5")],
        )]);
        m.merge_description(&pkg);
        assert_eq!(m.dependencies.get("cli"), Some(&dep(">= 3.6.5")));
    }

    #[test]
    fn merge_description_depends_sets_attach() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.clear();
        let pkg = package(vec![spec("crayon", &[RDepType::Depends], vec![])]);
        m.merge_description(&pkg);
        assert_eq!(
            m.dependencies.get("crayon"),
            Some(&Dependency::Detailed(Box::new(DepTable {
                version: Some("*".to_string()),
                attach: Some(true),
                ..Default::default()
            })))
        );
    }

    #[test]
    fn merge_description_r_depends_stays_plain() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.clear();
        let pkg = package(vec![spec(
            "R",
            &[RDepType::Depends],
            vec![constraint(VersionConstraintType::GreaterOrEqual, "4.1")],
        )]);
        m.merge_description(&pkg);
        assert_eq!(m.dependencies.get("R"), Some(&dep(">= 4.1")));
    }

    #[test]
    fn merge_description_linkingto_lands_in_both_tables() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.clear();
        let pkg = package(vec![spec(
            "Rcpp",
            &[RDepType::Imports, RDepType::LinkingTo],
            vec![constraint(VersionConstraintType::GreaterOrEqual, "1.0")],
        )]);
        m.merge_description(&pkg);
        assert_eq!(m.dependencies.get("Rcpp"), Some(&dep(">= 1.0")));
        assert_eq!(m.linking_dependencies.get("Rcpp"), Some(&dep(">= 1.0")));
    }

    #[test]
    fn merge_description_suggests_and_enhances_go_to_groups() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.clear();
        let pkg = package(vec![
            spec("testthat", &[RDepType::Suggests], vec![]),
            spec("otherpkg", &[RDepType::Enhances], vec![]),
        ]);
        m.merge_description(&pkg);
        assert_eq!(
            m.dependency_groups
                .get("dev")
                .unwrap()
                .dependencies
                .get("testthat"),
            Some(&dep("*"))
        );
        assert_eq!(
            m.dependency_groups
                .get("enhances")
                .unwrap()
                .dependencies
                .get("otherpkg"),
            Some(&dep("*"))
        );
        assert!(m.dependencies.is_empty());
    }

    #[test]
    fn merge_description_upserts_existing_entry() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.insert("cli".to_string(), dep(">= 1.0"));
        let pkg = package(vec![spec(
            "cli",
            &[RDepType::Imports],
            vec![constraint(VersionConstraintType::GreaterOrEqual, "3.6.5")],
        )]);
        m.merge_description(&pkg);
        assert_eq!(m.dependencies.get("cli"), Some(&dep(">= 3.6.5")));
    }

    /// The `(types, constraint strings)` of a converted manifest's dependency,
    /// or `None` if the package is not in the solver's dependency list.
    fn converted<'a>(
        deps: &'a PackageDependencies,
        name: &str,
    ) -> Option<(&'a [RDepType], Vec<String>)> {
        deps.dependencies.iter().find(|d| d.name == name).map(|d| {
            (
                d.types.as_slice(),
                d.constraints
                    .iter()
                    .map(|c| format!("{} {}", c.constraint_type, c.version))
                    .collect(),
            )
        })
    }

    #[test]
    fn to_dep_version_specs_plain_entry_is_an_import() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.insert("cli".to_string(), dep(">= 3.6.5"));
        let deps = m.to_dep_version_specs(false).unwrap();
        assert_eq!(
            converted(&deps, "cli"),
            Some((&[RDepType::Imports][..], vec![">= 3.6.5".to_string()]))
        );
    }

    #[test]
    fn to_dep_version_specs_attach_is_a_depends() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.insert(
            "crayon".to_string(),
            Dependency::Detailed(Box::new(DepTable {
                version: Some("*".to_string()),
                attach: Some(true),
                ..Default::default()
            })),
        );
        let deps = m.to_dep_version_specs(false).unwrap();
        assert_eq!(
            converted(&deps, "crayon"),
            Some((&[RDepType::Depends][..], vec![]))
        );
    }

    #[test]
    fn to_dep_version_specs_r_is_a_depends_with_its_constraint() {
        let deps = Rproj::minimal("mypkg").to_dep_version_specs(false).unwrap();
        assert_eq!(
            converted(&deps, "R"),
            Some((&[RDepType::Depends][..], vec![">= 4.1".to_string()]))
        );
    }

    #[test]
    fn to_dep_version_specs_versionless_source_has_no_constraints() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.insert(
            "ts".to_string(),
            Dependency::Detailed(Box::new(DepTable {
                git: Some("https://github.com/gaborcsardi/ts".to_string()),
                ..Default::default()
            })),
        );
        let deps = m.to_dep_version_specs(false).unwrap();
        assert_eq!(
            converted(&deps, "ts"),
            Some((&[RDepType::Imports][..], vec![]))
        );
    }

    #[test]
    fn to_dep_version_specs_merges_linkingto_into_one_entry() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.insert("Rcpp".to_string(), dep(">= 1.0"));
        m.linking_dependencies
            .insert("Rcpp".to_string(), dep(">= 1.0"));
        let deps = m.to_dep_version_specs(false).unwrap();
        assert_eq!(
            converted(&deps, "Rcpp"),
            Some((
                &[RDepType::Imports, RDepType::LinkingTo][..],
                vec![">= 1.0".to_string()]
            ))
        );
    }

    #[test]
    fn to_dep_version_specs_multiple_constraints_split_on_comma() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies
            .insert("cli".to_string(), dep(">= 1.0, << 2.0"));
        let deps = m.to_dep_version_specs(false).unwrap();
        assert_eq!(
            converted(&deps, "cli"),
            Some((
                &[RDepType::Imports][..],
                vec![">= 1.0".to_string(), "<< 2.0".to_string()]
            ))
        );
    }

    #[test]
    fn to_dep_version_specs_groups_are_soft_and_need_dev() {
        let mut m = Rproj::minimal("mypkg");
        m.dependency_groups.insert(
            "dev".to_string(),
            Group {
                include_groups: vec![],
                dependencies: BTreeMap::from([("testthat".to_string(), dep(">= 3.0"))]),
            },
        );
        m.dependency_groups.insert(
            "enhances".to_string(),
            Group {
                include_groups: vec![],
                dependencies: BTreeMap::from([("otherpkg".to_string(), dep("*"))]),
            },
        );
        // an unknown group has no DESCRIPTION dependency type, but is still
        // solved, as a `Suggests`
        m.dependency_groups.insert(
            "docs".to_string(),
            Group {
                include_groups: vec![],
                dependencies: BTreeMap::from([("pkgdown".to_string(), dep("*"))]),
            },
        );

        let deps = m.to_dep_version_specs(false).unwrap();
        assert_eq!(converted(&deps, "testthat"), None);
        assert_eq!(converted(&deps, "otherpkg"), None);
        assert_eq!(converted(&deps, "pkgdown"), None);

        let deps = m.to_dep_version_specs(true).unwrap();
        assert_eq!(
            converted(&deps, "testthat"),
            Some((&[RDepType::Suggests][..], vec![">= 3.0".to_string()]))
        );
        assert_eq!(
            converted(&deps, "pkgdown"),
            Some((&[RDepType::Suggests][..], vec![]))
        );
        assert_eq!(
            converted(&deps, "otherpkg"),
            Some((&[RDepType::Enhances][..], vec![]))
        );
    }

    #[test]
    fn to_dep_version_specs_optional_dependencies_are_soft_and_need_dev() {
        let mut m = Rproj::minimal("mypkg");
        m.optional_dependencies.insert(
            "viz".to_string(),
            BTreeMap::from([("ggplot2".to_string(), dep(">= 3.4"))]),
        );

        let deps = m.to_dep_version_specs(false).unwrap();
        assert_eq!(converted(&deps, "ggplot2"), None);

        let deps = m.to_dep_version_specs(true).unwrap();
        assert_eq!(
            converted(&deps, "ggplot2"),
            Some((&[RDepType::Suggests][..], vec![">= 3.4".to_string()]))
        );
    }

    #[test]
    fn dependency_group_roots_includes_optional_dependency_extras() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.insert("cli".to_string(), dep("*"));
        m.optional_dependencies.insert(
            "viz".to_string(),
            BTreeMap::from([("ggplot2".to_string(), dep("*"))]),
        );

        let roots = m.dependency_group_roots().unwrap();
        assert!(roots.get("main").unwrap().contains(&"cli".to_string()));
        assert_eq!(roots.get("viz"), Some(&vec!["ggplot2".to_string()]));
    }

    #[test]
    fn dependency_group_roots_includes_arbitrary_dependency_groups() {
        let mut m = Rproj::minimal("mypkg");
        m.dependency_groups.insert(
            "docs".to_string(),
            Group {
                include_groups: vec![],
                dependencies: BTreeMap::from([("pkgdown".to_string(), dep("*"))]),
            },
        );

        let roots = m.dependency_group_roots().unwrap();
        assert_eq!(roots.get("docs"), Some(&vec!["pkgdown".to_string()]));
    }

    #[test]
    fn include_groups_pulls_in_the_included_groups_packages() {
        let mut m = Rproj::minimal("mypkg");
        m.dependency_groups.insert(
            "test".to_string(),
            Group {
                include_groups: vec![],
                dependencies: BTreeMap::from([("testthat".to_string(), dep("*"))]),
            },
        );
        m.dependency_groups.insert(
            "dev".to_string(),
            Group {
                include_groups: vec!["test".to_string()],
                dependencies: BTreeMap::from([("devtools".to_string(), dep("*"))]),
            },
        );

        let roots = m.dependency_group_roots().unwrap();
        let mut dev = roots.get("dev").unwrap().clone();
        dev.sort();
        assert_eq!(dev, vec!["devtools".to_string(), "testthat".to_string()]);
    }

    #[test]
    fn include_groups_is_recursive() {
        let mut m = Rproj::minimal("mypkg");
        m.dependency_groups.insert(
            "c".to_string(),
            Group {
                include_groups: vec![],
                dependencies: BTreeMap::from([("pkgc".to_string(), dep("*"))]),
            },
        );
        m.dependency_groups.insert(
            "b".to_string(),
            Group {
                include_groups: vec!["c".to_string()],
                dependencies: BTreeMap::new(),
            },
        );
        m.dependency_groups.insert(
            "a".to_string(),
            Group {
                include_groups: vec!["b".to_string()],
                dependencies: BTreeMap::new(),
            },
        );

        let roots = m.dependency_group_roots().unwrap();
        assert_eq!(roots.get("a"), Some(&vec!["pkgc".to_string()]));
    }

    #[test]
    fn include_groups_detects_a_cycle() {
        let mut m = Rproj::minimal("mypkg");
        m.dependency_groups.insert(
            "a".to_string(),
            Group {
                include_groups: vec!["b".to_string()],
                dependencies: BTreeMap::new(),
            },
        );
        m.dependency_groups.insert(
            "b".to_string(),
            Group {
                include_groups: vec!["a".to_string()],
                dependencies: BTreeMap::new(),
            },
        );

        assert!(m.dependency_group_roots().is_err());
    }

    #[test]
    fn include_groups_errors_on_an_unknown_group_name() {
        let mut m = Rproj::minimal("mypkg");
        m.dependency_groups.insert(
            "dev".to_string(),
            Group {
                include_groups: vec!["nope".to_string()],
                dependencies: BTreeMap::new(),
            },
        );

        assert!(m.dependency_group_roots().is_err());
    }

    #[test]
    fn to_dep_version_specs_include_groups_are_soft_and_need_dev() {
        let mut m = Rproj::minimal("mypkg");
        m.dependency_groups.insert(
            "test".to_string(),
            Group {
                include_groups: vec![],
                dependencies: BTreeMap::from([("testthat".to_string(), dep("*"))]),
            },
        );
        m.dependency_groups.insert(
            "dev".to_string(),
            Group {
                include_groups: vec!["test".to_string()],
                dependencies: BTreeMap::new(),
            },
        );

        let nodev = m.to_dep_version_specs(false).unwrap();
        assert!(converted(&nodev, "testthat").is_none());

        let dev = m.to_dep_version_specs(true).unwrap();
        assert_eq!(
            converted(&dev, "testthat"),
            Some((&[RDepType::Suggests][..], vec![]))
        );
    }

    #[test]
    fn to_dep_version_specs_keeps_a_soft_dep_that_is_also_hard() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.insert("cli".to_string(), dep(">= 3.6.5"));
        m.dependency_groups.insert(
            "dev".to_string(),
            Group {
                include_groups: vec![],
                dependencies: BTreeMap::from([("cli".to_string(), dep("*"))]),
            },
        );
        let deps = m.to_dep_version_specs(false).unwrap();
        assert_eq!(
            converted(&deps, "cli"),
            Some((
                &[RDepType::Imports, RDepType::Suggests][..],
                vec![">= 3.6.5".to_string()]
            ))
        );
    }

    #[test]
    fn to_dep_version_specs_round_trips_a_description() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.clear();
        let pkg = package(vec![
            spec(
                "R",
                &[RDepType::Depends],
                vec![constraint(VersionConstraintType::GreaterOrEqual, "4.1")],
            ),
            spec("crayon", &[RDepType::Depends], vec![]),
            spec(
                "cli",
                &[RDepType::Imports],
                vec![constraint(VersionConstraintType::GreaterOrEqual, "3.6.5")],
            ),
            spec("Rcpp", &[RDepType::Imports, RDepType::LinkingTo], vec![]),
            spec("testthat", &[RDepType::Suggests], vec![]),
            spec("otherpkg", &[RDepType::Enhances], vec![]),
        ]);
        m.merge_description(&pkg);

        let deps = m.to_dep_version_specs(true).unwrap();
        let mut expected = pkg.dependencies.dependencies.clone();
        expected.sort_by(|a, b| a.name.cmp(&b.name));
        let mut got = deps.dependencies.clone();
        got.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(got, expected);
    }

    #[test]
    fn merge_description_multiple_constraints_join_with_comma() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.clear();
        let pkg = package(vec![spec(
            "cli",
            &[RDepType::Imports],
            vec![
                constraint(VersionConstraintType::GreaterOrEqual, "1.0"),
                constraint(VersionConstraintType::Less, "2.0"),
            ],
        )]);
        m.merge_description(&pkg);
        assert_eq!(m.dependencies.get("cli"), Some(&dep(">= 1.0, << 2.0")));
    }

    /// The constraints of a version requirement as `("op", "version")` pairs,
    /// which read more clearly in the expansion tests below than a
    /// `VersionConstraint` literal does.
    fn expanded(version: &str) -> Vec<(String, String)> {
        parse_constraints(version)
            .unwrap()
            .iter()
            .map(|c| (c.constraint_type.to_string(), c.version.to_string()))
            .collect()
    }

    fn range(lower: &str, upper: &str) -> Vec<(String, String)> {
        vec![
            (">=".to_string(), lower.to_string()),
            ("<<".to_string(), upper.to_string()),
        ]
    }

    #[test]
    fn a_caret_requirement_allows_the_leftmost_non_zero_component_to_stay() {
        assert_eq!(expanded("^1.2.3"), range("1.2.3", "2.0.0"));
        assert_eq!(expanded("^0.2.3"), range("0.2.3", "0.3.0"));
        assert_eq!(expanded("^0.0.3"), range("0.0.3", "0.0.4"));
        assert_eq!(expanded("^1.2"), range("1.2", "2.0"));
        assert_eq!(expanded("^1"), range("1", "2"));
        assert_eq!(expanded("^0"), range("0", "1"));
        assert_eq!(expanded("^0.0"), range("0.0", "0.1"));
        // R versions are not semver, they can have any number of components.
        assert_eq!(expanded("^1.1.0.9000"), range("1.1.0.9000", "2.0.0.0"));
    }

    #[test]
    fn a_bare_version_is_a_caret_requirement() {
        assert_eq!(expanded("1.2.3"), expanded("^1.2.3"));
        assert_eq!(expanded("0.0.3"), expanded("^0.0.3"));
    }

    #[test]
    fn a_tilde_requirement_allows_the_last_component_to_move() {
        assert_eq!(expanded("~1.2.3"), range("1.2.3", "1.3.0"));
        assert_eq!(expanded("~1.2"), range("1.2", "1.3"));
        assert_eq!(expanded("~1"), range("1", "2"));
        assert_eq!(expanded("~0.0.3"), range("0.0.3", "0.1.0"));
        assert_eq!(expanded("~1.1.0.9000"), range("1.1.0.9000", "1.2.0.0"));
    }

    #[test]
    fn the_operator_requirements_are_unchanged() {
        assert_eq!(
            expanded(">= 1.2"),
            vec![(">=".to_string(), "1.2".to_string())]
        );
        assert_eq!(
            expanded("= 1.2.3"),
            vec![("=".to_string(), "1.2.3".to_string())]
        );
        assert_eq!(expanded(">= 1.0, < 2.0"), range("1.0", "2.0"));
        assert_eq!(expanded("*"), vec![]);
        assert_eq!(expanded(""), vec![]);
    }

    #[test]
    fn an_unparseable_requirement_is_an_error() {
        assert!(parse_constraints("nope").is_err());
        assert!(parse_constraints("^nope").is_err());
        assert!(parse_constraints("^").is_err());
        assert!(parse_constraints(">= 1.0, nope").is_err());
    }

    #[test]
    fn an_add_spec_without_a_version_means_any_version() {
        assert_eq!(
            parse_add_spec("dplyr").unwrap(),
            ("dplyr".to_string(), "*".to_string())
        );
    }

    #[test]
    fn an_add_specs_bare_version_becomes_an_explicit_caret() {
        assert_eq!(
            parse_add_spec("dplyr@1.1.0").unwrap(),
            ("dplyr".to_string(), "^1.1.0".to_string())
        );
        assert_eq!(
            parse_add_spec("dplyr@^1.1.0").unwrap(),
            ("dplyr".to_string(), "^1.1.0".to_string())
        );
    }

    #[test]
    fn an_add_specs_other_versions_are_kept_as_they_are() {
        assert_eq!(
            parse_add_spec("cli@>= 3.6").unwrap(),
            ("cli".to_string(), ">= 3.6".to_string())
        );
        assert_eq!(
            parse_add_spec(" rlang@>= 1.0, < 2.0 ").unwrap(),
            ("rlang".to_string(), ">= 1.0, < 2.0".to_string())
        );
        assert_eq!(
            parse_add_spec("tidyr@~1.3.0").unwrap(),
            ("tidyr".to_string(), "~1.3.0".to_string())
        );
    }

    #[test]
    fn an_invalid_add_spec_is_an_error() {
        // No version after the `@`, no package name, and a version
        // requirement that does not parse.
        assert!(parse_add_spec("dplyr@").is_err());
        assert!(parse_add_spec("@1.0").is_err());
        assert!(parse_add_spec("").is_err());
        assert!(parse_add_spec("dplyr@nope").is_err());
        assert!(parse_add_spec("dplyr (>= 1.0)").is_err());
    }

    #[test]
    fn add_dependency_adds_a_new_dependency() {
        let mut m = Rproj::minimal("mypkg");
        assert_eq!(m.add_dependency("dplyr", "^1.1.0", false), None);
        assert_eq!(m.dependencies.get("dplyr"), Some(&dep("^1.1.0")));
        assert!(m.dependency_groups.is_empty());
    }

    #[test]
    fn add_dependency_dev_adds_to_the_dev_group() {
        let mut m = Rproj::minimal("mypkg");
        assert_eq!(m.add_dependency("testthat", ">= 3.0", true), None);
        assert!(!m.dependencies.contains_key("testthat"));
        assert_eq!(
            m.dependency_groups
                .get("dev")
                .unwrap()
                .dependencies
                .get("testthat"),
            Some(&dep(">= 3.0"))
        );
    }

    #[test]
    fn add_dependency_returns_the_previous_requirement() {
        let mut m = Rproj::minimal("mypkg");
        m.add_dependency("dplyr", "^1.0.0", false);
        assert_eq!(
            m.add_dependency("dplyr", "^1.1.0", false),
            Some("^1.0.0".to_string())
        );
        assert_eq!(m.dependencies.get("dplyr"), Some(&dep("^1.1.0")));
    }

    #[test]
    fn add_dependency_keeps_an_existing_entrys_other_fields() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.insert(
            "ts".to_string(),
            Dependency::Detailed(Box::new(DepTable {
                git: Some("https://github.com/gaborcsardi/ts".to_string()),
                attach: Some(true),
                ..Default::default()
            })),
        );
        // The entry had no version requirement, so the previous one reads as
        // "any version".
        assert_eq!(
            m.add_dependency("ts", ">= 1.0", false),
            Some("*".to_string())
        );
        assert_eq!(
            m.dependencies.get("ts"),
            Some(&Dependency::Detailed(Box::new(DepTable {
                version: Some(">= 1.0".to_string()),
                git: Some("https://github.com/gaborcsardi/ts".to_string()),
                attach: Some(true),
                ..Default::default()
            })))
        );
    }

    /// A `{ workspace = true }` entry, as a member manifest spells it.
    fn inherited() -> Dependency {
        Dependency::Detailed(Box::new(DepTable {
            workspace: Some(true),
            ..Default::default()
        }))
    }

    /// A workspace root's `[workspace.dependencies]` with one entry.
    fn workspace_with(name: &str, dep: Dependency) -> Workspace {
        let mut dependencies = BTreeMap::new();
        dependencies.insert(name.to_string(), dep);
        Workspace {
            dependencies,
            ..Default::default()
        }
    }

    #[test]
    fn inherit_workspace_deps_takes_the_roots_constraint() {
        let ws = workspace_with("cli", dep(">= 3.6.5"));
        let mut m = Rproj::minimal("member");
        m.dependencies.insert("cli".to_string(), inherited());
        m.inherit_workspace_deps(&ws, Path::new("a/rproj.toml"))
            .unwrap();
        let deps = m.to_dep_version_specs(false).unwrap();
        assert_eq!(
            converted(&deps, "cli"),
            Some((&[RDepType::Imports][..], vec![">= 3.6.5".to_string()]))
        );
    }

    #[test]
    fn inherit_workspace_deps_takes_the_roots_source() {
        let ws = workspace_with(
            "ts",
            Dependency::Detailed(Box::new(DepTable {
                git: Some("https://github.com/gaborcsardi/ts".to_string()),
                ..Default::default()
            })),
        );
        let mut m = Rproj::minimal("member");
        m.dependencies.insert("ts".to_string(), inherited());
        m.inherit_workspace_deps(&ws, Path::new("a/rproj.toml"))
            .unwrap();
        let Some(Dependency::Detailed(t)) = m.dependencies.get("ts") else {
            panic!("not a table: {:?}", m.dependencies.get("ts"));
        };
        assert_eq!(t.git.as_deref(), Some("https://github.com/gaborcsardi/ts"));
        assert_eq!(t.workspace, None);
    }

    #[test]
    fn inherit_workspace_deps_keeps_the_members_own_attach_flag() {
        let ws = workspace_with("crayon", dep(">= 1.5"));
        let mut m = Rproj::minimal("member");
        m.dependencies.insert(
            "crayon".to_string(),
            Dependency::Detailed(Box::new(DepTable {
                workspace: Some(true),
                attach: Some(true),
                ..Default::default()
            })),
        );
        m.inherit_workspace_deps(&ws, Path::new("a/rproj.toml"))
            .unwrap();
        let deps = m.to_dep_version_specs(false).unwrap();
        assert_eq!(
            converted(&deps, "crayon"),
            Some((&[RDepType::Depends][..], vec![">= 1.5".to_string()]))
        );
    }

    #[test]
    fn inherit_workspace_deps_reaches_every_dependency_table() {
        let mut ws = workspace_with("cli", dep(">= 3.6.5"));
        ws.dependencies.insert("cpp11".to_string(), dep(">= 0.4"));
        ws.dependencies
            .insert("testthat".to_string(), dep(">= 3.0"));
        ws.dependencies.insert("curl".to_string(), dep(">= 5.0"));

        let mut m = Rproj::minimal("member");
        m.linking_dependencies
            .insert("cpp11".to_string(), inherited());
        m.dependency_groups.insert(
            "dev".to_string(),
            Group {
                dependencies: BTreeMap::from([("testthat".to_string(), inherited())]),
                ..Default::default()
            },
        );
        m.optional_dependencies.insert(
            "web".to_string(),
            BTreeMap::from([("curl".to_string(), inherited())]),
        );

        m.inherit_workspace_deps(&ws, Path::new("a/rproj.toml"))
            .unwrap();

        let deps = m.to_dep_version_specs(true).unwrap();
        assert_eq!(
            converted(&deps, "cpp11"),
            Some((&[RDepType::LinkingTo][..], vec![">= 0.4".to_string()]))
        );
        assert_eq!(
            converted(&deps, "testthat"),
            Some((&[RDepType::Suggests][..], vec![">= 3.0".to_string()]))
        );
        // Optional dependencies have no DESCRIPTION type and so are not
        // solved, but the entry still has to be resolved, not left inherited.
        let Some(Dependency::Detailed(t)) = m.optional_dependencies.get("web").unwrap().get("curl")
        else {
            panic!("not a table");
        };
        assert_eq!(t.version.as_deref(), Some(">= 5.0"));
    }

    #[test]
    fn inherit_workspace_deps_without_a_root_entry_is_an_error() {
        let ws = workspace_with("cli", dep(">= 3.6.5"));
        let mut m = Rproj::minimal("member");
        m.dependencies.insert("dplyr".to_string(), inherited());
        let err = m
            .inherit_workspace_deps(&ws, Path::new("packages/a/rproj.toml"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("packages/a/rproj.toml"), "{}", err);
        assert!(err.contains("[workspace.dependencies]"), "{}", err);
        assert!(err.contains("dplyr"), "{}", err);
    }

    #[test]
    fn workspace_dependencies_nobody_inherits_are_dormant() {
        let ws = workspace_with("cli", dep(">= 3.6.5"));
        let mut m = Rproj::minimal("member");
        m.inherit_workspace_deps(&ws, Path::new("a/rproj.toml"))
            .unwrap();
        let deps = m.to_dep_version_specs(true).unwrap();
        assert_eq!(converted(&deps, "cli"), None);
    }

    #[test]
    fn remove_dependency_removes_a_hard_dependency() {
        let mut m = Rproj::minimal("mypkg");
        m.add_dependency("dplyr", "^1.1.0", false);
        assert_eq!(m.remove_dependency("dplyr"), Some(dep("^1.1.0")));
        assert!(!m.dependencies.contains_key("dplyr"));
    }

    #[test]
    fn remove_dependency_removes_a_dependency_group_entry() {
        let mut m = Rproj::minimal("mypkg");
        m.add_dependency("testthat", ">= 3.0", true);
        assert_eq!(m.remove_dependency("testthat"), Some(dep(">= 3.0")));
        assert!(!m
            .dependency_groups
            .get("dev")
            .unwrap()
            .dependencies
            .contains_key("testthat"));
    }

    #[test]
    fn remove_dependency_of_a_name_not_listed_anywhere_is_none() {
        let mut m = Rproj::minimal("mypkg");
        assert_eq!(m.remove_dependency("nosuchpkg"), None);
    }

    #[test]
    fn doc_set_dependency_preserves_comments_and_unmodeled_table() {
        let text = r#"[project]
name = "mypkg"
version = "0.1.0"

[dependencies]
# a comment about R
R = ">= 4.1"

[tool.foo]
bar = 1
"#;
        let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
        Rproj::doc_set_dependency(&mut doc, &["dependencies"], "dplyr", &dep("^1.1.0")).unwrap();
        let out = doc.to_string();
        assert!(out.contains("# a comment about R"), "{}", out);
        assert!(out.contains("[tool.foo]"), "{}", out);
        assert!(out.contains("bar = 1"), "{}", out);
        assert!(out.contains("dplyr = \"^1.1.0\""), "{}", out);
    }

    #[test]
    fn doc_set_dependency_creates_missing_dependencies_table() {
        let text = "[project]\nname = \"mypkg\"\nversion = \"0.1.0\"\n";
        let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
        Rproj::doc_set_dependency(&mut doc, &["dependencies"], "R", &dep(">= 4.1")).unwrap();
        let out = doc.to_string();
        assert!(out.contains("[dependencies]"), "{}", out);
        assert!(out.contains("R = \">= 4.1\""), "{}", out);
    }

    #[test]
    fn doc_set_dependency_remote_renders_inline_table() {
        let text = "[project]\nname = \"mypkg\"\nversion = \"0.1.0\"\n\n[dependencies]\n";
        let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
        let value = Dependency::Detailed(Box::new(DepTable {
            git: Some("https://github.com/gaborcsardi/ts".to_string()),
            ..Default::default()
        }));
        Rproj::doc_set_dependency(&mut doc, &["dependencies"], "ts", &value).unwrap();
        let out = doc.to_string();
        assert!(
            out.contains("ts = { git = \"https://github.com/gaborcsardi/ts\" }"),
            "{}",
            out
        );
        assert!(!out.contains("[dependencies.ts]"), "{}", out);
    }

    #[test]
    fn doc_set_dependency_creates_missing_dependency_group() {
        let text = "[project]\nname = \"mypkg\"\nversion = \"0.1.0\"\n";
        let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
        Rproj::doc_set_dependency(
            &mut doc,
            &["dependency-groups", "dev"],
            "testthat",
            &dep(">= 3.0"),
        )
        .unwrap();
        let out = doc.to_string();
        assert!(out.contains("[dependency-groups.dev]"), "{}", out);
        assert!(!out.contains("[dependency-groups]\n"), "{}", out);
        assert!(out.contains("testthat = \">= 3.0\""), "{}", out);
    }

    #[test]
    fn doc_remove_dependency_preserves_comments_and_unmodeled_table() {
        let text = r#"[project]
name = "mypkg"
version = "0.1.0"

[dependencies]
# about dplyr
dplyr = "^1.1.0"
# about R
R = ">= 4.1"

[tool.foo]
bar = 1
"#;
        let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
        assert!(Rproj::doc_remove_dependency(&mut doc, "dplyr"));
        let out = doc.to_string();
        assert!(!out.contains("dplyr"), "{}", out);
        assert!(!out.contains("# about dplyr"), "{}", out);
        assert!(out.contains("# about R"), "{}", out);
        assert!(out.contains("R = \">= 4.1\""), "{}", out);
        assert!(out.contains("[tool.foo]"), "{}", out);
        assert!(out.contains("bar = 1"), "{}", out);
    }

    #[test]
    fn doc_remove_dependency_finds_dependency_in_linking_and_group_tables() {
        let text = r#"[project]
name = "mypkg"
version = "0.1.0"

[linking-dependencies]
Rcpp = ">= 1.0"

[dependency-groups.website]
pkgdown = "*"
"#;
        let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
        assert!(Rproj::doc_remove_dependency(&mut doc, "Rcpp"));
        assert!(Rproj::doc_remove_dependency(&mut doc, "pkgdown"));
        let out = doc.to_string();
        assert!(!out.contains("Rcpp"), "{}", out);
        assert!(!out.contains("pkgdown"), "{}", out);
        assert!(out.contains("[project]"), "{}", out);
    }

    #[test]
    fn doc_set_config_preserves_comments_and_unmodeled_table() {
        let text = r#"[project]
name = "mypkg"
version = "0.1.0"

[config.testthat]
# existing setting
parallel = true

[config.other]
foo = "bar"
"#;
        let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
        Rproj::doc_set_config(&mut doc, "testthat", "edition", &toml::Value::Integer(3));
        let out = doc.to_string();
        assert!(out.contains("# existing setting"), "{}", out);
        assert!(out.contains("parallel = true"), "{}", out);
        assert!(out.contains("edition = 3"), "{}", out);
        assert!(out.contains("[config.other]"), "{}", out);
        assert!(out.contains("foo = \"bar\""), "{}", out);
    }

    #[test]
    fn a_dev_dependency_is_soft_and_needs_dev_to_be_solved() {
        let mut m = Rproj::minimal("mypkg");
        m.add_dependency("testthat", ">= 3.0", true);

        let dev = m.to_dep_version_specs(true).unwrap();
        assert_eq!(
            dev.dependencies
                .iter()
                .find(|d| d.name == "testthat")
                .map(|d| d.types.clone()),
            Some(vec![RDepType::Suggests])
        );

        let nodev = m.to_dep_version_specs(false).unwrap();
        assert!(!nodev.dependencies.iter().any(|d| d.name == "testthat"));
    }

    #[test]
    fn authors_r_parses_a_single_person() {
        let authors = Author::from_authors_r(
            "person(\"Jane\", \"Doe\", email = \"jane@x.com\", role = c(\"aut\", \"cre\"))",
        );
        assert_eq!(
            authors,
            vec![Author {
                given: Some("Jane".to_string()),
                family: Some("Doe".to_string()),
                middle: None,
                name: None,
                email: Some("jane@x.com".to_string()),
                roles: vec!["aut".to_string(), "cre".to_string()],
                orcid: None,
                ror: None,
                comment: None,
            }]
        );
    }

    #[test]
    fn authors_r_parses_multiple_people_in_order() {
        let authors = Author::from_authors_r(
            "c(\n  person(\"Jane\", \"Doe\", role = c(\"aut\", \"cre\")),\n  \
             person(\"John\", \"Smith\", role = \"ctb\")\n)",
        );
        assert_eq!(authors.len(), 2);
        assert_eq!(authors[0].full_name(), "Jane Doe");
        assert_eq!(authors[1].full_name(), "John Smith");
        assert_eq!(authors[1].roles, vec!["ctb".to_string()]);
    }

    #[test]
    fn authors_r_parses_orcid_from_comment() {
        let authors = Author::from_authors_r(
            "person(\"Jane\", \"Doe\", role = \"aut\", \
             comment = c(ORCID = \"0000-0001-7098-9676\"))",
        );
        assert_eq!(authors[0].orcid, Some("0000-0001-7098-9676".to_string()));
    }

    #[test]
    fn authors_r_keeps_a_free_text_comment() {
        let authors = Author::from_authors_r(
            "c(person(\"David Blackman\", role = \"cph\", comment = \"xoshiro256++\"),
               person(\"Jane\", \"Doe\", role = \"aut\",
                 comment = c(\"Wrote the C code\", ORCID = \"0000-0001-7098-9676\")))",
        );
        assert_eq!(
            authors[0].comment,
            Some(AuthorComment::Text("xoshiro256++".to_string()))
        );
        assert_eq!(authors[0].orcid, None);
        assert_eq!(
            authors[1].comment,
            Some(AuthorComment::Text("Wrote the C code".to_string()))
        );
        assert_eq!(authors[1].orcid, Some("0000-0001-7098-9676".to_string()));
    }

    #[test]
    fn person_r_writes_the_free_text_comment() {
        let plain = Author {
            given: Some("David Blackman".to_string()),
            roles: vec!["cph".to_string()],
            comment: Some(AuthorComment::Text("xoshiro256++".to_string())),
            ..Default::default()
        };
        assert_eq!(
            plain.to_person_r(),
            "person(\"David Blackman\", role = \"cph\", comment = \"xoshiro256++\")"
        );
        let mixed = Author {
            given: Some("Jane".to_string()),
            family: Some("Doe".to_string()),
            comment: Some(AuthorComment::Text("Wrote the C code".to_string())),
            orcid: Some("0000-0001-7098-9676".to_string()),
            ..Default::default()
        };
        assert_eq!(
            mixed.to_person_r(),
            "person(\"Jane\", \"Doe\", comment = c(\"Wrote the C code\", \
             ORCID = \"0000-0001-7098-9676\"))"
        );
        // Round trip.
        assert_eq!(Author::from_authors_r(&mixed.to_person_r()), vec![mixed]);
    }

    #[test]
    fn authors_r_keeps_every_comment_entry() {
        let raw = "person(\"Jane\", \"Doe\", comment = c(\"one\", \"two\", \
                   ORCID = \"0000-0001-7098-9676\", affiliation = \"Uni X\", \
                   `first name` = \"J\"))";
        let authors = Author::from_authors_r(raw);
        let author = &authors[0];
        assert_eq!(author.orcid, Some("0000-0001-7098-9676".to_string()));
        let mut table = BTreeMap::new();
        table.insert(
            "text".to_string(),
            StringOrList::Many(vec!["one".to_string(), "two".to_string()]),
        );
        table.insert(
            "affiliation".to_string(),
            StringOrList::One("Uni X".to_string()),
        );
        table.insert("first name".to_string(), StringOrList::One("J".to_string()));
        assert_eq!(author.comment, Some(AuthorComment::Table(table)));
        assert_eq!(
            author.to_person_r(),
            "person(\"Jane\", \"Doe\", comment = c(\"one\", \"two\", \
             ORCID = \"0000-0001-7098-9676\", affiliation = \"Uni X\", \
             \"first name\" = \"J\"))"
        );
        // The manifest form round trips, too.
        let toml = toml::to_string(author).unwrap();
        assert!(
            toml.contains("[comment]\naffiliation = \"Uni X\"\n\"first name\" = \"J\"\ntext = [\"one\", \"two\"]"),
            "{}",
            toml
        );
        assert_eq!(&toml::from_str::<Author>(&toml).unwrap(), author);
        assert_eq!(&Author::from_authors_r(&author.to_person_r())[0], author);
    }

    #[test]
    fn authors_r_keeps_several_unnamed_comments_as_a_list() {
        let authors = Author::from_authors_r("person(\"Jane\", comment = c(\"one\", \"two\"))");
        assert_eq!(
            authors[0].comment,
            Some(AuthorComment::List(vec![
                "one".to_string(),
                "two".to_string()
            ]))
        );
        assert_eq!(
            authors[0].to_person_r(),
            "person(\"Jane\", comment = c(\"one\", \"two\"))"
        );
    }

    #[test]
    fn authors_r_parses_a_positional_email() {
        // `middle` is left out, so the fourth argument is `email`.
        let authors = Author::from_authors_r(
            "person(\"Gábor\", \"Csárdi\", , \"gabor@posit.co\", role = c(\"aut\", \"cre\"))",
        );
        assert_eq!(
            authors,
            vec![Author {
                given: Some("Gábor".to_string()),
                family: Some("Csárdi".to_string()),
                middle: None,
                name: None,
                email: Some("gabor@posit.co".to_string()),
                roles: vec!["aut".to_string(), "cre".to_string()],
                orcid: None,
                ror: None,
                comment: None,
            }]
        );
    }

    #[test]
    fn authors_r_parses_all_arguments_positionally() {
        let authors = Author::from_authors_r(
            "person(\"Jane\", \"Doe\", \"Q\", \"jane@x.com\", \"cre\", \
             c(ORCID = \"0000-0001-7098-9676\"))",
        );
        assert_eq!(
            authors,
            vec![Author {
                given: Some("Jane".to_string()),
                family: Some("Doe".to_string()),
                middle: Some("Q".to_string()),
                name: None,
                email: Some("jane@x.com".to_string()),
                roles: vec!["cre".to_string()],
                orcid: Some("0000-0001-7098-9676".to_string()),
                ror: None,
                comment: None,
            }]
        );
    }

    #[test]
    fn authors_r_matches_positional_args_around_named_ones() {
        // `family` is named, so the second positional argument is `middle`,
        // and the third is `email`.
        let authors = Author::from_authors_r(
            "person(\"Jane\", family = \"Doe\", \"Q\", \"jane@x.com\", role = \"aut\")",
        );
        assert_eq!(
            authors,
            vec![Author {
                given: Some("Jane".to_string()),
                family: Some("Doe".to_string()),
                middle: Some("Q".to_string()),
                name: None,
                email: Some("jane@x.com".to_string()),
                roles: vec!["aut".to_string()],
                orcid: None,
                ror: None,
                comment: None,
            }]
        );
    }

    #[test]
    fn authors_r_skips_a_call_with_no_name() {
        // Only named args, none of which give a name: skipped, not an error.
        let authors = Author::from_authors_r("person(role = \"aut\")");
        assert!(authors.is_empty());
    }

    #[test]
    fn maintainer_parses_name_and_email() {
        let author = Author::from_maintainer("Jane Doe <jane@x.com>").unwrap();
        assert_eq!(author.given, Some("Jane".to_string()));
        assert_eq!(author.family, Some("Doe".to_string()));
        assert_eq!(author.email, Some("jane@x.com".to_string()));
        assert_eq!(author.roles, vec!["cre".to_string()]);
    }

    #[test]
    fn maintainer_without_email_still_parses() {
        let author = Author::from_maintainer("Jane Doe").unwrap();
        assert_eq!(author.full_name(), "Jane Doe");
        assert_eq!(author.email, None);
    }

    #[test]
    fn to_description_renders_metadata_and_deps_and_reports_dropped_bounds() {
        let mut m = Rproj::minimal("mypkg");
        m.project.title = Some("My Package".to_string());
        m.project.description = Some("Does things.".to_string());
        m.project.license = Some("MIT".to_string());
        m.project.authors.push(Author {
            given: Some("Jane".to_string()),
            family: Some("Doe".to_string()),
            middle: None,
            name: None,
            email: Some("jane@x.com".to_string()),
            roles: vec!["aut".to_string(), "cre".to_string()],
            orcid: None,
            ror: None,
            comment: None,
        });
        m.project
            .urls
            .insert("homepage".to_string(), "https://x.example/pkg".to_string());
        m.project.urls.insert(
            "bugreports".to_string(),
            "https://x.example/pkg/issues".to_string(),
        );
        // Two-sided range: the upper bound should be dropped and reported.
        m.dependencies.insert(
            "dplyr".to_string(),
            Dependency::Version(">= 1.1.0, < 2.0.0".to_string()),
        );
        // Single-sided: kept as-is.
        m.dependencies.insert(
            "rlang".to_string(),
            Dependency::Version(">= 1.0".to_string()),
        );
        m.add_dependency("testthat", ">= 3.0", true);

        let (desc, dropped) = m.to_description().unwrap();
        assert_eq!(dropped, vec!["dplyr".to_string()]);
        assert!(desc.contains("Package: mypkg\n"));
        assert!(desc.contains("Type: Project\n"));
        assert!(desc.contains("Title: My Package\n"));
        assert!(desc.contains(
            "Authors@R: person(\"Jane\", \"Doe\", email = \"jane@x.com\",\n    \
             role = c(\"aut\", \"cre\"))\n"
        ));
        assert!(desc.contains("Description: Does things.\n"));
        assert!(desc.contains("License: MIT\n"));
        assert!(desc.contains("URL: https://x.example/pkg\n"));
        assert!(desc.contains("BugReports: https://x.example/pkg/issues\n"));
        assert!(desc.contains("Depends:\n    R (>= 4.1)\n"));
        assert!(desc.contains("Imports:\n    dplyr (>= 1.1.0),\n    rlang (>= 1.0)\n"));
        assert!(desc.contains("Suggests:\n    testthat (>= 3.0)\n"));
    }

    #[test]
    fn apply_description_field_order_moves_only_recorded_fields() {
        let fields = |names: &[&str]| -> Vec<(String, String)> {
            names
                .iter()
                .map(|n| (n.to_string(), format!("{}: x", n)))
                .collect()
        };
        let names = |fields: Vec<(String, String)>| -> Vec<String> {
            fields.into_iter().map(|(n, _)| n).collect()
        };
        let order: Vec<String> = ["Version", "Package", "Imports", "Gone"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // `Title` and `License` are not recorded, they stay where they are.
        let got = apply_description_field_order(
            fields(&["Package", "Title", "Version", "License", "Imports"]),
            &order,
        );
        assert_eq!(
            names(got),
            vec!["Version", "Title", "Package", "License", "Imports"]
        );
        // No recorded order: unchanged.
        let got = apply_description_field_order(fields(&["Package", "Title"]), &[]);
        assert_eq!(names(got), vec!["Package", "Title"]);
    }

    #[test]
    fn to_description_uses_the_recorded_field_order() {
        let mut m = Rproj::minimal("mypkg");
        m.project.title = Some("My Package".to_string());
        m.project.license = Some("MIT".to_string());
        m.description.insert(
            "Encoding".to_string(),
            toml::Value::String("UTF-8".to_string()),
        );
        m.set_description_field_order(&[
            "Encoding".to_string(),
            "Package".to_string(),
            "Version".to_string(),
            "Title".to_string(),
        ]);
        let (desc, _) = m.to_description().unwrap();
        let keys: Vec<&str> = desc
            .lines()
            .filter(|l| !l.starts_with(' '))
            .map(|l| l.split(':').next().unwrap())
            .collect();
        // Without the recorded order the fields would be `Config/rig/note`,
        // `Package`, `Type`, `Title`, `Version`, `License`, `Depends`,
        // `Encoding`. `Type`, `License` and `Depends` were not recorded, so
        // they keep their positions, while the recorded ones move around them.
        assert_eq!(
            keys,
            vec![
                DESCRIPTION_RIG_NOTE_FIELD,
                "Encoding",
                "Type",
                "Package",
                "Version",
                "License",
                "Depends",
                "Title",
            ]
        );
    }

    #[test]
    fn to_description_writes_r_comparison_operators() {
        let mut m = Rproj::minimal("mypkg");
        m.dependencies.insert(
            "cli".to_string(),
            Dependency::Version("= 3.6.0".to_string()),
        );
        m.dependencies.insert(
            "dplyr".to_string(),
            Dependency::Version("== 1.1.0".to_string()),
        );
        m.dependencies.insert(
            "rlang".to_string(),
            Dependency::Version("> 1.0".to_string()),
        );
        m.add_dependency("testthat", "= 3.0", true);

        let (desc, dropped) = m.to_description().unwrap();
        assert!(dropped.is_empty());
        assert!(desc
            .contains("Imports:\n    cli (== 3.6.0),\n    dplyr (== 1.1.0),\n    rlang (> 1.0)\n"));
        assert!(desc.contains("Suggests:\n    testthat (== 3.0)\n"));
    }

    #[test]
    fn to_description_sorts_packages_case_insensitively() {
        let mut m = Rproj::minimal("mypkg");
        for name in ["rlang", "R6", "cli", "Rcpp", "data.table"] {
            m.dependencies
                .insert(name.to_string(), Dependency::Version("*".to_string()));
        }
        m.merge_config_needs(&needs(&[("website", "pkgdown, DT, bslib")]));

        let (desc, _) = m.to_description().unwrap();
        assert!(
            desc.contains("Imports:\n    cli,\n    data.table,\n    R6,\n    Rcpp,\n    rlang\n")
        );
        assert!(desc.contains("Config/Needs/website:\n    bslib,\n    DT,\n    pkgdown\n"));
    }

    #[test]
    fn to_description_omits_absent_optional_fields() {
        let m = Rproj::minimal("bare");
        let (desc, dropped) = m.to_description().unwrap();
        assert!(dropped.is_empty());
        assert!(!desc.contains("Title:"));
        assert!(!desc.contains("Authors@R:"));
        assert!(!desc.contains("Description:"));
        assert!(!desc.contains("License:"));
        assert!(!desc.contains("URL:"));
        assert!(!desc.contains("BugReports:"));
        assert!(desc.contains("Depends:\n    R (>= 4.1)\n"));
    }

    #[test]
    fn to_description_writes_every_url() {
        let mut m = Rproj::minimal("mypkg");
        for (label, url) in [
            ("homepage", "https://a.example"),
            ("source", "https://b.example"),
            ("url-3", "https://c.example"),
            ("url-10", "https://e.example"),
            ("url-4", "https://d.example"),
            ("documentation", "https://f.example"),
            ("bugreports", "https://b.example/issues"),
        ] {
            m.project.urls.insert(label.to_string(), url.to_string());
        }
        let (desc, _) = m.to_description().unwrap();
        assert!(
            desc.contains(
                "URL: https://a.example,\n    https://b.example,\n    https://c.example,\n    \
                 https://d.example,\n    https://e.example,\n    https://f.example\n"
            ),
            "{}",
            desc
        );
        assert!(
            desc.contains("BugReports: https://b.example/issues"),
            "{}",
            desc
        );
    }

    #[test]
    fn to_description_omits_type_for_package_projects() {
        let mut m = Rproj::minimal("mypkg");
        m.project.type_ = Some("package".to_string());
        let (desc, _) = m.to_description().unwrap();
        assert!(!desc.contains("Type:"));
    }

    #[test]
    fn to_description_wraps_title_at_75_columns() {
        let mut m = Rproj::minimal("mypkg");
        let words: Vec<String> = (0..40).map(|i| format!("word{}", i)).collect();
        m.project.title = Some(words.join(" "));
        let (desc, _) = m.to_description().unwrap();

        for line in desc.lines() {
            assert!(line.len() <= 75, "line too long: {:?}", line);
        }
        // The prefix counts towards the first line's width, the 4-space DCF
        // indent towards the continuation lines'.
        let prose: Vec<&str> = desc
            .lines()
            .skip_while(|l| !l.starts_with("Title:"))
            .take_while(|l| l.starts_with("Title:") || l.starts_with("    "))
            .collect();
        assert!(prose.len() > 1);
        assert!(prose[0].starts_with("Title: word0 "));
        // Reflowing the folded field gives the value back unchanged.
        let joined = prose.join(" ");
        assert_eq!(
            crate::textfmt::reflow(joined.trim_start_matches("Title:")),
            words.join(" ")
        );
    }

    #[test]
    fn to_description_keeps_description_line_breaks_literal() {
        let mut m = Rproj::minimal("mypkg");
        m.project.description = Some("First paragraph.\n\nSecond paragraph.".to_string());
        let (desc, _) = m.to_description().unwrap();
        assert!(desc.contains("Description: First paragraph.\n    .\n    Second paragraph.\n"));
    }

    #[test]
    fn exclude_newer_is_read_from_tool_rig() {
        let m: Rproj = toml::from_str(
            "[project]\nname = \"p\"\nversion = \"1.0\"\n\n\
             [tool.rig]\nexclude-newer = \"2020-01-01\"\n",
        )
        .unwrap();
        let spec = m.exclude_newer().unwrap().unwrap();
        assert_eq!(spec.cutoff().unwrap(), "2020-01-01");

        assert!(Rproj::minimal("p").exclude_newer().unwrap().is_none());

        // `[config.rig]` is a DESCRIPTION `Config/rig/*` field, not a setting.
        let m: Rproj = toml::from_str(
            "[project]\nname = \"p\"\nversion = \"1.0\"\n\n\
             [config.rig]\nexclude-newer = \"2020-01-01\"\n",
        )
        .unwrap();
        assert!(m.exclude_newer().unwrap().is_none());

        let m: Rproj = toml::from_str(
            "[project]\nname = \"p\"\nversion = \"1.0\"\n\n\
             [tool.rig]\nexclude-newer = 2020\n",
        )
        .unwrap();
        assert!(m.exclude_newer().is_err());
    }

    #[test]
    fn prefer_binary_user_setting_is_parsed() {
        let parse = |v: &str| parse_prefer_binary_setting(v).unwrap();
        assert_eq!(parse("true"), Some(PREFER_BINARY_DEFAULT));
        assert_eq!(parse("Yes"), Some(PREFER_BINARY_DEFAULT));
        assert_eq!(parse("false"), None);
        assert_eq!(parse("off"), None);
        assert_eq!(parse("0"), None);
        assert_eq!(parse("5"), Some(5));
        assert!(parse_prefer_binary_setting("maybe").is_err());
        assert!(parse_prefer_binary_setting("-1").is_err());
    }

    #[test]
    fn prefer_binary_is_read_from_tool_rig() {
        let read = |value: &str| {
            let text = format!(
                "[project]\nname = \"p\"\nversion = \"1.0\"\n\n\
                 [tool.rig]\nprefer-binary = {}\n",
                value
            );
            toml::from_str::<Rproj>(&text).unwrap().prefer_binary()
        };
        assert_eq!(read("true").unwrap(), Some(PREFER_BINARY_DEFAULT));
        assert_eq!(read("false").unwrap(), None);
        assert_eq!(read("5").unwrap(), Some(5));
        assert_eq!(read("0").unwrap(), None);
        assert!(read("-1").is_err());
        assert!(read("\"yes\"").is_err());
        assert!(Rproj::minimal("p").prefer_binary().unwrap().is_none());
    }

    #[test]
    fn platforms_are_read_from_tool_rig() {
        let read = |value: &str| {
            let text = format!(
                "[project]\nname = \"p\"\nversion = \"1.0\"\n\n\
                 [tool.rig]\nplatforms = {}\n",
                value
            );
            toml::from_str::<Rproj>(&text).unwrap().platforms()
        };
        assert_eq!(
            read("[\"aarch64-apple-darwin\", \"jammy-x86_64\", \"source\"]").unwrap(),
            Some(vec![
                "aarch64-apple-darwin".to_string(),
                "jammy-x86_64".to_string(),
                "source".to_string(),
            ])
        );
        assert!(read("\"aarch64-apple-darwin\"").is_err());
        assert!(read("[1]").is_err());
        assert!(read("[\"x86_64\"]").is_err());
        assert!(Rproj::minimal("p").platforms().unwrap().is_none());
    }

    #[test]
    fn r_versions_are_read_from_tool_rig() {
        let read = |value: &str| {
            let text = format!(
                "[project]\nname = \"p\"\nversion = \"1.0\"\n\n\
                 [tool.rig]\nr-versions = {}\n",
                value
            );
            toml::from_str::<Rproj>(&text).unwrap().r_versions()
        };
        assert_eq!(
            read("[\"4.5\", \"4.6.1\", \"release\"]").unwrap(),
            Some(vec![
                "4.5".to_string(),
                "4.6.1".to_string(),
                "release".to_string(),
            ])
        );
        assert!(read("\"4.5\"").is_err());
        assert!(read("[4.5]").is_err());
        assert!(read("[\"\"]").is_err());
        assert!(read("[]").is_err());
        assert!(Rproj::minimal("p").r_versions().unwrap().is_none());
    }

    #[test]
    fn r_versions_can_be_set() {
        let mut m = Rproj::minimal("p");
        m.set_r_versions(&["4.4.1".to_string()]);
        assert_eq!(m.r_versions().unwrap(), Some(vec!["4.4.1".to_string()]));
        let m: Rproj = toml::from_str(&toml::to_string_pretty(&m).unwrap()).unwrap();
        assert_eq!(m.r_versions().unwrap(), Some(vec!["4.4.1".to_string()]));
    }

    /// A version 7 lockfile spells the generic glibc Linux platform without
    /// its glibc version, and is read with the current spelling.
    #[test]
    fn reads_a_version_7_lockfile() {
        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION_PLAIN_GNU,
            tool: Default::default(),
            targets: [
                ("x86_64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"),
                (
                    "aarch64-unknown-linux-gnu-ubuntu-24.04",
                    "aarch64-unknown-linux-gnu",
                ),
            ]
            .iter()
            .map(|(target, package)| RprojLockTarget {
                r_version: "4.6".to_string(),
                platform: target.to_string(),
                direct_dependencies: vec![],
                bioc_version: None,
                packages: vec![RprojLockPackage {
                    platform: package.to_string(),
                    ..sample_package()
                }],
            })
            .collect(),
        };
        let text = toml::to_string_pretty(&lock).unwrap();
        let parsed = RprojLock::parse(&text).unwrap();
        assert_eq!(parsed.version, RPROJ_LOCK_VERSION);
        let platforms: Vec<(&str, &str)> = parsed
            .targets
            .iter()
            .map(|t| (t.platform.as_str(), t.packages[0].platform.as_str()))
            .collect();
        assert_eq!(
            platforms,
            vec![
                (
                    "x86_64-unknown-linux-gnu-manylinux_2_28",
                    "x86_64-unknown-linux-gnu-manylinux_2_28"
                ),
                (
                    "aarch64-unknown-linux-gnu-ubuntu-24.04",
                    "aarch64-unknown-linux-gnu-manylinux_2_28"
                ),
            ]
        );
    }

    /// A version 5 lockfile names platforms by their P3M target, and is read
    /// with canonical platform strings.
    #[test]
    fn reads_a_version_5_lockfile() {
        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION_P3M_PLATFORMS,
            tool: Default::default(),
            targets: ["macos-arm64", "manylinux_2_28-x86_64", "source"]
                .iter()
                .map(|platform| RprojLockTarget {
                    r_version: "4.6".to_string(),
                    platform: platform.to_string(),
                    direct_dependencies: vec![],
                    bioc_version: None,
                    packages: vec![RprojLockPackage {
                        platform: platform.to_string(),
                        ..sample_package()
                    }],
                })
                .collect(),
        };
        let text = toml::to_string_pretty(&lock).unwrap();
        let parsed = RprojLock::parse(&text).unwrap();
        assert_eq!(parsed.version, RPROJ_LOCK_VERSION);
        let platforms: Vec<(&str, &str)> = parsed
            .targets
            .iter()
            .map(|t| (t.platform.as_str(), t.packages[0].platform.as_str()))
            .collect();
        assert_eq!(
            platforms,
            vec![
                ("aarch64-apple-darwin", "aarch64-apple-darwin"),
                (
                    "x86_64-unknown-linux-gnu-manylinux_2_28",
                    "x86_64-unknown-linux-gnu-manylinux_2_28"
                ),
                ("source", "source"),
            ]
        );
        // Older versions are still refused.
        let old = text.replace("version = 5", "version = 4");
        assert!(RprojLock::parse(&old).is_err());
    }

    /// A version 6 lockfile keeps what is needed to install a remote package
    /// in its `metadata`; its `sources` are rebuilt from that on read.
    #[test]
    fn reads_a_version_6_lockfile() {
        let remote = |pkg: &str, fields: &[(&str, &str)], sources: Vec<String>| RprojLockPackage {
            package: pkg.to_string(),
            binary: false,
            platform: "source".to_string(),
            metadata: fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            sources,
            ..sample_package()
        };
        let packages = vec![
            sample_package(),
            remote(
                "gh",
                &[
                    ("RemoteType", "github"),
                    ("RemoteUrl", "https://github.com/o/r.git"),
                    ("RemoteSha", "3f2a"),
                    ("RemoteSubdir", "pkg"),
                ],
                vec!["https://codeload.github.com/o/r/tar.gz/3f2a".to_string()],
            ),
            remote(
                "gt",
                &[
                    ("RemoteType", "git"),
                    ("RemoteUrl", "https://example.com/repo.git"),
                    ("RemoteSha", "9b1c"),
                ],
                vec!["git+https://example.com/repo.git#9b1c".to_string()],
            ),
            remote(
                "ar",
                &[
                    ("RemoteType", "url"),
                    ("RemoteUrl", "https://example.com/ar.tar.gz"),
                    ("RemoteSha", "abcd"),
                    ("RemoteSubdir", "ar-1.0"),
                ],
                vec!["https://example.com/ar.tar.gz".to_string()],
            ),
            remote(
                "proj",
                &[("RemoteType", "local"), ("RemoteUrl", "/me/proj")],
                vec!["file:///me/proj/".to_string()],
            ),
        ];
        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION_METADATA_SOURCES,
            tool: Default::default(),
            targets: vec![RprojLockTarget {
                r_version: "4.6".to_string(),
                platform: "source".to_string(),
                direct_dependencies: vec![],
                bioc_version: None,
                packages,
            }],
        };
        let text = toml::to_string_pretty(&lock).unwrap();
        let parsed = RprojLock::parse(&text).unwrap();
        assert_eq!(parsed.version, RPROJ_LOCK_VERSION);
        let sources: Vec<&str> = parsed.targets[0]
            .packages
            .iter()
            .map(|p| p.sources[0].as_str())
            .collect();
        assert_eq!(
            sources,
            vec![
                "https://example.com/cli.tgz",
                "git+https://github.com/o/r.git#commit=3f2a&subdir=pkg",
                "git+https://example.com/repo.git#commit=9b1c",
                "https://example.com/ar.tar.gz#sha256=abcd&subdir=ar-1.0",
                "file:///me/proj/",
            ]
        );
    }

    #[test]
    fn prefer_binary_is_written_to_tool_rig() {
        for (n, written, read) in [
            (3, "prefer-binary = true", Some(3)),
            (5, "prefer-binary = 5", Some(5)),
            (0, "prefer-binary = false", None),
        ] {
            let mut m = Rproj::minimal("p");
            m.set_prefer_binary(n);
            let out = m.to_toml().unwrap();
            assert!(
                out.contains(&format!("[tool.rig]\n{}\n", written)),
                "{}",
                out
            );
            let back: Rproj = toml::from_str(&out).unwrap();
            assert_eq!(back.prefer_binary().unwrap(), read);

            let mut doc: toml_edit::DocumentMut =
                "# keep me\n[project]\nname = \"p\"\n".parse().unwrap();
            Rproj::doc_set_prefer_binary(&mut doc, n);
            let out = doc.to_string();
            assert!(out.starts_with("# keep me\n"), "{}", out);
            assert!(
                out.contains(&format!("[tool.rig]\n{}\n", written)),
                "{}",
                out
            );
        }
    }

    #[test]
    fn tool_tables_round_trip_and_stay_out_of_description() {
        let text = "[project]\nname = \"p\"\nversion = \"1.0\"\n\n\
                    [tool.rig]\nexclude-newer = \"2020-01-01\"\n\n\
                    [tool.other]\nkey = \"x\"\n";
        let m: Rproj = toml::from_str(text).unwrap();
        let out = m.to_toml().unwrap();
        assert!(
            out.contains("[tool.rig]\nexclude-newer = \"2020-01-01\"\n"),
            "{}",
            out
        );
        assert!(out.contains("[tool.other]\nkey = \"x\"\n"), "{}", out);
        let back: Rproj = toml::from_str(&out).unwrap();
        assert_eq!(back, m);

        let (desc, _) = m.to_description().unwrap();
        assert!(!desc.contains("exclude-newer"), "{}", desc);
        assert!(!desc.contains("other"), "{}", desc);
    }

    #[test]
    fn to_toml_writes_multiline_description_as_literal_string() {
        let mut m = Rproj::minimal("mypkg");
        m.project.description = Some("First paragraph.\n\nSecond paragraph.".to_string());
        let toml_text = m.to_toml().unwrap();
        assert!(
            toml_text.contains("'''\nFirst paragraph.\n\nSecond paragraph.'''"),
            "{}",
            toml_text
        );

        let round_tripped: Rproj = toml::from_str(&toml_text).unwrap();
        assert_eq!(round_tripped.project.description, m.project.description);
    }

    #[test]
    fn to_toml_leaves_single_line_description_as_a_plain_string() {
        let mut m = Rproj::minimal("mypkg");
        m.project.description = Some("Does things.".to_string());
        let toml_text = m.to_toml().unwrap();
        assert!(toml_text.contains("description = \"Does things.\""));
    }

    fn author(given: &str, family: &str, roles: &[&str]) -> Author {
        Author {
            given: Some(given.to_string()),
            family: Some(family.to_string()),
            roles: roles.iter().map(|r| r.to_string()).collect(),
            ..Default::default()
        }
    }

    /// An author from a rig 0.11 manifest, with a single combined `name`.
    fn legacy_author(name: &str, roles: &[&str]) -> Author {
        Author {
            name: Some(name.to_string()),
            roles: roles.iter().map(|r| r.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn to_description_writes_one_author_as_a_bare_call() {
        let mut m = Rproj::minimal("mypkg");
        m.project
            .authors
            .push(author("Jane", "Doe", &["aut", "cre"]));
        let (desc, _) = m.to_description().unwrap();
        assert!(desc.contains("Authors@R: person(\"Jane\", \"Doe\", role = c(\"aut\", \"cre\"))\n"));
    }

    #[test]
    fn to_person_r_writes_given_family_and_middle() {
        assert_eq!(
            author("Gábor", "Csárdi", &["aut", "cre"]).to_person_r(),
            "person(\"Gábor\", \"Csárdi\", role = c(\"aut\", \"cre\"))"
        );
        let mut a = author("Jane", "van Doe", &["aut"]);
        a.middle = Some("Q".to_string());
        assert_eq!(
            a.to_person_r(),
            "person(\"Jane\", \"van Doe\", middle = \"Q\", role = \"aut\")"
        );
        let org = Author {
            given: Some("Posit Software, PBC".to_string()),
            roles: vec!["cph".to_string(), "fnd".to_string()],
            ..Default::default()
        };
        assert_eq!(
            org.to_person_r(),
            "person(\"Posit Software, PBC\", role = c(\"cph\", \"fnd\"))"
        );
        let family_only = Author {
            family: Some("Doe".to_string()),
            ..Default::default()
        };
        assert_eq!(family_only.to_person_r(), "person(family = \"Doe\")");
    }

    #[test]
    fn to_person_r_splits_a_legacy_name_into_given_and_family() {
        assert_eq!(
            legacy_author("Gábor Csárdi", &["aut", "cre"]).to_person_r(),
            "person(\"Gábor\", \"Csárdi\", role = c(\"aut\", \"cre\"))"
        );
        assert_eq!(
            legacy_author("Jane Q Doe", &["aut"]).to_person_r(),
            "person(\"Jane Q\", \"Doe\", role = \"aut\")"
        );
        assert_eq!(
            legacy_author("Hadley", &["aut"]).to_person_r(),
            "person(\"Hadley\", role = \"aut\")"
        );
        // Organizations are not split.
        assert_eq!(
            legacy_author("Posit Software, PBC", &["cph", "fnd"]).to_person_r(),
            "person(\"Posit Software, PBC\", role = c(\"cph\", \"fnd\"))"
        );
        assert_eq!(
            legacy_author("R Core Team", &["cph"]).to_person_r(),
            "person(\"R Core Team\", role = \"cph\")"
        );
    }

    #[test]
    fn legacy_name_is_read_from_toml() {
        let a: Author = toml::from_str("name = \"Jane Doe\"\nroles = [\"aut\"]\n").unwrap();
        assert_eq!(a, legacy_author("Jane Doe", &["aut"]));
        assert_eq!(a.full_name(), "Jane Doe");
    }

    #[test]
    fn to_person_r_round_trips_through_the_parser() {
        for a in [
            author("Gábor", "Csárdi", &["aut", "cre"]),
            author("Jane", "van Doe", &["ctb"]),
        ] {
            let r = a.to_person_r();
            assert_eq!(Author::from_authors_r(&r), vec![a]);
        }
    }

    #[test]
    fn to_description_writes_multiple_authors_one_per_line() {
        let mut m = Rproj::minimal("mypkg");
        m.project
            .authors
            .push(author("Jane", "Doe", &["aut", "cre"]));
        m.project
            .authors
            .push(author("Rich", "Contributor", &["ctb"]));
        let (desc, _) = m.to_description().unwrap();
        assert!(desc.contains(
            "Authors@R: c(\n    \
             person(\"Jane\", \"Doe\", role = c(\"aut\", \"cre\")),\n    \
             person(\"Rich\", \"Contributor\", role = \"ctb\")\n  \
             )\n"
        ));
    }

    #[test]
    fn to_description_wraps_a_long_person_call_across_lines() {
        let mut m = Rproj::minimal("mypkg");
        m.project.authors.push(Author {
            given: Some("Salim".to_string()),
            family: Some("Brüggemann".to_string()),
            middle: None,
            name: None,
            email: Some("salim-b@pm.me".to_string()),
            roles: vec!["ctb".to_string()],
            orcid: Some("0000-0002-5329-5987".to_string()),
            ror: None,
            comment: None,
        });
        m.project
            .authors
            .push(author("Rich", "Contributor", &["ctb"]));
        let (desc, _) = m.to_description().unwrap();

        // The first author's call is too long for one line, so it wraps,
        // aligned under its own opening paren; the second author still
        // fits on a single line.
        assert!(desc.contains(
            "Authors@R: c(\n    \
             person(\"Salim\", \"Brüggemann\", email = \"salim-b@pm.me\", role = \"ctb\",\n           \
             comment = c(ORCID = \"0000-0002-5329-5987\")),\n    \
             person(\"Rich\", \"Contributor\", role = \"ctb\")\n  \
             )\n"
        ));
    }

    fn needs(fields: &[(&str, &str)]) -> Vec<(String, String)> {
        fields
            .iter()
            .map(|(g, v)| (g.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn merge_config_needs_creates_a_group_per_field() {
        let mut m = Rproj::minimal("mypkg");
        m.merge_config_needs(&needs(&[
            ("website", "pkgdown, tidyverse/tidytemplate"),
            ("coverage", "covr (>= 3.6)"),
        ]));

        let website = &m.dependency_groups.get("website").unwrap().dependencies;
        assert_eq!(website.get("pkgdown"), Some(&dep("*")));
        assert_eq!(
            website.get("tidytemplate"),
            Some(&Dependency::Detailed(Box::new(DepTable {
                git: Some("https://github.com/tidyverse/tidytemplate.git".to_string()),
                ref_: Some("tidyverse/tidytemplate".to_string()),
                ..Default::default()
            })))
        );
        assert_eq!(
            m.dependency_groups
                .get("coverage")
                .unwrap()
                .dependencies
                .get("covr"),
            Some(&dep(">= 3.6"))
        );
    }

    #[test]
    fn merge_config_needs_keeps_an_empty_field_as_an_empty_group() {
        let mut m = Rproj::minimal("mypkg");
        m.merge_config_needs(&needs(&[("website", "")]));
        assert!(m
            .dependency_groups
            .get("website")
            .unwrap()
            .dependencies
            .is_empty());

        let (desc, _) = m.to_description().unwrap();
        assert!(desc.contains("Config/Needs/website:\n"));
    }

    #[test]
    fn merge_config_needs_merges_into_the_description_backed_groups() {
        // `Config/Needs/dev` has nowhere else to go, so it lands in the
        // group `Suggests` is imported into, and exports as `Suggests`.
        let mut m = Rproj::minimal("mypkg");
        m.add_dependency("testthat", ">= 3.0", true);
        m.merge_config_needs(&needs(&[("dev", "mockery")]));

        let dev = &m.dependency_groups.get("dev").unwrap().dependencies;
        assert_eq!(dev.get("testthat"), Some(&dep(">= 3.0")));
        assert_eq!(dev.get("mockery"), Some(&dep("*")));

        let (desc, _) = m.to_description().unwrap();
        assert!(desc.contains("Suggests:\n    mockery,\n    testthat (>= 3.0)\n"));
        assert!(!desc.contains("Config/Needs/"));
    }

    #[test]
    fn to_description_writes_the_other_groups_as_config_needs() {
        let mut m = Rproj::minimal("mypkg");
        m.add_dependency("testthat", "*", true);
        m.merge_config_needs(&needs(&[
            ("website", "pkgdown, tidyverse/tidytemplate"),
            ("coverage", "covr"),
        ]));

        let (desc, dropped) = m.to_description().unwrap();
        assert!(dropped.is_empty());
        assert!(desc.contains("Suggests:\n    testthat\n"));
        assert!(desc.contains("Config/Needs/coverage:\n    covr\n"));
        assert!(desc.contains("Config/Needs/website:\n    pkgdown,\n    tidyverse/tidytemplate\n"));
        // Dependency fields come first, `Config/Needs/*` after them.
        assert!(desc.find("Suggests:").unwrap() < desc.find("Config/Needs/").unwrap());
    }

    #[test]
    fn to_description_writes_remotes_for_git_sourced_dependencies() {
        let mut m = Rproj::minimal("mypkg");
        m.add_remote_dependency(
            "tidytemplate",
            DepTable {
                git: Some("https://github.com/tidyverse/tidytemplate".to_string()),
                branch: Some("main".to_string()),
                ..Default::default()
            },
            false,
        );
        m.add_remote_dependency(
            "jsonlite",
            DepTable {
                git: Some("https://github.com/jeroen/jsonlite".to_string()),
                rev: Some("v1.8.0".to_string()),
                ..Default::default()
            },
            true,
        );

        let (desc, dropped) = m.to_description().unwrap();
        assert!(dropped.is_empty());
        assert!(desc.contains("Imports:\n    tidytemplate\n"));
        assert!(desc.contains("Suggests:\n    jsonlite\n"));
        // Entries are sorted by package name, rebuilt as pak references.
        assert!(desc
            .contains("Remotes:\n    jeroen/jsonlite@v1.8.0,\n    tidyverse/tidytemplate@main\n"));
        // `Remotes:` comes after the dependency fields.
        assert!(desc.find("Suggests:").unwrap() < desc.find("Remotes:").unwrap());
    }

    #[test]
    fn to_description_writes_config_needs_optional_for_git_sourced_optional_dependencies() {
        let mut m = Rproj::minimal("mypkg");
        m.optional_dependencies.insert(
            "viz".to_string(),
            BTreeMap::from([(
                "tidytemplate".to_string(),
                Dependency::Detailed(Box::new(DepTable {
                    git: Some("https://github.com/tidyverse/tidytemplate".to_string()),
                    branch: Some("main".to_string()),
                    ..Default::default()
                })),
            )]),
        );

        let (desc, dropped) = m.to_description().unwrap();
        assert!(dropped.is_empty());
        // Still `Suggests`-listed, so `R CMD check` allows using it
        // conditionally, but its pak reference lives only in
        // `Config/Needs/Optional/viz` now, not also duplicated into
        // `Remotes:`.
        assert!(desc.contains("Suggests:\n    tidytemplate\n"));
        assert!(!desc.contains("Remotes:"));
        assert!(desc.contains("Config/Needs/Optional/viz:\n    tidyverse/tidytemplate@main\n"));
    }

    #[test]
    fn to_description_writes_optional_dependencies_as_config_needs_optional() {
        let mut m = Rproj::minimal("mypkg");
        m.optional_dependencies.insert(
            "viz".to_string(),
            BTreeMap::from([
                ("ggplot2".to_string(), dep(">= 3.4")),
                ("plotly".to_string(), dep("*")),
            ]),
        );

        let (desc, dropped) = m.to_description().unwrap();
        assert!(dropped.is_empty());
        assert!(desc.contains("Suggests:\n    ggplot2 (>= 3.4),\n    plotly\n"));
        assert!(desc.contains("Config/Needs/Optional/viz:\n    ggplot2 (>= 3.4),\n    plotly\n"));
    }

    #[test]
    fn merge_optional_dependencies_creates_a_group_per_field() {
        let mut m = Rproj::minimal("mypkg");
        m.merge_optional_dependencies(&needs(&[
            ("viz", "ggplot2, tidyverse/tidytemplate"),
            ("docs", "pkgdown (>= 2.0)"),
        ]));

        let viz = m.optional_dependencies.get("viz").unwrap();
        assert_eq!(viz.get("ggplot2"), Some(&dep("*")));
        assert_eq!(
            viz.get("tidytemplate"),
            Some(&Dependency::Detailed(Box::new(DepTable {
                git: Some("https://github.com/tidyverse/tidytemplate.git".to_string()),
                ref_: Some("tidyverse/tidytemplate".to_string()),
                ..Default::default()
            })))
        );
        assert_eq!(
            m.optional_dependencies.get("docs").unwrap().get("pkgdown"),
            Some(&dep(">= 2.0"))
        );
    }

    #[test]
    fn merge_optional_dependencies_keeps_an_empty_field_as_an_empty_group() {
        let mut m = Rproj::minimal("mypkg");
        m.merge_optional_dependencies(&needs(&[("viz", "")]));
        assert!(m.optional_dependencies.get("viz").unwrap().is_empty());

        let (desc, _) = m.to_description().unwrap();
        assert!(desc.contains("Config/Needs/Optional/viz:\n"));
    }

    #[test]
    fn optional_dependencies_roundtrip_through_description() {
        let mut m = Rproj::minimal("mypkg");
        m.merge_config_needs(&needs(&[("dev", "mockery")]));
        m.merge_optional_dependencies(&needs(&[(
            "viz",
            "ggplot2 (>= 3.4), tidyverse/tidytemplate",
        )]));

        let (desc, _) = m.to_description().unwrap();
        let paragraph =
            crate::proj::parse_description_paragraph(std::io::Cursor::new(desc)).unwrap();
        let pkg = DcfPackage::from_dcf_paragraph(&paragraph).unwrap();

        let mut m2 = Rproj::minimal("mypkg");
        m2.merge_description(&pkg);
        let optional_needs: Vec<(String, String)> = paragraph
            .iter()
            .filter_map(|(key, value)| {
                key.strip_prefix("Config/Needs/Optional/")
                    .map(|group| (group.to_string(), value.to_string()))
            })
            .collect();
        m2.merge_optional_dependencies(&optional_needs);

        assert_eq!(m2.optional_dependencies, m.optional_dependencies);
        // `ggplot2`/`tidytemplate` are `Suggests`-listed too, so they also
        // land in `dependency_groups["dev"]`, alongside the unrelated
        // `mockery` -- no dedup against `optional_dependencies`.
        let dev = &m2.dependency_groups.get("dev").unwrap().dependencies;
        assert!(dev.contains_key("mockery"));
        assert!(dev.contains_key("ggplot2"));
        assert!(dev.contains_key("tidytemplate"));
    }

    #[test]
    fn to_description_writes_remotes_verbatim_for_gitlab_sourced_dependencies() {
        // `dep_table_from_remote` (the only real producer of these tables)
        // always fills in `ref_` with the original reference text; a plain
        // git URL alone cannot always be reconstructed back into gitlab::
        // syntax (or preserve a subdir, which pak's bare `git::` syntax has
        // no field for), so `dep_table_to_pak_ref` must prefer `ref_`.
        let mut m = Rproj::minimal("mypkg");
        m.add_remote_dependency(
            "pkg",
            DepTable {
                git: Some("https://gitlab.com/group/subgroup/pkg.git".to_string()),
                rev: Some("main".to_string()),
                subdir: Some("pkg".to_string()),
                ref_: Some("gitlab::group/subgroup/pkg/-/pkg@main".to_string()),
                ..Default::default()
            },
            false,
        );

        let (desc, dropped) = m.to_description().unwrap();
        assert!(dropped.is_empty());
        assert!(desc.contains("Remotes:\n    gitlab::group/subgroup/pkg/-/pkg@main\n"));
    }

    #[test]
    fn to_description_writes_remotes_verbatim_for_self_hosted_gitlab_dependencies() {
        let mut m = Rproj::minimal("mypkg");
        m.add_remote_dependency(
            "pkg",
            DepTable {
                git: Some("https://gitlab.example.com/group/pkg.git".to_string()),
                ref_: Some("gitlab::https://gitlab.example.com/group/pkg".to_string()),
                ..Default::default()
            },
            false,
        );

        let (desc, _) = m.to_description().unwrap();
        assert!(desc.contains("Remotes:\n    gitlab::https://gitlab.example.com/group/pkg\n"));
    }

    #[test]
    fn to_description_writes_remotes_for_url_sourced_dependencies() {
        let mut m = Rproj::minimal("mypkg");
        m.add_remote_dependency(
            "otherpkg",
            DepTable {
                url: Some("https://example.com/otherpkg_1.0.0.tar.gz".to_string()),
                ..Default::default()
            },
            false,
        );

        let (desc, dropped) = m.to_description().unwrap();
        assert!(dropped.is_empty());
        assert!(desc.contains("Imports:\n    otherpkg\n"));
        assert!(desc
            .contains("Remotes:\n    otherpkg=url::https://example.com/otherpkg_1.0.0.tar.gz\n"));
    }

    #[test]
    fn to_description_omits_remotes_for_config_needs_git_dependencies() {
        let mut m = Rproj::minimal("mypkg");
        m.merge_config_needs(&needs(&[("website", "tidyverse/tidytemplate")]));

        let (desc, _) = m.to_description().unwrap();
        // The `Config/Needs/website` entry already carries the pak
        // reference itself; it must not also produce a `Remotes:` field.
        assert!(!desc.contains("Remotes:"));
        assert!(desc.contains("Config/Needs/website:\n    tidyverse/tidytemplate\n"));
    }

    #[test]
    fn bioc_repository_entry_is_checked() {
        crate::proj_repos::use_public_ppm();
        let parse = |text: &str| -> Rproj {
            let m: Rproj = toml::from_str(&format!(
                "[project]\nname = \"p\"\nversion = \"1.0.0\"\n{}",
                text
            ))
            .unwrap();
            m
        };
        let ok = parse("[[repository]]\nname = \"bioc\"\nversion = \"3.24\"\n");
        assert!(ok.check_repositories().is_ok());
        let setting = crate::proj_repos::ProjRepos::from_manifest(&ok)
            .unwrap()
            .bioc_setting();
        assert_eq!(setting.version.as_deref(), Some("3.24"));

        let off = parse("[[repository]]\nname = \"bioc\"\nenabled = false\n");
        assert!(
            !crate::proj_repos::ProjRepos::from_manifest(&off)
                .unwrap()
                .bioc_setting()
                .enabled
        );

        // The built-in CRAN entry: no `version`, `enabled` and `url` are
        // fine, a password in the `url` is not.
        let cran_off = parse("[[repository]]\nname = \"cran\"\nenabled = false\n");
        assert!(cran_off.check_repositories().is_ok());
        let cran_url =
            parse("[[repository]]\nname = \"cran\"\nurl = \"https://x\"\ntype = \"ppm-cran\"\n");
        assert!(cran_url.check_repositories().is_ok());
        let cran_pw = parse("[[repository]]\nname = \"cran\"\nurl = \"https://u:pw@x\"\n");
        assert!(cran_pw.check_repositories().is_err());
        let cran_version = parse("[[repository]]\nname = \"CRAN\"\nversion = \"1\"\n");
        assert!(cran_version.check_repositories().is_err());
        let explicit =
            parse("[[repository]]\nname = \"acme\"\nurl = \"https://x\"\nexplicit = true\n");
        assert!(explicit.check_repositories().is_ok());
        assert!(explicit.repository[0].is_explicit());
        let twice = parse(
            "[[repository]]\nname = \"acme\"\nurl = \"https://x\"\n\n\
             [[repository]]\nname = \"ACME\"\nurl = \"https://y\"\n",
        );
        assert!(twice.check_repositories().is_err());

        let with_url =
            parse("[[repository]]\nname = \"bioc\"\nurl = \"https://x\"\nversion = \"3.22\"\n");
        assert!(with_url.check_repositories().is_ok());
        let no_url = parse("[[repository]]\nname = \"other\"\n");
        assert!(no_url.check_repositories().is_err());
        let url_version =
            parse("[[repository]]\nname = \"other\"\nurl = \"https://x\"\nversion = \"1\"\n");
        assert!(url_version.check_repositories().is_err());

        // `type` and `extend`.
        let typed = parse(
            "[[repository]]\nname = \"rlib\"\nurl = \"https://x\"\ntype = \"r-universe\"\n\n\
             [[repository]]\nname = \"cran\"\nextend = false\n",
        );
        assert!(typed.check_repositories().is_ok());
        assert_eq!(typed.repository[0].repo_type, Some(RepoType::RUniverse));
        assert!(typed.repository[0].is_extended());
        assert!(!typed.repository[1].is_extended());
        let text = toml::to_string_pretty(&typed).unwrap();
        assert!(text.contains("type = \"r-universe\""), "{}", text);
        assert_eq!(toml::from_str::<Rproj>(&text).unwrap(), typed);
        let builtin_type = parse("[[repository]]\nname = \"cran\"\ntype = \"cran\"\n");
        assert!(builtin_type.check_repositories().is_ok());
        let bad_type = toml::from_str::<Rproj>(
            "[project]\nname = \"p\"\nversion = \"1.0.0\"\n\
             [[repository]]\nname = \"x\"\nurl = \"https://x\"\ntype = \"nope\"\n",
        );
        assert!(bad_type.is_err());

        // Round trip keeps the entry and its place.
        let both = parse(
            "[[repository]]\nname = \"other\"\nurl = \"https://x\"\n\n\
             [[repository]]\nname = \"bioc\"\nversion = \"3.24\"\n",
        );
        let text = toml::to_string_pretty(&both).unwrap();
        assert_eq!(toml::from_str::<Rproj>(&text).unwrap(), both);
        assert!(both.repository[1].is_bioc());
    }

    #[test]
    fn repository_pins_are_read_and_checked() {
        let parse = |text: &str| -> Rproj {
            toml::from_str(&format!(
                "[project]\nname = \"p\"\nversion = \"1.0.0\"\n{}",
                text
            ))
            .unwrap()
        };
        let m = parse(
            "[dependencies]\ncli = { version = \"*\", repository = \"acme\" }\npak = \"*\"\n\n\
             [dependency-groups.dev]\nlimma = { repository = \"bioc\" }\n",
        );
        let pins = m.repository_pins().unwrap();
        assert_eq!(pins.len(), 2);
        assert_eq!(pins["cli"], "acme");
        assert_eq!(pins["limma"], "bioc");

        let two = parse(
            "[dependencies]\ncli = { repository = \"acme\" }\n\n\
             [dependency-groups.dev]\ncli = { repository = \"cran\" }\n",
        );
        assert!(two.repository_pins().is_err());

        let git = parse(
            "[dependencies]\ncli = { git = \"https://github.com/r-lib/cli\", repository = \"cran\" }\n",
        );
        assert!(git.check_repositories().is_err());
    }

    #[test]
    fn config_needs_roundtrips_through_the_manifest() {
        let mut m = Rproj::minimal("mypkg");
        let field = "tidyverse/tidytemplate, pkgdown (>= 2.0), \
                     bioc::S4Vectors, jsonlite=jeroen/jsonlite@v1.8.0";
        m.merge_config_needs(&needs(&[("website", field)]));

        // The manifest survives a TOML round trip, `git`/`ref` and all.
        let text = toml::to_string_pretty(&m).unwrap();
        assert_eq!(toml::from_str::<Rproj>(&text).unwrap(), m);

        let (desc, _) = m.to_description().unwrap();
        // Entries are sorted case insensitively by package name, each
        // written back verbatim as it came in (`ref_`), `jsonlite=...`'s
        // redundant name override included. `bioc::S4Vectors` is a plain
        // `S4Vectors` dependency.
        assert!(desc.contains(
            "Config/Needs/website:\n    \
             jsonlite=jeroen/jsonlite@v1.8.0,\n    pkgdown (>= 2.0),\n    \
             S4Vectors,\n    tidyverse/tidytemplate\n"
        ));
    }

    #[test]
    fn merge_config_infers_integer_and_boolean_types() {
        let mut m = Rproj::minimal("mypkg");
        m.merge_config(&[
            (
                "testthat".to_string(),
                "edition".to_string(),
                "3".to_string(),
            ),
            (
                "testthat".to_string(),
                "parallel".to_string(),
                "true".to_string(),
            ),
            (
                "Roxygen".to_string(),
                "roclets".to_string(),
                "list".to_string(),
            ),
        ]);

        let testthat = m.config.get("testthat").unwrap();
        assert_eq!(testthat.get("edition"), Some(&toml::Value::Integer(3)));
        assert_eq!(testthat.get("parallel"), Some(&toml::Value::Boolean(true)));
        assert_eq!(
            m.config.get("Roxygen").unwrap().get("roclets"),
            Some(&toml::Value::String("list".to_string()))
        );
    }

    #[test]
    fn config_roundtrips_through_description() {
        let mut m = Rproj::minimal("mypkg");
        m.merge_config(&[(
            "testthat".to_string(),
            "edition".to_string(),
            "3".to_string(),
        )]);

        let (desc, _) = m.to_description().unwrap();
        assert!(desc.contains("Config/testthat/edition: 3\n"));

        // The manifest survives a TOML round trip.
        let text = toml::to_string_pretty(&m).unwrap();
        assert_eq!(toml::from_str::<Rproj>(&text).unwrap(), m);
    }

    #[test]
    fn to_description_writes_build_flags() {
        let mut m = Rproj::minimal("mypkg");
        m.build = Some(Build {
            byte_compile: Some(true),
            needs_compilation: Some(false),
            lazy_data: None,
            biarch: None,
            keep_source: Some(false),
        });

        let (desc, _) = m.to_description().unwrap();
        assert!(desc.contains("ByteCompile: true\nNeedsCompilation: no\nKeepSource: false\n"));
        assert!(!desc.contains("LazyData:"));
        assert!(!desc.contains("Biarch:"));
    }

    #[test]
    fn build_flags_are_read_from_description_fields() {
        let mut build = Build::default();
        assert!(build.set_description_field("NeedsCompilation", "yes"));
        assert!(build.set_description_field("LazyData", "TRUE"));
        assert!(build.set_description_field("KeepSource", " false "));
        assert!(build.set_description_field("Biarch", "No"));
        assert_eq!(
            build,
            Build {
                byte_compile: None,
                needs_compilation: Some(true),
                lazy_data: Some(true),
                biarch: Some(false),
                keep_source: Some(false),
            }
        );

        // Not a logical, or not a build flag: nothing changes.
        assert!(!build.set_description_field("ByteCompile", "maybe"));
        assert!(!build.set_description_field("Encoding", "true"));
        assert_eq!(build.byte_compile, None);
    }

    #[test]
    fn description_escape_hatch_roundtrips_through_description() {
        let mut m = Rproj::minimal("mypkg");
        m.description.insert(
            "Encoding".to_string(),
            toml::Value::String("UTF-8".to_string()),
        );

        let (desc, _) = m.to_description().unwrap();
        assert!(desc.contains("Encoding: UTF-8\n"));

        // The manifest survives a TOML round trip.
        let text = toml::to_string_pretty(&m).unwrap();
        assert_eq!(toml::from_str::<Rproj>(&text).unwrap(), m);
    }

    #[test]
    fn pak_ref_name_keeps_dots_in_package_names() {
        let cases = [
            ("Rdatatable/data.table", Some("data.table")),
            ("Rdatatable/data.table@master", Some("data.table")),
            ("github::Rdatatable/data.table#123", Some("data.table")),
            (
                "git::https://github.com/Rdatatable/data.table.git",
                Some("data.table"),
            ),
            ("git::https://github.com/r-lib/cli.git", Some("cli")),
            (
                "url::https://example.com/data.table.tar.gz",
                Some("data.table"),
            ),
            ("url::https://example.com/mypkg_1.0.0.tar.gz", None),
            ("owner/foo.zip", Some("foo.zip")),
            ("owner/repo.git", Some("repo.git")),
            ("github::owner/repo.git@main", Some("repo.git")),
            (
                "gitlab::https://gitlab.example.com/group/pkg.git",
                Some("pkg"),
            ),
            ("owner/foo.tar@main", Some("foo.tar")),
            ("data.table=foo/bar", Some("data.table")),
            // https://github.com/r-lib/rig/issues/527: a subdirectory
            // names the repository, not the subdirectory.
            ("apache/arrow/r", Some("arrow")),
            ("apache/arrow/r@apache-arrow-15.0.2", Some("arrow")),
            ("github::apache/arrow/r@apache-arrow-15.0.2", Some("arrow")),
            (
                "posit-dev/shinychat/pkg-r@fc50706f914290bceba5ccf6712a83af38e00ede",
                Some("shinychat"),
            ),
            ("gitlab::group/project/-/pkg@main", Some("project")),
            ("rstudio/pins-r", None),
            ("pins=rstudio/pins-r", Some("pins")),
        ];
        for (entry, want) in cases {
            assert_eq!(pak_ref_name(entry).as_deref(), want, "{}", entry);
        }
    }

    #[test]
    fn config_needs_entry_names_the_package_a_reference_implies() {
        // A `git`/GitHub reference, the same syntax `Remotes:` understands,
        // is parsed into a `git`-sourced `DepTable`, exactly like a `Remotes:`
        // entry.
        let git_cases = [
            (
                "tidyverse/tidytemplate",
                "tidytemplate",
                DepTable {
                    git: Some("https://github.com/tidyverse/tidytemplate.git".to_string()),
                    ref_: Some("tidyverse/tidytemplate".to_string()),
                    ..Default::default()
                },
            ),
            (
                "tidyverse/tidytemplate@main",
                "tidytemplate",
                DepTable {
                    git: Some("https://github.com/tidyverse/tidytemplate.git".to_string()),
                    rev: Some("main".to_string()),
                    ref_: Some("tidyverse/tidytemplate@main".to_string()),
                    ..Default::default()
                },
            ),
            (
                "r-lib/pak#123",
                "pak",
                DepTable {
                    git: Some("https://github.com/r-lib/pak.git".to_string()),
                    pr: Some(123),
                    ref_: Some("r-lib/pak#123".to_string()),
                    ..Default::default()
                },
            ),
            (
                "git::https://github.com/r-lib/cli.git",
                "cli",
                DepTable {
                    git: Some("https://github.com/r-lib/cli.git".to_string()),
                    ref_: Some("git::https://github.com/r-lib/cli.git".to_string()),
                    ..Default::default()
                },
            ),
            (
                "jsonlite=jeroen/jsonlite",
                "jsonlite",
                DepTable {
                    git: Some("https://github.com/jeroen/jsonlite.git".to_string()),
                    ref_: Some("jsonlite=jeroen/jsonlite".to_string()),
                    ..Default::default()
                },
            ),
            (
                "r-lib/usethis/subdir",
                "usethis",
                DepTable {
                    git: Some("https://github.com/r-lib/usethis.git".to_string()),
                    subdir: Some("subdir".to_string()),
                    ref_: Some("r-lib/usethis/subdir".to_string()),
                    ..Default::default()
                },
            ),
        ];
        for (entry, name, table) in git_cases {
            let (key, dep) = config_needs_entry(entry);
            assert_eq!(key, name, "{}", entry);
            assert_eq!(dep, Dependency::Detailed(Box::new(table)), "{}", entry);
        }

        // `bioc::S4Vectors` is the same as `S4Vectors`.
        let (key, dep) = config_needs_entry("bioc::S4Vectors");
        assert_eq!(key, "S4Vectors");
        assert_eq!(dep, Dependency::Version("*".to_string()));

        // A reference with no package name in it is kept under the reference
        // itself, rather than being dropped.
        let (key, _) = config_needs_entry("url::https://example.org/x?a=1");
        assert_eq!(key, "url::https://example.org/x?a=1");
    }
}
