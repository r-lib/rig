//! R package tools: the command line apps that ship inside R packages.
//!
//! An installed R package tool is a rig project that rig generates and
//! manages, in `<tool-dir>/r/<pkg>/`, see [`build_env`]. The package and its
//! dependencies go into the project's library, `.rvenv/lib`, and each of the
//! package's commands gets a launcher in `bin/`, linked into the binary
//! directory.
//!
//! rig finds the commands of a package the same way as Rapp's
//! `Rapp::install_pkg_cli_apps()` (checked against Rapp 0.4.1), and runs
//! them with the same `Rscript` arguments, see [`find_commands`] and
//! [`command_line`].

use std::error::Error;
use std::path::{Path, PathBuf};

use clap::ArgMatches;

use crate::output::OUTPUT;
use crate::rproj::{Dependency, Rproj, RprojLock, RPROJ_MANIFEST_FILE};
use crate::rvenv::{read_rvenv_cfg, rvenv_env_vars, RPROJ_LOCK_FILE};

use super::spec::{Backend, VersionReq};
use super::store::{self, Entrypoint, Receipt, ReceiptSource, ReceiptTool};

/// The package of Rapp. Commands of kind `rapp` need it in the library.
pub const RAPP: &str = "Rapp";

/// The directory of the generated `Rprofile` of a tool, see
/// [`profile_text`], relative to the tool's directory.
const ETC_DIR: &str = "etc";
const PROFILE_FILE: &str = "Rprofile";
/// The directory of the launchers, relative to the tool's directory.
pub const LAUNCHER_DIR: &str = "bin";

// ------------------------------------------------------------- commands --

/// How a command runs: with `Rapp::run()`, or as a plain `Rscript` script.
/// The shebang of the script decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandKind {
    Rapp,
    Rscript,
}

impl CommandKind {
    pub fn key(self) -> &'static str {
        match self {
            CommandKind::Rapp => "rapp",
            CommandKind::Rscript => "rscript",
        }
    }
}

/// The `launcher:` table of a script's front matter.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LauncherOptions {
    pub vanilla: bool,
    pub no_environ: bool,
    pub no_site_file: bool,
    pub no_init_file: bool,
    pub restore: bool,
    pub save: bool,
    pub verbose: bool,
    /// `default_packages`, `None` if not given. An empty list means no
    /// `--default-packages` option at all.
    pub default_packages: Option<Vec<String>>,
}

impl LauncherOptions {
    /// The `Rscript` options, in the order Rapp's launchers have them.
    fn rscript_options(&self) -> Vec<String> {
        let mut out = vec![];
        for (on, opt) in [
            (self.vanilla, "--vanilla"),
            (self.no_environ, "--no-environ"),
            (self.no_site_file, "--no-site-file"),
            (self.no_init_file, "--no-init-file"),
            (self.restore, "--restore"),
            (self.save, "--save"),
            (self.verbose, "--verbose"),
        ] {
            if on {
                out.push(opt.to_string());
            }
        }
        out
    }

    /// Whether R reads `R_PROFILE_USER` with these options.
    fn reads_profile(&self) -> bool {
        !self.vanilla && !self.no_init_file
    }

    /// Whether R reads `R_ENVIRON_USER` with these options.
    fn reads_environ(&self) -> bool {
        !self.vanilla && !self.no_environ
    }
}

/// A command of an R package.
#[derive(Debug, Clone, PartialEq)]
pub struct PkgCommand {
    pub name: String,
    pub kind: CommandKind,
    /// The script's file name in the package's `exec` directory.
    pub file: String,
    pub options: LauncherOptions,
}

/// The kind of command a script with the first line `line` is, or `None` if
/// it is not a command: the line must be a `#!/` shebang that names `Rapp`
/// or `Rscript` as a whole word. `Rapp` wins if it names both, as in Rapp.
pub fn shebang_kind(line: &str) -> Option<CommandKind> {
    let line = line.trim_end_matches('\r');
    if !line.starts_with("#!/") {
        return None;
    }
    let has_word = |word: &str| {
        line.match_indices(word).any(|(i, _)| {
            let before = line[..i].chars().next_back();
            let after = line[i + word.len()..].chars().next();
            let is_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
            !is_word(before) && !is_word(after)
        })
    };
    if has_word("Rapp") {
        Some(CommandKind::Rapp)
    } else if has_word("Rscript") {
        Some(CommandKind::Rscript)
    } else {
        None
    }
}

/// Whether `line` is a front matter line: `#| ` after optional white space.
fn is_hashpipe(line: &str) -> bool {
    line.trim_start_matches([' ', '\t']).starts_with("#| ")
}

/// The YAML of the front matter of the script `text`: the first block of
/// `#| ` lines, at the start of the file or right after the shebang, without
/// the `#| ` prefixes. `None` if there is no front matter.
pub fn front_matter(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).collect();
    let start = if lines.first().is_some_and(|l| is_hashpipe(l)) {
        0
    } else if lines.first().is_some_and(|l| l.starts_with("#!/"))
        && lines.get(1).is_some_and(|l| is_hashpipe(l))
    {
        1
    } else {
        return None;
    };
    let mut yaml = String::new();
    for line in lines[start..].iter().take_while(|l| is_hashpipe(l)) {
        let line = line.trim_start_matches([' ', '\t']);
        yaml.push_str(&line[3..]);
        yaml.push('\n');
    }
    Some(yaml)
}

/// The name and launcher options from the front matter `yaml`. The name is
/// `launcher: name:`, then `name:`. In the `launcher:` table `-` and `_` are
/// the same in keys, as in Rapp.
fn parse_front_matter(yaml: &str) -> Result<(Option<String>, LauncherOptions), Box<dyn Error>> {
    use serde_yaml::Value;
    let value: Value = serde_yaml::from_str(yaml)?;
    let Value::Mapping(map) = value else {
        return Ok((None, LauncherOptions::default()));
    };
    let string = |v: &Value| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    };
    let mut name = map.get("name").and_then(string);
    let mut options = LauncherOptions::default();
    if let Some(Value::Mapping(launcher)) = map.get("launcher") {
        for (key, value) in launcher {
            let Some(key) = key.as_str() else { continue };
            let is_true = matches!(value, Value::Bool(true));
            match key.replace('-', "_").as_str() {
                "name" => {
                    if let Some(n) = string(value) {
                        name = Some(n);
                    }
                }
                "vanilla" => options.vanilla = is_true,
                "no_environ" => options.no_environ = is_true,
                "no_site_file" => options.no_site_file = is_true,
                "no_init_file" => options.no_init_file = is_true,
                "restore" => options.restore = is_true,
                "save" => options.save = is_true,
                "verbose" => options.verbose = is_true,
                "default_packages" => {
                    options.default_packages = match value {
                        Value::Sequence(items) => Some(items.iter().filter_map(string).collect()),
                        Value::Null => None,
                        other => string(other).map(|s| vec![s]),
                    }
                }
                _ => {}
            }
        }
    }
    Ok((name, options))
}

