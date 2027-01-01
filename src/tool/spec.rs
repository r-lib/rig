//! Parsing `rig tool` arguments: `bin:pandoc`, `bin:pandoc@3.1.11`,
//! `bin:pandoc@latest`, `bin:pandoc@~3.1`, `bin:pandoc@>= 3, < 4`, R
//! packages, which have no prefix: `lintr`, `lintr@>=3.1`, and groups of
//! tools, e.g. `@check`.

use std::error::Error;
use std::fmt;

use crate::dcf::{RPackageVersion, VersionConstraint, VersionConstraintType};

/// The prefix of external tools. R package tools have no prefix.
pub const BIN_PREFIX: &str = "bin:";

/// The prefix of tool groups, e.g. `@check`. The registry defines the
/// groups.
pub const GROUP_PREFIX: &str = "@";

/// Whether `name` is a valid tool or group name.
fn valid_name(name: &str) -> bool {
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// Where a tool comes from. Each backend keeps its tools in its own
/// subdirectory of the tool directory, so an external tool and an R package
/// of the same name do not clash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// External tools, from the tool registry (`src/data/tools.json`).
    Bin,
    /// The commands of R packages, see [`super::rpkg`].
    R,
}

impl Backend {
    /// The name of the backend's subdirectory in the tool directory and in
    /// the cache, and its name in the receipt.
    pub fn key(self) -> &'static str {
        match self {
            Backend::Bin => "bin",
            Backend::R => "r",
        }
    }

    pub fn from_key(key: &str) -> Option<Backend> {
        match key {
            "bin" => Some(Backend::Bin),
            "r" => Some(Backend::R),
            _ => None,
        }
    }

    pub fn prefix(self) -> &'static str {
        match self {
            Backend::Bin => BIN_PREFIX,
            Backend::R => "",
        }
    }

    /// All backends, in the order `rig tool list` shows them.
    pub fn all() -> [Backend; 2] {
        [Backend::Bin, Backend::R]
    }
}

/// The version part of a tool specification.
#[derive(Debug, Clone, PartialEq)]
pub enum VersionReq {
    /// No version given: any version will do.
    Any,
    /// `@latest`: the newest version, even if another one is installed.
    Latest,
    /// Version constraints, all of which must hold. A bare version means an
    /// exact version, like in uv. `text` is the requirement as given.
    Constraints {
        text: String,
        constraints: Vec<VersionConstraint>,
    },
}

impl VersionReq {
    pub fn parse(text: &str) -> Result<VersionReq, Box<dyn Error>> {
        let text = text.trim();
        if text.is_empty() {
            bail!("the version requirement after `@` is missing");
        }
        if text == "latest" {
            return Ok(VersionReq::Latest);
        }
        // A bare version is an exact version, unlike in `rig proj add`, where
        // it means the caret form.
        let normalized = if text.starts_with(|c: char| c.is_ascii_digit()) && !text.contains(',') {
            format!("=={}", text)
        } else {
            text.to_string()
        };
        let constraints = crate::rproj::parse_constraints(&normalized)
            .map_err(|err| format!("invalid version requirement `{}`: {}", text, err))?;
        Ok(VersionReq::Constraints {
            text: text.to_string(),
            constraints,
        })
    }

    /// Whether `version` satisfies the requirement. `Latest` is satisfied by
    /// every version, the caller decides whether that version is the newest.
    pub fn matches(&self, version: &RPackageVersion) -> bool {
        match self {
            VersionReq::Any | VersionReq::Latest => true,
            VersionReq::Constraints { constraints, .. } => constraints.iter().all(|c| {
                let v = &c.version;
                match c.constraint_type {
                    VersionConstraintType::Less => version < v,
                    VersionConstraintType::LessOrEqual => version <= v,
                    VersionConstraintType::Equal => version == v,
                    VersionConstraintType::Greater => version > v,
                    VersionConstraintType::GreaterOrEqual => version >= v,
                }
            }),
        }
    }

