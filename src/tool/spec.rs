//! Parsing `rig tool` arguments: `bin:pandoc`, `bin:pandoc@3.1.11`,
//! `bin:pandoc@latest`, `bin:pandoc@~3.1`, `bin:pandoc@>= 3, < 4`, and
//! groups of tools, e.g. `@check`.

use std::error::Error;
use std::fmt;

use crate::dcf::{RPackageVersion, VersionConstraint, VersionConstraintType};

/// The prefix of external tools. R-package tools, which `rig tool` will
/// support later, have no prefix.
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
}

impl Backend {
    /// The name of the backend's subdirectory in the tool directory and in
    /// the cache, and its name in the receipt.
    pub fn key(self) -> &'static str {
        match self {
            Backend::Bin => "bin",
        }
    }

    pub fn from_key(key: &str) -> Option<Backend> {
        match key {
            "bin" => Some(Backend::Bin),
            _ => None,
        }
    }

    pub fn prefix(self) -> &'static str {
        match self {
            Backend::Bin => BIN_PREFIX,
        }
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
        let rest = match spec.strip_prefix(BIN_PREFIX) {
            Some(rest) => rest,
            None => bail!(
                "Cannot use `{}`: tools from R packages are not supported yet. \
                 External tools need the `{}` prefix, e.g. `{}pandoc`, groups \
                 of tools the `{}` prefix, e.g. `{}check`. See \
                 `rig tool list --available` for the available tools and groups.",
                spec,
                BIN_PREFIX,
                BIN_PREFIX,
                GROUP_PREFIX,
                GROUP_PREFIX
            ),
        };
        let (name, req) = match rest.split_once('@') {
            Some((name, req)) => (name.trim(), VersionReq::parse(req)?),
            None => (rest.trim(), VersionReq::Any),
        };
        if name.is_empty() {
            bail!("Invalid tool `{}`: the tool name is missing", spec);
        }
        if !valid_name(name) {
            bail!("Invalid tool name `{}`", name);
        }
        Ok(ToolSpec {
            backend: Backend::Bin,
            name: name.to_lowercase(),
            req,
        })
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

/// `bin:pandoc` for the `pandoc` tool of the `Bin` backend.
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
    fn needs_the_prefix() {
        let err = ToolSpec::parse("pandoc").unwrap_err().to_string();
        assert!(err.contains("bin:pandoc"), "{}", err);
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
        assert!(ToolArg::parse("pandoc").is_err());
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