/// The command in the script `path`, or `None` if it is not one, see
/// [`shebang_kind`].
pub fn read_command(path: &Path) -> Result<Option<PkgCommand>, Box<dyn Error>> {
    let text =
        std::fs::read(path).map_err(|err| format!("Cannot read {}: {}", path.display(), err))?;
    let text = String::from_utf8_lossy(&text);
    let first = text.lines().next().unwrap_or("");
    let Some(kind) = shebang_kind(first) else {
        return Ok(None);
    };
    let file = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let (name, options) = match front_matter(&text) {
        Some(yaml) => parse_front_matter(&yaml)
            .map_err(|err| format!("Invalid front matter in {}: {}", path.display(), err))?,
        None => (None, LauncherOptions::default()),
    };
    let name = name.unwrap_or_else(|| strip_r_ext(&file).unwrap_or(&file).to_string());
    Ok(Some(PkgCommand {
        name,
        kind,
        file,
        options,
    }))
}

fn strip_r_ext(file: &str) -> Option<&str> {
    file.strip_suffix(".R").or_else(|| file.strip_suffix(".r"))
}

/// The commands in a package's `exec` directory, sorted by name, and the
/// names of the other files there.
#[derive(Debug, Default)]
pub struct FoundCommands {
    pub commands: Vec<PkgCommand>,
    pub other_files: Vec<String>,
}

/// The commands of the installed package in `pkg_dir`: the `.R` and `.r`
/// files in its `exec` directory that have an `Rapp` or `Rscript` shebang.
pub fn find_commands(pkg_dir: &Path) -> Result<FoundCommands, Box<dyn Error>> {
    let mut out = FoundCommands::default();
    let exec = pkg_dir.join("exec");
    let entries = match std::fs::read_dir(&exec) {
        Ok(entries) => entries,
        Err(_) => return Ok(out),
    };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    files.sort();
    for path in files {
        let file = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let command = if path.is_file() && strip_r_ext(&file).is_some() {
            read_command(&path)?
        } else {
            None
        };
        match command {
            Some(command) => {
                if let Some(other) = out.commands.iter().find(|c| c.name == command.name) {
                    bail!(
                        "Both {} and {} in {} are called `{}`",
                        other.file,
                        command.file,
                        exec.display(),
                        command.name
                    );
                }
                out.commands.push(command)
            }
            None => out.other_files.push(file),
        }
    }
    out.commands.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

// ------------------------------------------------------------ launchers --

/// Everything needed to run a command: the `Rscript` binary, its arguments
/// before the user's own, and the environment.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandLine {
    pub rscript: PathBuf,
    pub args: Vec<String>,
    /// The environment variables, except `R_ENVIRON_USER`.
    pub env: Vec<(String, String)>,
    /// Whether to set `R_ENVIRON_USER` to `~/.Renviron`, see
    /// [`user_renviron`].
    pub environ_user: bool,
}

impl CommandLine {
    /// The environment, with `R_ENVIRON_USER` filled in.
    pub fn full_env(&self) -> Vec<(String, String)> {
        let mut env = self.env.clone();
        if self.environ_user {
            env.push((
                "R_ENVIRON_USER".to_string(),
                user_renviron().display().to_string(),
            ));
        }
        env
    }
}

/// `~/.Renviron`, as R finds it: in `HOME` on Unix, and in `R_USER`, `HOME`
/// or the Documents folder on Windows. The file does not have to exist, R
/// skips it then, and still does not read the `.Renviron` of the current
/// directory.
pub fn user_renviron() -> PathBuf {
    #[cfg(windows)]
    {
        let home = std::env::var_os("R_USER")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .or_else(|| {
                directories::UserDirs::new().and_then(|d| d.document_dir().map(|p| p.to_path_buf()))
            })
            .unwrap_or_default();
        crate::utils::r_path(&home.join(".Renviron"))
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()))
            .unwrap_or_default();
        home.join(".Renviron")
    }
}

/// The library of the tool in `root`.
pub fn tool_library(root: &Path) -> PathBuf {
    crate::rvenv::project_library_in_tree(root)
}

fn profile_path(root: &Path) -> PathBuf {
    root.join(ETC_DIR).join(PROFILE_FILE)
}

/// The environment variables of the tool's library, see
/// [`rvenv_env_vars`].
fn library_env(root: &Path) -> Vec<(String, String)> {
    rvenv_env_vars(&crate::rvenv::project_venv(root))
}

/// How to run `command` of the package `pkg`, installed in the tool in
/// `root`, with the R `rscript`. `root` is where the tool is when it runs,
/// even if it is still being built somewhere else. With `startup_files`
/// R reads its startup files as usual: the command line does not set
/// `R_PROFILE_USER` and `R_ENVIRON_USER`.
pub fn command_line(
    root: &Path,
    pkg: &str,
    command: &PkgCommand,
    rscript: &Path,
    startup_files: bool,
) -> CommandLine {
    let opts = &command.options;
    let mut args = opts.rscript_options();
    let default_packages = match &opts.default_packages {
        Some(pkgs) => pkgs.clone(),
        None => match command.kind {
            CommandKind::Rapp => vec!["base".to_string(), pkg.to_string()],
            // R's usual default packages, so the script runs as it does
            // with `Rscript`.
            CommandKind::Rscript => vec![],
        },
    };
    if !default_packages.is_empty() {
        args.push(format!("--default-packages={}", default_packages.join(",")));
    }
    if command.kind == CommandKind::Rapp {
        args.push("-e".to_string());
        args.push("Rapp::run()".to_string());
    }
    let script = tool_library(root)
        .join(pkg)
        .join("exec")
        .join(&command.file);
    args.push(crate::utils::r_path(&script).display().to_string());

    let mut env = library_env(root);
    if opts.reads_profile() && !startup_files {
        env.push((
            "R_PROFILE_USER".to_string(),
            crate::utils::r_path(&profile_path(root))
                .display()
                .to_string(),
        ));
    }
    env.push(("RAPP_LAUNCHER_NAME".to_string(), command.name.clone()));
    CommandLine {
        rscript: rscript.to_path_buf(),
        args,
        env,
        environ_user: opts.reads_environ() && !startup_files,
    }
}