    /// Whether `version` (a version string) satisfies the requirement. A
    /// version that does not parse satisfies nothing but `Any` and `Latest`.
    pub fn matches_str(&self, version: &str) -> bool {
        match RPackageVersion::from_str(version) {
            Ok(v) => self.matches(&v),
            Err(_) => matches!(self, VersionReq::Any | VersionReq::Latest),
        }
    }

    /// The requirement in `rproj.toml` syntax, `*` for none. A bare version
    /// is exact here, but means the caret form in `rproj.toml`.
    pub fn rproj_requirement(&self) -> String {
        match self {
            VersionReq::Any | VersionReq::Latest => "*".to_string(),
            VersionReq::Constraints { text, .. } => {
                if text.starts_with(|c: char| c.is_ascii_digit()) && !text.contains(',') {
                    format!("== {}", text)
                } else {
                    text.clone()
                }
            }
        }
    }

    /// The exact version, if the requirement asks for exactly one.
    pub fn exact(&self) -> Option<String> {
        match self {
            VersionReq::Constraints { constraints, .. }
                if constraints.len() == 1
                    && constraints[0].constraint_type == VersionConstraintType::Equal =>
            {
                Some(constraints[0].version.original.clone())
            }
            _ => None,
        }
    }
}

impl fmt::Display for VersionReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VersionReq::Any => Ok(()),
            VersionReq::Latest => write!(f, "@latest"),
            VersionReq::Constraints { text, .. } => write!(f, "@{}", text),
        }
    }
}

/// A tool, as given on the command line.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub backend: Backend,
    pub name: String,
    pub req: VersionReq,
}

impl ToolSpec {
    pub fn parse(spec: &str) -> Result<ToolSpec, Box<dyn Error>> {
        let spec = spec.trim();
        if spec.starts_with(GROUP_PREFIX) {
            bail!(
                "`{}` is a group of tools, use a single tool here, e.g. `{}pandoc`",
                spec,
                BIN_PREFIX
            );
        }
        let (backend, rest) = match spec.strip_prefix(BIN_PREFIX) {
            Some(rest) => (Backend::Bin, rest),
            None => (Backend::R, spec),
        };
        let (name, req) = match rest.split_once('@') {
            Some((name, req)) => (name.trim(), VersionReq::parse(req)?),
            None => (rest.trim(), VersionReq::Any),
        };
        if name.is_empty() {
            bail!("Invalid tool `{}`: the tool name is missing", spec);
        }
        match backend {
            Backend::Bin => {
                if !valid_name(name) {
                    bail!("Invalid tool name `{}`", name);
                }
                Ok(ToolSpec {
                    backend,
                    name: name.to_lowercase(),
                    req,
                })
            }
            Backend::R => {
                if !crate::utils::is_r_package_name(name) {
                    let hint = if name.contains(':') {
                        format!(
                            " External tools need the `{}` prefix, e.g. `{}pandoc`.",
                            BIN_PREFIX, BIN_PREFIX
                        )
                    } else if name.contains('/') {
                        " Use `--from` for a package that is not in a repository, \
                         e.g. `--from r-lib/lintr lintr`."
                            .to_string()
                    } else {
                        String::new()
                    };
                    bail!("Invalid tool `{}`: not an R package name.{}", spec, hint);
                }
                // R package names are case sensitive. The real name comes from
                // the repository metadata later, see `rpkg::real_package_name`.
                Ok(ToolSpec {
                    backend,
                    name: name.to_string(),
                    req,
                })
            }
        }
    }

    /// The tool, without the version requirement, e.g. `bin:pandoc`.
    pub fn id(&self) -> String {
        tool_id(self.backend, &self.name)
    }
}

impl fmt::Display for ToolSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.id(), self.req)
    }
}