/// `s` as an R string literal.
fn r_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The `Rprofile` of the tool in `root`, which the launchers use as
/// `R_PROFILE_USER`. So R reads neither `~/.Rprofile` nor a `.Rprofile` in
/// the current directory.
///
/// R reads `~/.Renviron` after the launcher has set the tool's library
/// variables, so a library set there would win. This profile sets them
/// again, and the library path, before R attaches the default packages.
pub fn profile_text(root: &Path, pkg: &str) -> String {
    let vars: Vec<String> = library_env(root)
        .into_iter()
        .filter(|(name, _)| name != "RVENV")
        .map(|(name, value)| format!("{} = {}", name, r_string(&value)))
        .collect();
    format!(
        "\
# Written by rig for the R package tool {pkg}. Do not edit,
# `rig tool install --reinstall {pkg}` writes it again.
#
# R reads ~/.Renviron after the launcher set the tool's library, so set it
# again, in case ~/.Renviron changed it.
local({{
  vars <- c({vars})
  do.call(Sys.setenv, as.list(vars))
  lib <- vars[[\"R_LIBS_USER\"]]
  if (\"include.site\" %in% names(formals(.libPaths))) {{
    invisible(.libPaths(lib, include.site = FALSE))
  }} else {{
    invisible(.libPaths(lib))
  }}
}})
",
        pkg = pkg,
        vars = vars.join(", ")
    )
}

/// `s` quoted for `sh`.
#[cfg(unix)]
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The message of a launcher whose R is gone.
fn missing_r_message(tool: &str, r_version: &str) -> [String; 2] {
    [
        format!("R {} of tool {} is not installed, run", r_version, tool),
        format!(
            "`rig tool install --reinstall {}` to use another R version",
            tool
        ),
    ]
}

/// The `sh` launcher of the command `command` of the tool `tool`.
#[cfg(unix)]
pub fn unix_launcher(tool: &str, r_version: &str, command: &str, line: &CommandLine) -> String {
    let mut out = String::from("#!/bin/sh\n");
    out.push_str(&format!(
        "# Launcher of the `{}` command of the R package {}, written by rig.\n",
        command, tool
    ));
    out.push_str(&format!(
        "# Do not edit, `rig tool install --reinstall {}` writes it again.\n",
        tool
    ));
    out.push_str(&format!(
        "R={}\n",
        sh_quote(&line.rscript.display().to_string())
    ));
    out.push_str("if [ ! -x \"$R\" ]; then\n");
    for msg in missing_r_message(tool, r_version) {
        out.push_str(&format!("  echo {} >&2\n", sh_quote(&msg)));
    }
    out.push_str("  exit 1\nfi\n");
    let exports: Vec<String> = line
        .env
        .iter()
        .map(|(k, v)| format!("{}={}", k, sh_quote(v)))
        .collect();
    out.push_str(&format!("export {}\n", exports.join(" ")));
    if line.environ_user {
        out.push_str("export R_ENVIRON_USER=\"$HOME/.Renviron\"\n");
    }
    let args: Vec<String> = line.args.iter().map(|a| sh_quote(a)).collect();
    out.push_str(&format!("exec \"$R\" {} \"$@\"\n", args.join(" ")));
    out
}

/// The shim config of the command, for Windows.
#[cfg(windows)]
pub fn shim_config(
    tool: &str,
    r_version: &str,
    line: &CommandLine,
) -> crate::shim_format::ShimConfig {
    crate::shim_format::ShimConfig {
        target: line.rscript.display().to_string(),
        marker: String::new(),
        env: line.full_env(),
        args: line.args.clone(),
        missing: missing_r_message(tool, r_version).join(" "),
    }
}

/// The launcher of a command in the tool directory `root`, relative to it.
pub fn launcher_rel_path(name: &str) -> String {
    if cfg!(windows) {
        format!("{}/{}.exe", LAUNCHER_DIR, name)
    } else {
        format!("{}/{}", LAUNCHER_DIR, name)
    }
}

#[cfg(unix)]
fn write_executable(path: &Path, text: &str) -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// Write the launcher of `command` to `path`.
pub fn write_launcher(
    path: &Path,
    tool: &str,
    r_version: &str,
    command: &str,
    line: &CommandLine,
) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    write_executable(path, &unix_launcher(tool, r_version, command, line))?;
    #[cfg(windows)]
    {
        let _ = command;
        crate::windows::write_shim_config(path, &shim_config(tool, r_version, line))?;
    }
    Ok(())
}

// ---------------------------------------------------------- environment --

/// The R a tool runs with.
#[derive(Debug, Clone, PartialEq)]
pub struct RPin {
    /// The name of the installation, e.g. `4.5.2` or `4.5-arm64`.
    pub name: String,
    /// The full R version, e.g. `4.5.2`.
    pub version: String,
    /// The architecture, e.g. `arm64`.
    pub arch: String,
}

#[cfg(target_os = "linux")]
use crate::linux::sc_get_default;
#[cfg(target_os = "macos")]
use crate::macos::sc_get_default;
#[cfg(target_os = "windows")]
use crate::windows::sc_get_default;

fn pin_of(name: String) -> Result<RPin, Box<dyn Error>> {
    let version = crate::common::get_r_version_data_version(&name)?;
    let arch = crate::proj::rvenv_r_arch(&name);
    Ok(RPin {
        name,
        version,
        arch,
    })
}

/// The installed R that `requested` (an `--r-version` argument: a version,
/// an installation name or an alias) selects, or the default R version.
/// rig does not install R for a tool.
pub fn resolve_r(requested: Option<&str>) -> Result<RPin, Box<dyn Error>> {
    match requested {
        Some(requested) => {
            let arch = crate::proj::rvenv_r_arch("");
            let name = match crate::common::find_installed(requested)? {
                Some(name) => Some(name),
                None => crate::proj::find_r_installation(requested, &arch)?,
            };
            match name {
                Some(name) => pin_of(name),
                None => bail!(
                    "R {} is not installed. Install it with `rig add {}` first, \
                     rig does not install R for tools.",
                    requested,
                    requested
                ),
            }
        }
        None => match sc_get_default()? {
            Some(name) => pin_of(crate::common::check_installed(&name)?),
            None => bail!(
                "There is no default R version. Set one with `rig default`, or \
                 choose one with `--r-version`."
            ),
        },
    }
}

/// The installed R of a tool's receipt, `None` if it is not installed any
/// more.
pub fn find_pin(version: &str, arch: &str) -> Result<Option<RPin>, Box<dyn Error>> {
    match crate::proj::find_r_installation(version, arch)? {
        Some(name) => Ok(Some(pin_of(name)?)),
        None => Ok(None),
    }
}

/// What to put into a tool's environment: the package and the `--with`
/// packages, with their manifest entries.
#[derive(Debug, Clone)]
pub struct EnvSpec {
    /// The real name of the package.
    pub pkg: String,
    /// The manifest entry of the package.
    pub dep: Dependency,
    /// The requirement as given, for the receipt, empty for none.
    pub requirement: String,
    /// `--from`, as given, `None` for a package from a repository.
    pub from: Option<String>,
    /// `--with`, as given.
    pub with: Vec<String>,
    /// The manifest entries of the `--with` packages.
    pub with_deps: Vec<(String, Dependency)>,
    /// `--exclude-newer`, as given.
    pub exclude_newer: Option<String>,
    /// `--startup-files`: R reads its startup files as usual.
    pub startup_files: bool,
}

impl EnvSpec {
    /// The generated `rproj.toml` of the tool, for R `r`.
    pub fn manifest(&self, r: &RPin, rapp: bool) -> Result<Rproj, Box<dyn Error>> {
        let mut manifest = Rproj::minimal("rig-tool");
        let minor = crate::repos::cranlike_metadata::minor_r_version(&r.version)?;
        manifest
            .dependencies
            .insert("R".to_string(), Dependency::Version(format!("~{}", minor)));
        for (name, dep) in &self.with_deps {
            manifest.dependencies.insert(name.clone(), dep.clone());
        }
        manifest
            .dependencies
            .insert(self.pkg.clone(), self.dep.clone());
        if rapp && !manifest.dependencies.contains_key(RAPP) {
            manifest
                .dependencies
                .insert(RAPP.to_string(), Dependency::Version("*".to_string()));
        }
        if let Some(cutoff) = &self.exclude_newer {
            let mut table = toml::Table::new();
            table.insert(
                "exclude-newer".to_string(),
                toml::Value::String(cutoff.clone()),
            );
            manifest.tool.insert("rig".to_string(), table);
        }
        Ok(manifest)
    }
}

/// The key of the cache environment of `rig tool run`, from its arguments
/// as given, so a cached environment is found without resolving anything:
/// the first 16 hex digits of a hash of the package reference (the package
/// name with its version requirement, or `--from`), the `--with` packages,
/// the R version and `--exclude-newer`, like the script environments.
pub fn cache_key(
    reference: &str,
    with: &[String],
    r: &RPin,
    exclude_newer: Option<&str>,
) -> String {
    let text = format!(
        "ref = {}\nwith = {}\nr = {} {}\nexclude-newer = {}\n",
        reference,
        with.join("\n       "),
        r.version,
        r.arch,
        exclude_newer.unwrap_or("")
    );
    crate::utils::calculate_hash(&text)[..16].to_string()
}

/// The manifest entry of a version requirement of a repository package.
pub fn requirement_dep(req: &VersionReq) -> Dependency {
    Dependency::Version(req.rproj_requirement())
}

/// The real name of the repository package `name`, matched without regard
/// to case against the CRAN metadata embedded in rig. `name` itself, if the
/// metadata does not have it, e.g. a package of another repository.
pub fn real_package_name(name: &str) -> String {
    let Some(cran) = crate::repos::offline::embedded_cran() else {
        return name.to_string();
    };
    let mut other = None;
    for record in &cran.data.records {
        if record.package == name {
            return name.to_string();
        }
        if other.is_none() && record.package.eq_ignore_ascii_case(name) {
            other = Some(record.package.clone());
        }
    }
    other.unwrap_or_else(|| name.to_string())
}

/// A package reference (`--from` or `--with`) as a manifest entry, and the
/// real package name. Local paths are made absolute: the tool's directory
/// is not where the user is.
pub fn reference_dep(reference: &str) -> Result<(String, Dependency), Box<dyn Error>> {
    let cwd = std::env::current_dir()?;
    let source = crate::pkgsource::parse_pkg_source(reference)?;
    match crate::proj::parse_add_arg(reference, &cwd)? {
        crate::proj::AddSpec::Cran(name, version) => {
            Ok((real_package_name(&name), Dependency::Version(version)))
        }
        crate::proj::AddSpec::Remote(name, mut table) => {
            if let crate::pkgsource::PkgSource::Local(local) = source {
                let path = crate::pkgsource::local::resolve_local_path(&local.path)?;
                let path = path.canonicalize().unwrap_or(path);
                table.path = Some(crate::utils::r_path(&path).display().to_string());
            }
            Ok((name, Dependency::Detailed(table)))
        }
    }
}

/// Whether `reference` is a plain repository package, `name` or
/// `name@requirement`, and not a git, URL or local reference.
pub fn is_repo_reference(reference: &str) -> bool {
    matches!(
        crate::pkgsource::parse_pkg_source(reference),
        Ok(crate::pkgsource::PkgSource::Cran)
    )
}

/// `Package` and `Version` of an installed package.
fn installed_package(lib: &Path, pkg: &str) -> Option<(String, String)> {
    let text = std::fs::read_to_string(lib.join(pkg).join("DESCRIPTION")).ok()?;
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{}:", name)))
            .map(|v| v.trim().to_string())
    };
    Some((field("Package")?, field("Version")?))
}

/// The packages and versions of a lock file, to tell whether an upgrade
/// changed anything.
fn locked_versions(root: &Path) -> Option<Vec<(String, String)>> {
    let text = std::fs::read_to_string(root.join(RPROJ_LOCK_FILE)).ok()?;
    let lock = RprojLock::parse(&text).ok()?;
    let mut out: Vec<(String, String)> = lock
        .targets
        .iter()
        .flat_map(|t| t.packages.iter())
        .map(|p| (p.package.clone(), p.version.clone()))
        .collect();
    out.sort();
    out.dedup();
    Some(out)
}

/// Whether the lock file `lock` has `pkg` as a direct dependency.
fn lock_has_direct_dependency(lock: &[u8], pkg: &str) -> bool {
    let Ok(text) = std::str::from_utf8(lock) else {
        return false;
    };
    let Ok(lock) = RprojLock::parse(text) else {
        return false;
    };
    lock.targets
        .iter()
        .any(|t| t.direct_dependencies.iter().any(|d| d.name == pkg))
}

/// How to build an environment.
pub struct BuildOptions<'a> {
    /// Start from this lock file instead of solving from scratch.
    pub lock: Option<Vec<u8>>,
    /// Lock again, with every package allowed to upgrade.
    pub upgrade: bool,
    /// Stop after locking, if the lock file did not change.
    pub stop_if_unchanged: bool,
    /// The arguments of the `rig tool` subcommand, for locking and syncing.
    pub args: &'a ArgMatches,
}

/// A built environment, in `dir`, not linked anywhere yet.
pub struct BuiltEnv {
    pub receipt: Receipt,
    pub commands: Vec<PkgCommand>,
}