/// A tool or a group of tools, as given on the command line.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolArg {
    Tool(ToolSpec),
    /// A group, by its name, without the `@`.
    Group(String),
}

impl ToolArg {
    pub fn parse(arg: &str) -> Result<ToolArg, Box<dyn Error>> {
        let arg = arg.trim();
        let Some(name) = arg.strip_prefix(GROUP_PREFIX) else {
            return Ok(ToolArg::Tool(ToolSpec::parse(arg)?));
        };
        if name.contains('@') {
            bail!(
                "Invalid tool group `{}`: groups take no version, give the tool \
                 with a version instead",
                arg
            );
        }
        if name.is_empty() {
            bail!("Invalid tool group `{}`: the group name is missing", arg);
        }
        if !valid_name(name) {
            bail!("Invalid tool group name `{}`", name);
        }
        Ok(ToolArg::Group(name.to_lowercase()))
    }
}

/// `bin:pandoc` for the `pandoc` tool of the `Bin` backend, `lintr` for the
/// `lintr` package.
pub fn tool_id(backend: Backend, name: &str) -> String {
    format!("{}{}", backend.prefix(), name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> RPackageVersion {
        RPackageVersion::from_str(s).unwrap()
    }

    #[test]
    fn parses_names_and_prefix() {
        let s = ToolSpec::parse("bin:pandoc").unwrap();
        assert_eq!(s.backend, Backend::Bin);
        assert_eq!(s.name, "pandoc");
        assert_eq!(s.req, VersionReq::Any);
        assert_eq!(s.id(), "bin:pandoc");
        assert_eq!(s.to_string(), "bin:pandoc");

        let s = ToolSpec::parse("bin:Quarto@latest").unwrap();
        assert_eq!(s.name, "quarto");
        assert_eq!(s.req, VersionReq::Latest);
        assert_eq!(s.to_string(), "bin:quarto@latest");
    }

    #[test]
    fn no_prefix_is_an_r_package() {
        let s = ToolSpec::parse("lintr").unwrap();
        assert_eq!(s.backend, Backend::R);
        assert_eq!(s.name, "lintr");
        assert_eq!(s.id(), "lintr");
        assert_eq!(s.to_string(), "lintr");

        // The case is kept, R package names are case sensitive.
        let s = ToolSpec::parse("Rapp@>=0.4").unwrap();
        assert_eq!(s.name, "Rapp");
        assert!(s.req.matches(&v("0.4.1")));
        assert_eq!(s.to_string(), "Rapp@>=0.4");

        let s = ToolSpec::parse("data.table@1.17.0").unwrap();
        assert_eq!(s.name, "data.table");
        assert_eq!(s.req.exact().as_deref(), Some("1.17.0"));

        let s = ToolSpec::parse("lintr@~3.1").unwrap();
        assert!(s.req.matches(&v("3.1.2")));
        assert!(!s.req.matches(&v("3.2.0")));
        assert_eq!(
            ToolSpec::parse("lintr@latest").unwrap().req,
            VersionReq::Latest
        );
    }

    #[test]
    fn invalid_r_package_names() {
        let err = ToolSpec::parse("pandoc:x").unwrap_err().to_string();
        assert!(err.contains("bin:pandoc"), "{}", err);
        let err = ToolSpec::parse("r-lib/lintr").unwrap_err().to_string();
        assert!(err.contains("--from"), "{}", err);
        assert!(ToolSpec::parse("my-pkg").is_err());
        assert!(ToolSpec::parse("1pkg").is_err());
        assert!(ToolSpec::parse("x").is_err());
        assert!(ToolSpec::parse("@1.0").is_err());
    }

    #[test]
    fn bin_needs_a_name() {
        assert!(ToolSpec::parse("bin:").is_err());
        assert!(ToolSpec::parse("bin:@1.0").is_err());
        assert!(ToolSpec::parse("bin:pan/doc").is_err());
        assert!(ToolSpec::parse("bin:pandoc@").is_err());
    }

    #[test]
    fn groups() {
        assert_eq!(
            ToolArg::parse("@check").unwrap(),
            ToolArg::Group("check".to_string())
        );
        assert_eq!(
            ToolArg::parse(" @Check ").unwrap(),
            ToolArg::Group("check".to_string())
        );
        assert_eq!(
            ToolArg::parse("bin:pandoc@3.8").unwrap(),
            ToolArg::Tool(ToolSpec::parse("bin:pandoc@3.8").unwrap())
        );
        assert!(ToolArg::parse("@").is_err());
        assert!(ToolArg::parse("@check@1.0").is_err());
        assert!(ToolArg::parse("@ch/eck").is_err());
        assert_eq!(
            ToolArg::parse("lintr").unwrap(),
            ToolArg::Tool(ToolSpec::parse("lintr").unwrap())
        );
        let err = ToolSpec::parse("@check").unwrap_err().to_string();
        assert!(err.contains("group"), "{}", err);
    }

    #[test]
    fn bare_version_is_exact() {
        let s = ToolSpec::parse("bin:pandoc@3.1.11").unwrap();
        assert_eq!(s.req.exact().as_deref(), Some("3.1.11"));
        assert!(s.req.matches(&v("3.1.11")));
        assert!(!s.req.matches(&v("3.1.12")));
        assert!(!s.req.matches(&v("3.1.10")));
        assert_eq!(s.to_string(), "bin:pandoc@3.1.11");

        let s = ToolSpec::parse("bin:pandoc@==3.1.11").unwrap();
        assert_eq!(s.req.exact().as_deref(), Some("3.1.11"));
    }

    #[test]
    fn ranges_work_like_rig_proj_add() {
        let r = VersionReq::parse("^3.1").unwrap();
        assert!(r.matches(&v("3.1.0")));
        assert!(r.matches(&v("3.9")));
        assert!(!r.matches(&v("4.0")));
        assert!(r.exact().is_none());

        let r = VersionReq::parse("~3.1").unwrap();
        assert!(r.matches(&v("3.1.11")));
        assert!(!r.matches(&v("3.2")));

        let r = VersionReq::parse(">= 3, < 4").unwrap();
        assert!(r.matches(&v("3.14")));
        assert!(!r.matches(&v("4.0")));
        assert!(!r.matches(&v("2.19")));

        let r = VersionReq::parse(">=1.6").unwrap();
        assert!(r.matches(&v("1.11.9")));
        assert!(!r.matches(&v("1.5.57")));
    }

    #[test]
    fn rproj_requirements() {
        assert_eq!(VersionReq::Any.rproj_requirement(), "*");
        assert_eq!(VersionReq::Latest.rproj_requirement(), "*");
        let r = VersionReq::parse("3.2.0").unwrap();
        assert_eq!(r.rproj_requirement(), "== 3.2.0");
        let r = VersionReq::parse(">=3.1").unwrap();
        assert_eq!(r.rproj_requirement(), ">=3.1");
        let r = VersionReq::parse("~3.1").unwrap();
        assert_eq!(r.rproj_requirement(), "~3.1");
        // Each of them parses as an `rproj.toml` requirement.
        for text in ["== 3.2.0", ">=3.1", "~3.1", ">= 3, < 4"] {
            assert!(crate::rproj::parse_constraints(text).is_ok(), "{}", text);
        }
    }

    #[test]
    fn invalid_requirements() {
        assert!(VersionReq::parse("abc").is_err());
        assert!(VersionReq::parse("").is_err());
        assert!(VersionReq::parse(">= x").is_err());
    }

    #[test]
    fn any_and_latest_match_everything() {
        assert!(VersionReq::Any.matches_str("1.0"));
        assert!(VersionReq::Latest.matches_str("weird-version"));
        let r = VersionReq::parse("1.0").unwrap();
        assert!(!r.matches_str("weird-version"));
    }
}