/// Write the manifest of `spec` into `dir`.
fn write_manifest(dir: &Path, spec: &EnvSpec, r: &RPin, rapp: bool) -> Result<(), Box<dyn Error>> {
    let manifest = spec.manifest(r, rapp)?;
    let text = toml::to_string(&manifest)?;
    crate::utils::write_atomically(&dir.join(RPROJ_MANIFEST_FILE), text.as_bytes())?;
    Ok(())
}

fn lock(dir: &Path, r: &RPin, upgrade: bool, args: &ArgMatches) -> Result<(), Box<dyn Error>> {
    crate::proj::proj_lock_host(
        dir,
        Some(r.version.clone()),
        Some(&r.arch),
        upgrade,
        vec![],
        args,
    )
}

fn sync(dir: &Path, r: &RPin, args: &ArgMatches) -> Result<(), Box<dyn Error>> {
    let opts = crate::proj::ProjSyncOptions {
        install_r: false,
        r_version: Some(r.version.clone()),
        arch: Some(r.arch.clone()).filter(|arch| crate::proj::is_foreign_arch(arch)),
        ..Default::default()
    };
    crate::proj::proj_sync(dir, &opts, args)
}

/// Build the environment of `spec` for R `r` in the new directory `dir`,
/// for a tool that will be in `root`: lock it, sync it, find the commands
/// and write the launchers and the receipt. `dir` must not exist yet. The
/// caller removes it if this fails. `None` if `opts.stop_if_unchanged` and
/// the lock file did not change.
pub fn build_env(
    dir: &Path,
    root: &Path,
    spec: &EnvSpec,
    r: &RPin,
    opts: &BuildOptions,
) -> Result<Option<BuiltEnv>, Box<dyn Error>> {
    std::fs::create_dir_all(dir)?;
    // Rapp, if rig added it to the environment before, see below.
    let mut rapp = opts
        .lock
        .as_deref()
        .is_some_and(|lock| lock_has_direct_dependency(lock, RAPP));
    write_manifest(dir, spec, r, rapp)?;
    crate::rvenv::rvenv_init(dir)?;
    let old_lock = opts.lock.as_ref().map(|lock| {
        let path = dir.join(RPROJ_LOCK_FILE);
        (path, lock)
    });
    let mut before = None;
    if let Some((path, lock)) = &old_lock {
        crate::utils::write_atomically(path, lock)?;
        before = locked_versions(dir);
    }
    lock(dir, r, opts.upgrade, opts.args)?;
    if opts.stop_if_unchanged && before.is_some() && before == locked_versions(dir) {
        return Ok(None);
    }
    sync(dir, r, opts.args)?;

    let lib = tool_library(dir);
    let pkg_dir = lib.join(&spec.pkg);
    let Some((pkg, version)) = installed_package(&lib, &spec.pkg) else {
        bail!(
            "Package {} is not in the library of the tool after installing it",
            spec.pkg
        );
    };
    let found = find_commands(&pkg_dir)?;
    if found.commands.is_empty() {
        if found.other_files.is_empty() {
            bail!("`{}` has no commands", pkg);
        }
        bail!(
            "`{}` has no commands. rig only uses the .R files in the package's \
             exec directory that have an Rapp or Rscript shebang, e.g. \
             `#!/usr/bin/env Rscript`.",
            pkg
        );
    }

    // Rapp commands need Rapp. Packages with Rapp scripts normally depend on
    // it, if this one does not, add it, like a `--with` package.
    let needs_rapp = found.commands.iter().any(|c| c.kind == CommandKind::Rapp);
    if needs_rapp && !lib.join(RAPP).join("DESCRIPTION").exists() {
        OUTPUT.info(&format!(
            "{} has Rapp commands, but does not depend on Rapp, adding Rapp",
            pkg
        ));
        rapp = true;
        write_manifest(dir, spec, r, rapp)?;
        lock(dir, r, false, opts.args)?;
        sync(dir, r, opts.args)?;
    }

    // The launchers, the profile and the receipt.
    let cfg = read_rvenv_cfg(dir)?.ok_or("The environment of the tool has no rvenv.cfg")?;
    let rscript = crate::rvenv::rscript_of(&cfg.r_binary);
    let etc = dir.join(ETC_DIR);
    std::fs::create_dir_all(&etc)?;
    crate::utils::write_atomically(&etc.join(PROFILE_FILE), profile_text(root, &pkg).as_bytes())?;
    let mut entrypoints = vec![];
    for command in &found.commands {
        let line = command_line(root, &pkg, command, &rscript, spec.startup_files);
        let rel = launcher_rel_path(&command.name);
        write_launcher(&dir.join(&rel), &pkg, &r.version, &command.name, &line)?;
        entrypoints.push(Entrypoint {
            name: command.name.clone(),
            kind: command.kind.key().to_string(),
            path: rel,
            install_path: String::new(),
        });
    }
    let receipt = Receipt {
        tool: ReceiptTool {
            name: pkg.clone(),
            backend: Backend::R.key().to_string(),
            version,
            requirement: spec.requirement.clone(),
            platform: store::current_platform(),
            r_version: r.version.clone(),
            r_arch: r.arch.clone(),
            with: spec.with.clone(),
            exclude_newer: spec.exclude_newer.clone().unwrap_or_default(),
            startup_files: spec.startup_files,
            source: ReceiptSource {
                reference: Some(spec.from.clone().unwrap_or_default()),
                ..Default::default()
            },
            entrypoints,
            env: vec![],
            installed_at: store::now(),
            rig_version: env!("CARGO_PKG_VERSION").to_string(),
        },
    };
    receipt.write(&dir.join(store::RECEIPT_FILE))?;
    Ok(Some(BuiltEnv {
        receipt,
        commands: found.commands,
    }))
}

/// The commands of the installed tool in `root`, from its library.
pub fn installed_commands(root: &Path, pkg: &str) -> Result<Vec<PkgCommand>, Box<dyn Error>> {
    Ok(find_commands(&tool_library(root).join(pkg))?.commands)
}

/// How to run the command `name` of the tool in `root`, with its receipt.
/// `startup_files`: see [`command_line`].
pub fn tool_command_line(
    root: &Path,
    receipt: &Receipt,
    name: &str,
    startup_files: bool,
) -> Result<Option<CommandLine>, Box<dyn Error>> {
    let commands = installed_commands(root, &receipt.tool.name)?;
    let Some(command) = commands.iter().find(|c| c.name == name) else {
        return Ok(None);
    };
    let cfg = read_rvenv_cfg(root)?.ok_or("The environment of the tool has no rvenv.cfg")?;
    let rscript = crate::rvenv::rscript_of(&cfg.r_binary);
    if !rscript.exists() {
        let [a, b] = missing_r_message(&receipt.tool.name, &receipt.tool.r_version);
        bail!("{} {}", a, b);
    }
    Ok(Some(command_line(
        root,
        &receipt.tool.name,
        command,
        &rscript,
        startup_files,
    )))
}

/// The cache directory of an environment of `rig tool run`, see
/// [`cache_key`].
pub fn cache_env_dir(key: &str) -> Result<PathBuf, Box<dyn Error>> {
    Ok(crate::cache::get_cache_dir()?
        .join("tools")
        .join(Backend::R.key())
        .join(key))
}

/// The receipt of a complete cache environment in `dir`, `None` if there is
/// none.
pub fn read_cache_env(dir: &Path) -> Option<Receipt> {
    let path = dir.join(store::RECEIPT_FILE);
    if !path.exists() {
        return None;
    }
    Receipt::read(&path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shebangs() {
        assert_eq!(shebang_kind("#!/usr/bin/env Rapp"), Some(CommandKind::Rapp));
        assert_eq!(
            shebang_kind("#!/usr/bin/env Rscript"),
            Some(CommandKind::Rscript)
        );
        assert_eq!(
            shebang_kind("#!/usr/local/bin/Rscript --vanilla"),
            Some(CommandKind::Rscript)
        );
        assert_eq!(shebang_kind("#!/usr/bin/Rapp\r"), Some(CommandKind::Rapp));
        // Rapp wins, as in Rapp.
        assert_eq!(
            shebang_kind("#!/usr/bin/env Rscript -e Rapp::run()"),
            Some(CommandKind::Rapp)
        );
        // Whole words only.
        assert_eq!(shebang_kind("#!/usr/bin/env Rapplication"), None);
        assert_eq!(shebang_kind("#!/usr/bin/env MyRscript"), None);
        assert_eq!(shebang_kind("#!/usr/bin/env Rscript2"), None);
        assert_eq!(shebang_kind("#!/usr/bin/env python"), None);
        // `#!/` exactly.
        assert_eq!(shebang_kind("#! /usr/bin/env Rscript"), None);
        assert_eq!(shebang_kind("# Rscript"), None);
        assert_eq!(shebang_kind(""), None);
    }

    #[test]
    fn front_matter_blocks() {
        let text = "#!/usr/bin/env Rapp\n#| name: todo\n#| description: x\n\n#| other: 1\nx <- 1\n";
        assert_eq!(
            front_matter(text).as_deref(),
            Some("name: todo\ndescription: x\n")
        );
        // At the start, without a shebang.
        assert_eq!(
            front_matter("#| name: a\n1\n").as_deref(),
            Some("name: a\n")
        );
        // Indented.
        assert_eq!(
            front_matter("#!/usr/bin/env Rapp\n  #| name: a\n").as_deref(),
            Some("name: a\n")
        );
        // Not right after the shebang.
        assert_eq!(front_matter("#!/usr/bin/env Rapp\n\n#| name: a\n"), None);
        // `#|` needs a space after it.
        assert_eq!(front_matter("#|name: a\n"), None);
        assert_eq!(front_matter(""), None);
    }

    fn command(text: &str, file: &str) -> Option<PkgCommand> {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(file);
        std::fs::write(&path, text).unwrap();
        read_command(&path).unwrap()
    }

    #[test]
    fn command_names() {
        let c = command("#!/usr/bin/env Rscript\ncat(1)\n", "hello.R").unwrap();
        assert_eq!(c.name, "hello");
        assert_eq!(c.kind, CommandKind::Rscript);
        assert_eq!(c.file, "hello.R");
        assert_eq!(c.options, LauncherOptions::default());

        let c = command("#!/usr/bin/env Rscript\n", "hello.r").unwrap();
        assert_eq!(c.name, "hello");

        let c = command("#!/usr/bin/env Rapp\n#| name: greet\n", "greet-app.R").unwrap();
        assert_eq!(c.name, "greet");
        assert_eq!(c.kind, CommandKind::Rapp);

        let c = command(
            "#!/usr/bin/env Rapp\n#| name: greet\n#| launcher:\n#|   name: hi\n",
            "x.R",
        )
        .unwrap();
        assert_eq!(c.name, "hi");

        assert!(command("cat(1)\n", "x.R").is_none());
        assert!(command("#!/usr/bin/env python\n", "x.R").is_none());
    }

    #[test]
    fn launcher_options() {
        let c = command(
            "#!/usr/bin/env Rapp\n#| launcher:\n#|   vanilla: true\n#|   no-environ: true\n\
             #|   verbose: false\n#|   default_packages: [base, todo, utils]\n",
            "todo.R",
        )
        .unwrap();
        assert!(c.options.vanilla);
        assert!(c.options.no_environ);
        assert!(!c.options.verbose);
        assert_eq!(
            c.options.default_packages,
            Some(vec![
                "base".to_string(),
                "todo".to_string(),
                "utils".to_string()
            ])
        );
        assert_eq!(
            c.options.rscript_options(),
            vec!["--vanilla", "--no-environ"]
        );

        let c = command(
            "#!/usr/bin/env Rapp\n#| launcher:\n#|   default-packages: []\n",
            "x.R",
        )
        .unwrap();
        assert_eq!(c.options.default_packages, Some(vec![]));

        // Invalid YAML is an error.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("bad.R");
        std::fs::write(&path, "#!/usr/bin/env Rapp\n#| name: [unclosed\n").unwrap();
        assert!(read_command(&path).is_err());
    }

    #[test]
    fn rapp_example_scripts() {
        // The front matter of Rapp's examples.
        let todo = "#!/usr/bin/env Rapp\n#| name: todo\n#| title: Todo manager\n\
                    #| description: Manage a simple todo list.\n#| examples:\n\
                    #|   - todo add write-tests\n#|   - todo list\n\n\
                    #| description: Path to the todo list file.\n#| short: s\n\
                    store <- \".todo.yml\"\n";
        let c = command(todo, "todo.R").unwrap();
        assert_eq!(c.name, "todo");
        assert_eq!(c.kind, CommandKind::Rapp);

        let flip = "#!/usr/bin/env Rapp\n#| name: flip-coin\n#| description: |\n\
                    #|   Flip a coin.\n#| examples: flip-coin --flips 3\n\n\
                    #| description: Number of coin flips\n#| short: 'n'\nflips <- 1L\n";
        let c = command(flip, "flip-coin.R").unwrap();
        assert_eq!(c.name, "flip-coin");

        let unique = "#!/usr/bin/env Rapp\n#| description: Print unique lines.\n";
        assert_eq!(command(unique, "unique.R").unwrap().name, "unique");
    }

    #[test]
    fn finding_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let exec = tmp.path().join("exec");
        std::fs::create_dir_all(&exec).unwrap();
        std::fs::write(exec.join("hello.R"), "#!/usr/bin/env Rscript\n").unwrap();
        std::fs::write(exec.join("greet.R"), "#!/usr/bin/env Rapp\n#| name: hi\n").unwrap();
        std::fs::write(exec.join("plain.R"), "cat(1)\n").unwrap();
        std::fs::write(exec.join("tool"), "#!/usr/bin/env Rscript\n").unwrap();
        std::fs::write(exec.join("tool.sh"), "#!/bin/sh\n").unwrap();
        let found = find_commands(tmp.path()).unwrap();
        let names: Vec<&str> = found.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["hello", "hi"]);
        assert_eq!(found.other_files, vec!["plain.R", "tool", "tool.sh"]);

        // No exec directory, no commands.
        let found = find_commands(&tmp.path().join("nope")).unwrap();
        assert!(found.commands.is_empty() && found.other_files.is_empty());

        // Two commands of the same name.
        std::fs::write(exec.join("hi.R"), "#!/usr/bin/env Rscript\n").unwrap();
        assert!(find_commands(tmp.path()).is_err());
    }

    fn cmd(kind: CommandKind, options: LauncherOptions) -> PkgCommand {
        PkgCommand {
            name: "todo".to_string(),
            kind,
            file: "todo.R".to_string(),
            options,
        }
    }

    #[test]
    fn command_lines() {
        let root = Path::new("/t/r/todo");
        let rscript = Path::new("/opt/R/4.5.2/lib/R/bin/Rscript");
        let line = command_line(
            root,
            "todo",
            &cmd(CommandKind::Rapp, Default::default()),
            rscript,
            false,
        );
        assert_eq!(
            line.args,
            vec![
                "--default-packages=base,todo",
                "-e",
                "Rapp::run()",
                "/t/r/todo/.rvenv/lib/todo/exec/todo.R"
            ]
        );
        let names: Vec<&str> = line.env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "RVENV",
                "R_LIBS_USER",
                "R_LIBS",
                "R_LIBS_SITE",
                "R_REPOSITORIES",
                "R_PROFILE_USER",
                "RAPP_LAUNCHER_NAME"
            ]
        );
        assert!(line.env.contains(&(
            "R_LIBS_USER".to_string(),
            "/t/r/todo/.rvenv/lib".to_string()
        )));
        assert!(line.env.contains(&(
            "R_PROFILE_USER".to_string(),
            "/t/r/todo/etc/Rprofile".to_string()
        )));
        assert!(line.environ_user);

        // Rscript commands get R's default packages.
        let line = command_line(
            root,
            "todo",
            &cmd(CommandKind::Rscript, Default::default()),
            rscript,
            false,
        );
        assert_eq!(line.args, vec!["/t/r/todo/.rvenv/lib/todo/exec/todo.R"]);

        // The front matter's options and default packages.
        let opts = LauncherOptions {
            no_init_file: true,
            no_environ: true,
            verbose: true,
            default_packages: Some(vec!["base".to_string(), "utils".to_string()]),
            ..Default::default()
        };
        let line = command_line(
            root,
            "todo",
            &cmd(CommandKind::Rscript, opts),
            rscript,
            false,
        );
        assert_eq!(
            line.args,
            vec![
                "--no-environ",
                "--no-init-file",
                "--verbose",
                "--default-packages=base,utils",
                "/t/r/todo/.rvenv/lib/todo/exec/todo.R"
            ]
        );
        assert!(!line.env.iter().any(|(k, _)| k == "R_PROFILE_USER"));
        assert!(!line.environ_user);

        // An empty list: no option at all.
        let opts = LauncherOptions {
            default_packages: Some(vec![]),
            ..Default::default()
        };
        let line = command_line(root, "todo", &cmd(CommandKind::Rapp, opts), rscript, false);
        assert_eq!(line.args[0], "-e");

        let opts = LauncherOptions {
            vanilla: true,
            ..Default::default()
        };
        let line = command_line(root, "todo", &cmd(CommandKind::Rapp, opts), rscript, false);
        assert_eq!(line.args[0], "--vanilla");
        assert!(!line.env.iter().any(|(k, _)| k == "R_PROFILE_USER"));
        assert!(!line.environ_user);
        assert!(!line.full_env().iter().any(|(k, _)| k == "R_ENVIRON_USER"));

        // --startup-files: R reads its startup files as usual.
        let line = command_line(
            root,
            "todo",
            &cmd(CommandKind::Rapp, Default::default()),
            rscript,
            true,
        );
        assert!(!line.env.iter().any(|(k, _)| k == "R_PROFILE_USER"));
        assert!(!line.environ_user);
        assert!(!line.full_env().iter().any(|(k, _)| k == "R_ENVIRON_USER"));
        assert!(line.env.iter().any(|(k, _)| k == "R_LIBS_USER"));
    }

    #[cfg(unix)]
    #[test]
    fn sh_quoting() {
        assert_eq!(sh_quote("abc"), "'abc'");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("$HOME \"x\""), "'$HOME \"x\"'");
    }

    #[cfg(unix)]
    #[test]
    fn unix_launcher_text() {
        let root = Path::new("/home/me/my tools/r/todo");
        let rscript = Path::new("/opt/R/4.5.2/lib/R/bin/Rscript");
        let line = command_line(
            root,
            "todo",
            &cmd(CommandKind::Rapp, Default::default()),
            rscript,
            false,
        );
        let text = unix_launcher("todo", "4.5.2", "todo", &line);
        assert!(text.starts_with("#!/bin/sh\n# Launcher of the `todo` command"));
        // Never Rapp's second line, so Rapp leaves it alone.
        assert_eq!(super::super::links::rapp_launcher_package_of(&text), None);
        assert!(text.contains("\nR='/opt/R/4.5.2/lib/R/bin/Rscript'\n"));
        assert!(text.contains("R_LIBS_USER='/home/me/my tools/r/todo/.rvenv/lib'"));
        assert!(text.contains("\nexport R_ENVIRON_USER=\"$HOME/.Renviron\"\n"));
        assert!(text.contains(
            "\nexec \"$R\" '--default-packages=base,todo' '-e' 'Rapp::run()' \
             '/home/me/my tools/r/todo/.rvenv/lib/todo/exec/todo.R' \"$@\"\n"
        ));
        assert!(text.contains("echo 'R 4.5.2 of tool todo is not installed, run' >&2"));

        // Quotes in paths.
        let root = Path::new("/home/it's/r/todo");
        let line = command_line(
            root,
            "todo",
            &cmd(CommandKind::Rscript, Default::default()),
            rscript,
            false,
        );
        let text = unix_launcher("todo", "4.5.2", "todo", &line);
        assert!(text.contains("'/home/it'\\''s/r/todo/.rvenv/lib/todo/exec/todo.R'"));
    }

    #[cfg(unix)]
    #[test]
    fn launchers_run() {
        // A fake Rscript that prints its arguments and some variables.
        let tmp = tempfile::tempdir().unwrap();
        let rscript = tmp.path().join("Rscript");
        write_executable(
            &rscript,
            "#!/bin/sh\nfor a in \"$@\"; do echo \"arg:$a\"; done\n\
             echo \"lib:$R_LIBS_USER\"\necho \"name:$RAPP_LAUNCHER_NAME\"\n",
        )
        .unwrap();
        let root = tmp.path().join("it's a tool");
        let line = command_line(
            &root,
            "todo",
            &cmd(CommandKind::Rapp, Default::default()),
            &rscript,
            false,
        );
        let launcher = tmp.path().join("todo");
        write_launcher(&launcher, "todo", "4.5.2", "todo", &line).unwrap();
        let out = std::process::Command::new(&launcher)
            .args(["a b", "it's"])
            .output()
            .unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        let script = root.join(".rvenv/lib/todo/exec/todo.R");
        assert_eq!(
            out,
            format!(
                "arg:--default-packages=base,todo\narg:-e\narg:Rapp::run()\narg:{}\n\
                 arg:a b\narg:it's\nlib:{}\nname:todo\n",
                script.display(),
                root.join(".rvenv/lib").display()
            )
        );

        // R is gone.
        std::fs::remove_file(&rscript).unwrap();
        let out = std::process::Command::new(&launcher).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(
            err.contains("R 4.5.2 of tool todo is not installed"),
            "{}",
            err
        );
        assert!(
            err.contains("`rig tool install --reinstall todo`"),
            "{}",
            err
        );
    }

    #[test]
    fn profile() {
        let text = profile_text(Path::new("/t/r/todo"), "todo");
        assert!(
            text.contains("R_LIBS_USER = \"/t/r/todo/.rvenv/lib\""),
            "{}",
            text
        );
        assert!(text.contains("R_LIBS = \"\""), "{}", text);
        assert!(!text.contains("RVENV ="), "{}", text);
        assert_eq!(r_string("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }

    #[cfg(windows)]
    #[test]
    fn shim_configs() {
        let root = Path::new("C:/Users/me/AppData/Roaming/rig/data/tools/r/todo");
        let rscript = Path::new("C:/Program Files/R/R-4.5.2/bin/x64/Rscript.exe");
        let line = command_line(
            root,
            "todo",
            &cmd(CommandKind::Rapp, Default::default()),
            rscript,
            false,
        );
        let cfg = shim_config("todo", "4.5.2", &line);
        assert_eq!(cfg.target, "C:/Program Files/R/R-4.5.2/bin/x64/Rscript.exe");
        assert_eq!(cfg.args[0], "--default-packages=base,todo");
        assert!(cfg.env.iter().any(|(k, _)| k == "R_ENVIRON_USER"));
        assert!(cfg
            .env
            .contains(&("RAPP_LAUNCHER_NAME".to_string(), "todo".to_string())));
        assert!(cfg.missing.contains("rig tool install --reinstall todo"));
        let text = crate::shim_format::format_config(&cfg).unwrap();
        assert_eq!(crate::shim_format::parse_config(&text).unwrap(), cfg);
    }

    fn spec() -> EnvSpec {
        EnvSpec {
            pkg: "todo".to_string(),
            dep: requirement_dep(&VersionReq::parse(">=1.0").unwrap()),
            requirement: ">=1.0".to_string(),
            from: None,
            with: vec!["cli".to_string()],
            with_deps: vec![("cli".to_string(), Dependency::Version("*".to_string()))],
            exclude_newer: Some("2026-06-01".to_string()),
            startup_files: false,
        }
    }

    fn pin() -> RPin {
        RPin {
            name: "4.5.2".to_string(),
            version: "4.5.2".to_string(),
            arch: "arm64".to_string(),
        }
    }

    #[test]
    fn generated_manifests() {
        let manifest = spec().manifest(&pin(), false).unwrap();
        assert_eq!(
            manifest.dependencies.get("R"),
            Some(&Dependency::Version("~4.5".to_string()))
        );
        assert_eq!(
            manifest.dependencies.get("todo"),
            Some(&Dependency::Version(">=1.0".to_string()))
        );
        assert!(manifest.dependencies.contains_key("cli"));
        assert!(!manifest.dependencies.contains_key(RAPP));
        assert_eq!(
            manifest.tool["rig"]["exclude-newer"].as_str(),
            Some("2026-06-01")
        );
        let manifest = spec().manifest(&pin(), true).unwrap();
        assert!(manifest.dependencies.contains_key(RAPP));
        // It is a valid manifest.
        let text = toml::to_string(&manifest).unwrap();
        let back: Rproj = toml::from_str(&text).unwrap();
        assert_eq!(back.dependencies, manifest.dependencies);
    }

    #[test]
    fn cache_keys() {
        let with = vec!["cli".to_string()];
        let key = cache_key("todo@>=1.0", &with, &pin(), Some("2026-06-01"));
        assert_eq!(key.len(), 16);
        assert_eq!(
            key,
            cache_key("todo@>=1.0", &with, &pin(), Some("2026-06-01"))
        );
        assert_ne!(key, cache_key("todo", &with, &pin(), Some("2026-06-01")));
        assert_ne!(
            key,
            cache_key("todo@>=1.0", &[], &pin(), Some("2026-06-01"))
        );
        assert_ne!(key, cache_key("todo@>=1.0", &with, &pin(), None));
        let mut r = pin();
        r.version = "4.6.0".to_string();
        assert_ne!(key, cache_key("todo@>=1.0", &with, &r, Some("2026-06-01")));
        r = pin();
        r.arch = "x86_64".to_string();
        assert_ne!(key, cache_key("todo@>=1.0", &with, &r, Some("2026-06-01")));
    }

    #[test]
    fn repo_references() {
        assert!(is_repo_reference("lintr"));
        assert!(is_repo_reference("lintr@3.2.0"));
        assert!(!is_repo_reference("r-lib/lintr"));
        assert!(!is_repo_reference("./pkg"));
        assert!(!is_repo_reference("url::https://example.com/x_1.0.tar.gz"));
    }

    #[test]
    fn real_names_from_the_metadata() {
        assert_eq!(real_package_name("rapp"), "Rapp");
        assert_eq!(real_package_name("Rapp"), "Rapp");
        assert_eq!(real_package_name("CLI"), "cli");
        assert_eq!(
            real_package_name("NoSuchPackageAnywhere"),
            "NoSuchPackageAnywhere"
        );
    }
}
